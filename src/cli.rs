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
    peak: usize,
    above: Option<f64>,
}

struct Peak {
    group: Group,
    score: f64,
    at: libc::time_t,
}

fn rank(a: &Group, x: f64, b: &Group, y: f64) -> std::cmp::Ordering {
    y.total_cmp(&x).then_with(|| a.key.cmp(&b.key))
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

// A quiet alert or a long window may not write for hours after its reader exits.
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
            peak: 0,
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
                "--peak" if top => q.peak = positive(value()?, flag)?,
                "--above" if top => above = Some(value()?),
                _ => return Err(format!("Unexpected option {flag:?}").into()),
            }
        }
        if q.peak > 0 && q.delta > 0 {
            return Err("Use either --peak or --delta".into());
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
                "peak_at" => q.peak > 0,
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
        let mut peaks = Vec::new();
        let mut readings = 0;
        let mut emitted = 0;
        loop {
            if (self.count.is_none() || self.delta > 0 || self.peak > 0) && reader_closed() {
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
                    let mut report = current.report_by(previous.as_ref(), self.by);
                    let ready = if self.peak > 0 {
                        self.observe(&mut peaks, &mut report);
                        readings += 1;
                        readings == self.peak
                    } else {
                        self.delta == 0 || baseline.is_some()
                    };
                    if ready {
                        self.write(&report, baseline.as_ref(), &peaks, out)?;
                        peaks.clear();
                        readings = 0;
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

    fn observe(&self, peaks: &mut Vec<Peak>, report: &mut Report) {
        let known: HashMap<_, _> = peaks
            .iter()
            .enumerate()
            .map(|(i, p)| (p.group.key.clone(), i))
            .collect();
        for group in report.groups.drain(..).filter(|g| self.matches(g)) {
            let Some(score) = self.sort.value(group.usage) else {
                continue;
            };
            if self.above.is_some_and(|min| score <= min) {
                continue;
            }
            let peak = Peak {
                group,
                score,
                at: report.timestamp,
            };
            if let Some(&i) = known.get(&peak.group.key) {
                if score > peaks[i].score {
                    peaks[i] = peak;
                }
            } else {
                peaks.push(peak);
            }
        }
        // A discarded group can only re-enter the top K with a higher reading.
        if peaks.len() > self.limit {
            peaks.select_nth_unstable_by(self.limit, |a, b| {
                rank(&a.group, a.score, &b.group, b.score)
            });
            peaks.truncate(self.limit);
        }
    }

    fn write(
        &self,
        r: &Report,
        before: Option<&Report>,
        peaks: &[Peak],
        out: &mut impl Write,
    ) -> Result<()> {
        let device = self.device.as_ref().map_or("local", |d| d.target.as_str());
        let old: HashMap<_, _> = before
            .into_iter()
            .flat_map(|r| &r.groups)
            .map(|g| (&g.key, g))
            .collect();
        let mut rows: Vec<_> = peaks
            .iter()
            .map(|p| (&p.group, Some(p.score), p.at))
            .collect();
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
                rows.push((g, score, r.timestamp));
            }
        }
        rows.sort_unstable_by(|(a, x, _), (b, y, _)| {
            rank(a, x.unwrap_or(-1.), b, y.unwrap_or(-1.))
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
                if self.peak > 0 {
                    frame["peak_samples"] = self.peak.into();
                }
                let mut data = Vec::new();
                for (g, score, at) in rows {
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
                    if self.peak > 0 {
                        row["peak_at"] = at.into()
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
                let prefix = if before.is_some() {
                    format!("{:>14} ", format!("+{}", self.sort.label()))
                } else if self.peak > 0 {
                    writeln!(
                        out,
                        "Peak {}  Readings {}  System totals at end",
                        self.sort.label(),
                        self.peak
                    )?;
                    format!("{:>8} ", "PEAK AT")
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "{prefix}{id:>6} {:>7} {:>10} {:>12} {:>12}  NAME",
                    "CPU", "MEMORY", "DISK", "NETWORK"
                )?;
                for (g, score, at) in rows {
                    let id = if self.by == GroupBy::Process {
                        g.members[0].pid as usize
                    } else {
                        g.members.len()
                    };
                    if before.is_some() {
                        let (v, unit) = self.sort.format_value(score.unwrap(), false);
                        write!(out, "{:>14} ", format!("+{v}{unit}"))?;
                    } else if self.peak > 0 {
                        let time = crate::local_time(at).unwrap_or_else(|| at.to_string());
                        write!(out, "{time:>8} ")?;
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

#[test]
fn peaks_keep_exited_processes_separate_from_reused_pids() {
    let query = Query::parse(
        true,
        &[
            "--fields",
            "pid,name,memory_bytes,peak_at",
            "--peak",
            "3",
            "--limit",
            "2",
        ],
    )
    .unwrap();
    let mut peaks = Vec::new();
    let mut out = Vec::new();
    for (at, processes) in [
        (
            1,
            json!([
                [1, "worker", 1, 0, 900, null, true],
                [2, "small", 1, 0, 10, null, true],
                [3, "other", 1, 0, 20, null, true]
            ]),
        ),
        (
            2,
            json!([
                [1, "worker", 2, 0, 800, null, true],
                [3, "other", 1, 0, 700, null, true]
            ]),
        ),
        (3, json!([[1, "worker", 2, 0, 800, null, true]])),
    ] {
        let data = json!({"uptime":at,"cores":2,"ram":4096,"used":2048,"cpu":[at,at],"processes":processes});
        let mut report = Sample::remote(data.to_string().as_bytes())
            .unwrap()
            .report_by(None, query.by);
        report.timestamp = at;
        query.observe(&mut peaks, &mut report);
        assert_eq!(peaks.len(), 2);
        if at == 3 {
            query.write(&report, None, &peaks, &mut out).unwrap();
        }
    }
    let frame: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(frame["timestamp"], 3);
    assert_eq!(frame["rows"][0]["memory_bytes"], 900);
    assert_eq!(frame["rows"][0]["peak_at"], 1);
    assert_eq!(frame["rows"][1]["memory_bytes"], 800);
    assert_eq!(frame["rows"][1]["peak_at"], 2);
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
