use serde_json::Value;
use std::{
    fs,
    process::{Command, Output},
};

fn raster(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_raster"));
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
    let mut worker = Command::new("/bin/sleep")
        .arg("15")
        .current_dir(&subdir)
        .spawn()
        .unwrap();
    let result = raster(&[
        "top",
        "--by",
        "project",
        "--sort",
        "memory",
        "--match",
        root.file_name().unwrap().to_str().unwrap(),
        "--above",
        "1KiB",
        "--json",
    ])
    .output();
    let _ = worker.kill();
    worker.wait().unwrap();
    let path = root.canonicalize().unwrap();
    fs::remove_dir_all(root).unwrap();
    let rows = frames(result.unwrap());
    let project = &rows[0]["rows"][0];
    assert_eq!(project["path"], path.to_str().unwrap());
    assert_eq!(project["processes"], 1);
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
fn invalid_requests_never_emit_partial_json_or_invoke_a_shell() {
    for args in [
        &["top", "--delta", "0"][..],
        &["top", "--sort", "cpu", "--above", "NaN"],
        &["top", "--above", "1GiB"],
        &["status", "--count", "0"],
        &["status", "--watch", "--count", "1"],
        &["status", "--device", "-oProxyCommand=anything"],
        &["run", "echo", "hello"],
    ] {
        let output = raster(args).output().unwrap();
        assert!(!output.status.success() && output.stdout.is_empty() && !output.stderr.is_empty());
    }
}

#[test]
fn silent_watch_ends_when_the_pipe_closes() {
    use std::{process::Stdio, thread, time::Duration};
    let mut watcher = raster(&[
        "top",
        "--name",
        "no-such-app-for-raster",
        "--above",
        "100",
        "--watch",
        "--json",
    ])
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    drop(watcher.stdout.take());
    for _ in 0..80 {
        if let Some(status) = watcher.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = watcher.kill();
    watcher.wait().unwrap();
    panic!("silent watch did not exit when the reader closed");
}
