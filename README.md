# Raster

Raster is a native macOS resource monitor built with Rust and [GPUI](https://www.gpui.rs/). It groups processes by app and shows CPU, memory, disk and network usage. You can also monitor Linux and Windows devices over SSH and open a terminal below the charts.

## Install

The [published build](https://github.com/izadoesdev/homebrew-tap/releases/latest) runs on Apple silicon with macOS Monterey or later.

```sh
brew install --cask izadoesdev/tap/raster
open -a Raster
```

The app is ad hoc signed and has no Apple notarization ticket. If macOS blocks the first launch, see [Apple’s guidance](https://support.apple.com/en-us/102445).

Use **Raster → Check for Updates…** to check manually. Homebrew installations can also check daily and install updates on quit. This is off by default.

## CLI and coding agents

The CLI is available from source. The Homebrew 0.2.2 release predates it. With the [build prerequisites](#build-from-source) installed, run `make cli` in this checkout. It links the same executable into `~/.local/bin`. Keep the checkout and add that directory to your PATH.

```sh
raster status
raster top --fields pid,memory_bytes --limit 3
raster top --fields path,processes,memory_bytes --limit 5
raster top --device linux:devbox --sort cpu --delta 5
raster run --json -- cargo test
```

Give coding agents the [CLI guide](CLI.md) or have them run `raster --help`. Both use the same text. Commands sample on demand and exit unless you pass `--watch`. No service runs in the background.

Use `--fields` for small JSON responses. The two memory examples above need only one reading and skip collecting per-process network traffic. CPU and I/O rates still use two readings. Use `--json` alone for the full report.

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

Raster stores no CLI history by default. Redirected traces can include private names and project paths. The project view reads local working directories on request and checks for a `.git` file or directory. It omits processes outside a checkout or with inaccessible directories.

## Inspect a spike

Click a graph to see which apps increased their usage most over the preceding 10 seconds, or less when fewer samples are available. Drag through history or use the arrow keys. Click **Live** to return. Click a card heading to sort the process list.

Raster keeps the last 60 readings for each device in memory. When you switch devices, the chart shows a gap for the time away. Hiding or minimizing the window pauses per-app recording and refreshes the selected device’s CPU and memory in the menu bar every three seconds.

## Connect a device

1. Set up SSH key access and verify the host key in Terminal. Linux needs Python 3. Windows needs OpenSSH Server and PowerShell.
2. Press **⌘⇧D**, choose the system and enter an SSH alias or `user@host:port`.
3. Choose **Monitor only**, **Open SSH shell** or, on Linux with tmux installed, **Resume tmux session**.

Press **⌘D** to switch devices and **⌘J** to switch between the terminal and process list. The tmux option creates or rejoins a session named `raster`. Jobs continue after disconnecting while the host stays awake. A VM on your Mac pauses when the Mac sleeps.

Raster uses the system SSH client and streams a [Python](src/linux.py) or [PowerShell](src/windows.ps1) collector over standard input. No service installation is required. Remote network usage is device-wide. Windows disk usage is also device-wide.

## Build from source

Use an Apple silicon Mac with Rust and Cargo, Xcode with Swift 6.2 or newer, and the macOS SDK. The first build fetches dependencies from the checked-in Cargo and Swift package lockfiles.

```sh
git clone https://github.com/izadoesdev/raster.git
cd raster
make bundle
open target/Raster.app
```

The local build stays in `target/`. You can run it alongside a Homebrew installation. Both copies use the same macOS preferences for saved devices.

Run the checks before submitting a change.

```sh
cargo fmt --check
cargo test --release --locked
cargo clippy --release --locked --all-targets --no-deps -- -D warnings
```

The [Rust UI](src/main.rs) uses [AppKit and Core Animation](src/macos.m) for native controls and charts. [Sampling and app grouping](src/stats.rs) are separate from the [SSH connection](src/remote.rs) and the [SwiftTerm terminal](src/terminal/Terminal.swift).

## License

Raster is available under the [MIT License](LICENSE). Dependencies retain their own licenses. Each [binary release](https://github.com/izadoesdev/homebrew-tap/releases/latest) includes a separate third-party notices file.
