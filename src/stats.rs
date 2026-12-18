use std::{collections::HashMap, mem, process::Command, time::Instant};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Machine {
    busy: u64,
    idle: u64,
    used: u64,
    pub ram: u64,
    pub swap: u64,
    pub available: u64,
    read: u64,
    write: u64,
    received: u64,
    sent: u64,
    ticks: u64,
    seconds_per_tick: f64,
    pub gpu: i32,
    pub battery: i32,
    pub cores: i32,
    chip: [u8; 96],
}

unsafe extern "C" {
    fn raster_machine(machine: *mut Machine) -> bool;
}

impl Machine {
    pub fn chip(&self) -> &str {
        std::str::from_utf8(&self.chip)
            .unwrap_or("Mac")
            .trim_end_matches('\0')
    }
}

type Pair = [u64; 2];

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub cpu: Option<f64>,
    pub memory: u64,
    pub disk: Option<Pair>,
    pub network: Option<Pair>,
    pub resident_only: bool,
}

impl Usage {
    fn add(&mut self, other: Self) {
        // Keep available readings when another helper is protected or still warming up.
        let combine = |a: Option<Pair>, b: Option<Pair>| match (a, b) {
            (Some(a), Some(b)) => Some([a[0] + b[0], a[1] + b[1]]),
            _ => a.or(b),
        };
        if let Some(cpu) = other.cpu {
            *self.cpu.get_or_insert(0.) += cpu;
        }
        self.memory += other.memory;
        self.disk = combine(self.disk, other.disk);
        self.network = combine(self.network, other.network);
        self.resident_only |= other.resident_only;
    }
}

pub struct Process {
    pub pid: i32,
    pub name: String,
    pub usage: Usage,
}

pub struct Group {
    pub key: String,
    pub name: String,
    pub app: bool,
    pub usage: Usage,
    pub members: Vec<Process>,
}

pub struct Report {
    pub machine: Machine,
    pub system: Usage,
    pub groups: Vec<Group>,
    pub count: usize,
    pub network_ok: bool,
}

struct Counters {
    path: String,
    parent: i32,
    start: u64,
    cpu_seconds: f64,
    memory: u64,
    disk: Option<Pair>,
    network: Option<Pair>,
}

pub struct Sample {
    at: Instant,
    machine: Machine,
    processes: HashMap<i32, Counters>,
    network_ok: bool,
}

fn rate(now: Pair, old: Pair, dt: f64) -> Option<Pair> {
    if now[0] == u64::MAX || old[0] == u64::MAX {
        return None;
    }
    let bytes = |i: usize| (now[i].saturating_sub(old[i]) as f64 / dt).round() as u64;
    Some([bytes(0), bytes(1)])
}

fn net_row(line: &str) -> Option<(i32, Pair)> {
    // nettop truncates names, which may themselves contain dots and commas.
    let mut cols = line.trim_end_matches(',').rsplitn(3, ',');
    let out = cols.next()?.parse().ok()?;
    let input = cols.next()?.parse().ok()?;
    let pid = cols.next()?.rsplit_once('.')?.1.parse().ok()?;
    Some((pid, [input, out]))
}

fn nettop() -> Option<HashMap<i32, Pair>> {
    let output = Command::new("/usr/bin/nettop")
        .args([
            "-n",
            "-x",
            "-P",
            "-L",
            "1",
            "-t",
            "external",
            "-J",
            "bytes_in,bytes_out",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !text.starts_with(",bytes_in,bytes_out") {
        return None;
    }
    Some(text.lines().skip(1).filter_map(net_row).collect())
}

fn executable(pid: i32, path: &str) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n > 0 {
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    } else {
        path.to_owned()
    }
}

fn read_process(line: &str, seconds_per_tick: f64) -> Option<(i32, Counters)> {
    let mut rest = line.trim_start();
    let mut next = || {
        let (value, tail) = rest.split_once(char::is_whitespace)?;
        rest = tail.trim_start();
        Some(value)
    };
    let pid: i32 = next()?.parse().ok()?;
    let parent: i32 = next()?.parse().ok()?;
    let rss: u64 = next()?.parse().ok()?;
    let time = next()?;
    if parent == std::process::id() as i32 && rest == "/bin/ps" {
        return None;
    }
    let path = executable(pid, rest);
    let mut r: libc::rusage_info_v2 = unsafe { mem::zeroed() };
    // libproc takes a pointer to the struct for the requested flavor, despite its opaque typedef.
    let ok = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut r).cast()) } == 0;
    let mut data = Counters {
        parent,
        path,
        start: r.ri_proc_start_abstime,
        memory: r.ri_phys_footprint,
        cpu_seconds: (r.ri_user_time + r.ri_system_time) as f64 * seconds_per_tick,
        disk: ok.then_some([r.ri_diskio_bytesread, r.ri_diskio_byteswritten]),
        network: None,
    };
    // Our short-lived ps and nettop helpers exit between snapshots.
    if ok && pid == std::process::id() as i32 {
        data.cpu_seconds +=
            (r.ri_child_user_time + r.ri_child_system_time) as f64 * seconds_per_tick;
    }
    if !ok {
        // macOS restricts other users' task counters. ps still exposes CPU time and RSS.
        let (min, sec) = time.split_once(':')?;
        data.cpu_seconds = min.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?;
        data.memory = rss * 1024;
    }
    Some((pid, data))
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn owner<'a>(p: &'a Counters, all: &'a HashMap<i32, Counters>) -> &'a str {
    let mut current = p;
    // Prefer the outer bundle, then follow the launch tree for unbundled tools.
    for _ in 0..all.len() {
        if let Some((bundle, _)) = current.path.split_once(".app/") {
            return &current.path[..bundle.len() + 4];
        }
        if current.parent <= 1 {
            break;
        }
        let Some(parent) = all.get(&current.parent) else {
            break;
        };
        current = parent;
    }
    &p.path
}

impl Sample {
    pub fn collect() -> Result<Self, &'static str> {
        let mut machine: Machine = unsafe { mem::zeroed() };
        if !unsafe { raster_machine(&mut machine) } || machine.cores < 1 {
            return Err("Cannot read hardware counters");
        }
        let at = Instant::now();
        let list = Command::new("/bin/ps")
            .env("LC_ALL", "C")
            .args(["-Aww", "-o", "pid=,ppid=,rss=,time=,comm="])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .ok_or("Cannot read running processes")?;
        let mut processes: HashMap<_, _> = String::from_utf8_lossy(&list.stdout)
            .lines()
            .filter_map(|s| read_process(s, machine.seconds_per_tick))
            .collect();
        if processes.is_empty() {
            return Err("No process readings returned");
        }
        let traffic = nettop();
        if let Some(values) = &traffic {
            for (pid, p) in &mut processes {
                p.network = Some(values.get(pid).copied().unwrap_or_default());
            }
        }
        Ok(Self {
            at,
            machine,
            processes,
            network_ok: traffic.is_some(),
        })
    }

    pub fn report(&self, previous: Option<&Self>) -> Report {
        let m = self.machine;
        let prev =
            previous.filter(|s| self.at > s.at && self.at.duration_since(s.at).as_secs() < 5);
        let dt = prev.map_or(1., |s| self.at.duration_since(s.at).as_secs_f64());
        let mut system = Usage {
            memory: m.used,
            ..Default::default()
        };
        if let Some(old) = prev.map(|s| s.machine) {
            let busy = m.busy.saturating_sub(old.busy);
            let total = busy + m.idle.saturating_sub(old.idle);
            system.cpu = (total != 0).then(|| 100. * busy as f64 / total as f64);
            system.disk = rate([m.read, m.write], [old.read, old.write], dt);
            system.network = rate([m.received, m.sent], [old.received, old.sent], dt);
        }
        let mut groups: HashMap<&str, Group> = HashMap::new();
        for (&pid, p) in &self.processes {
            let mut usage = Usage {
                memory: p.memory,
                resident_only: p.disk.is_none(),
                ..Default::default()
            };
            if let Some(prev) = prev {
                let old = prev
                    .processes
                    .get(&pid)
                    .filter(|old| old.start == p.start && old.path == p.path);
                // A helper born in this interval has a known zero baseline, even after PID reuse.
                if old.is_some() || p.start > prev.machine.ticks {
                    let cpu = p.cpu_seconds - old.map_or(0., |o| o.cpu_seconds);
                    usage.cpu = Some((cpu * 100. / dt / m.cores as f64).clamp(0., 100.));
                    let delta = |now: Option<Pair>, old: Option<Pair>| {
                        now.and_then(|a| rate(a, old.unwrap_or_default(), dt))
                    };
                    usage.disk = delta(p.disk, old.and_then(|o| o.disk));
                    if prev.network_ok {
                        usage.network = delta(p.network, old.and_then(|o| o.network));
                    }
                }
            }
            let key = owner(p, &self.processes);
            let group = groups
                .entry(key)
                .and_modify(|g| g.usage.add(usage))
                .or_insert_with(|| Group {
                    key: key.to_owned(),
                    name: base(key).trim_end_matches(".app").to_owned(),
                    app: key.ends_with(".app")
                        && (!key.starts_with("/System/Library/") || key.ends_with("/Finder.app")),
                    usage,
                    members: Vec::new(),
                });
            group.members.push(Process {
                name: base(&p.path).to_owned(),
                pid,
                usage,
            });
        }
        Report {
            machine: m,
            system,
            groups: groups.into_values().collect(),
            count: self.processes.len(),
            network_ok: self.network_ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_network_names_and_counter_resets() {
        assert_eq!(
            net_row("app,inc.renderer.433,5000,240,"),
            Some((433, [5000, 240]))
        );
        assert_eq!(net_row(",bytes_in,bytes_out,"), None);
        assert_eq!(rate([5100, 2], [100, 9000], 2.), Some([2500, 0]));
        assert_eq!(rate([u64::MAX, 0], [0, 0], 1.), None);
    }

    #[test]
    fn installed_app_groups_helpers_and_child_tools_once() {
        let process = |parent, path: &str| Counters {
            parent,
            path: path.to_owned(),
            start: 42,
            memory: 2000,
            cpu_seconds: 1.,
            disk: Some([10, 15]),
            network: Some([100, 20]),
        };
        let mut machine: Machine = unsafe { mem::zeroed() };
        machine.cores = 4;
        machine.ticks = 100;
        let mut sample = Sample {
            machine,
            at: Instant::now(),
            network_ok: true,
            processes: HashMap::from([
                (2, process(1, "/Applications/Art.app/Contents/MacOS/Art")),
                (
                    3,
                    process(
                        1,
                        "/Applications/Art.app/Contents/Helpers/Print.app/Contents/MacOS/Print",
                    ),
                ),
                (4, process(2, "/usr/bin/tool")),
                (5, process(1, "/usr/bin/tool")),
            ]),
        };
        let mut previous = Sample {
            machine,
            at: sample.at,
            processes: HashMap::new(),
            network_ok: true,
        };
        for (&pid, p) in &mut sample.processes {
            previous.processes.insert(pid, process(p.parent, &p.path));
            p.cpu_seconds += 0.5;
            p.disk = Some([110, 15]);
        }
        sample.at += std::time::Duration::from_secs(2);
        let report = sample.report(Some(&previous));
        assert_eq!(report.groups.len(), 2);
        let app = report.groups.iter().find(|g| g.app).unwrap();
        assert_eq!(app.name, "Art");
        assert_eq!(app.members.len(), 3);
        assert_eq!(app.usage.memory, 6000);
        assert_eq!(app.usage.disk, Some([150, 0]));
        assert_eq!(app.usage.cpu, Some(18.75));
        let mut new_worker = process(2, "/usr/bin/worker");
        new_worker.start = 101;
        sample.processes.insert(6, new_worker);
        sample.processes.insert(7, process(2, "/usr/bin/unknown"));
        sample.processes.get_mut(&5).unwrap().start += 1;
        let report = sample.report(Some(&previous));
        let app = report.groups.iter().find(|g| g.app).unwrap();
        assert_eq!(app.usage.cpu, Some(31.25));
        assert_eq!(app.usage.disk, Some([155, 8]));
        assert!(
            report
                .groups
                .iter()
                .find(|g| !g.app)
                .unwrap()
                .usage
                .cpu
                .is_none()
        );
    }

    #[test]
    fn real_mac_intervals() {
        let cpu_clock = || {
            let mut time = unsafe { mem::zeroed() };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) },
                0
            );
            let mut children: libc::rusage = unsafe { mem::zeroed() };
            assert_eq!(
                unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut children) },
                0
            );
            let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            time.tv_sec as f64
                + time.tv_nsec as f64 / 1e9
                + secs(children.ru_utime)
                + secs(children.ru_stime)
        };
        let pid = std::process::id() as i32;
        let first = Sample::collect().unwrap();
        let started = cpu_clock();
        let memory = vec![0xabu8; 16 * 1024 * 1024];
        let now = Instant::now();
        while now.elapsed().as_millis() < 350 {
            std::hint::spin_loop();
        }
        let second = Sample::collect().unwrap();
        let elapsed = cpu_clock() - started;
        let report = second.report(Some(&first));
        std::hint::black_box(&memory);
        assert!(report.system.memory > 0 && report.system.memory <= report.machine.ram);
        assert!((0.0..=100.0).contains(&report.system.cpu.unwrap()));
        assert_eq!(
            report.groups.iter().map(|g| g.members.len()).sum::<usize>(),
            report.count
        );
        let usage = report
            .groups
            .iter()
            .flat_map(|g| &g.members)
            .find(|p| p.pid == pid)
            .unwrap()
            .usage;
        let measured =
            usage.cpu.unwrap() * (second.at - first.at).as_secs_f64() * report.machine.cores as f64
                / 100.;
        let growth = usage.memory.saturating_sub(first.processes[&pid].memory);
        eprintln!(
            "CPU {:.3}s vs process clock {:.3}s, footprint grew by {:.1} MiB for 16 MiB allocated",
            measured,
            elapsed,
            growth as f64 / 1048576.
        );
        assert!((measured - elapsed).abs() < 0.08 && measured > 0.);
        assert!(growth > 12 * 1024 * 1024);
    }
}
