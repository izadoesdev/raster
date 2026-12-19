use serde_json::Value;
use std::{
    fs,
    process::{Command, Output},
};

fn raster(args: &[&str]) -> Command {
    let binary =
        std::env::var_os("RASTER_TEST_CLI").unwrap_or_else(|| env!("CARGO_BIN_EXE_raster").into());
    let mut cmd = Command::new(binary);
    cmd.args(args);
    cmd
}

fn frames(output: Output) -> Vec<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn bounded_streams_have_rates_from_the_first_frame() {
    let results = frames(
        raster(&["status", "--count", "2", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(results.len(), 2);
    for frame in results {
        let system = &frame["system"];
        assert!((0.0..=100.0).contains(&system["cpu_pct"].as_f64().unwrap()));
        let gpu = system.get("gpu_pct").unwrap();
        assert!(gpu.is_null() || gpu.as_u64().is_some_and(|n| n <= 100));
        assert!(system["memory_bytes"].as_u64().unwrap() > 0);
        assert!(system["memory_total_bytes"].as_u64() >= system["memory_bytes"].as_u64());
        assert!(frame.get("rows").is_none());
    }
}

#[test]
fn real_processes_are_counted_under_their_git_root() {
    let root = std::env::temp_dir().join(format!("raster-cli-{}", std::process::id()));
    let subdir = root.join("subdir");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&subdir).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&root)
            .status()
            .unwrap()
            .success()
    );
    let path = root.canonicalize().unwrap();
    let alias = root.join("Alias");
    std::os::unix::fs::symlink(&subdir, &alias).unwrap();
    let mut query = raster(&[
        "top",
        "--fields",
        "path,memory_bytes,processes",
        "--name",
        alias.to_str().unwrap(),
        "--above",
        "1KiB",
    ]);
    query.current_dir(&subdir);
    let empty = frames(query.output().unwrap());
    let mut worker = Command::new("/bin/sleep")
        .arg("15")
        .current_dir(&subdir)
        .spawn()
        .unwrap();
    let mut sibling = Command::new("/bin/sleep")
        .arg("15")
        .current_dir(&root)
        .spawn()
        .unwrap();
    let result = query.output();
    let current = raster(&["top", "--fields", "path,processes", "--name", "."])
        .current_dir(&subdir)
        .output();
    let _ = worker.kill();
    worker.wait().unwrap();
    let _ = sibling.kill();
    sibling.wait().unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(empty[0]["rows"].as_array().unwrap().len(), 0);
    let rows = frames(result.unwrap());
    let project = &rows[0]["rows"][0];
    assert_eq!(project["path"], path.to_str().unwrap());
    assert_eq!(project["processes"], 2);
    assert_eq!(
        frames(current.unwrap())[0]["rows"][0]["path"],
        project["path"]
    );
    assert!(project["memory_bytes"].as_u64().unwrap() > 1024);
}

#[test]
fn profiles_preserve_arguments_streams_and_exit_status() {
    let output = raster(&[
        "run",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        "echo \"$1\"; echo diagnostic >&2; exit 7",
        "sh",
        "$USER *",
    ])
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stderr, b"$USER *\ndiagnostic\n");
    let stats: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stats["exit_code"], 7);
    assert!(stats["wall_seconds"].as_f64().unwrap() > 0.);
    assert!(stats["peak_rss_bytes"].as_u64().unwrap() > 1024);
    let text = raster(&["run", "--", "/bin/echo", "unmodified"])
        .output()
        .unwrap();
    assert_eq!(text.stdout, b"unmodified\n");
    assert!(text.status.success());
}

#[test]
fn memory_budgets_check_the_finished_command_and_keep_its_exit_code() {
    for (limit, child, expected, over) in
        [("1", 0, 1, true), ("1", 7, 7, true), ("2GB", 0, 0, false)]
    {
        let result = raster(&[
            "run",
            "--max-memory",
            limit,
            "--json",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo finished; exit {child}"),
        ])
        .output()
        .unwrap();
        assert_eq!(result.status.code(), Some(expected));
        assert_eq!(result.stderr, b"finished\n");
        let json: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(json["exit_code"], child);
        assert_eq!(json["over_budget"], over);
        assert_eq!(
            json["peak_rss_bytes"].as_u64() > json["max_memory_bytes"].as_u64(),
            over
        );
    }
}

#[test]
fn diff_reads_one_snapshot_from_stdin_and_rejects_unrelated_inputs() {
    use std::{io::Write, process::Stdio};
    let dir = std::env::temp_dir().join(format!("raster-diff-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let output = raster(&["status", "--fields", "memory_total_bytes"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let path = dir.join("before.json");
    fs::write(&path, &output.stdout).unwrap();
    let diff = |input: &[u8]| {
        let mut cmd = raster(&["diff", "--json", path.to_str().unwrap(), "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        cmd.stdin.take().unwrap().write_all(input).unwrap();
        cmd.wait_with_output().unwrap()
    };
    let frame = frames(diff(&output.stdout));
    assert_eq!(frame[0]["system"]["memory_total_bytes"], 0);
    let mut other: Value = serde_json::from_slice(&output.stdout).unwrap();
    other["device"] = "other".into();
    for invalid in [
        other.to_string().as_bytes(),
        &output.stdout.repeat(2),
        b"{}",
    ] {
        let result = diff(invalid);
        assert!(!result.status.success() && result.stdout.is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_requests_never_emit_partial_json_or_invoke_a_shell() {
    for args in [
        &["top", "--delta", "0"][..],
        &["top", "--peak", "0"],
        &["top", "--since", "0s"],
        &["top", "--since", "301s"],
        &["top", "--since", "2m", "--peak", "3"],
        &["top", "--since", "3s", "--fields", "pid"],
        &["top", "--since", "3s", "--watch"],
        &["top", "--since", "3s", "--fresh"],
        &["top", "--all"],
        &["status", "--all", "--device", "linux:fake"],
        &["status", "--all", "--watch"],
        &["diff", "-", "-"],
        &["run", "--max-memory", "0", "--", "/bin/echo"],
        &["run", "--max-memory", "NaN", "--", "/bin/echo"],
        &["top", "--peak", "2", "--delta", "1"],
        &["status", "--peak", "2"],
        &["top", "--fields", "peak_at"],
        &["top", "--sort", "cpu", "--above", "NaN"],
        &["top", "--sort", "gpu", "--above", "10MiB"],
        &["top", "--above", "1GiB"],
        &["status", "--count", "0"],
        &["status", "--fields", "pid"],
        &["top", "--fields", "name,unknown"],
        &["top", "--fields", "pid,path"],
        &["top", "--fields", "pid", "--by", "app"],
        &["top", "--fields", "delta"],
        &["status", "--watch", "--count", "1"],
        &["status", "--device", "-oProxyCommand=anything"],
        &["run", "echo", "hello"],
    ] {
        let output = raster(args).output().unwrap();
        assert!(!output.status.success() && output.stdout.is_empty() && !output.stderr.is_empty());
    }
}

#[test]
fn silent_queries_end_when_the_pipe_closes() {
    use std::{process::Stdio, thread, time::Duration};
    'queries: for mode in [&["--watch"][..], &["--peak", "600"]] {
        let mut watcher = raster(&[
            "top",
            "--name",
            "no-such-app-for-raster",
            "--above",
            "100",
            "--json",
        ])
        .args(mode)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
        drop(watcher.stdout.take());
        for _ in 0..80 {
            if let Some(status) = watcher.try_wait().unwrap() {
                assert!(status.success());
                continue 'queries;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = watcher.kill();
        watcher.wait().unwrap();
        panic!("{mode:?} did not exit when the reader closed");
    }
}

#[test]
fn peak_windows_use_complete_readings_and_reset_after_each_result() {
    let frames = frames(
        raster(&[
            "top",
            "--fields",
            "pid,cpu_pct,peak_at",
            "--peak",
            "2",
            "--count",
            "2",
            "--limit",
            "3",
        ])
        .output()
        .unwrap(),
    );
    assert_eq!(frames.len(), 2);
    let mut end = 0;
    for frame in frames {
        assert_eq!(frame["peak_samples"], 2);
        let rows = frame["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert!(
            rows.windows(2)
                .all(|pair| pair[0]["cpu_pct"].as_f64() >= pair[1]["cpu_pct"].as_f64())
        );
        let timestamp = frame["timestamp"].as_i64().unwrap();
        for row in rows {
            assert!(row["pid"].is_number() && row["cpu_pct"].is_number());
            assert!((end..=timestamp).contains(&row["peak_at"].as_i64().unwrap()));
            assert!(row.get("name").is_none());
        }
        end = timestamp;
    }
}

#[test]
fn selected_fields_keep_ranking_and_never_include_the_observer() {
    let observer = raster(&[
        "top",
        "--fresh",
        "--fields",
        "pid,memory_bytes",
        "--limit",
        "all",
    ])
    .stdout(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    let pid = observer.id();
    let data = frames(observer.wait_with_output().unwrap());
    let frame = &data[0];
    assert_eq!(frame["by"], "process");
    assert_eq!(frame["sort"], "memory");
    assert!(frame.get("system").is_none());
    let rows = frame["rows"].as_array().unwrap();
    // Include both launchd (protected RSS) and the test runner (native footprint).
    for expected in [1, std::process::id()] {
        assert!(
            rows.iter()
                .any(|r| r["pid"] == expected && r["memory_bytes"].as_u64().unwrap() > 0)
        );
    }
    assert!(
        rows.windows(2)
            .all(|r| r[0]["memory_bytes"].as_u64() >= r[1]["memory_bytes"].as_u64())
    );
    assert!(rows.iter().all(|r| r["pid"].is_number()
        && r["pid"] != pid
        && r["memory_bytes"].is_number()
        && r.as_object().unwrap().len() == 2));
}

#[test]
fn gpu_snapshots_rank_measured_processes_before_missing_readings() {
    let data = frames(
        raster(&[
            "top",
            "--fresh",
            "--fields",
            "pid,gpu_pct",
            "--limit",
            "all",
        ])
        .output()
        .unwrap(),
    );
    let frame = &data[0];
    assert_eq!(frame["sort"], "gpu");
    assert_eq!(frame["by"], "process");
    let rows = frame["rows"].as_array().unwrap();
    assert!(!rows.is_empty());
    let mut previous = f64::INFINITY;
    for row in rows {
        let gpu = row.get("gpu_pct").unwrap();
        if gpu.is_null() {
            previous = -1.;
        } else {
            let value = gpu.as_f64().unwrap();
            assert!(value >= 0. && value <= previous);
            previous = value;
        }
    }
}

#[test]
fn rate_queries_still_measure_cpu_and_explicit_sort_wins() {
    let status = frames(
        raster(&["--fields", "cpu_pct,memory_bytes"])
            .output()
            .unwrap(),
    );
    let system = &status[0]["system"];
    assert!(system["cpu_pct"].is_number() && system["memory_bytes"].is_number());
    assert_eq!(system.as_object().unwrap().len(), 2);
    let top = frames(
        raster(&[
            "top",
            "--sort",
            "cpu",
            "--fields",
            "pid,memory_bytes",
            "--limit",
            "1",
        ])
        .output()
        .unwrap(),
    );
    assert_eq!(top[0]["sort"], "cpu");
    assert_eq!(top[0]["rows"].as_array().unwrap().len(), 1);
}
