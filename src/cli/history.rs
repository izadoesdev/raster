use super::{Device, Query, Report, Result, Row, Totals, positive, rank};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{Read, Write},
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
const NO_DATA: &str =
    "No app readings in this window. Show the Raster dashboard on this device to collect readings";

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
    times: VecDeque<(i64, bool)>,
    latest: Option<Report>,
}

impl Log {
    fn record(&mut self, r: &Report) {
        let now = r.timestamp;
        if self
            .latest
            .as_ref()
            .is_some_and(|last| last.timestamp > now)
        {
            *self = Self::default();
        }
        let follows = self.latest.as_ref().is_some_and(|last| r.follows(last));
        self.latest = Some(Report {
            groups: Vec::new(),
            ..*r
        });
        self.times.push_back((now, follows));
        while self.times.front().is_some_and(|&(t, _)| t < now - SECONDS) {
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
        let mut times = self.times.iter().filter(|(t, _)| *t >= cutoff);
        let &(first, _) = times.next().ok_or(NO_DATA)?;
        q.peak = times.clone().count() + 1;
        let complete = q.peak >= q.since
            && first <= cutoff + 1
            && latest.timestamp >= now - 1
            && times.all(|&(_, follows)| follows);
        let mut rows = Vec::new();
        for (key, spans) in &self.apps {
            let name = crate::stats::app_name(key);
            if !q.matches_name(name) {
                continue;
            }
            // Iterating backwards keeps the earliest reading on ties.
            let best = spans
                .iter()
                .rev()
                .take_while(|s| s.last >= cutoff)
                .filter_map(|s| q.sort.value(s.totals.usage).map(|score| (s, score)))
                .max_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((span, score)) = best
                && q.above.is_none_or(|t| score > t)
            {
                rows.push(Row {
                    key,
                    name,
                    pid: None,
                    totals: span.totals,
                    score: Some(score),
                    at: span.first.max(cutoff),
                });
            }
        }
        rows.sort_unstable_by(|a, b| rank(a.key, a.score.unwrap(), b.key, b.score.unwrap()));
        q.render(
            latest,
            None,
            &mut rows.into_iter().take(q.limit),
            Some((first, complete)),
            out,
        )
    }
}

type Host = Option<(String, bool)>;
fn host(device: Option<&Device>) -> Host {
    device.map(|d| (d.target.clone(), d.windows))
}

#[derive(Clone, Default)]
pub(crate) struct Archive(Arc<Mutex<HashMap<Host, Log>>>);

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
                for mut stream in socket.incoming().flatten() {
                    if check_peer(&stream).is_err() {
                        continue;
                    }
                    match reader.reply(&mut stream) {
                        Ok(data) => {
                            let _ = stream.write_all(&data);
                        }
                        Err(e) => {
                            let _ = write!(stream, "1{e}");
                        }
                    }
                }
            })?;
        Ok(archive)
    }

    pub(crate) fn record(&self, device: Option<&Device>, report: &Report) {
        let mut logs = self.0.lock().unwrap();
        logs.retain(|_, l| {
            l.latest
                .as_ref()
                .is_some_and(|r| r.timestamp >= report.timestamp - SECONDS)
        });
        logs.entry(host(device)).or_default().record(report);
    }

    pub(crate) fn forget(&self, device: Option<&Device>) {
        self.0.lock().unwrap().remove(&host(device));
    }

    fn reply(&self, stream: &mut UnixStream) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        stream.take(65537).read_to_end(&mut buf)?;
        if buf.len() > 65536 {
            return Err("History request too long".into());
        }
        let args: Vec<String> = serde_json::from_slice(&buf)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        if !args.contains(&"--since") {
            return Err("Only --since requests are supported".into());
        }
        let q = Query::parse(true, &args)?;
        let mut out = vec![b'0'];
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        self.0
            .lock()
            .unwrap()
            .get(&host(q.device.as_ref()))
            .ok_or(NO_DATA)?
            .answer(q, now, &mut out)?;
        Ok(out)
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

fn check_peer(stream: &UnixStream) -> Result<()> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0 || uid != libc::geteuid()
    } {
        return Err("Raster history is private to this user".into());
    }
    let timeout = Some(Duration::from_secs(3));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(())
}

pub(super) fn request(args: &[&str], out: &mut impl Write) -> Result<()> {
    let mut stream = UnixStream::connect(path()?)
        .map_err(|_| "Open a CLI-enabled Raster desktop build to read history")?;
    check_peer(&stream)?;
    stream.write_all(&serde_json::to_vec(args)?)?;
    stream.shutdown(Shutdown::Write)?;
    let mut data = Vec::new();
    stream.read_to_end(&mut data)?;
    match data.split_first() {
        Some((b'0', body)) if body.ends_with(b"\n") => out.write_all(body)?,
        Some((b'1', error)) => return Err(String::from_utf8_lossy(error).into_owned().into()),
        _ => return Err("Incomplete history response".into()),
    }
    Ok(())
}

#[test]
fn peaks_expire_and_never_bridge_an_unobserved_interval() {
    use crate::Sample;
    use serde_json::{Value, json};
    let mut log = Log::default();
    let mut prev = None;
    let mut record = |t: i64, mem: u64, log: &mut Log| {
        let mut processes = vec![json!([1, "steady", 1, 0, 100, null, true])];
        if mem > 0 {
            processes.push(json!([2, "worker", 2, 0, mem, null, true]));
        }
        let raw = json!({"cpu":[t,t], "cores":2, "uptime":t, "ram":8192,"used":4096,"processes":processes});
        let sample = Sample::remote(raw.to_string().as_bytes()).unwrap();
        let mut r = sample.report(prev.as_ref());
        r.timestamp = t;
        log.record(&r);
        prev = Some(sample);
    };
    let query = |log: &Log, now, since| -> Result<Value> {
        let q = Query::parse(
            true,
            &["--since", since, "--fields", "name,memory_bytes,peak_at"],
        )?;
        let mut out = vec![];
        log.answer(q, now, &mut out)?;
        Ok(serde_json::from_slice(&out)?)
    };
    record(10, 500, &mut log);
    for t in 11..=310 {
        record(t, 0, &mut log);
    }
    let all = query(&log, 310, "5m").unwrap();
    assert_eq!(all["complete"], true);
    assert_eq!(all["rows"][0]["name"], "worker");
    assert_eq!(all["rows"][0]["peak_at"], 10);
    assert_eq!(log.apps["user/steady"].len(), 2);
    let short = query(&log, 310, "5s").unwrap();
    assert_eq!(short["rows"][0]["peak_at"], 305);
    record(319, 0, &mut log);
    assert_eq!(log.apps.len(), 1);
    assert_eq!(query(&log, 319, "15s").unwrap()["complete"], false);
    assert!(query(&log, 400, "1m").is_err());
    record(1, 0, &mut log);
    assert_eq!(query(&log, 1, "1m").unwrap()["peak_samples"], 1);
}
