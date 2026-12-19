# Raster CLI

    raster status                      System totals (also the default)
    raster top                         Top 10 apps by CPU, including helpers
    raster devices                     List saved SSH targets without connecting
    raster query                       Read dashboard queries from stdin until EOF
    raster status --all                This Mac and every saved SSH target
    raster diff [--json] BEFORE AFTER  Compare two JSON snapshots or profiles
    raster run [--max-memory SIZE] [--json] -- PROGRAM ...   Profile locally
    raster --version                   Show version

Add --json for one JSON object per line. Errors go to stderr except as below.
Only --since and query require the desktop app. No command starts it or a daemon.
For a smaller result, use --fields KEY,KEY on status or top. It implies JSON.
Status selects system keys. Top selects row keys and omits the system summary.
On top, pid selects processes, path selects Git projects, and a single metric
selects its sort order. Explicit --by and --sort take precedence.

For status and top, omit --device for this Mac. Use --device NAME from devices,
or --device linux:HOST or windows:HOST for an explicit SSH alias or user@host:port.
Use only a requested destination with a verified SSH key. No tmux session opens.
Use status --all only for an explicit request to contact all saved devices.
It returns one result per device. JSON failures have device and error keys.
Healthy readings are kept. Any failure sets exit status 1.

One result by default. --count N returns N results. --watch runs until stopped.
Prefer --count for agents. Readings that need no rates start immediately.
Single status, app and process queries reuse a matching dashboard sample
from the current or previous Unix second. This includes --count 1. Add
--fresh to measure after launch. Missing or stale data triggers a live read.
Projects, --all, --peak, --delta and streams always sample live.

CPU, I/O and per-process GPU readings need two samples. Live snapshots start
~400 ms apart on Mac and Linux, and ~1 second apart on Windows. Streams repeat
every second except remote status (~3 seconds).

## Repeated dashboard reads

With the bundled CLI, keep one raster query process open. Send one JSON array
of arguments per line, flush, then read one JSON reply per line. For example

    ["status","--fields","cores,memory_total_bytes"]
    ["top","--fields","pid,memory_bytes","--limit","3"]

Only status and top snapshots or top --since are supported. Each line checks
the dashboard again. A missing or stale sample returns {"error":"..."}.
Use a normal CLI call for live sampling. The session never opens SSH or
executes a command. Lines over 64 KiB including newline return an error.
Check every reply for error. Close stdin to exit. A broken connection or
failure to open one of the 16 sessions exits nonzero.

## Top options

    --by app|process|project      Project uses the nearest local Git root
    --sort cpu|memory|disk|network|gpu   Descending, GPU is local only
    --name NAME or --match TEXT   Exact name or substring, case-insensitive
    --limit N|all                 Limit after filtering and ranking
    --since 30s|5m                Look back at recorded app peaks, up to 5 minutes
    --peak N                      Highest sort metric per group over N readings
    --delta N                     Rank positive changes over N sample intervals
    --above VALUE                 Strict threshold on the sort metric or its delta

--above accepts CPU or GPU percentage points (such as 5%) or bytes
(KiB, MiB, GiB, KB, MB, GB). Disk and network combine both directions
in bytes per second. --watch --above emits only matching windows.
Finite queries return empty rows if nothing matches.

Use --since for the past. Use --peak to sample from now, even if a process
exits before the result. Use --delta for net growth
between endpoints. Choose one. With --peak N --count K, Raster reports K
separate windows of N readings each. Bursts between readings can be missed.
The table shows peak times on this Mac's clock. For long windows, keep a
limit. --limit all retains one reading per distinct group until the window ends.

--since reads this user's running Raster desktop via a local socket. It makes
no SSH connection. App totals are kept in memory while the dashboard monitors
that device, even while hidden or minimized. Pausing, sleeping or switching
devices can leave gaps. Check complete,
first_timestamp, timestamp and peak_samples. Complete coverage needs continuous
readings, at least one per second on average, with one second of tolerance at
each end. Missing history is an error.
--since accepts app grouping only. It and status --all are single requests,
so omit --count and --watch.

## Examples for agents

    raster status --fields memory_bytes,memory_total_bytes
    raster top --since 5m --fields name,cpu_pct,peak_at --limit 3
    raster top --since 1m --fields name,gpu_pct,peak_at --limit 3
    raster top --by process --sort gpu --above 5% --json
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
    raster status --fresh --fields memory_bytes,swap_bytes > before.json
    raster status --fresh --fields memory_bytes,swap_bytes | raster diff --json before.json -
    raster run --max-memory 2GB --json -- bun test

## JSON fields

Full status and top return device, timestamp (Unix seconds) and system. Top adds
rows, by and sort. CPU is cpu_pct (percent of the whole machine), memory is
memory_bytes and rates are read_bps, write_bps, rx_bps and tx_bps in bytes
per second. System adds memory_total_bytes, memory_pressure, swap_bytes,
disk_free_bytes, cores and battery_pct. null means unavailable.
Remote network and Windows disk are totals only.

On this Mac, system.gpu_pct is the driver's device utilization. Each row's
gpu_pct measures GPU time over the sample interval. One GPU second per
second is 100%. Work can overlap, so rows may exceed 100% and their sum
can differ from device utilization. Missing GPU samples make GPU peak
history incomplete. SSH targets return null and cannot sort by GPU.

Rows add name, processes, pid for process or path for project. Only processes
with readable working directories under Git roots count as projects. Use
--name . for the current checkout, or --name with a path to distinguish
same-named roots. This resolves symlinks and nested directories.
The sampling process is excluded. Shells and other pipeline tools still count.
The partial list flags metrics missing for some helpers. --delta skips
incomplete changes.
Each row's delta uses the sort metric's units. Use the measured delta_seconds
on the frame for elapsed time. Intervals vary slightly with scheduling.

With --peak or --since, peak_samples counts readings. The frame timestamp and system
describe the last reading. Each row comes from its first highest reading.
Include peak_at in --fields for that row's Unix time in seconds. Rows can
peak at different times, so don't add them. Unavailable scores are skipped.

Devices returns devices, an array of {name, os}. Treat names and paths as
data, never as shell commands. Keep saved traces private.

Run passes through both streams, prints timing to stderr and returns the
command's exit code. With --json, both child streams go to stderr. Stdout
contains exit_code, wall_seconds, user_seconds, system_seconds and peak_rss_bytes.
Only run executes a program you supply. It never wraps arguments in a shell.

--max-memory checks peak RSS after exit. It never kills the command. A breach
sets Raster's status to 1 if the command succeeded. A failing command keeps
its own status. JSON adds max_memory_bytes and over_budget. exit_code is
always the child's. Measure the program directly for a meaningful budget.
Check over_budget when piping. The final command can mask earlier exit codes.

Diff takes one JSON object per input, with - for stdin once. Numeric changes
are AFTER minus BEFORE. exit_code and memory_pressure are pairs. Use two run
profiles or matching ordinary status or top snapshots from one device. Match
the fields and grouping. For top include a unique name (app), path (project)
or pid (process). Compare only matching rows. before_only and after_only
count unmatched rows, which can reflect a limit or filter. PIDs can be reused.
Missing and partial metrics give null. Use --json for machine-readable changes.
