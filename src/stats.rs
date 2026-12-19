use std::{
    borrow::Cow,
    cell::LazyCell,
    collections::HashMap,
    fmt::Write,
    mem,
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
};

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
    pub hardware: Hardware,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Hardware {
    pub gpu_memory: u64,
    pub wired: u64,
    pub compressed: u64,
    pub performance: u32,
    pub efficiency: u32,
    pub gpu_cores: u32,
    pub renderer: i32,
    pub tiler: i32,
    pub cycles: i32,
    thermal: i32,
    power: i32,
    pub celsius: [f32; 2],
    gpu_name: [u8; 96],
}

impl Hardware {
    fn unavailable() -> Self {
        Self {
            gpu_memory: u64::MAX,
            renderer: -1,
            tiler: -1,
            cycles: -1,
            thermal: -1,
            ..unsafe { mem::zeroed() }
        }
    }

    pub fn gpu_name(&self) -> Option<&str> {
        let name = std::str::from_utf8(&self.gpu_name)
            .ok()?
            .trim_end_matches('\0');
        (!name.is_empty()).then_some(name)
    }

    pub fn thermal(&self) -> Option<&'static str> {
        match self.thermal {
            0 => Some("Nominal"),
            1 => Some("Fair"),
            2 => Some("Serious"),
            3 => Some("Critical"),
            _ => None,
        }
    }

    pub fn power(&self) -> Option<&'static str> {
        match self.power {
            1 => Some("Battery"),
            2 => Some("AC power"),
            3 => Some("Charging"),
            4 => Some("AC · Not charging"),
            _ => None,
        }
    }
}

unsafe extern "C" {
    fn raster_machine(
        machine: *mut Machine,
        summary: bool,
        context: *mut std::ffi::c_void,
        core: extern "C" fn(*mut std::ffi::c_void, u64, u64),
        fan: extern "C" fn(*mut std::ffi::c_void, f32),
    ) -> bool;
    fn raster_gpu_times(
        context: *mut std::ffi::c_void,
        record: extern "C" fn(*mut std::ffi::c_void, i32, u64, u64),
    ) -> bool;
    fn raster_traffic(
        interfaces: u64,
        context: *mut std::ffi::c_void,
        record: extern "C" fn(*mut std::ffi::c_void, i32, u64, u64),
    ) -> bool;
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
    pub gpu: Option<f64>,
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
        if let Some(gpu) = other.gpu {
            *self.gpu.get_or_insert(0.) += gpu;
        }
        self.memory = self.memory.saturating_add(other.memory);
        self.disk = combine(self.disk, other.disk);
        self.network = combine(self.network, other.network);
        self.resident_only |= other.resident_only;
    }
}

pub struct Process {
    pub pid: i32,
    pub start: u64,
    pub stopped: bool,
    pub path: Arc<str>,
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

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    App,
    Process,
    Project,
}

pub fn project_root(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|p| p.join(".git").exists())
}

// T must be the zero-initializable Darwin output type for this flavor.
unsafe fn proc_info<T>(pid: i32, flavor: i32) -> Option<T> {
    let mut info: T = unsafe { mem::zeroed() };
    let size = mem::size_of::<T>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info)
}

// Only project queries need a working directory. Never run git in another process's directory.
fn project<'a>(
    pid: i32,
    cache: &mut HashMap<String, Option<usize>>,
    groups: &'a mut Vec<Group>,
) -> Option<&'a mut Group> {
    let info: libc::proc_vnodepathinfo = unsafe { proc_info(pid, libc::PROC_PIDVNODEPATHINFO)? };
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
    if let Some(index) = cache.get(cwd) {
        return groups.get_mut((*index)?);
    }
    let index = project_root(Path::new(cwd))
        .and_then(Path::to_str)
        .map(|root| {
            if let Some(Some(index)) = cache.get(root) {
                return *index;
            }
            let index = groups.len();
            groups.push(Group::new(root.into(), false));
            if root != cwd {
                cache.insert(root.to_owned(), Some(index));
            }
            index
        });
    cache.insert(cwd.to_owned(), index);
    groups.get_mut(index?)
}

impl Group {
    fn new(key: Arc<str>, app: bool) -> Self {
        Self {
            key,
            app,
            usage: Usage::default(),
            members: Vec::with_capacity(1),
        }
    }

    fn add(&mut self, process: Process) {
        self.usage.add(process.usage);
        self.members.push(process);
    }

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
    pub core_load: Vec<Option<f32>>,
    pub fans: Vec<Option<f32>>,
    pub groups: Vec<Group>,
    pub count: usize,
    pub network_ok: bool,
    pub gpu_ok: bool,
}

struct Counters {
    stopped: bool,
    remote_user: Option<bool>,
    path: Arc<str>,
    executable: Option<Arc<str>>,
    coalition: Option<u64>,
    parent: i32,
    start: u64,
    cpu_seconds: f64,
    memory: u64,
    disk: Option<Pair>,
    // Idle processes can be absent. Sample::network_ok distinguishes zero from missing.
    network: Pair,
}

#[derive(Default)]
struct Sensors {
    cores: Vec<Pair>,
    fans: Vec<Option<f32>>,
}

pub struct Sample {
    pub timestamp: libc::time_t,
    machine: Machine,
    sensors: Sensors,
    processes: HashMap<i32, Counters>,
    gpu: Option<GpuTimes>,
    pub network_ok: bool,
}

// A process can open several clients and close any one between samples.
type GpuTimes = HashMap<(i32, u64), u64>;

fn gpu_times() -> Option<GpuTimes> {
    extern "C" fn record(context: *mut std::ffi::c_void, pid: i32, entry: u64, ns: u64) {
        // The callback is synchronous and never retains the map.
        let times = unsafe { &mut *context.cast::<GpuTimes>() };
        times.insert((pid, entry), ns);
    }
    let mut times = GpuTimes::new();
    unsafe { raster_gpu_times((&raw mut times).cast(), record) }.then_some(times)
}

fn gpu_deltas(now: &GpuTimes, old: &GpuTimes) -> HashMap<i32, Option<u64>> {
    let mut deltas = HashMap::new();
    for (&key @ (pid, _), &ns) in now {
        // A new client started at zero. A counter that went backwards has no usable baseline.
        let delta = ns.checked_sub(old.get(&key).copied().unwrap_or(0));
        let sum = deltas.entry(pid).or_insert(Some(0u64));
        *sum = sum.and_then(|n| n.checked_add(delta?));
    }
    deltas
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

// Matches nettop -t external (cellular, Wi-Fi, wired and companion link).
const EXTERNAL: u64 = 0x21c;

fn traffic(interfaces: u64) -> Option<HashMap<i32, Pair>> {
    extern "C" fn add(context: *mut std::ffi::c_void, pid: i32, rx: u64, tx: u64) {
        // The callback runs synchronously and never retains the map.
        let totals = unsafe { &mut *context.cast::<HashMap<i32, Pair>>() };
        let pair = totals.entry(pid).or_default();
        pair[0] = pair[0].saturating_add(rx);
        pair[1] = pair[1].saturating_add(tx);
    }
    let mut totals = HashMap::new();
    unsafe { raster_traffic(interfaces, (&raw mut totals).cast(), add) }.then_some(totals)
}

fn nettop() -> std::io::Result<Child> {
    Command::new("/usr/bin/nettop")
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn shared_path(name: &str, known: Option<&Arc<str>>) -> Arc<str> {
    known
        .filter(|path| path.as_ref() == name)
        .cloned()
        .unwrap_or_else(|| name.into())
}

fn executable(pid: i32, buf: &mut [u8]) -> Option<Cow<'_, str>> {
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]))
}

fn resource_coalition(pid: i32) -> Option<u64> {
    // XNU proc_info_private.h: resource and jetsam IDs followed by three reserved words.
    const PROC_PIDCOALITIONINFO: i32 = 20;
    let ids: [u64; 5] = unsafe { proc_info(pid, PROC_PIDCOALITIONINFO)? };
    // Never infer an app from launchd's system coalition or an unrecognized ABI.
    (ids[0] > 1).then_some(ids[0])
}

fn rusage(pid: i32) -> Option<libc::rusage_info_v2> {
    let mut r = unsafe { mem::zeroed::<libc::rusage_info_v2>() };
    let ok = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut r).cast()) } == 0;
    ok.then_some(r)
}

fn native_counters(
    pid: i32,
    parent: i32,
    stopped: bool,
    path: Arc<str>,
    executable: Option<Arc<str>>,
    r: libc::rusage_info_v2,
    scale: f64,
) -> Counters {
    let mut ticks = r.ri_user_time + r.ri_system_time;
    if pid == std::process::id() as i32 {
        // Our short-lived ps and nettop helpers exit between snapshots.
        ticks += r.ri_child_user_time + r.ri_child_system_time;
    }
    Counters {
        stopped,
        remote_user: None,
        coalition: if path.is_empty() {
            None
        } else {
            resource_coalition(pid)
        },
        path,
        executable,
        parent,
        start: r.ri_proc_start_abstime,
        cpu_seconds: ticks as f64 * scale,
        memory: r.ri_phys_footprint,
        disk: Some([r.ri_diskio_bytesread, r.ri_diskio_byteswritten]),
        network: [0, 0],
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
    let stopped = next()?.starts_with('T');
    if parent == std::process::id() as i32 && matches!(rest.trim_end(), "/bin/ps" | "ps") {
        return None;
    }
    let usage = rusage(pid);
    let mut buf = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let physical = if usage.is_some() || !rest.starts_with('/') {
        executable(pid, &mut buf)
    } else {
        None
    };
    let name = if rest.starts_with('/') {
        rest
    } else {
        physical.as_deref().unwrap_or(rest)
    };
    // History shares unchanged paths across samples, including protected processes.
    let known = previous
        .and_then(|s| s.processes.get(&pid))
        .map(|p| &p.path);
    let path = shared_path(name, known);
    let physical = physical.as_deref().map(|s| shared_path(s, Some(&path)));
    if let Some(r) = usage {
        return Some((
            pid,
            native_counters(pid, parent, stopped, path, physical, r, scale),
        ));
    }
    // macOS restricts other users' task counters. ps still exposes CPU time and RSS.
    let (min, sec) = time.split_once(':')?;
    Some((
        pid,
        Counters {
            stopped,
            remote_user: None,
            path,
            executable: physical,
            parent,
            coalition: resource_coalition(pid),
            start: 0,
            memory: rss * 1024,
            cpu_seconds: min.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?,
            disk: None,
            network: [0, 0],
        },
    ))
}

fn refresh(pid: i32, old: &Counters, scale: f64) -> Option<Counters> {
    let physical = old.executable.as_deref()?;
    if old.start == 0 {
        return None;
    }
    let r = rusage(pid)?;
    // ps preserves launch paths inside app bundles. Only reuse one for the same executable
    // and process lifetime. The parent can change when a process is reparented.
    let mut buf = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    if old.start != r.ri_proc_start_abstime || physical != executable(pid, &mut buf)? {
        return None;
    }
    let b: libc::proc_bsdshortinfo = unsafe { proc_info(pid, libc::PROC_PIDT_SHORTBSDINFO)? };
    (b.pbsi_pid == pid as u32).then(|| {
        native_counters(
            pid,
            b.pbsi_ppid as i32,
            b.pbsi_status == libc::SSTOP,
            old.path.clone(),
            old.executable.clone(),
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
    paths: bool,
) -> Result<HashMap<i32, Counters>, &'static str> {
    let mut all = HashMap::new();
    let mut needed = String::new();
    if (previous.is_some() || !paths)
        && let Some(ids) = process_ids()
    {
        all.reserve(ids.len());
        let unnamed = (!paths).then(|| Arc::<str>::from(""));
        for pid in ids.into_iter().filter(|pid| *pid > 0) {
            let current = if let Some(path) = &unnamed {
                // PID-only memory queries need ps only for protected processes.
                rusage(pid).map(|r| native_counters(pid, 0, false, path.clone(), None, r, scale))
            } else if pid == std::process::id() as i32 {
                // Read our own child CPU time at the same point after ps each interval.
                None
            } else {
                previous
                    .and_then(|s| s.processes.get(&pid))
                    .and_then(|p| refresh(pid, p, scale))
            };
            if let Some(p) = current {
                all.insert(pid, p);
            } else {
                write!(needed, "{pid},").unwrap();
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
        command.args(["-ww", "-p", needed.trim_end_matches(',')]);
    }
    // Asking ps for launch paths roughly doubles the cost of a PID-only snapshot.
    let name = if paths { "comm=" } else { "ucomm=" };
    let list = command
        .env("LC_ALL", "C")
        .args(["-o", "pid=,ppid=,rss=,time=,state=", "-o", name])
        .output();
    if let Ok(output) = list
        && output.status.success()
    {
        let known = all.len();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some((pid, p)) = read_process(line, scale, previous) {
                all.insert(pid, p);
            }
        }
        if all.len() > known {
            return Ok(all);
        }
        if needed.is_empty() {
            return Err("No process readings returned");
        }
    }
    if needed.is_empty() {
        Err("Cannot read running processes")
    } else {
        processes(None, scale, true)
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
    if p.remote_user.is_some() {
        return &p.path;
    }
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
        Self::local(summary, false)
    }

    fn local(summary: bool, dashboard: bool) -> Result<Self, &'static str> {
        // The native sampler invokes both callbacks synchronously on this thread.
        extern "C" fn core(context: *mut std::ffi::c_void, busy: u64, idle: u64) {
            let sensors = unsafe { &mut *context.cast::<Sensors>() };
            sensors.cores.push([busy, idle]);
        }
        extern "C" fn fan(context: *mut std::ffi::c_void, rpm: f32) {
            let sensors = unsafe { &mut *context.cast::<Sensors>() };
            sensors
                .fans
                .push((rpm.is_finite() && rpm >= 0.).then_some(rpm));
        }
        let mut sensors = Sensors::default();
        let context = if dashboard {
            (&raw mut sensors).cast()
        } else {
            std::ptr::null_mut()
        };
        let mut machine: Machine = unsafe { mem::zeroed() };
        if !unsafe { raster_machine(&mut machine, summary, context, core, fan) }
            || machine.cores < 1
        {
            return Err("Cannot read hardware counters");
        }
        Ok(Self {
            sensors,
            ..Self::system_only(machine)
        })
    }

    fn system_only(machine: Machine) -> Self {
        Self {
            timestamp: unsafe { libc::time(std::ptr::null_mut()) },
            machine,
            sensors: Sensors::default(),
            processes: HashMap::new(),
            gpu: None,
            network_ok: false,
        }
    }

    // A single projected memory read never feeds a rate calculation or dashboard.
    pub fn linux_memory(data: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(data).ok()?.strip_suffix('\n')?;
        let (mut total, mut available, mut swap, mut free) = (None, None, None, None);
        for line in text.lines() {
            let mut fields = line.split_ascii_whitespace();
            let slot = match fields.next()? {
                "MemTotal:" => &mut total,
                "MemAvailable:" => &mut available,
                "SwapTotal:" => &mut swap,
                "SwapFree:" => &mut free,
                _ => continue,
            };
            let bytes = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
            if fields.next()? != "kB" || fields.next().is_some() || slot.replace(bytes).is_some() {
                return None;
            }
        }
        let mut m: Machine = unsafe { mem::zeroed() };
        m.hardware = Hardware::unavailable();
        m.gpu = -1;
        m.ram = total.filter(|&n| n > 0)?;
        m.used = m.ram.checked_sub(available?)?;
        m.swap = match (swap, free) {
            (Some(total), Some(free)) => total.checked_sub(free)?,
            _ => u64::MAX,
        };
        Some(Self::system_only(m))
    }

    pub fn collect(previous: Option<&Self>) -> Result<Self, &'static str> {
        Self::local(false, true)?.read_processes(previous, true, true, true)
    }

    // A project snapshot needs working directories and footprints, not launch paths.
    // Fall back to the full scan if a project member needs ps for its RSS.
    pub fn project_memory() -> Option<Report> {
        let mut report = Self::system(true).ok()?.report(None);
        let mut projects = HashMap::new();
        for pid in process_ids()? {
            if pid <= 0 || pid == std::process::id() as i32 {
                continue;
            }
            let Some(group) = project(pid, &mut projects, &mut report.groups) else {
                continue;
            };
            let usage = Usage {
                memory: rusage(pid)?.ri_phys_footprint,
                ..Usage::default()
            };
            group.add(Process {
                pid,
                start: 0,
                stopped: false,
                path: group.key.clone(),
                usage,
            });
            report.count += 1;
        }
        Some(report)
    }

    pub fn omit_observer(&mut self) {
        self.processes.remove(&(std::process::id() as i32));
    }

    pub fn read_processes(
        mut self,
        previous: Option<&Self>,
        network: bool,
        paths: bool,
        gpu: bool,
    ) -> Result<Self, &'static str> {
        if gpu {
            self.gpu = gpu_times();
        }
        let mut totals = network.then(|| traffic(EXTERNAL)).flatten();
        let fallback = (network && totals.is_none())
            .then(nettop)
            .and_then(Result::ok);
        let rows = processes(
            previous.filter(|s| !s.processes.is_empty()),
            self.machine.seconds_per_tick,
            paths,
        );
        let output = fallback.map(|child| (child.id() as i32, child.wait_with_output()));
        self.processes = rows?;
        if let Some((pid, output)) = output {
            self.processes.remove(&pid);
            if let Ok(output) = output
                && output.status.success()
                && output.stdout.starts_with(b",bytes_in,bytes_out")
            {
                let text = String::from_utf8_lossy(&output.stdout);
                totals = Some(text.lines().skip(1).filter_map(net_row).collect());
            }
        }
        if let Some(totals) = totals {
            self.network_ok = true;
            for (pid, pair) in totals {
                if let Some(p) = self.processes.get_mut(&pid) {
                    p.network = pair;
                }
            }
        }
        Ok(self)
    }

    pub fn remote(data: &[u8]) -> Option<Self> {
        // Process tuples keep the once-a-second SSH stream compact.
        #[derive(serde::Deserialize)]
        struct Name<'a>(#[serde(borrow)] Cow<'a, str>);
        type Row<'a> = (i32, Name<'a>, u64, f64, u64, Option<Pair>, bool);
        #[derive(serde::Deserialize)]
        struct Snapshot<'a> {
            uptime: f64,
            cores: i32,
            ram: u64,
            used: u64,
            swap: Option<u64>,
            free: Option<u64>,
            cpu: Pair,
            disk: Option<Pair>,
            network: Option<Pair>,
            #[serde(borrow)]
            processes: Vec<Row<'a>>,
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
            hardware: Hardware::unavailable(),
        };
        let mut processes = HashMap::with_capacity(s.processes.len());
        for (pid, Name(name), start, cpu_seconds, memory, disk, user) in s.processes {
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
                stopped: false,
                path: path.into(),
                remote_user: Some(user),
                start,
                cpu_seconds,
                memory,
                disk,
                parent: 0,
                executable: None,
                coalition: None,
                network: [0, 0],
            };
            if processes.insert(pid, process).is_some() {
                return None;
            }
        }
        Some(Self {
            processes,
            ..Self::system_only(machine)
        })
    }

    fn interval(&self, earlier: &Self) -> Option<f64> {
        let dt = self.machine.uptime() - earlier.machine.uptime();
        (dt > 0. && dt < 5.).then_some(dt)
    }

    pub fn continuous(&self, earlier: &Self) -> bool {
        self.interval(earlier).is_some() && (0..=5).contains(&(self.timestamp - earlier.timestamp))
    }

    fn core_load(&self, previous: Option<&Self>) -> Vec<Option<f32>> {
        let now = &self.sensors.cores;
        let Some(old) =
            previous.filter(|p| p.sensors.cores.len() == now.len() && self.continuous(p))
        else {
            return Vec::new();
        };
        now.iter()
            .zip(&old.sensors.cores)
            .map(|(current, earlier)| {
                let busy = current[0].checked_sub(earlier[0])?;
                let total = busy + current[1].checked_sub(earlier[1])?;
                (total > 0).then(|| 100. * busy as f32 / total as f32)
            })
            .collect()
    }

    pub fn report(&self, previous: Option<&Self>) -> Report {
        // The dashboard keeps a minute of these immutable reports per device.
        let mut report = self.report_by(previous, GroupBy::App);
        report.groups.shrink_to_fit();
        for g in &mut report.groups {
            g.members.shrink_to_fit();
        }
        report
    }

    pub fn report_by(&self, previous: Option<&Self>, by: GroupBy) -> Report {
        let m = self.machine;
        // Use the sampled machine's clock so transport delays can't distort rates.
        let dt = previous.and_then(|s| self.interval(s)).unwrap_or_default();
        let prev = previous.filter(|_| dt > 0.);
        let network_ok = self.network_ok && previous.is_none_or(|old| old.network_ok);
        let gpu = self
            .gpu
            .as_ref()
            .zip(prev.and_then(|s| s.gpu.as_ref()))
            .map(|(now, old)| gpu_deltas(now, old));
        let mut system = Usage {
            memory: m.used,
            gpu: (m.gpu >= 0).then_some(m.gpu as f64),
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
        let apps = LazyCell::new(|| {
            let mut apps = HashMap::new();
            for p in self.processes.values() {
                if let Some(id) = p.coalition
                    && let Some(key) = bundle(&p.path).filter(|k| is_app(k))
                {
                    let candidate = apps.entry(id).or_insert(Some(key));
                    if *candidate != Some(key) {
                        *candidate = None;
                    }
                }
            }
            apps
        });
        let mut groups = Vec::new();
        if by == GroupBy::Process {
            groups.reserve(self.processes.len());
        }
        let mut projects = HashMap::new();
        let mut by_app = HashMap::new();
        for (&pid, p) in &self.processes {
            let group = match by {
                GroupBy::Process => {
                    groups.push_mut(Group::new(format!("{pid}:{}", p.start).into(), false))
                }
                GroupBy::Project => {
                    let Some(group) = project(pid, &mut projects, &mut groups) else {
                        continue;
                    };
                    group
                }
                GroupBy::App => {
                    let mut key = owner(p, &self.processes);
                    if let Some(id) = p.coalition
                        && !is_app(key)
                        && let Some(Some(app)) = apps.get(&id)
                    {
                        key = app;
                    }
                    let index = by_app.entry(key).or_insert_with(|| {
                        let app = p.remote_user.unwrap_or_else(|| is_app(key));
                        groups.push(Group::new(shared_path(key, Some(&p.path)), app));
                        groups.len() - 1
                    });
                    &mut groups[*index]
                }
            };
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
                    if let Some(deltas) = &gpu {
                        // Only a complete driver scan can distinguish an idle PID from a missing sample.
                        usage.gpu = deltas
                            .get(&pid)
                            .copied()
                            .unwrap_or(Some(0))
                            .map(|ns| ns as f64 / 1e9 / dt * 100.);
                    }
                    let delta = |now: Option<Pair>, old: Option<Pair>| {
                        now.and_then(|a| rate(a, old.unwrap_or_default(), dt))
                    };
                    if old.is_none_or(|o| o.disk.is_some()) {
                        usage.disk = delta(p.disk, old.and_then(|o| o.disk));
                    }
                    if network_ok {
                        usage.network = rate(p.network, old.map_or([0, 0], |o| o.network), dt);
                    }
                }
            }
            group.add(Process {
                pid,
                start: p.start,
                stopped: p.stopped,
                path: p.path.clone(),
                usage,
            });
        }
        Report {
            timestamp: self.timestamp,
            previous_tick: prev.map(|s| s.machine.uptime()),
            machine: m,
            system,
            core_load: self.core_load(prev),
            fans: self.sensors.fans.clone(),
            groups,
            count: self.processes.len(),
            network_ok,
            gpu_ok: gpu.is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn memory_snapshots_validate_units_and_bounds() {
        let read = |s: &str| Sample::linux_memory(s.as_bytes()).map(|s| s.report(None));
        let ram = "MemTotal: 8192 kB\nMemFree: 120 kB\nMemAvailable: 2048 kB\n";
        let report = read(&format!("{ram}SwapTotal: 640 kB\nSwapFree: 256 kB\n")).unwrap();
        assert_eq!(report.machine.ram, 8192 * 1024);
        assert_eq!(report.system.memory, 6144 * 1024);
        assert_eq!(report.machine.swap, 384 * 1024);
        assert_eq!(read(ram).unwrap().machine.swap, u64::MAX);
        for invalid in [
            ram.trim_end().to_owned(),
            ram.replace("kB", "B"),
            ram.replace("2048", "8193"),
            ram.replace("8192", "18446744073709551615"),
            format!("{ram}MemTotal: 1 kB\n"),
            format!("{ram}SwapTotal: 0 kB\nSwapFree: 1 kB\n"),
        ] {
            assert!(read(&invalid).is_none());
        }
    }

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
        assert_eq!(r.system.gpu, None);
        assert!(!r.gpu_ok && r.groups.iter().all(|g| g.usage.gpu.is_none()));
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
        frame["processes"][0][1] = "quoted\\tool".into();
        let escaped = parse(&frame).unwrap();
        assert_eq!(escaped.processes[&2].path.as_ref(), "user/quoted\\tool");
        frame["processes"][0][1] = "/Applications/Bad.app".into();
        assert!(parse(&frame).is_none());
        frame["processes"] = serde_json::json!([]);
        assert!(parse(&frame).unwrap().report(None).groups.is_empty());
        frame["cores"] = 0.into();
        assert!(parse(&frame).is_none());
    }

    #[test]
    fn gpu_time_tracks_clients_across_churn_resets_and_missed_scans() {
        let frame = |t, gpu| {
            let raw = serde_json::json!({
                "uptime":t, "cores":8, "ram":4096, "used":1024, "cpu":[t,t],
                "processes":[[1,"paint",11,1,150,null,true], [2,"paint",12,1,100,null,true],
                             [3,"idle",13,1,50,null,true]]
            });
            let mut sample = Sample::remote(raw.to_string().as_bytes()).unwrap();
            sample.machine.gpu = 37;
            sample.gpu = gpu;
            sample
        };
        let first = frame(
            1,
            Some(GpuTimes::from([
                ((1, 10), 1_000_000_000),
                ((1, 11), 2_000_000_000),
                ((2, 12), 50_000_000),
            ])),
        );
        let mut last = frame(
            3,
            Some(GpuTimes::from([
                ((1, 10), 1_250_000_000),
                ((1, 13), 125_000_000),
                ((2, 12), 175_000_000),
            ])),
        );
        let paint = |r: &Report| {
            r.groups
                .iter()
                .find(|g| g.name() == "paint")
                .unwrap()
                .usage
                .gpu
        };
        let r = last.report(Some(&first));
        assert_eq!(r.system.gpu, Some(37.));
        assert_eq!(paint(&r), Some(25.));
        assert_eq!(
            r.groups
                .iter()
                .find(|g| g.name() == "idle")
                .unwrap()
                .usage
                .gpu,
            Some(0.)
        );
        let reset = frame(
            4,
            Some(GpuTimes::from([((1, 10), 10), ((2, 12), 425_000_000)])),
        );
        let r = reset.report_by(Some(&last), GroupBy::Process);
        let value = |pid| {
            r.groups
                .iter()
                .find(|g| g.members[0].pid == pid)
                .unwrap()
                .usage
                .gpu
        };
        assert_eq!(value(1), None);
        assert_eq!(value(2), Some(25.));
        last.gpu = None;
        for r in [
            first.report(None),
            last.report(Some(&first)),
            reset.report(Some(&last)),
        ] {
            assert!(!r.gpu_ok);
            assert_eq!(paint(&r), None);
        }
        let recovered = frame(5, Some(GpuTimes::from([((1, 10), 500_000_010)])));
        assert_eq!(paint(&recovered.report(Some(&reset))), Some(50.));
        assert_eq!(paint(&frame(10, recovered.gpu).report(Some(&reset))), None);
    }

    #[test]
    fn native_traffic_counts_multiple_pages_and_excludes_loopback() {
        use std::net::UdpSocket;
        let pid = std::process::id() as i32;
        let Some(before) = traffic(2) else { return }; // Only macOS 26 has a verified layout.
        let socket = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = socket();
        server
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let senders: Vec<_> = (0..110).map(|_| socket()).collect();
        for sender in &senders {
            sender.connect(server.local_addr().unwrap()).unwrap();
            sender.send(&[1; 128]).unwrap();
            assert_eq!(server.recv(&mut [0; 128]).unwrap(), 128);
        }
        let bytes = senders.len() as u64 * 128;
        let start = before.get(&pid).copied().unwrap_or_default();
        assert_eq!(traffic(2).unwrap()[&pid], start.map(|n| n + bytes));
        assert!(!traffic(EXTERNAL).unwrap().contains_key(&pid));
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
            stopped: false,
            remote_user: None,
            parent,
            path: path.into(),
            executable: Some(path.into()),
            coalition: None,
            start: 42,
            memory: 2000,
            cpu_seconds: 1.,
            disk: Some([10, 15]),
            network: [100, 20],
        };
        let mut machine: Machine = unsafe { mem::zeroed() };
        machine.cores = 4;
        machine.ticks = 100;
        machine.seconds_per_tick = 1.;
        let mut sample = Sample {
            machine,
            sensors: Sensors::default(),
            timestamp: 100,
            gpu: None,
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
            sensors: Sensors::default(),
            timestamp: sample.timestamp,
            gpu: None,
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
        assert_eq!(app.usage.network, Some([0, 0]));
        sample.network_ok = false;
        assert!(
            sample
                .report(Some(&previous))
                .groups
                .iter()
                .all(|g| g.usage.network.is_none())
        );
        sample.network_ok = true;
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
    fn row_actions_require_the_original_live_process() {
        unsafe extern "C" {
            fn raster_process_token(
                pid: i32,
                start: u64,
                token: *mut [u32; 8],
                stopped: *mut bool,
            ) -> i32;
        }
        let mut child = Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let pid = child.id() as i32;
        let mut token = [0; 8];
        let mut stopped = false;
        let mut check =
            |pid, start| unsafe { raster_process_token(pid, start, &mut token, &mut stopped) };
        let report = Sample::collect(None).unwrap().report(None);
        let row = report
            .groups
            .iter()
            .flat_map(|g| &g.members)
            .find(|p| p.pid == pid)
            .unwrap();
        let valid = check(pid, row.start);
        let stale = check(pid, row.start + 1);
        child.kill().unwrap();
        child.wait().unwrap();
        if valid == libc::ENOTSUP {
            return;
        }
        assert_eq!(valid, 0);
        assert_eq!(stale, libc::ESRCH);
        assert_eq!(check(pid, row.start), libc::ESRCH);
        assert_eq!(check(std::process::id() as i32, row.start), libc::EPERM);
        assert_eq!(check(1, row.start), libc::EPERM);
    }

    #[test]
    fn refresh_rejects_reused_pids_and_changed_executables() {
        let pid = std::process::id() as i32;
        let line = format!("{pid} 1 0 0:00 S /launch path");
        let (_, mut old) = read_process(&line, 1., None).unwrap();
        let current = refresh(pid, &old, 1.).unwrap();
        assert!(Arc::ptr_eq(&current.path, &old.path));
        assert_eq!(current.path.as_ref(), "/launch path");
        assert!(Arc::ptr_eq(
            current.executable.as_ref().unwrap(),
            old.executable.as_ref().unwrap()
        ));
        assert_eq!(current.parent, unsafe { libc::getppid() });
        old.start += 1;
        assert!(refresh(pid, &old, 1.).is_none());
        old.start -= 1;
        old.executable = Some("previous executable".into());
        assert!(refresh(pid, &old, 1.).is_none());
    }

    #[test]
    fn system_queries_read_mac_totals_without_application_data() {
        // Exercise a burst of queries from several monitors sharing the same host.
        let mut first = Sample::system(true).unwrap();
        for _ in 0..16 {
            std::thread::sleep(std::time::Duration::from_millis(35));
            let second = Sample::system(true).unwrap();
            let report = second.report(Some(&first));
            assert!((0.0..=100.0).contains(&report.system.cpu.unwrap()));
            assert!(report.system.memory > 0 && report.machine.ram >= report.system.memory);
            assert!(report.groups.is_empty() && !report.network_ok);
            assert!(report.core_load.is_empty() && report.fans.is_empty());
            assert!(report.machine.hardware.thermal().is_none());
            first = second;
        }
    }

    #[test]
    fn core_activity_keeps_idle_cores_and_rejects_stale_or_reset_counters() {
        let mut old = Sample::local(false, true).unwrap();
        let mut next = Sample::local(false, true).unwrap();
        assert!(!old.sensors.cores.is_empty());
        assert!(old.core_load(None).is_empty());
        assert!(old.core_load(Some(&old)).is_empty());
        next.sensors.cores.clone_from(&old.sensors.cores);
        next.sensors.cores[0][1] += 3;
        assert_eq!(next.core_load(Some(&old))[0], Some(0.));
        next.sensors.cores[0][0] += 1;
        assert_eq!(next.core_load(Some(&old))[0], Some(25.));
        assert!(next.core_load(Some(&old))[1..].iter().all(Option::is_none));
        next.sensors.cores[0][0] = 0;
        old.sensors.cores[0][0] = 1;
        assert_eq!(next.core_load(Some(&old))[0], None);
        old.timestamp -= 6;
        assert!(next.core_load(Some(&old)).is_empty());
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
        let first = Sample::collect(None).unwrap();
        let started = cpu_clock();
        let memory = vec![0xabu8; 16 * 1024 * 1024];
        let now = Instant::now();
        while now.elapsed().as_millis() < 350 {
            std::hint::spin_loop();
        }
        let second = Sample::collect(Some(&first)).unwrap();
        let elapsed = cpu_clock() - started;
        assert!(
            !second
                .processes
                .values()
                .any(|p| p.parent == pid && base(&p.path) == "nettop")
        );
        let report = second.report(Some(&first));
        std::hint::black_box(&memory);
        let hardware = report.machine.hardware;
        assert_eq!(report.core_load.len(), second.sensors.cores.len());
        assert!(report.core_load.iter().flatten().any(|v| *v > 0.));
        assert!(
            report
                .core_load
                .iter()
                .flatten()
                .all(|v| (0.0..=100.0).contains(v))
        );
        assert!(
            report
                .fans
                .iter()
                .flatten()
                .all(|rpm| rpm.is_finite() && *rpm >= 0.)
        );
        assert!(hardware.wired > 0 && hardware.wired + hardware.compressed <= report.machine.ram);
        assert!((-1..=100).contains(&hardware.renderer) && (-1..=100).contains(&hardware.tiler));
        for celsius in hardware.celsius {
            assert!(celsius == 0. || (10.0..130.0).contains(&celsius));
        }
        assert_eq!(hardware.gpu_name(), first.machine.hardware.gpu_name());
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
