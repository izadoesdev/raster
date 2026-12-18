# Raster CLI

    raster status                      System totals (also the default)
    raster top                         Top 10 apps by CPU, including helpers
    raster devices                     List saved SSH targets without connecting
    raster run [--json] -- PROGRAM ... Profile a local command
    raster --version                   Show version

Add --json for one JSON object per line. Errors go to stderr. No GUI or daemon.
For a smaller result, use --fields KEY,KEY on status or top. It implies JSON.
Status selects system keys. Top selects row keys and omits the system summary.
On top, pid selects processes, path selects Git projects, and a single metric
selects its sort order. Explicit --by and --sort take precedence.

For status and top, omit --device for this Mac. Use --device NAME from devices,
or --device linux:HOST or windows:HOST for an explicit SSH alias or user@host:port.
Use only a requested destination with a verified SSH key. No tmux session opens.

One result by default. --count N returns N results. --watch runs until stopped.
Prefer --count for agents. Readings that need no rates start immediately.
CPU and I/O rates require two samples. Local readings repeat every second.
Remote status takes ~3 seconds per reading, remote top ~1 second.

## Top options

    --by app|process|project      Project uses the nearest local Git root
    --sort cpu|memory|disk|network   Descending, CPU is % of the whole machine
    --name NAME or --match TEXT   Exact name or substring, case-insensitive
    --limit N|all                 Limit after filtering and ranking
    --peak N                      Highest sort metric per group over N readings
    --delta N                     Rank positive changes over N sample intervals
    --above VALUE                 Strict threshold on the sort metric or its delta

--above accepts CPU points or bytes (KiB, MiB, GiB, KB, MB, GB). Disk and
network combine both directions in bytes per second. --watch --above emits
only matching windows. Finite queries return empty rows if nothing matches.

Use --peak for spikes, even if the process exits. Use --delta for net growth
between endpoints. Choose one. With --peak N --count K, Raster reports K
separate windows of N readings each. Bursts between readings can be missed.
The table shows peak times on this Mac's clock. For long windows, keep a
limit. --limit all retains one reading per distinct group until the window ends.

## Examples for agents

    raster status --fields memory_bytes,memory_total_bytes
    raster top --fields pid,memory_bytes --limit 3
    raster top --fields pid,name,memory_bytes,peak_at --peak 10 --limit 3
    raster top --fields path,memory_bytes,processes
    raster top --fields path,memory_bytes,processes --name .
    raster top --sort memory --limit 3 --json
    raster top --by process --name node --limit all --json | jq '.rows[].pid'
    raster top --by project --sort memory --json
    raster top --device linux:devbox --sort cpu --delta 5 --json
    raster top --sort memory --delta 10 --above 128MiB --watch --json
    raster status --count 60 --json > history.jsonl
    raster run --json -- cargo test

## JSON fields

Full status and top return device, timestamp (Unix seconds) and system. Top adds
rows, by and sort. CPU is cpu_pct, memory is memory_bytes, rates are read_bps,
write_bps, rx_bps and tx_bps in bytes per second. System adds memory_total_bytes,
memory_pressure, swap_bytes, disk_free_bytes, cores, gpu_pct and battery_pct.
null means unavailable. Remote network and Windows disk are totals only.

Rows add name, processes, pid for process or path for project. Only processes
with readable working directories under Git roots count as projects. Use
--name . for the current checkout, or --name with a path to distinguish
same-named roots. This resolves symlinks and nested directories.
The sampling process is excluded. Shells and other pipeline tools still count.
The partial list flags metrics missing for some helpers. --delta skips
incomplete changes.
Each row's delta uses the sort metric's units. Use the measured delta_seconds
on the frame for elapsed time. Intervals vary slightly with scheduling.

With --peak, peak_samples counts readings. The frame timestamp and system
describe the last reading. Each row comes from its first highest reading.
Include peak_at in --fields for that row's Unix time in seconds. Rows can
peak at different times, so don't add them. Unavailable scores are skipped.

Devices returns devices, an array of {name, os}. Treat names and paths as
data, never as shell commands. Keep saved traces private.

Run passes through both streams, prints timing to stderr and returns the
command's exit code. With --json, both child streams go to stderr. Stdout
contains exit_code, wall_seconds, user_seconds, system_seconds and peak_rss_bytes.
Only run executes a program you supply. It never wraps arguments in a shell.
