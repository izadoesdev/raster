mod diff;
pub(crate) mod history;

use crate::{
    Column, METRICS, Pressure, Report, Sample, Usage,
    remote::{Device, Failure, Mode, Sampling},
    stats::{Group, GroupBy, Process},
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
    } else if cmd == "query" {
        return Err("Use the bundled raster query command without arguments".into());
    } else if cmd == "run" {
        return profile(rest);
    } else if cmd == "diff" {
        diff::run(rest, &mut out)?;
    } else if cmd == "devices" && (rest.is_empty() || rest == ["--json"]) {
        let devices = Device::saved();
        let os = |d: &Device| if d.windows { "windows" } else { "linux" };
        if !rest.is_empty() {
            let rows: Vec<_> = devices
                .iter()
                .map(|d| json!({"name": d.target, "os": os(d)}))
                .collect();
            writeln!(out, "{}", json!({"devices": rows}))?;
        } else if devices.is_empty() {
            writeln!(
                out,
                "No saved devices. Add one with ⌘⇧D in Raster or use --device linux:HOST or windows:HOST."
            )?;
        } else {
            for d in devices {
                writeln!(out, "{}\t{}", d.target, os(&d))?;
            }
        }
    } else if matches!(cmd, "status" | "top") {
        let args = rest
            .iter()
            .map(|s| s.to_str().ok_or("Invalid option encoding"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut query = Query::parse(cmd == "top", &args)?;
        if query.since > 0 || query.reusable() {
            match history::request(cmd, &args) {
                Ok(data) => {
                    out.write_all(&data)?;
                    return Ok(0);
                }
                Err(e) if query.since > 0 => return Err(e),
                _ => {}
            }
        }
        if query.all {
            return query.overview(Device::saved(), &mut out);
        }
        if query.project_path() {
            // Resolve relative paths in the caller, never in the dashboard.
            let directory = Path::new(&query.search).canonicalize()?;
            query.search = crate::stats::project_root(&directory)
                .and_then(Path::to_str)
                .ok_or("No Git project found at this path")?
                .to_owned();
        }
        smol::block_on(query.sample(&mut out))?;
    } else {
        return Err("Expected status, top, devices, query, diff or run".into());
    }
    Ok(0)
}

#[derive(Clone, Default)]
struct Query<'a> {
    fields: Vec<&'a str>,
    top: bool,
    json: bool,
    device: Option<Device>,
    all: bool,
    fresh: bool,
    since: usize,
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

#[derive(Clone, Copy, PartialEq)]
struct Totals {
    usage: Usage,
    processes: usize,
    partial: [bool; METRICS.len()],
}

impl From<&Group> for Totals {
    fn from(g: &Group) -> Self {
        Self {
            usage: g.usage,
            processes: g.members.len(),
            partial: METRICS.map(|m| g.partial(m)),
        }
    }
}

// Rank borrowed readings first. Only the winners need names and completeness checks.
enum Reading<'a> {
    Group(&'a Group),
    Process(&'a Process),
    History(&'a Totals),
}

struct Row<'a> {
    key: &'a str,
    pid: Option<i32>,
    reading: Reading<'a>,
    score: Option<f64>,
    at: libc::time_t,
}

impl Row<'_> {
    fn details(&self, q: &Query) -> (&str, Totals) {
        match self.reading {
            Reading::Group(g) => (q.name(g), g.into()),
            Reading::History(t) => (crate::stats::app_name(self.key), *t),
            Reading::Process(p) => (
                p.name(),
                Totals {
                    usage: p.usage,
                    processes: 1,
                    partial: [false; METRICS.len()],
                },
            ),
        }
    }
}

fn rank(a: &str, x: f64, b: &str, y: f64) -> std::cmp::Ordering {
    y.total_cmp(&x).then_with(|| a.cmp(b))
}

fn threshold(text: &str, sort: Column) -> Result<f64> {
    let (number, factor) = if matches!(sort, Column::Cpu | Column::Gpu) {
        (text.strip_suffix('%').unwrap_or(text), 1.)
    } else {
        [
            ("KiB", 1024.),
            ("MiB", 1048576.),
            ("GiB", 1073741824.),
            ("KB", 1e3),
            ("MB", 1e6),
            ("GB", 1e9),
        ]
        .into_iter()
        .find_map(|(suffix, scale)| text.strip_suffix(suffix).map(|n| (n, scale)))
        .unwrap_or((text, 1.))
    };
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
        "gpu_pct" => Some(Column::Gpu),
        "memory_bytes" => Some(Column::Memory),
        "read_bps" | "write_bps" => Some(Column::Disk),
        "rx_bps" | "tx_bps" => Some(Column::Network),
        _ => None,
    }
}

fn system_field(key: &str) -> bool {
    matches!(
        key,
        "memory_total_bytes"
            | "swap_bytes"
            | "disk_free_bytes"
            | "cores"
            | "battery_pct"
            | "memory_pressure"
    )
}

impl<'a> Query<'a> {
    fn parse(top: bool, args: &[&'a str]) -> Result<Self> {
        let mut q = Self {
            top,
            count: Some(1),
            limit: 10,
            ..Self::default()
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
                "--all" if !top => q.all = true,
                "--fresh" => q.fresh = true,
                "--since" if top => q.since = history::seconds(value()?)?,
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
                        .ok_or("--sort expects cpu, memory, disk, network or gpu")?;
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
        let stream = q.count.is_none() || args.contains(&"--count");
        if q.all && (device.is_some() || stream) {
            return Err(
                "--all returns one snapshot per device. Omit --device, --count and --watch".into(),
            );
        }
        if top && !args.contains(&"--by") {
            if q.fields.contains(&"pid") {
                q.by = GroupBy::Process;
            } else if q.fields.contains(&"path") {
                q.by = GroupBy::Project;
            }
        }
        if q.since > 0 && (q.by != GroupBy::App || stream || q.delta > 0 || q.peak > 0 || q.fresh) {
            return Err("--since returns one app peak report. Omit pid, path, --fresh, --peak, --delta, --count and --watch".into());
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
                "peak_at" => q.peak > 0 || q.since > 0,
                _ => metric(field).is_some() || !top && system_field(field),
            };
            if !valid {
                return Err(format!("Invalid field {field:?} for this query").into());
            }
        }
        q.above = above.map(|v| threshold(v, q.sort)).transpose()?;
        if !q.project_path() {
            q.search = q.search.to_lowercase();
        }
        if let Some(name) = device {
            if q.by == GroupBy::Project {
                return Err("Project grouping requires local working directories".into());
            }
            let d = Device::monitor(name)?;
            if top && !q.sort.sortable(Some(&d)) {
                if q.sort == Column::Gpu {
                    return Err("GPU monitoring is only available on this Mac".into());
                }
                return Err(
                    "Only device totals are available for this metric. Use raster status".into(),
                );
            }
            q.device = Some(d);
        }
        Ok(q)
    }

    fn project_path(&self) -> bool {
        self.by == GroupBy::Project
            && self.exact
            && (self.search.contains('/') || matches!(self.search.as_str(), "." | ".."))
    }

    fn snapshot(&self) -> bool {
        self.count == Some(1) && self.peak == 0 && self.delta == 0 && self.since == 0
    }

    fn reusable(&self) -> bool {
        self.snapshot() && !self.fresh && !self.all && self.by != GroupBy::Project
    }

    fn summary_only(&self) -> bool {
        !self.top
            && !self.fields.is_empty()
            && self.fields.iter().all(|f| {
                matches!(
                    *f,
                    "cpu_pct" | "memory_bytes" | "memory_total_bytes" | "cores"
                )
            })
    }

    fn needs(&self, column: Column) -> bool {
        self.fields.is_empty()
            || self.top && column == self.sort
            || self
                .fields
                .iter()
                .any(|field| metric(field) == Some(column))
    }

    fn record(&self, u: Usage, extra: impl FnOnce(&mut dyn FnMut(&str, Value))) -> Value {
        let mut record = json!({});
        let mut put = |key: &str, value| {
            if self.fields.is_empty() || self.fields.contains(&key) {
                record[key] = value;
            }
        };
        put("cpu_pct", u.cpu.into());
        put("memory_bytes", u.memory.into());
        put("read_bps", u.disk.map(|p| p[0]).into());
        put("write_bps", u.disk.map(|p| p[1]).into());
        put("rx_bps", u.network.map(|p| p[0]).into());
        put("tx_bps", u.network.map(|p| p[1]).into());
        extra(&mut put);
        record
    }

    fn overview(&self, devices: Vec<Device>, out: &mut dyn Write) -> Result<i32> {
        let executor = smol::LocalExecutor::new();
        let mut jobs = Vec::new();
        for device in std::iter::once(None).chain(devices.into_iter().map(Some)) {
            let query = Self {
                device,
                ..self.clone()
            };
            jobs.push(executor.spawn(async move {
                let mut buf = Vec::new();
                let result = query.sample(&mut buf).await;
                (query.device, buf, result)
            }));
        }
        smol::block_on(executor.run(async {
            let mut code = 0;
            for job in jobs {
                let (device, buf, result) = job.await;
                if let Err(error) = result {
                    code = 1;
                    let name = device.as_ref().map_or("local", |d| &d.target);
                    if self.json {
                        writeln!(out, "{}", json!({"device":name,"error":error.to_string()}))?;
                    } else {
                        eprintln!("raster: {name}: {error}");
                    }
                } else {
                    out.write_all(&buf)?;
                }
            }
            Ok(code)
        }))
    }

    async fn sample(&self, out: &mut dyn Write) -> Result<()> {
        let disk = self.needs(Column::Disk);
        let network = self.needs(Column::Network);
        let gpu = self.top && self.device.is_none() && self.needs(Column::Gpu);
        let rates = network || disk || gpu || self.needs(Column::Cpu);
        let system = !self.top || self.fields.is_empty();
        let mode = if !self.snapshot() {
            Mode::Stream
        } else if rates {
            Mode::Rates
        } else if !self.top
            && self.device.as_ref().is_some_and(|d| !d.windows)
            && self
                .fields
                .iter()
                .all(|f| matches!(*f, "memory_bytes" | "memory_total_bytes" | "swap_bytes"))
        {
            Mode::Meminfo
        } else {
            Mode::Once
        };
        let sampling = Sampling {
            mode,
            summary: !self.top,
            disk: system && disk,
            network: system && network,
            process_io: self.top && disk,
        };
        if mode == Mode::Once
            && self.by == GroupBy::Project
            && let Some(report) = Sample::project_memory()
        {
            return self.write(&report, None, &[], out);
        }
        let samples_needed = if rates { 2 } else { 1 };
        let mut session = None;
        let mut previous = None;
        let mut deadline = Instant::now();
        let mut baseline: Option<Report> = None;
        let mut remaining = 0;
        let mut peaks = Vec::new();
        let mut readings = 0;
        let mut emitted = 0;
        let paths = mode != Mode::Once
            || self.by != GroupBy::Process
            || !self.search.is_empty()
            || self.fields.contains(&"name");
        loop {
            if (self.count.is_none() || self.delta > 0 || self.peak > 0) && reader_closed() {
                return Ok(());
            }
            let current = if let Some(device) = &self.device {
                let (next, sample) =
                    device
                        .sample(session.take(), sampling)
                        .await
                        .map_err(|e| match e {
                            Failure::Retry(s) | Failure::Stop(s) => s,
                        })?;
                session = next;
                sample
            } else {
                if previous.is_some() {
                    smol::Timer::at(deadline).await;
                }
                let delay = if rates && previous.is_none() {
                    400
                } else {
                    1000
                };
                deadline = Instant::now() + Duration::from_millis(delay);
                // Rates need two full samples at each end. Skip ps, nettop and Git
                // lookups between them, keeping only the machine clock to detect gaps.
                if self.top && remaining <= samples_needed {
                    let mut sample = Sample::system(!self.fields.is_empty())?.read_processes(
                        previous.as_ref(),
                        network,
                        paths,
                        gpu,
                    )?;
                    // A separately running desktop app is real usage.
                    sample.omit_observer();
                    sample
                } else {
                    Sample::system(self.top || self.summary_only())?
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
        if self.by == GroupBy::Project && self.search.contains('/') {
            return if self.exact {
                g.key.as_ref() == self.search
            } else {
                g.key.to_lowercase().contains(&self.search)
            };
        }
        self.matches_name(|| self.name(g))
    }

    fn matches_name<'n>(&self, name: impl FnOnce() -> &'n str) -> bool {
        if self.search.is_empty() {
            return true;
        }
        let name = name();
        if self.exact && name.is_ascii() {
            return name.eq_ignore_ascii_case(&self.search);
        }
        let name = name.to_lowercase();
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
                rank(&a.group.key, a.score, &b.group.key, b.score)
            });
            peaks.truncate(self.limit);
        }
    }

    fn write<'g>(
        &self,
        r: &'g Report,
        before: Option<&Report>,
        peaks: &'g [Peak],
        out: &mut dyn Write,
    ) -> Result<()> {
        if !self.top {
            return self.render(r, before, Vec::new(), None, out);
        }
        let processes = self.by == GroupBy::Process && self.snapshot();
        let mut rows = Vec::with_capacity(if processes {
            r.count
        } else {
            r.groups.len() + peaks.len()
        });
        if processes {
            // The desktop already measured each member. No need to regroup by PID.
            for p in r.groups.iter().flat_map(|g| &g.members) {
                if self.matches_name(|| p.name()) {
                    rows.push(Row {
                        key: "",
                        pid: Some(p.pid),
                        reading: Reading::Process(p),
                        score: self.sort.value(p.usage),
                        at: r.timestamp,
                    });
                }
            }
        } else {
            let mut add = |g: &'g Group, score, at| {
                rows.push(Row {
                    key: &g.key,
                    pid: (self.by == GroupBy::Process).then(|| g.members[0].pid),
                    reading: Reading::Group(g),
                    score,
                    at,
                })
            };
            if let Some(old) = before {
                for (g, up) in r.increases(old, self.sort) {
                    if self.matches(g) {
                        add(g, Some(up), r.timestamp);
                    }
                }
            } else if self.peak > 0 {
                for p in peaks {
                    add(&p.group, Some(p.score), p.at);
                }
            } else {
                for g in r.groups.iter().filter(|g| self.matches(g)) {
                    add(g, self.sort.value(g.usage), r.timestamp);
                }
            }
        }
        self.render(r, before, rows, None, out)
    }

    fn render(
        &self,
        r: &Report,
        before: Option<&Report>,
        mut rows: Vec<Row>,
        history: Option<(i64, bool)>,
        out: &mut dyn Write,
    ) -> Result<()> {
        if let Some(t) = self.above {
            rows.retain(|r| r.score.is_some_and(|x| x > t));
            if self.count.is_none() && rows.is_empty() {
                return Ok(());
            }
        }
        let compare = |a: &Row, b: &Row| {
            rank(a.key, a.score.unwrap_or(-1.), b.key, b.score.unwrap_or(-1.))
                .then_with(|| a.pid.cmp(&b.pid))
        };
        if rows.len() > self.limit {
            rows.select_nth_unstable_by(self.limit, compare);
            rows.truncate(self.limit);
        }
        rows.sort_unstable_by(compare);
        let device = self.device.as_ref().map_or("local", |d| d.target.as_str());
        let m = r.machine;
        if self.json {
            let mut frame = json!({"device":device,"timestamp":r.timestamp});
            if !self.top || self.fields.is_empty() {
                frame["system"] = self.record(r.system, |put| {
                    put("memory_total_bytes", m.ram.into());
                    put("swap_bytes", (m.swap != u64::MAX).then_some(m.swap).into());
                    put(
                        "disk_free_bytes",
                        (m.available != u64::MAX).then_some(m.available).into(),
                    );
                    put("cores", m.cores.into());
                    put("gpu_pct", (m.gpu >= 0).then_some(m.gpu).into());
                    put("battery_pct", (m.battery >= 0).then_some(m.battery).into());
                    let pressure = m.pressure();
                    put(
                        "memory_pressure",
                        (pressure != Pressure::Unknown)
                            .then(|| pressure.label())
                            .into(),
                    );
                });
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
                if let Some((start, complete)) = history {
                    frame["since_seconds"] = self.since.into();
                    frame["first_timestamp"] = start.into();
                    frame["complete"] = complete.into();
                }
                let mut data = Vec::with_capacity(rows.len());
                for g in rows {
                    let (name, totals) = g.details(self);
                    let mut row = self.record(totals.usage, |put| {
                        put("gpu_pct", totals.usage.gpu.into());
                        put("name", name.into());
                        put("processes", totals.processes.into());
                        if let Some(pid) = g.pid {
                            put("pid", pid.into());
                        }
                        if self.by == GroupBy::Project {
                            put("path", g.key.into());
                        }
                        if before.is_some() {
                            put("delta", g.score.into());
                        }
                        if self.peak > 0 {
                            put("peak_at", g.at.into());
                        }
                    });
                    let partial: Vec<_> = METRICS
                        .into_iter()
                        .zip(totals.partial)
                        .filter(|&(c, missing)| missing && self.needs(c))
                        .map(|(c, _)| c.label().to_lowercase())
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
                "{}  {}  CPU {}  RAM {} / {:.1} GiB  Disk {}  Network {}  GPU {}",
                device,
                r.timestamp,
                fmt(Column::Cpu, r.system),
                fmt(Column::Memory, r.system),
                m.ram as f64 / crate::GIB,
                fmt(Column::Disk, r.system),
                fmt(Column::Network, r.system),
                fmt(Column::Gpu, r.system)
            )?;
            if self.top {
                if let Some((start, complete)) = history {
                    writeln!(
                        out,
                        "History from {}  {} coverage of {}s",
                        crate::local_time(start).unwrap_or_else(|| start.to_string()),
                        if complete { "Full" } else { "Partial" },
                        self.since
                    )?;
                }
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
                    "{prefix}{id:>6} {:>7} {:>10} {:>12} {:>12} {:>7}  NAME",
                    "CPU", "MEMORY", "DISK", "NETWORK", "GPU"
                )?;
                for g in rows {
                    let (name, totals) = g.details(self);
                    let id = g.pid.map_or(totals.processes, |pid| pid as usize);
                    if before.is_some() {
                        let (v, unit) = self.sort.format_value(g.score.unwrap(), false);
                        write!(out, "{:>14} ", format!("+{v}{unit}"))?;
                    } else if self.peak > 0 {
                        let time = crate::local_time(g.at).unwrap_or_else(|| g.at.to_string());
                        write!(out, "{time:>8} ")?;
                    }
                    let [cpu, mem, disk, net, gpu] = METRICS.map(|c| fmt(c, totals.usage));
                    let name = name.replace(char::is_control, "?");
                    writeln!(
                        out,
                        "{id:>6} {cpu:>7} {mem:>10} {disk:>12} {net:>12} {gpu:>7}  {name}"
                    )?;
                }
            }
        }
        Ok(())
    }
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
    let mut json = false;
    let mut budget = None;
    let mut args = args.iter();
    loop {
        match args.next().and_then(|s| s.to_str()) {
            Some("--") if args.len() > 0 => break,
            Some("--json") => json = true,
            Some("--max-memory") if budget.is_none() => {
                let bytes = threshold(
                    args.next().and_then(|s| s.to_str()).unwrap_or(""),
                    Column::Memory,
                )?;
                if bytes < 1. || bytes >= u64::MAX as f64 {
                    return Err("--max-memory needs a positive byte size".into());
                }
                budget = Some(bytes as u64);
            }
            _ => {
                return Err(
                    "Usage: raster run [--json] [--max-memory SIZE] -- PROGRAM [ARG ...]".into(),
                );
            }
        }
    }
    let mut cmd = Command::new(args.next().unwrap());
    cmd.args(args);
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
    let over = budget.is_some_and(|limit| rss as u64 > limit);
    if json {
        let mut result = json!({"exit_code":code,"wall_seconds":wall,"user_seconds":user,"system_seconds":sys,"peak_rss_bytes":rss});
        if let Some(limit) = budget {
            result["max_memory_bytes"] = limit.into();
            result["over_budget"] = over.into();
        }
        writeln!(io::stdout(), "{result}")?;
    } else {
        eprintln!(
            "{wall:.3}s wall  {user:.3}s user  {sys:.3}s system  {:.1} MiB peak RSS  exit {code}",
            rss as f64 / 1048576.
        );
        if let Some(limit) = budget.filter(|_| over) {
            eprintln!("raster: peak RSS exceeded the {limit} byte budget");
        }
    }
    Ok(if over && code == 0 { 1 } else { code })
}

#[test]
fn overview_keeps_a_good_reading_when_another_device_fails() {
    let q = Query::parse(false, &["--all", "--fields", "memory_bytes"]).unwrap();
    let invalid = Device {
        target: "-bad-address".into(),
        windows: false,
        on_switch: crate::remote::OnSwitch::Monitor,
    };
    let mut buf = Vec::new();
    assert_eq!(q.overview(vec![invalid], &mut buf).unwrap(), 1);
    let results: Vec<Value> = serde_json::Deserializer::from_slice(&buf)
        .into_iter()
        .collect::<serde_json::Result<_>>()
        .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0]["system"]["memory_bytes"].as_u64().unwrap() > 0);
    assert!(results[1]["error"].is_string());
    buf.clear();
    assert_eq!(q.overview(vec![], &mut buf).unwrap(), 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&buf).unwrap()["device"],
        "local"
    );
}
