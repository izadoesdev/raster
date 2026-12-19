# Raster

Raster is a native macOS resource monitor built with Rust and [GPUI](https://www.gpui.rs/). It groups processes by app and shows CPU, memory, disk, network and GPU usage. You can also monitor Linux and Windows devices over SSH and open a terminal below the charts.

## Install

The [published build](https://github.com/izadoesdev/raster/releases/latest) runs on Apple silicon with macOS Monterey or later.

```sh
brew install --cask izadoesdev/tap/raster
open -a Raster
raster status
```

The app is ad hoc signed and has no Apple notarization ticket. If macOS blocks the first launch, see [Apple’s guidance](https://support.apple.com/en-us/102445).

Use **Raster → Check for Updates…** to check manually. Homebrew installations can also check daily and install updates on quit, configurable in **Raster → Settings…** (**⌘,**). This is off by default. To upgrade from the terminal, quit Raster and run `brew update && brew upgrade --cask izadoesdev/tap/raster`.

## CLI and coding agents

Homebrew installs the `raster` command with the app starting in 0.3.0. Run `raster --version` to check your installation.

```sh
raster status
raster top --fields pid,memory_bytes --limit 3
raster top --fields path,processes,memory_bytes --limit 5
raster top --device linux:devbox --sort cpu --delta 5
raster run --json -- cargo test
```

Give coding agents the [Raster skill](skills/raster/SKILL.md) or the [CLI guide](CLI.md). The guide is also available with `raster --help`. A [small native client](src/cli/client.c) reads the dashboard without loading the UI frameworks. Other commands run in the main executable.

For repeated questions, keep `raster query` open while the desktop app is running. Send one JSON argument array per line and check each reply for `error`. The connection stays open until you close stdin. This example asks twice and exits.

```sh
printf '%s\n' '["status","--fields","cores,memory_total_bytes"]' \
  '["top","--fields","name,memory_bytes","--limit","3"]' | raster query
```

Each request checks the current dashboard or recorded history. A missing reading returns an error without starting SSH. Use an ordinary command when you need live sampling.

Use `--fields` for small JSON responses. The two memory examples above need only one reading and skip collecting per-process network traffic. CPU and I/O rates still use two readings. Use `--json` alone for the full report.

On macOS 26 Raster reads per-process traffic from the kernel's [network statistics interface](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/ntstat.h). This interface is private. Other versions, denied access, incomplete reads and unfamiliar record layouts use `nettop` instead. Both paths exclude loopback traffic.

Single system, app and process queries automatically use the dashboard's latest reading for that device if its timestamp is in the current or previous second. This also works over SSH without another remote command. Hidden and minimized dashboards supply the same readings. If no recent reading matches, Raster samples live. The running app can read local memory and core counts even while monitoring another device. Use `--fresh` right after starting a workload or when comparing two snapshots.

`raster status --all --fields cpu_pct,memory_bytes` contacts this Mac and every saved SSH target in parallel. It prints one JSON object per device and exits with status 1 if any device failed. Check each line for `error`. Use `raster devices` to list saved targets offline.

### Look back at an app spike

Open the CLI-enabled desktop build with `open target/Raster.app`. To find the three apps with the highest observed CPU usage in the past five minutes, run

```sh
raster top --since 5m --fields name,cpu_pct,peak_at --limit 3
```

The desktop keeps up to five minutes of app totals in memory. Only this Mac's current user can query them through the local socket. Add `--device NAME` to read a device you monitored earlier without reconnecting. Quitting clears the readings.

Check `complete` before drawing conclusions. Starting late, sleeping, switching devices, pausing or losing the connection can leave gaps. The response includes the first and last timestamps and the number of readings. A window with no readings returns an error. Use live sampling for individual processes and projects.

### Compare snapshots and check a memory budget

```sh
raster top --name . --fields path,memory_bytes,processes > before.json
# After running your workload, pipe a second snapshot into the comparison.
raster top --name . --fields path,memory_bytes,processes | raster diff --json before.json -
raster run --max-memory 2GB --json -- bun test
```

`diff` also accepts two files from `raster status --json` or two command profiles from `raster run --json`. Changes are the second value minus the first. Compare like workloads. Unmatched rows are counted separately, as a filter or limit may have excluded them.

The memory budget checks the launched program's peak resident memory after it exits. It won't stop a running command or measure the combined memory of its whole process tree. If a successful command exceeds the budget, Raster exits with status 1. Otherwise it preserves the command's status. JSON reports the child's `exit_code` and whether it went `over_budget`.

### Catch a spike, record a trace or watch for growth

To find which processes used the most memory over ten readings, including ones that exited, run

```sh
raster top --fields pid,name,memory_bytes,peak_at --peak 10 --limit 3
```

Each row shows the process at its own highest observed memory use. Peaks between readings can be missed. Use `--delta` to measure net growth instead.

This records a minute of local readings and finds the busiest sample with [jq](https://jqlang.org/). The second example prints only apps that gained more than 128 MiB in a ten-interval window. Stop a watch with Control-C.

```sh
raster status --count 60 --json > history.jsonl
jq -s 'max_by(.system.cpu_pct)' history.jsonl
raster top --sort memory --delta 10 --above 128MiB --watch
```

Only redirected traces write readings to disk. They can include private names and project paths. The project view reads local working directories on request and checks for a `.git` file or directory. It omits processes outside a checkout or with inaccessible directories.

## Control a process

Press **⌘/** for the shortcut guide. Search with **⌘F**, press **Return** to select the first result, then press **Return** again for actions. You can also right-click, Control-click or press **Shift-F10** on a selected row.

- **One group** — Right-click a group such as `node` and choose **Kill All…**. When Raster identifies an app’s main process, it lists controls for that process separately. Expand the group to choose individual helpers.
- **Several rows** — Command-click to add or remove processes and groups. Shift-click or use Shift with the up and down arrows to extend a range. Right-click a selected row or click **Actions** in the footer. Escape clears the selection.
- **Search results** — Search by name, a single PID or a space-separated list of PIDs. Numbers alone match exact PIDs. Click **Select all** or press Return and Command-A. While typing, Command-A selects the search text. If only a helper matches, its siblings stay out of the selection.

| With rows selected | Shortcut |
| --- | --- |
| Copy PIDs, separated by spaces | ⌘C |
| Copy names | ⇧⌘C |
| Copy path or show in Finder for one local app or process | ⌥⌘C or ⌘R |
| Suspend or resume | ⌘S or ⇧⌘S |
| Request a clean exit | ⌘T |
| Kill immediately after confirmation | ⌘Delete |

Use **⌘↑** or **⌘↓** to jump to the first or last row. Hold Shift to extend a selection. **←** and **→** collapse and expand groups without changing which processes are selected. **Tab** and **Shift-Tab** cycle filters. **⌘0** sorts by name and **⌘1–5** sort by CPU, memory, disk, network and GPU (on **This Mac**, **⌘4** and **⌘6** sort by download and upload when separate columns are enabled).

While editing the search, **⌘C** copies selected text and **⌘Delete** clears the query. Shortcuts for process actions leave the remote terminal alone.

**Suspend** pauses execution without freeing memory. A pause icon marks suspended processes and their groups. Choose **Resume** to continue. **Terminate** requests an exit and **Kill** stops execution immediately. Both ask for confirmation because unsaved work can be lost. Check the names and PIDs before confirming a batch.

Controls require a live local reading and a process that macOS lets you control. Raster targets the selected processes once, skips protected processes and checks identity at delivery. Newly launched processes stay out of an existing selection. Historical readings, remote devices and Macs without identity-checked signals remain read-only.

## Inspect a spike

Click a graph to see which apps increased their usage most over the preceding 10 seconds, or less when fewer samples are available. Drag through history or use the arrow keys. Click **Live** to return. Click a card heading to sort the process list.

**Option-click** a chart to jump to its highest reading. **⌥⌘1–5** jump to the CPU, memory, disk, network and GPU peaks. If several readings tie, Raster selects the first so you can see the rise.

On Apple silicon, **⌘5** ranks apps by GPU time. **⌥⌘5** jumps to the busiest GPU reading. Expand an app to see which helper did the work, or check recent peaks from the terminal.

```sh
raster top --since 1m --fields name,gpu_pct,peak_at --limit 5
```

The chart shows device utilization. Rows show how much GPU time the driver recorded during each interval. For example, 250 ms in one second is 25%. Work can overlap, so row totals can differ from the chart. Raster reads the driver's undocumented `AppUsage` counters without administrator access. A dash means no reading is available. Short-lived GPU clients can disappear between samples. GPU monitoring is local only.

Raster keeps recording the selected device once a second when you minimize the dashboard (**⌘M**), hide Raster (**⌘H**) or close the window (**⌘W**). Click the menu bar reading or the Dock icon to bring it back. **⌘/** restores Keyboard Shortcuts.

The Network card and process list show download (**↓**) and upload (**↑**) rates separately. Open **Raster → Settings…** (**⌘,**) to hide the menu bar reading, split Network into separate Download and Upload columns on **This Mac** or scale the upload graph independently from download.

The charts keep 60 detailed readings per device. The CLI keeps five minutes of app totals in memory. Switching devices leaves a gap on the previous device. Press **⌘P** while live to pause recording. Quitting clears the history.

## Hardware tab

On **This Mac**, switch between **Processes** and **Hardware** with **⌘I**. Both tabs follow the same recording. Click or drag a chart, or use **←** and **→** to step through samples. Switch tabs to check the apps at that exact time. Click **Live** or press **⌘P** to catch up.

The heatmap and sensor charts share a time axis, with the newest reading on the right. Each heatmap row represents one logical CPU core in macOS order. Brighter cells mean more time busy. The percentages at the right follow the selected sample.

The charts below show average CPU and GPU sensor temperatures, macOS thermal state and each fan’s actual RPM. The thermal state alone cannot tell you whether the chip is throttling.

The GPU section shows renderer and tiler activity and shared memory. Memory shows how much RAM is in use, wired or compressed. Battery shows charge, power source and cycle count.

Raster omits readings it cannot get. Some sensors use undocumented macOS interfaces and availability varies by Mac. Breaks in a recording stay blank.

## Connect a device

1. Set up SSH key access and verify the host key in Terminal. Linux needs Python 3. Windows needs OpenSSH Server and PowerShell.
2. Press **⌘⇧D**, choose the system and enter an SSH alias or `user@host:port`.
3. Choose **Monitor only**, **Open SSH shell** or, on Linux with tmux installed, **Resume tmux session**.

Press **⌘D** to switch devices and **⌘J** to switch between the terminal and process list. The tmux option creates or rejoins a session named `raster`. Jobs continue after disconnecting while the host stays awake. A VM on your Mac pauses when the Mac sleeps.

Raster uses the system SSH client and streams a [Python](src/linux.py) or [PowerShell](src/windows.ps1) collector over standard input. No service installation is required. Remote network usage is device-wide. Windows disk usage is also device-wide.

A live Linux snapshot can use your existing OpenSSH control socket. Raster never starts a shared SSH connection. Interactive terminals and monitoring streams keep their own connections. Linux snapshots that request only RAM and swap read `/proc/meminfo` directly. Remote collectors skip disk and network scans when the requested fields and sort order allow it.

CPU and I/O snapshots take two readings, 400 ms apart on Linux and one second apart on Windows. Remote streams keep the one-second process and three-second system intervals.

## Build from source

Use an Apple silicon Mac with Rust and Cargo, Xcode with Swift 6.2 or newer, and the macOS SDK. The first build fetches dependencies from the checked-in Cargo and Swift package lockfiles.

```sh
git clone https://github.com/izadoesdev/raster.git
cd raster
make bundle
open target/Raster.app
```

The local build stays in `target/`. You can run it alongside a Homebrew installation. Both copies use the same macOS preferences for saved devices.

To use the CLI from this checkout, run `make cli`. It links the bundled client into `~/.local/bin`. Keep the checkout and add that directory to your PATH. If you also use Homebrew, `which raster` shows which copy your shell runs.

`make install` copies the signed app to `~/Applications` using filesystem compression where available. `make package` creates a `.tar.xz` archive in `target/` and prints its SHA-256 digest.

Run the checks before submitting a change. `make test` runs the integration tests through the signed CLI in the app bundle.

```sh
cargo fmt --check
make test
cargo clippy --release --locked --all-targets --no-deps -- -D warnings
```

The [Rust UI](src/main.rs) uses [AppKit and Core Animation](src/macos.m) for native controls and charts. [Sampling and app grouping](src/stats.rs) are separate from the [SSH connection](src/remote.rs) and the [SwiftTerm terminal](src/terminal/Terminal.swift).

## License

Raster is available under the [MIT License](LICENSE). Dependencies retain their own licenses. Each [binary release](https://github.com/izadoesdev/raster/releases/latest) includes a separate third-party notices file.
