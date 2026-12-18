use std::{collections::HashMap, mem, path::Path, process::Command, sync::Arc};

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
    pressure: u32,
    chip: [u8; 96],
}

unsafe extern "C" {
    fn raster_machine(machine: *mut Machine, summary: bool) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
    Unknown,
}

impl Machine {
    pub fn uptime(&self) -> f64 {
        self.ticks as f64 * self.seconds_per_tick
    }

    pub fn pressure(&self) -> Pressure {
        // The sysctl returns DISPATCH_MEMORYPRESSURE flags, not XNU's internal level.
        match self.pressure {
            1 => Pressure::Normal,
            2 => Pressure::Warning,
            4 => Pressure::Critical,
            _ => Pressure::Unknown,
        }
    }

    pub fn chip(&self) -> &str {
        std::str::from_utf8(&self.chip)
            .unwrap_or("Mac")
            .trim_end_matches('\0')
    }
}

type Pair = [u64; 2];

#[derive(Default, Clone, Copy, Debug, PartialEq)]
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
            (Some(a), Some(b)) => Some([a[0].saturating_add(b[0]), a[1].saturating_add(b[1])]),
            _ => a.or(b),
        };
        if let Some(cpu) = other.cpu {
            *self.cpu.get_or_insert(0.) += cpu;
        }
        self.memory = self.memory.saturating_add(other.memory);
        self.disk = combine(self.disk, other.disk);
        self.network = combine(self.network, other.network);
        self.resident_only |= other.resident_only;
    }
}

pub struct Process {
    pub pid: i32,
    path: Arc<str>,
    pub usage: Usage,
}

impl Process {
    pub fn name(&self) -> &str {
        base(&self.path)
    }
}

pub struct Group {
    pub key: Arc<str>,
    pub app: bool,
    pub usage: Usage,
    pub members: Vec<Process>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    App,
    Process,
    Project,
}

pub fn project_root(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|p| p.join(".git").exists())
}

// Only project queries need a working directory. Never run git in another process's directory.
fn project(pid: i32, cache: &mut HashMap<String, Option<Arc<str>>>) -> Option<Arc<str>> {
    let mut info: libc::proc_vnodepathinfo = unsafe { mem::zeroed() };
    let size = mem::size_of_val(&info) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    let path = info.pvi_cdir.vip_path.as_flattened();
    // Darwin returns a fixed-size, NUL-terminated char array.
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast(), path.len()) };
    let cwd = std::ffi::CStr::from_bytes_until_nul(bytes)
        .ok()?
        .to_str()
        .ok()?;
    if !cwd.starts_with('/') {
        return None;
    }
    cache
        .entry(cwd.to_owned())
        .or_insert_with(|| project_root(Path::new(cwd))?.to_str().map(Arc::from))
        .clone()
}

fn add_project(groups: &mut HashMap<Arc<str>, Group>, root: Arc<str>, member: Process) {
    let group = groups.entry(root).or_insert_with_key(|root| Group {
        key: root.clone(),
        app: false,
        usage: Usage::default(),
        members: Vec::with_capacity(1),
    });
    group.usage.add(member.usage);
    group.members.push(member);
}

impl Group {
    pub fn name(&self) -> &str {
        app_name(&self.key)
    }
}

pub fn app_name(key: &str) -> &str {
    base(key).trim_end_matches(".app")
}

pub struct Report {
    pub timestamp: libc::time_t,
    pub previous_tick: Option<f64>,
    pub machine: Machine,
    pub system: Usage,
    pub groups: Vec<Group>,
    pub count: usize,
    pub network_ok: bool,
}

struct Counters {
    remote_user: Option<bool>,
    path: Arc<str>,
    executable: String,
    coalition: Option<u64>,
    parent: i32,
    start: u64,
    cpu_seconds: f64,
    memory: u64,
    disk: Option<Pair>,
    network: Option<Pair>,
}

pub struct Sample {
    pub timestamp: libc::time_t,
    machine: Machine,
    processes: HashMap<i32, Counters>,
    pub network_ok: bool,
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

fn executable(pid: i32) -> String {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned()
}

fn resource_coalition(pid: i32) -> Option<u64> {
    // XNU proc_info_private.h: resource and jetsam IDs followed by three reserved words.
    const PROC_PIDCOALITIONINFO: i32 = 20;
    let mut ids = [0u64; 5];
    let size = mem::size_of_val(&ids) as i32;
    let n =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDCOALITIONINFO, 0, ids.as_mut_ptr().cast(), size) };
    // Never infer an app from launchd's system coalition or an unrecognized ABI.
    (n == size && ids[0] > 1).then_some(ids[0])
}

fn rusage(pid: i32) -> Option<libc::rusage_info_v2> {
    let mut r = unsafe { mem::zeroed::<libc::rusage_info_v2>() };
    let ok = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut r).cast()) } == 0;
    ok.then_some(r)
}

fn native_counters(
    pid: i32,
    parent: i32,
    path: Arc<str>,
    executable: String,
    r: libc::rusage_info_v2,
    scale: f64,
) -> Counters {
    let mut ticks = r.ri_user_time + r.ri_system_time;
    if pid == std::process::id() as i32 {
        // Our short-lived ps and nettop helpers exit between snapshots.
        ticks += r.ri_child_user_time + r.ri_child_system_time;
    }
    Counters {
        remote_user: None,
        path,
        executable,
        parent,
        coalition: resource_coalition(pid),
        start: r.ri_proc_start_abstime,
        cpu_seconds: ticks as f64 * scale,
        memory: r.ri_phys_footprint,
        disk: Some([r.ri_diskio_bytesread, r.ri_diskio_byteswritten]),
        network: None,
    }
}

fn read_process(line: &str, scale: f64, previous: Option<&Sample>) -> Option<(i32, Counters)> {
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
    let usage = rusage(pid);
    let physical = if usage.is_some() || !rest.starts_with('/') {
        executable(pid)
    } else {
        String::new()
    };
    let name = if !rest.starts_with('/') && !physical.is_empty() {
        physical.as_str()
    } else {
        rest
    };
    // History shares unchanged paths across samples, including protected processes.
    let path = previous
        .and_then(|s| s.processes.get(&pid))
        .filter(|old| old.path.as_ref() == name)
        .map_or_else(|| Arc::from(name), |old| old.path.clone());
    if let Some(r) = usage {
        return Some((pid, native_counters(pid, parent, path, physical, r, scale)));
    }
    // macOS restricts other users' task counters. ps still exposes CPU time and RSS.
    let (min, sec) = time.split_once(':')?;
    Some((
        pid,
        Counters {
            remote_user: None,
            path,
            executable: physical,
            parent,
            coalition: resource_coalition(pid),
            start: 0,
            memory: rss * 1024,
            cpu_seconds: min.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?,
            disk: None,
            network: None,
        },
    ))
}

fn refresh(pid: i32, old: &Counters, scale: f64) -> Option<Counters> {
    if old.start == 0 || old.executable.is_empty() {
        return None;
    }
    let r = rusage(pid)?;
    // ps preserves launch paths inside app bundles. Only reuse one for the same executable
    // and process lifetime. The parent can change when a process is reparented.
    let physical = executable(pid);
    if old.start != r.ri_proc_start_abstime || old.executable != physical {
        return None;
    }
    let mut b: libc::proc_bsdshortinfo = unsafe { mem::zeroed() };
    let size = mem::size_of_val(&b) as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut b).cast(),
            size,
        )
    };
    (n == size && b.pbsi_pid == pid as u32).then(|| {
        native_counters(
            pid,
            b.pbsi_ppid as i32,
            old.path.clone(),
            physical,
            r,
            scale,
        )
    })
}

fn process_ids() -> Option<Vec<i32>> {
    let estimate = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if estimate <= 0 {
        return None;
    }
    let mut ids = vec![0; estimate as usize + 128];
    let size = mem::size_of_val(&ids[..]).try_into().ok()?;
    let n = unsafe { libc::proc_listallpids(ids.as_mut_ptr().cast(), size) };
    // When the list grew to fill the buffer, use the full ps scan instead of losing rows.
    if n <= 0 || n as usize >= ids.len() {
        return None;
    }
    ids.truncate(n as usize);
    Some(ids)
}

fn processes(
    previous: Option<&Sample>,
    scale: f64,
) -> Result<HashMap<i32, Counters>, &'static str> {
    let mut all = HashMap::new();
    let mut needed = Vec::new();
    if let Some(old) = previous
        && let Some(ids) = process_ids()
    {
        for pid in ids.into_iter().filter(|pid| *pid > 0) {
            // Read our own child CPU time at the same point after ps each interval.
            if pid != std::process::id() as i32
                && let Some(p) = old.processes.get(&pid).and_then(|p| refresh(pid, p, scale))
            {
                all.insert(pid, p);
            } else {
                needed.push(pid.to_string());
            }
        }
        if needed.is_empty() && !all.is_empty() {
            return Ok(all);
        }
    }
    let mut command = Command::new("/bin/ps");
    if needed.is_empty() {
        command.arg("-Aww");
    } else {
        command.args(["-ww", "-p", &needed.join(",")]);
    }
    let list = command
        .env("LC_ALL", "C")
        .args(["-o", "pid=,ppid=,rss=,time=,comm="])
        .output();
    match list {
        Ok(output) if output.status.success() => {
            let known = all.len();
            all.extend(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|s| read_process(s, scale, previous)),
            );
            if all.len() > known {
                return Ok(all);
            }
        }
        _ if needed.is_empty() => return Err("Cannot read running processes"),
        _ => {}
    }
    if needed.is_empty() {
        Err("No process readings returned")
    } else {
        processes(None, scale)
    }
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn bundle(path: &str) -> Option<&str> {
    let (prefix, _) = path.split_once(".app/")?;
    Some(&path[..prefix.len() + 4])
}

fn is_app(key: &str) -> bool {
    key.ends_with(".app") && (!key.starts_with("/System/Library/") || key.ends_with("/Finder.app"))
}

fn owner<'a>(p: &'a Counters, all: &'a HashMap<i32, Counters>) -> &'a str {
    let mut current = p;
    // Prefer the outer bundle, then follow the launch tree for unbundled tools.
    for _ in 0..all.len() {
        if let Some(key) = bundle(&current.path) {
            return key;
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
    pub fn system(summary: bool) -> Result<Self, &'static str> {
        let mut machine: Machine = unsafe { mem::zeroed() };
        if !unsafe { raster_machine(&mut machine, summary) } || machine.cores < 1 {
            return Err("Cannot read hardware counters");
        }
        let timestamp = unsafe { libc::time(std::ptr::null_mut()) };
        Ok(Self {
            timestamp,
            machine,
            processes: HashMap::new(),
            network_ok: false,
        })
    }

    pub fn collect(previous: Option<&Self>, summary: bool) -> Result<Self, &'static str> {
        if summary {
            return Self::system(true);
        }
        let mut sample = Self::system(false)?;
        sample.read_processes(previous, true)?;
        Ok(sample)
    }

    // A project snapshot needs working directories and footprints, not launch paths.
    // Fall back to the full scan if a project member needs ps for its RSS.
    pub fn project_memory() -> Option<Report> {
        let mut report = Self::system(true).ok()?.report(None);
        let mut projects = HashMap::new();
        let mut groups = HashMap::new();
        for pid in process_ids()? {
            if pid <= 0 || pid == std::process::id() as i32 {
                continue;
            }
            let Some(root) = project(pid, &mut projects) else {
                continue;
            };
            let usage = Usage {
                memory: rusage(pid)?.ri_phys_footprint,
                ..Usage::default()
            };
            add_project(
                &mut groups,
                root.clone(),
                Process {
                    pid,
                    path: root,
                    usage,
                },
            );
            report.count += 1;
        }
        report.groups.extend(groups.into_values());
        Some(report)
    }

    pub fn cli_top(
        previous: Option<&Self>,
        rows_only: bool,
        network: bool,
    ) -> Result<Self, &'static str> {
        let mut sample = Self::system(rows_only)?;
        sample.read_processes(previous, network)?;
        // Omit this observer only. A separately running Raster desktop app is real usage.
        sample.processes.remove(&(std::process::id() as i32));
        Ok(sample)
    }

    fn read_processes(
        &mut self,
        previous: Option<&Self>,
        network: bool,
    ) -> Result<(), &'static str> {
        self.processes = processes(
            previous.filter(|s| !s.processes.is_empty()),
            self.machine.seconds_per_tick,
        )?;
        if network && let Some(traffic) = nettop() {
            self.network_ok = true;
            for (pid, p) in &mut self.processes {
                p.network = Some(traffic.get(pid).copied().unwrap_or_default());
            }
        }
        Ok(())
    }

    pub fn remote(data: &[u8]) -> Option<Self> {
        // Process tuples keep the once-a-second SSH stream compact.
        #[derive(serde::Deserialize)]
        struct Row(i32, String, u64, f64, u64, Option<Pair>, bool);
        #[derive(serde::Deserialize)]
        struct Snapshot {
            uptime: f64,
            cores: i32,
            ram: u64,
            used: u64,
            swap: Option<u64>,
            free: Option<u64>,
            cpu: Pair,
            disk: Option<Pair>,
            network: Option<Pair>,
            processes: Vec<Row>,
        }
        let s: Snapshot = serde_json::from_slice(data).ok()?;
        if s.cores < 1 || s.ram == 0 || s.used > s.ram || s.uptime < 0. {
            return None;
        }
        let [read, write] = s.disk.unwrap_or([u64::MAX; 2]);
        let [received, sent] = s.network.unwrap_or([u64::MAX; 2]);
        let machine = Machine {
            busy: s.cpu[0],
            idle: s.cpu[1],
            used: s.used,
            ram: s.ram,
            swap: s.swap.unwrap_or(u64::MAX),
            available: s.free.unwrap_or(u64::MAX),
            read,
            write,
            received,
            sent,
            ticks: (s.uptime * 1e6) as u64,
            seconds_per_tick: 1e-6,
            gpu: -1,
            battery: -1,
            cores: s.cores,
            pressure: 0,
            chip: [0; 96],
        };
        let mut processes = HashMap::with_capacity(s.processes.len());
        for Row(pid, name, start, cpu_seconds, memory, disk, user) in s.processes {
            if pid < 1
                || cpu_seconds < 0.
                || name.is_empty()
                || name.len() > 1024
                || name.contains('/')
                || name.chars().any(char::is_control)
            {
                return None;
            }
            // Keep services separate from login processes sharing an executable name.
            let path = format!("{}/{name}", if user { "user" } else { "system" });
            let process = Counters {
                path: path.into(),
                remote_user: Some(user),
                start,
                cpu_seconds,
                memory,
                disk,
                parent: 0,
                executable: String::new(),
                coalition: None,
                network: None,
            };
            if processes.insert(pid, process).is_some() {
                return None;
            }
        }
        Some(Self {
            timestamp: unsafe { libc::time(std::ptr::null_mut()) },
            machine,
            processes,
            network_ok: false,
        })
    }

    fn interval(&self, earlier: &Self) -> Option<f64> {
        let dt = self.machine.uptime() - earlier.machine.uptime();
        (dt > 0. && dt < 5.).then_some(dt)
    }

    pub fn continuous(&self, earlier: &Self) -> bool {
        self.interval(earlier).is_some() && (0..=5).contains(&(self.timestamp - earlier.timestamp))
    }

    pub fn report(&self, previous: Option<&Self>) -> Report {
        self.report_by(previous, GroupBy::App)
    }

    pub fn report_by(&self, previous: Option<&Self>, by: GroupBy) -> Report {
        let m = self.machine;
        // Use the sampled machine's clock so transport delays can't distort rates.
        let dt = previous.and_then(|s| self.interval(s)).unwrap_or_default();
        let prev = previous.filter(|_| dt > 0.);
        let mut system = Usage {
            memory: m.used,
            ..Default::default()
        };
        if let Some(old) = prev.map(|s| s.machine) {
            let busy = m.busy.saturating_sub(old.busy);
            let total = busy.saturating_add(m.idle.saturating_sub(old.idle));
            system.cpu = (total != 0).then(|| 100. * busy as f64 / total as f64);
            system.disk = rate([m.read, m.write], [old.read, old.write], dt);
            system.network = rate([m.received, m.sent], [old.received, old.sent], dt);
        }
        // XPC and WebKit helpers can be launched by launchd outside their app bundle.
        // Ambiguous coalitions are never used to pick a winner.
        let mut apps = HashMap::new();
        if by == GroupBy::App {
            for p in self.processes.values() {
                if let (Some(id), Some(key)) = (p.coalition, bundle(&p.path).filter(|k| is_app(k)))
                {
                    let candidate = apps.entry(id).or_insert(Some(key));
                    if *candidate != Some(key) {
                        *candidate = None;
                    }
                }
            }
        }
        let mut groups = Vec::new();
        let mut projects = HashMap::new();
        let mut by_project = HashMap::new();
        let mut by_app = HashMap::new();
        for (&pid, p) in &self.processes {
            let mut usage = Usage {
                memory: p.memory,
                resident_only: p.remote_user.is_none() && p.disk.is_none(),
                ..Default::default()
            };
            if let Some(prev) = prev {
                let old = prev
                    .processes
                    .get(&pid)
                    .filter(|old| old.start == p.start && old.path == p.path);
                // A helper born in this interval has a known zero baseline, even after PID reuse.
                if old.is_some() || (p.remote_user.is_none() && p.start > prev.machine.ticks) {
                    let cpu = p.cpu_seconds - old.map_or(0., |o| o.cpu_seconds);
                    usage.cpu = Some((cpu * 100. / dt / m.cores as f64).clamp(0., 100.));
                    let delta = |now: Option<Pair>, old: Option<Pair>| {
                        now.and_then(|a| rate(a, old.unwrap_or_default(), dt))
                    };
                    if old.is_none_or(|o| o.disk.is_some()) {
                        usage.disk = delta(p.disk, old.and_then(|o| o.disk));
                    }
                    if prev.network_ok {
                        usage.network = delta(p.network, old.and_then(|o| o.network));
                    }
                }
            }
            let member = Process {
                path: p.path.clone(),
                pid,
                usage,
            };
            let group = match by {
                GroupBy::Process => {
                    groups.push(Group {
                        key: format!("{pid}:{}", p.start).into(),
                        app: false,
                        usage,
                        members: vec![member],
                    });
                    continue;
                }
                GroupBy::Project => {
                    let Some(root) = project(pid, &mut projects) else {
                        continue;
                    };
                    add_project(&mut by_project, root, member);
                    continue;
                }
                GroupBy::App => {
                    let mut key = owner(p, &self.processes);
                    if !is_app(key)
                        && let Some(Some(app)) = p.coalition.and_then(|id| apps.get(&id))
                    {
                        key = app;
                    }
                    by_app.entry(key).or_insert_with(|| Group {
                        key: if key == p.path.as_ref() {
                            p.path.clone()
                        } else {
                            key.into()
                        },
                        app: p.remote_user.unwrap_or_else(|| is_app(key)),
                        usage: Usage::default(),
                        members: Vec::with_capacity(1),
                    })
                }
            };
            group.usage.add(usage);
            group.members.push(member);
        }
        groups.extend(by_app.into_values());
        groups.extend(by_project.into_values());
        Report {
            timestamp: self.timestamp,
            previous_tick: prev.map(|s| s.machine.uptime()),
            machine: m,
            system,
            groups,
            count: self.processes.len(),
            network_ok: self.network_ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn remote_rates_follow_the_host_clock_and_process_lifetime() {
        let mut frame = serde_json::json!({
            "uptime": 13.25, "cores": 2, "ram": 8192, "used": 4150,
            "swap": null, "free": null, "cpu": [110, 490],
            "disk": null, "network": [1000, 2000],
            "processes": [
                [2,"node",31,1.0,300,[200,100],true],
                [3,"node",33,0.5,100,null,true],
                [4,"node",35,0.5,100,null,false]
            ]
        });
        let parse = |value: &serde_json::Value| Sample::remote(value.to_string().as_bytes());
        let first = parse(&frame).unwrap();
        frame["uptime"] = 15.25.into();
        frame["cpu"] = serde_json::json!([210, 790]);
        frame["network"] = serde_json::json!([1400, 8000]);
        frame["processes"][0][3] = 2.0.into();
        frame["processes"][0][5] = serde_json::json!([400, 110]);
        frame["processes"][1][2] = 500000.into();
        frame["processes"][1][3] = 12.0.into();
        let second = parse(&frame).unwrap();
        let r = second.report(Some(&first));
        assert_eq!(r.system.cpu, Some(25.));
        assert_eq!(r.system.network, Some([200, 3000]));
        assert_eq!(r.system.disk, None);
        assert_eq!(r.groups.len(), 2);
        let group = r.groups.iter().find(|g| g.app).unwrap();
        assert_eq!(group.name(), "node");
        assert_eq!(group.usage.cpu, Some(25.));
        assert_eq!(group.usage.memory, 400);
        assert_eq!(group.usage.disk, Some([100, 5]));
        assert_eq!(group.usage.network, None);
        assert!(first.report(Some(&second)).system.cpu.is_none());
        frame["processes"][0][1] = "/Applications/Bad.app".into();
        assert!(parse(&frame).is_none());
        frame["processes"] = serde_json::json!([]);
        assert!(parse(&frame).unwrap().report(None).groups.is_empty());
        frame["cores"] = 0.into();
        assert!(parse(&frame).is_none());
    }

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
            remote_user: None,
            parent,
            path: path.into(),
            executable: path.to_owned(),
            coalition: None,
            start: 42,
            memory: 2000,
            cpu_seconds: 1.,
            disk: Some([10, 15]),
            network: Some([100, 20]),
        };
        let mut machine: Machine = unsafe { mem::zeroed() };
        machine.cores = 4;
        machine.ticks = 100;
        machine.seconds_per_tick = 1.;
        let mut sample = Sample {
            machine,
            timestamp: 100,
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
            timestamp: sample.timestamp,
            processes: HashMap::new(),
            network_ok: true,
        };
        for (&pid, p) in &mut sample.processes {
            previous.processes.insert(pid, process(p.parent, &p.path));
            p.cpu_seconds += 0.5;
            p.disk = Some([110, 15]);
        }
        sample.machine.ticks += 2;
        let report = sample.report(Some(&previous));
        assert_eq!(report.groups.len(), 2);
        let app = report.groups.iter().find(|g| g.app).unwrap();
        assert_eq!(app.name(), "Art");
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

        // A detached helper follows its sole app, but shared coalitions are ambiguous.
        for pid in [2, 3, 5] {
            sample.processes.get_mut(&pid).unwrap().coalition = Some(12);
        }
        let linked = sample.report(Some(&previous));
        assert_eq!(linked.groups.len(), 1);
        assert_eq!(linked.groups[0].members.len(), sample.processes.len());
        assert_eq!(linked.groups[0].usage.memory, 12_000);
        let mut other = process(1, "/Applications/Editor.app/Contents/MacOS/Editor");
        other.coalition = Some(12);
        sample.processes.insert(8, other);
        let shared = sample.report(Some(&previous));
        assert_eq!(shared.groups.len(), 3);
        let tool = shared.groups.iter().find(|g| !g.app).unwrap();
        assert_eq!(tool.members.len(), 1);
        assert_eq!(tool.members[0].pid, 5);
        assert_eq!(
            shared.groups.iter().map(|g| g.usage.memory).sum::<u64>(),
            14_000
        );
    }

    #[test]
    fn refresh_rejects_reused_pids_and_changed_executables() {
        let pid = std::process::id() as i32;
        let mut old = native_counters(
            pid,
            1,
            "launch path".into(),
            executable(pid),
            rusage(pid).unwrap(),
            1.,
        );
        let current = refresh(pid, &old, 1.).unwrap();
        assert!(Arc::ptr_eq(&current.path, &old.path));
        assert_eq!(current.parent, unsafe { libc::getppid() });
        old.start += 1;
        assert!(refresh(pid, &old, 1.).is_none());
        old.start -= 1;
        old.executable.push_str(".previous");
        assert!(refresh(pid, &old, 1.).is_none());
    }

    #[test]
    fn menu_only_reads_mac_totals_without_application_data() {
        // Exercise a burst of queries from several monitors sharing the same host.
        let mut first = Sample::collect(None, true).unwrap();
        for _ in 0..16 {
            std::thread::sleep(std::time::Duration::from_millis(35));
            let second = Sample::collect(Some(&first), true).unwrap();
            let report = second.report(Some(&first));
            assert!((0.0..=100.0).contains(&report.system.cpu.unwrap()));
            assert!(report.system.memory > 0 && report.machine.ram >= report.system.memory);
            assert!(report.groups.is_empty() && !report.network_ok);
            first = second;
        }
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
        let first = Sample::collect(None, false).unwrap();
        let started = cpu_clock();
        let memory = vec![0xabu8; 16 * 1024 * 1024];
        let now = Instant::now();
        while now.elapsed().as_millis() < 350 {
            std::hint::spin_loop();
        }
        let second = Sample::collect(Some(&first), false).unwrap();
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
        let measured = usage.cpu.unwrap()
            * (second.machine.uptime() - first.machine.uptime())
            * report.machine.cores as f64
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
