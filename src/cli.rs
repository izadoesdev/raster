use crate::{
    Column, METRICS, Pressure, Report, Sample, Usage,
    remote::{Device, Failure},
    stats::{Group, GroupBy},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    io::{self, Write},
    os::fd::AsFd,
    path::Path,
    process::{self, Command, Stdio},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const HELP: &str = include_str!("../CLI.md");

pub fn dispatch() {
    let mut args = env::args_os();
    let path = args.next().unwrap_or_default();
    let args: Vec<_> = args.collect();
    // Finder launches the bundle executable directly. The lowercase symlink is the CLI.
    if Path::new(&path).file_name().is_some_and(|n| n == "Raster")
        && args.first().is_none_or(|s| {
            s.to_str().is_some_and(|s| {
                s.starts_with("-psn_") || s.starts_with("-NS") || s.starts_with("-Apple")
            })
        })
    {
        return;
    }
    let code = match execute(&args) {
        Ok(code) => code,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            0
        }
        Err(e) => {
            eprintln!("raster: {e}. See raster --help");
            1
        }
    };
    process::exit(code)
}

fn execute(args: &[OsString]) -> Result<i32> {
    let mut out = io::stdout().lock();
    let cmd = args
        .first()
        .map_or(Some("status"), |s| s.to_str())
        .ok_or("Invalid command")?;
    let (cmd, rest) = if cmd.starts_with("--") && !matches!(cmd, "--version" | "--help") {
        ("status", args)
    } else {
        (cmd, args.get(1..).unwrap_or_default())
    };
    if matches!(cmd, "help" | "--help" | "-h") || rest == ["--help"] || rest == ["-h"] {
        write!(out, "{HELP}")?;
    } else if cmd == "--version" && rest.is_empty() {
        writeln!(out, "raster {}", env!("CARGO_PKG_VERSION"))?;
    } else if cmd == "run" {
        return profile(rest);
    } else if cmd == "devices" && (rest.is_empty() || rest == ["--json"]) {
        let devices = Device::saved();
        if devices.is_empty() && rest.is_empty() {
            writeln!(
                out,
                "No saved devices. Add one with ⌘⇧D in Raster or use --device linux:HOST or windows:HOST."
            )?;
        } else if rest.is_empty() {
            for d in devices {
                writeln!(
                    out,
                    "{}\t{}",
                    d.target,
                    if d.windows { "windows" } else { "linux" }
                )?;
            }
        } else {
            let rows: Vec<_> = devices
                .iter()
                .map(|d| json!({"name": d.target, "os": if d.windows {"windows"} else {"linux"}}))
                .collect();
            writeln!(out, "{}", json!({"devices": rows}))?;
        }
    } else if matches!(cmd, "status" | "top") {
        let args = rest
            .iter()
            .map(|s| s.to_str().ok_or("Invalid option encoding"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let query = Query::parse(cmd == "top", &args)?;
        smol::block_on(query.sample(&mut out))?;
    } else {
        return Err("Expected status, top, devices or run".into());
    }
    Ok(0)
}

struct Query<'a> {
    fields: Vec<&'a str>,
    top: bool,
    json: bool,
    device: Option<Device>,
    count: Option<usize>,
    by: GroupBy,
    sort: Column,
    limit: usize,
    search: String,
    exact: bool,
    delta: usize,
    above: Option<f64>,
}

fn threshold(text: &str, sort: Column) -> Result<f64> {
    let mut number = text;
    let mut factor = 1.;
    if sort == Column::Cpu {
        number = text.strip_suffix('%').unwrap_or(text);
    } else {
        for (suffix, scale) in [
            ("KiB", 1024.),
            ("MiB", 1048576.),
            ("GiB", 1073741824.),
            ("KB", 1e3),
            ("MB", 1e6),
            ("GB", 1e9),
        ] {
            if let Some(n) = text.strip_suffix(suffix) {
                number = n;
                factor = scale;
                break;
            }
        }
    }
    let value = number
        .parse::<f64>()
        .map_err(|_| "Expected a threshold like 20, 512MiB or 2GB")?
        * factor;
    if !value.is_finite() || value < 0. || (sort == Column::Cpu && value > 100.) {
        return Err("Threshold out of range".into());
    }
    Ok(value)
}

fn positive(n: &str, flag: &str) -> Result<usize> {
    n.parse::<std::num::NonZeroUsize>()
        .map(usize::from)
        .map_err(|_| format!("{flag} needs a positive integer").into())
}

// A quiet alert or a long delta window may not write for hours after its reader exits.
fn reader_closed() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: libc::POLLOUT,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
}

fn metric(field: &str) -> Option<Column> {
    match field {
        "cpu_pct" => Some(Column::Cpu),
        "memory_bytes" => Some(Column::Memory),
        "read_bps" | "write_bps" => Some(Column::Disk),
        "rx_bps" | "tx_bps" => Some(Column::Network),
        _ => None,
    }
}

impl<'a> Query<'a> {
    fn parse(top: bool, args: &[&'a str]) -> Result<Self> {
        let mut q = Self {
            top,
            fields: Vec::new(),
            json: false,
            device: None,
            count: Some(1),
            by: GroupBy::App,
            sort: Column::Cpu,
            limit: 10,
            search: String::new(),
            exact: false,
            delta: 0,
            above: None,
        };
        if args.contains(&"--count") && args.contains(&"--watch") {
            return Err("Use either --count or --watch".into());
        }
        let mut above = None;
        let mut device = None;
        let mut it = args.iter().copied();
        while let Some(flag) = it.next() {
            let mut value = || {
                it.next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            match flag {
                "--json" => q.json = true,
                "--fields" => {
                    q.fields.extend(value()?.split(',').map(str::trim));
                    q.json = true;
                }
                "--device" => device = Some(value()?),
                "--watch" => q.count = None,
                "--count" => q.count = Some(positive(value()?, flag)?),
                "--by" if top => {
                    q.by = match value()? {
                        "app" => GroupBy::App,
                        "process" => GroupBy::Process,
                        "project" => GroupBy::Project,
                        _ => return Err("--by expects app, process or project".into()),
                    }
                }
                "--sort" if top => {
                    let metric = value()?;
                    q.sort = METRICS
                        .into_iter()
                        .find(|m| m.label().eq_ignore_ascii_case(metric))
                        .ok_or("--sort expects cpu, memory, disk or network")?;
                }
                "--limit" if top => {
                    q.limit = match value()? {
                        "all" => usize::MAX,
                        n => positive(n, flag)?,
                    }
                }
                "--match" | "--name" if top => {
                    if !q.search.is_empty() {
                        return Err("Use one --match or --name filter".into());
                    }
                    q.exact = flag == "--name";
                    q.search = value()?.to_owned();
                }
                "--delta" if top => q.delta = positive(value()?, flag)?,
                "--above" if top => above = Some(value()?),
                _ => return Err(format!("Unexpected option {flag:?}").into()),
            }
        }
        if top && !args.contains(&"--by") {
            if q.fields.contains(&"pid") {
                q.by = GroupBy::Process;
            } else if q.fields.contains(&"path") {
                q.by = GroupBy::Project;
            }
        }
        if top && !args.contains(&"--sort") {
            let mut metrics = q.fields.iter().filter_map(|key| metric(key));
            if let Some(first) = metrics.next()
                && metrics.all(|m| m == first)
            {
                q.sort = first;
            }
        }
        for &field in &q.fields {
            let valid = match field {
                "name" | "processes" => top,
                "pid" => top && q.by == GroupBy::Process,
                "path" => top && q.by == GroupBy::Project,
                "delta" => q.delta > 0,
                "memory_total_bytes" | "swap_bytes" | "disk_free_bytes" | "cores" | "gpu_pct"
                | "battery_pct" | "memory_pressure" => !top,
                _ => metric(field).is_some(),
            };
            if !valid {
                return Err(format!("Invalid field {field:?} for this query").into());
            }
        }
        q.above = above.map(|v| threshold(v, q.sort)).transpose()?;
        if q.by == GroupBy::Project
            && q.exact
            && (q.search.contains('/') || matches!(q.search.as_str(), "." | ".."))
        {
            let directory = Path::new(&q.search).canonicalize()?;
            q.search = crate::stats::project_root(&directory)
                .and_then(Path::to_str)
                .ok_or("No Git project found at this path")?
                .to_owned();
        } else {
            q.search = q.search.to_lowercase();
        }
        if let Some(name) = device {
            if q.by == GroupBy::Project {
                return Err("Project grouping requires local working directories".into());
            }
            let d = Device::monitor(name)?;
            if top && (q.sort == Column::Network || d.windows && q.sort == Column::Disk) {
                return Err(
                    "Only device totals are available for this metric. Use raster status".into(),
                );
            }
            q.device = Some(d);
        }
        Ok(q)
    }

    fn needs(&self, column: Column) -> bool {
        self.fields.is_empty()
            || self.top && column == self.sort
            || self
                .fields
                .iter()
                .any(|field| metric(field) == Some(column))
    }

    fn select(&self, record: &mut Value) {
        if !self.fields.is_empty() {
            record
                .as_object_mut()
                .unwrap()
                .retain(|key, _| self.fields.contains(&key.as_str()));
        }
    }

    async fn sample(&self, out: &mut impl Write) -> Result<()> {
        let network = self.needs(Column::Network);
        let rates = network || self.needs(Column::Disk) || self.needs(Column::Cpu);
        let samples_needed = if rates { 2 } else { 1 };
        let mut session = None;
        let mut previous = None;
        let mut deadline = Instant::now();
        let mut baseline: Option<Report> = None;
        let mut remaining = 0;
        let mut emitted = 0;
        loop {
            if (self.count.is_none() || self.delta > 0) && reader_closed() {
                return Ok(());
            }
            let current = if let Some(device) = &self.device {
                let (next, sample) =
                    device
                        .sample(session.take(), !self.top)
                        .await
                        .map_err(|e| match e {
                            Failure::Retry(s) | Failure::Stop(s) => s,
                        })?;
                session = next;
                sample
            } else {
                smol::Timer::at(deadline).await;
                deadline = Instant::now()
                    + Duration::from_millis(if rates && previous.is_none() {
                        400
                    } else {
                        1000
                    });
                // Rates need two full samples at each end. Skip ps, nettop and Git
                // lookups between them, keeping only the machine clock to detect gaps.
                if self.top && remaining <= samples_needed {
                    Sample::cli_top(previous.as_ref(), !self.fields.is_empty(), network)?
                } else {
                    Sample::system(self.top)?
                }
            };
            if previous
                .as_ref()
                .is_some_and(|prev| !current.continuous(prev))
            {
                return Err("Sampling gap. Restart the reading".into());
            }
            if !rates || previous.is_some() {
                if remaining > 1 {
                    remaining -= 1;
                } else {
                    let report = current.report_by(previous.as_ref(), self.by);
                    if self.delta == 0 || baseline.is_some() {
                        self.write(&report, baseline.as_ref(), out)?;
                        emitted += 1;
                        if self.count == Some(emitted) {
                            return Ok(());
                        }
                    }
                    if self.delta > 0 {
                        baseline = Some(report);
                        remaining = self.delta;
                    }
                }
            }
            previous = Some(current);
        }
    }

    fn name<'g>(&self, g: &'g Group) -> &'g str {
        match self.by {
            GroupBy::Process => g.members[0].name(),
            GroupBy::Project => g.key.rsplit('/').next().unwrap_or_default(),
            GroupBy::App => g.name(),
        }
    }

    fn matches(&self, g: &Group) -> bool {
        if self.search.is_empty() {
            return true;
        }
        if self.by == GroupBy::Project && self.search.contains('/') {
            return if self.exact {
                g.key.as_ref() == self.search
            } else {
                g.key.to_lowercase().contains(&self.search)
            };
        }
        let name = self.name(g).to_lowercase();
        if self.exact {
            name == self.search
        } else {
            name.contains(&self.search)
        }
    }

    fn write(&self, r: &Report, before: Option<&Report>, out: &mut impl Write) -> Result<()> {
        let device = self.device.as_ref().map_or("local", |d| d.target.as_str());
        let old: HashMap<_, _> = before
            .into_iter()
            .flat_map(|r| &r.groups)
            .map(|g| (&g.key, g))
            .collect();
        let mut rows = Vec::new();
        for g in r.groups.iter().filter(|g| self.matches(g)) {
            let score = if before.is_some() {
                let Some(up) = g.increase(old.get(&g.key).copied(), self.sort) else {
                    continue;
                };
                Some(up)
            } else {
                self.sort.value(g.usage)
            };
            if self.above.is_none_or(|t| score.is_some_and(|x| x > t)) {
                rows.push((g, score));
            }
        }
        rows.sort_unstable_by(|(a, x), (b, y)| {
            y.unwrap_or(-1.)
                .total_cmp(&x.unwrap_or(-1.))
                .then_with(|| a.key.cmp(&b.key))
        });
        rows.truncate(self.limit);
        if self.count.is_none() && self.above.is_some() && rows.is_empty() {
            return Ok(());
        }

        let m = r.machine;
        if self.json {
            let mut frame = json!({"device":device,"timestamp":r.timestamp});
            if !self.top || self.fields.is_empty() {
                let mut system = metrics(r.system);
                system["memory_total_bytes"] = m.ram.into();
                system["swap_bytes"] = (m.swap != u64::MAX).then_some(m.swap).into();
                system["disk_free_bytes"] = (m.available != u64::MAX).then_some(m.available).into();
                system["cores"] = m.cores.into();
                system["gpu_pct"] = (m.gpu >= 0).then_some(m.gpu).into();
                system["battery_pct"] = (m.battery >= 0).then_some(m.battery).into();
                system["memory_pressure"] = (m.pressure() != Pressure::Unknown)
                    .then(|| m.pressure().label())
                    .into();
                self.select(&mut system);
                frame["system"] = system;
            }
            if self.top {
                frame["by"] = match self.by {
                    GroupBy::App => "app",
                    GroupBy::Process => "process",
                    GroupBy::Project => "project",
                }
                .into();
                frame["sort"] = self.sort.label().to_lowercase().into();
                if let Some(prev) = before {
                    frame["delta_seconds"] = (m.uptime() - prev.machine.uptime()).into();
                }
                let mut data = Vec::new();
                for (g, score) in rows {
                    let mut row = metrics(g.usage);
                    row["name"] = self.name(g).into();
                    row["processes"] = g.members.len().into();
                    if self.by == GroupBy::Process {
                        row["pid"] = g.members[0].pid.into()
                    }
                    if self.by == GroupBy::Project {
                        row["path"] = g.key.as_ref().into()
                    }
                    if before.is_some() {
                        row["delta"] = score.into()
                    }
                    self.select(&mut row);
                    let partial: Vec<_> = METRICS
                        .iter()
                        .filter(|&&c| self.needs(c) && g.partial(c))
                        .map(|c| c.label().to_lowercase())
                        .collect();
                    if !partial.is_empty() {
                        row["partial"] = partial.into()
                    }
                    data.push(row);
                }
                frame["rows"] = data.into();
            }
            writeln!(out, "{frame}")?;
        } else {
            let fmt = |c: Column, u: Usage| {
                let (v, unit) = c.display(u, false);
                if c == Column::Memory {
                    v + &unit.replace("B", "iB")
                } else {
                    v + unit
                }
            };
            writeln!(
                out,
                "{}  {}  CPU {}  RAM {} / {:.1} GiB  Disk {}  Network {}",
                device,
                r.timestamp,
                fmt(Column::Cpu, r.system),
                fmt(Column::Memory, r.system),
                m.ram as f64 / crate::GIB,
                fmt(Column::Disk, r.system),
                fmt(Column::Network, r.system)
            )?;
            if self.top {
                let id = if self.by == GroupBy::Process {
                    "PID"
                } else {
                    "PROCS"
                };
                let delta = if before.is_some() {
                    format!("{:>14} ", format!("+{}", self.sort.label()))
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "{delta}{id:>6} {:>7} {:>10} {:>12} {:>12}  NAME",
                    "CPU", "MEMORY", "DISK", "NETWORK"
                )?;
                for (g, score) in rows {
                    let id = if self.by == GroupBy::Process {
                        g.members[0].pid as usize
                    } else {
                        g.members.len()
                    };
                    if before.is_some() {
                        let (v, unit) = self.sort.format_value(score.unwrap(), false);
                        write!(out, "{:>14} ", format!("+{v}{unit}"))?;
                    }
                    let [cpu, mem, disk, net] = METRICS.map(|c| fmt(c, g.usage));
                    let name = self.name(g).replace(char::is_control, "?");
                    writeln!(
                        out,
                        "{id:>6} {cpu:>7} {mem:>10} {disk:>12} {net:>12}  {name}"
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn metrics(u: Usage) -> Value {
    json!({
        "cpu_pct":u.cpu, "memory_bytes":u.memory,
        "read_bps":u.disk.map(|p|p[0]), "write_bps":u.disk.map(|p|p[1]),
        "rx_bps":u.network.map(|p|p[0]), "tx_bps":u.network.map(|p|p[1]),
    })
}

fn profile(args: &[OsString]) -> Result<i32> {
    let json = args.first().is_some_and(|s| s == "--json");
    let args = &args[usize::from(json)..];
    if args.len() < 2 || args[0] != "--" {
        return Err("Usage: raster run [--json] -- PROGRAM [ARG ...]".into());
    }
    let mut cmd = Command::new(&args[1]);
    cmd.args(&args[2..]);
    if json {
        cmd.stdout(Stdio::from(io::stderr().as_fd().try_clone_to_owned()?));
    }
    let start = Instant::now();
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!("raster: cannot start command: {err}");
            return Ok(if err.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    // Only the child handles terminal interrupts. wait4 returns usage for this child without polling.
    let mut status = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        while libc::wait4(child.id() as i32, &mut status, 0, &mut usage) < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.into());
            }
        }
    }
    let wall = start.elapsed().as_secs_f64();
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    let (user, sys, rss) = (
        seconds(usage.ru_utime),
        seconds(usage.ru_stime),
        usage.ru_maxrss,
    );
    let code = if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        libc::WEXITSTATUS(status)
    };
    if json {
        writeln!(
            io::stdout(),
            "{}",
            json!({"exit_code":code,"wall_seconds":wall,"user_seconds":user,"system_seconds":sys,"peak_rss_bytes":rss})
        )?;
    } else {
        eprintln!(
            "{wall:.3}s wall  {user:.3}s user  {sys:.3}s system  {:.1} MiB peak RSS  exit {code}",
            rss as f64 / 1048576.
        );
    }
    Ok(code)
}
