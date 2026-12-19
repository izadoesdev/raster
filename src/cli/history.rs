use super::{Column, Device, Query, Report, Result, Row, Sample, Totals, positive};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, OpenOptionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const SECONDS: i64 = 300;
const MAX_REQUEST: u64 = 65536;
const NO_DATA: &str =
    "No app readings in this window. Make sure Raster is monitoring this device and isn't paused";

pub(super) fn seconds(value: &str) -> Result<usize> {
    let (n, scale) = if let Some(n) = value.strip_suffix('m') {
        (n, 60)
    } else {
        (value.strip_suffix('s').unwrap_or(value), 1)
    };
    positive(n, "--since")?
        .checked_mul(scale)
        .filter(|&s| s <= SECONDS as usize)
        .ok_or_else(|| "--since accepts 1s through 5m".into())
}

// Coalesce consecutive identical readings, retaining neither PIDs nor helper paths.
struct Span {
    first: i64,
    last: i64,
    totals: Totals,
}

#[derive(Default)]
struct Log {
    apps: HashMap<Arc<str>, VecDeque<Span>>,
    times: VecDeque<(i64, bool, bool)>, // timestamp, follows previous, GPU counters available
    latest: Option<Report>,
}

impl Log {
    fn record(&mut self, r: &Report) {
        let now = r.timestamp;
        if self.times.back().is_some_and(|&(t, ..)| t > now) {
            *self = Self::default();
        }
        let follows = self.latest.as_ref().is_some_and(|last| r.follows(last));
        self.latest = Some(Report {
            groups: Vec::new(),
            core_load: Vec::new(),
            fans: Vec::new(),
            ..*r
        });
        self.times.push_back((now, follows, r.gpu_ok));
        while self.times.front().is_some_and(|&(t, ..)| t < now - SECONDS) {
            self.times.pop_front();
        }
        self.apps.retain(|_, spans| {
            while spans.front().is_some_and(|s| s.last < now - SECONDS) {
                spans.pop_front();
            }
            !spans.is_empty()
        });
        for group in &r.groups {
            let spans = self.apps.entry(group.key.clone()).or_default();
            let totals = Totals::from(group);
            if let Some(prev) = spans.back_mut()
                && now == prev.last + 1
                && prev.totals == totals
            {
                prev.last = now;
            } else {
                spans.push_back(Span {
                    first: now,
                    last: now,
                    totals,
                });
            }
        }
    }

    fn answer(&self, mut q: Query, now: i64, out: &mut Vec<u8>) -> Result<()> {
        let cutoff = now - q.since as i64;
        let latest = self
            .latest
            .as_ref()
            .filter(|r| (cutoff..=now).contains(&r.timestamp))
            .ok_or(NO_DATA)?;
        let start = self.times.partition_point(|&(t, ..)| t < cutoff);
        let first = self.times.get(start).ok_or(NO_DATA)?.0;
        q.peak = self.times.len() - start;
        let complete = q.peak >= q.since
            && first <= cutoff + 1
            && latest.timestamp >= now - 1
            && self
                .times
                .range(start + 1..)
                .all(|&(_, follows, _)| follows)
            && (q.sort != Column::Gpu || self.times.range(start..).all(|&(_, _, gpu_ok)| gpu_ok));
        let mut rows = Vec::new();
        for (key, spans) in &self.apps {
            if !q.matches_name(|| crate::stats::app_name(key)) {
                continue;
            }
            // Iterating backwards keeps the earliest reading on ties.
            let best = spans
                .iter()
                .rev()
                .take_while(|s| s.last >= cutoff)
                .filter_map(|s| q.sort.value(s.totals.usage).map(|score| (s, score)))
                .max_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((span, score)) = best {
                rows.push(Row {
                    key,
                    pid: None,
                    reading: super::Reading::History(&span.totals),
                    score: Some(score),
                    at: span.first.max(cutoff),
                });
            }
        }
        q.render(latest, None, rows, Some((first, complete)), out)
    }
}

pub(crate) type Host = Option<(String, bool)>;
pub(crate) fn host(device: Option<&Device>) -> Host {
    device.map(|d| (d.target.clone(), d.windows))
}

// Only the current report is shared. History keeps app totals without process details.
#[derive(Clone)]
struct Reading {
    host: Host,
    report: Arc<Report>,
}

#[derive(Default)]
struct Store {
    logs: HashMap<Host, Log>,
    reading: Option<Reading>,
}

#[derive(Clone, Default)]
pub(crate) struct Archive(Arc<Mutex<Store>>);

impl Archive {
    pub(crate) fn start() -> Result<Self> {
        let path = path()?;
        // A second app instance must not take over the first one's socket.
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .map_err(|_| "Another copy of Raster is serving history")?;
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
            fs::remove_file(&path)?;
        }
        let socket = UnixListener::bind(path)?;
        let archive = Self::default();
        let reader = archive.clone();
        std::thread::Builder::new()
            .name("Raster history".into())
            .spawn(move || {
                let _lock = lock;
                let sessions = Arc::new(smol::lock::Semaphore::new(16));
                for stream in socket.incoming().flatten() {
                    if check_peer(&stream, Duration::from_secs(3)).is_err() {
                        continue;
                    }
                    let mut input = BufReader::new(stream);
                    // Ordinary commands start with "status" or "top". A leading NUL
                    // opens a session, which must never hold up the snapshot listener.
                    let Ok([first, ..]) = input.fill_buf() else {
                        continue;
                    };
                    if *first == 0 {
                        input.consume(1);
                        if let Some(slot) = sessions.try_acquire_arc() {
                            let archive = reader.clone();
                            let _ = std::thread::Builder::new()
                                .name("Raster query".into())
                                .spawn(move || {
                                    let _slot = slot;
                                    let _ = archive.session(input);
                                });
                        } else {
                            let _ = input.get_mut().write_all(b"1");
                        }
                        continue;
                    }
                    let response = reader
                        .reply(&mut input)
                        .unwrap_or_else(|e| format!("1{e}").into_bytes());
                    let _ = input.get_mut().write_all(&response);
                }
            })?;
        Ok(archive)
    }

    pub(crate) fn record(&self, device: Option<&Device>, report: Arc<Report>) {
        let mut store = self.0.lock().unwrap();
        let host = host(device);
        let cutoff = report.timestamp - SECONDS;
        store
            .logs
            .retain(|_, log| log.times.back().is_some_and(|&(t, ..)| t >= cutoff));
        store.logs.entry(host.clone()).or_default().record(&report);
        store.reading = Some(Reading { host, report });
    }

    pub(crate) fn clear(&self, forget: Option<&Device>) {
        let mut store = self.0.lock().unwrap();
        store.reading = None;
        if let Some(d) = forget {
            store.logs.remove(&host(Some(d)));
        }
    }

    fn snapshot(&self, q: &Query, now: i64, out: &mut Vec<u8>) -> Result<()> {
        if !q.reusable() {
            return Err("Live query".into());
        }
        let reading = self.0.lock().unwrap().reading.clone();
        let Some(reading) = reading.filter(|r| {
            r.host == host(q.device.as_ref()) && (now - 1..=now).contains(&r.report.timestamp)
        }) else {
            // Local memory and capacity remain available while monitoring another device.
            if q.device.is_none() && q.summary_only() && !q.needs(Column::Cpu) {
                return q.write(&Sample::system(true)?.report(None), None, &[], out);
            }
            return Err("No matching dashboard sample".into());
        };
        if q.top && q.device.is_none() && q.needs(Column::Network) && !reading.report.network_ok {
            return Err("Missing process network counters".into());
        }
        q.write(&reading.report, None, &[], out)
    }

    fn reply(&self, stream: impl Read) -> Result<Vec<u8>> {
        let mut buf = String::new();
        stream.take(MAX_REQUEST + 1).read_to_string(&mut buf)?;
        if buf.len() > MAX_REQUEST as usize {
            return Err("History request too long".into());
        }
        let args = buf.strip_suffix('\0').ok_or("Incomplete request")?;
        let args: Vec<_> = args.split('\0').collect();
        let mut out = vec![b'0'];
        self.answer(&args, false, &mut out)?;
        Ok(out)
    }

    fn session(&self, mut input: BufReader<UnixStream>) -> Result<()> {
        input.get_ref().set_read_timeout(None)?;
        input.get_mut().write_all(b"0")?;
        let mut line = Vec::new();
        let mut out = Vec::new();
        loop {
            line.clear();
            out.clear();
            let n = input
                .by_ref()
                .take(MAX_REQUEST + 1)
                .read_until(b'\n', &mut line)?;
            if n == 0 {
                return Ok(());
            }
            let result = if n > MAX_REQUEST as usize {
                if !line.ends_with(b"\n") {
                    input.skip_until(b'\n')?;
                }
                Err("Input too long".into())
            } else {
                self.json_query(&line, &mut out)
            };
            if let Err(e) = result {
                out.clear();
                writeln!(out, "{}", serde_json::json!({"error":e.to_string()}))?;
            }
            input.get_mut().write_all(&out)?;
        }
    }

    fn json_query(&self, line: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let args: Vec<String> = serde_json::from_slice(line)?;
        if args.iter().any(|s| s.contains('\0')) {
            return Err("Invalid NUL in argument".into());
        }
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        self.answer(&args, true, out)
    }

    fn answer(&self, args: &[&str], json: bool, out: &mut Vec<u8>) -> Result<()> {
        let [cmd @ ("status" | "top"), flags @ ..] = args else {
            return Err("Expected status or top".into());
        };
        let mut q = Query::parse(*cmd == "top", flags)?;
        q.json |= json;
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        if q.since == 0 {
            self.snapshot(&q, now, out)
        } else {
            self.0
                .lock()
                .unwrap()
                .logs
                .get(&host(q.device.as_ref()))
                .ok_or(NO_DATA)?
                .answer(q, now, out)
        }
    }
}

// Use the per-user Darwin directory regardless of shell or Finder TMPDIR overrides.
fn path() -> Result<PathBuf> {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    let len = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if len < 2 || len > buf.len() {
        return Err("Cannot locate this user's temporary directory".into());
    }
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len - 1]))
        .join("local.raster.monitor.sock"))
}

fn check_peer(stream: &UnixStream, timeout: Duration) -> Result<()> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0 || uid != libc::geteuid()
    } {
        return Err("Raster history is private to this user".into());
    }
    let timeout = Some(timeout);
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(())
}

pub(super) fn request(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut stream = UnixStream::connect(path()?)
        .map_err(|_| "Open a CLI-enabled Raster desktop build to read history")?;
    let timeout = if args.contains(&"--since") {
        Duration::from_secs(3)
    } else {
        Duration::from_millis(30)
    };
    check_peer(&stream, timeout)?;
    let mut request = String::from(cmd);
    for arg in args {
        request.push('\0');
        request.push_str(arg);
    }
    request.push('\0');
    stream.write_all(request.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut status = [0];
    stream.read_exact(&mut status)?;
    let mut data = Vec::new();
    stream.read_to_end(&mut data)?;
    match status[0] {
        b'0' if data.ends_with(b"\n") => Ok(data),
        b'1' => Err(String::from_utf8_lossy(&data).into_owned().into()),
        _ => Err("Incomplete history response".into()),
    }
}

#[test]
fn session_recovers_between_requests_without_running_live_commands() {
    let (client, server) = UnixStream::pair().unwrap();
    check_peer(&client, Duration::from_secs(3)).unwrap();
    let worker = std::thread::spawn(move || {
        Archive::default().session(BufReader::new(server)).unwrap();
    });
    let mut client = BufReader::new(client);
    let mut ack = [0];
    client.read_exact(&mut ack).unwrap();
    assert_eq!(ack, *b"0");
    let valid = br#"["status","--fields","cores"]"#;
    for bad in [
        &b"not json"[..],
        br#"["run","--","true"]"#,
        br#"["top","--fresh"]"#,
        br#"["status","--watch"]"#,
        br#"["top","--name","a\u0000b"]"#,
        &vec![b'x'; MAX_REQUEST as usize + 5],
    ] {
        client
            .get_mut()
            .write_all(&[bad, b"\n", valid, b"\n"].concat())
            .unwrap();
        let mut reply = || {
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap()
        };
        assert!(reply()["error"].is_string());
        assert!(reply()["system"]["cores"].as_u64().unwrap() > 0);
    }
    client.get_ref().shutdown(Shutdown::Write).unwrap();
    worker.join().unwrap();
}

#[test]
fn peaks_expire_and_never_bridge_an_unobserved_interval() {
    use serde_json::{Value, json};
    let archive = Archive::default();
    let mut prev = None;
    let mut record = |t: i64, mem: u64| {
        let mut processes = vec![json!([1, "steady", 1, 0, 100, null, true])];
        if mem > 0 {
            processes.push(json!([2, "worker", 2, 0, mem, null, true]));
        }
        let raw = json!({"cpu":[t,t], "cores":2, "uptime":t, "ram":8192,"used":4096,"processes":processes});
        let mut sample = Sample::remote(raw.to_string().as_bytes()).unwrap();
        sample.timestamp = t;
        archive.record(None, sample.report(prev.as_ref()).into());
        prev = Some(sample);
    };
    let query = |now, since| -> Result<Value> {
        let q = Query::parse(
            true,
            &["--since", since, "--fields", "name,memory_bytes,peak_at"],
        )?;
        let mut out = vec![];
        archive.0.lock().unwrap().logs[&None].answer(q, now, &mut out)?;
        Ok(serde_json::from_slice(&out)?)
    };
    record(10, 500);
    for t in 11..=310 {
        record(t, 0);
    }
    let all = query(310, "5m").unwrap();
    assert_eq!(all["complete"], true);
    assert_eq!(all["peak_samples"], 301);
    assert_eq!(all["rows"][0]["name"], "worker");
    assert_eq!(all["rows"][0]["peak_at"], 10);
    assert_eq!(
        archive.0.lock().unwrap().logs[&None].apps["user/steady"].len(),
        2
    );
    let short = query(310, "5s").unwrap();
    assert_eq!(short["rows"][0]["peak_at"], 305);
    archive.clear(None);
    assert!(query(318, "5s").is_err());
    for t in 319..=324 {
        record(t, 0);
    }
    assert_eq!(
        query(324, "5m").unwrap()["rows"].as_array().unwrap().len(),
        1
    );
    assert_eq!(query(324, "15s").unwrap()["complete"], false);
    assert_eq!(query(324, "5s").unwrap()["complete"], true);
    assert!(query(400, "1m").is_err());
    record(1, 0);
    assert_eq!(query(1, "1m").unwrap()["peak_samples"], 1);
}

#[test]
fn gpu_peaks_skip_gaps_and_recover_coverage() {
    use serde_json::{Value, json};
    let mut log = Log::default();
    let mut previous = None;
    for (t, gpu) in [(1, None), (2, Some(6.25)), (3, Some(123.75)), (4, Some(5.))] {
        let raw = json!({"cpu":[t,t], "cores":2, "uptime":t, "ram":8192,"used":4096,
            "processes":[[1,"worker",1,0,100,null,true]]});
        let mut sample = Sample::remote(raw.to_string().as_bytes()).unwrap();
        sample.timestamp = t;
        let mut report = sample.report(previous.as_ref());
        report.gpu_ok = gpu.is_some();
        report.groups[0].usage.gpu = gpu;
        report.groups[0].members[0].usage.gpu = gpu;
        log.record(&report);
        previous = Some(sample);
    }
    let query = |since, above| {
        let args = [
            "--fields",
            "name,gpu_pct,peak_at",
            "--since",
            since,
            "--above",
            above,
        ];
        let mut out = Vec::new();
        log.answer(Query::parse(true, &args).unwrap(), 4, &mut out)
            .unwrap();
        serde_json::from_slice::<Value>(&out).unwrap()
    };
    assert_eq!(query("3s", "0")["complete"], false);
    let peak = query("2s", "100%");
    assert_eq!(peak["complete"], true);
    assert_eq!(
        peak["rows"],
        json!([{"name":"worker","gpu_pct":123.75,"peak_at":3}])
    );
    assert_eq!(query("2s", "123.75%")["rows"], json!([]));
}

#[test]
fn snapshots_only_reuse_compatible_readings_from_the_same_device() {
    use serde_json::{Value, json};
    let archive = Archive::default();
    let dev = Device::monitor("linux:example").unwrap();
    let sample = |t: i64| {
        let frame = json!({"cpu":[t,t], "cores":2,"uptime":t,"ram":8192,"used":4096,
            "processes":[[1,"worker",1,t,300,null,true],[2,"worker",1,0,500,null,true]]});
        let mut s = Sample::remote(frame.to_string().as_bytes()).unwrap();
        s.timestamp = t;
        s
    };
    let (old, new) = (sample(10), sample(11));
    let report = Arc::new(new.report(Some(&old)));
    let query = |top, now, args: &[&str]| -> Result<Value> {
        let mut out = Vec::new();
        archive.snapshot(&Query::parse(top, args)?, now, &mut out)?;
        Ok(serde_json::from_slice(&out)?)
    };
    let apps = &[
        "--device",
        "linux:example",
        "--fields",
        "memory_bytes,processes",
    ];
    let system = &["--device", "linux:example", "--fields", "cpu_pct"];
    archive.record(Some(&dev), report.clone());
    let req = b"status\0--fields\0cores,memory_total_bytes\0";
    assert!(archive.reply(&req[..req.len() - 1]).is_err());
    assert!(archive.reply(&b"status\0--since\x005s\0"[..]).is_err());
    let reply = archive.reply(&req[..]).unwrap();
    assert_eq!(reply[0], b'0');
    let local: Value = serde_json::from_slice(&reply[1..]).unwrap();
    assert!(local["system"]["memory_total_bytes"].as_u64().unwrap() > 8192);
    assert!(query(false, 11, &["--fresh", "--fields", "cores"]).is_err());
    assert_eq!(
        query(true, 12, apps).unwrap()["rows"],
        json!([{"memory_bytes":800,"processes":2}])
    );
    let processes = &["--device", "linux:example", "--fields", "pid,cpu_pct"];
    let pids = query(true, 11, processes).unwrap();
    assert_eq!(pids["rows"][0]["pid"], 1);
    assert_eq!(pids["rows"][0]["cpu_pct"], 50.);
    for t in [10, 13] {
        assert!(query(true, t, apps).is_err());
    }
    for args in [
        &["--json"][..],
        &["--device", "windows:example"],
        &["--device", "linux:other"],
        &["--device", "linux:example", "--fresh"],
        &["--device", "linux:example", "--sort", "gpu"],
        &["--device", "linux:example", "--count", "2"],
        &["--device", "linux:example", "--peak", "1"],
        &["--device", "linux:example", "--delta", "1"],
    ] {
        assert!(query(true, 11, args).is_err());
    }
    assert_eq!(query(false, 11, system).unwrap()["system"]["cpu_pct"], 50.);
    archive.clear(None);
    assert!(query(false, 11, system).is_err());
    assert!(query(true, 11, apps).is_err());
    assert!(query(true, 11, processes).is_err());
    archive.record(Some(&dev), sample(12).report(Some(&new)).into());
    assert_eq!(query(true, 12, processes).unwrap()["timestamp"], 12);
    archive.record(None, report);
    assert!(query(true, 11, &["--fields", "name,rx_bps"]).is_err());
    assert!(
        query(
            true,
            11,
            &["--fields", "path,memory_bytes", "--name", "./absent"]
        )
        .is_err()
    );
    assert!(query(true, 11, &["--fields", "name,memory_bytes"]).is_ok());
    let memory = &["--fields", "memory_bytes"];
    assert_eq!(
        query(false, 12, memory).unwrap()["system"]["memory_bytes"],
        4096
    );
    assert_ne!(
        query(false, 13, memory).unwrap()["system"]["memory_bytes"],
        4096
    );
    // Sampling this Mac must not retain the previous device's history forever.
    for (time, kept) in [(12 + SECONDS, true), (13 + SECONDS, false)] {
        archive.record(None, sample(time).report(None).into());
        let store = archive.0.lock().unwrap();
        assert_eq!(store.logs.contains_key(&host(Some(&dev))), kept);
    }
}
