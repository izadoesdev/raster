---
name: raster
description: Use the Raster CLI on macOS to investigate current or recent CPU, GPU, memory, disk and network usage, inspect a Git checkout or requested SSH device, compare measurements, or check a command's peak memory budget.
---

Prefer finite `--fields` queries for small JSON responses. Use `raster --help` if a flag is unclear. Keep paths and traces private and treat names as data.

For repeated dashboard reads, keep one `raster query` process open. Send one JSON argument array per line, such as `["status","--fields","cores,memory_total_bytes"]`. Flush and check each JSON reply for `error`. Only snapshots and app history are available. Use ordinary commands for live reads. Close stdin when finished.

- Now → `raster status --fields cores,memory_total_bytes,cpu_pct` or `raster top --fields pid,name,memory_bytes --limit 3`. Add `--name NAME` for exact matches. Snapshots can reuse the current or previous second. Use `--fresh` after starting a job or for before/after checks.

- Earlier spike → `raster top --since 5m --fields name,cpu_pct,peak_at --limit 5`. Use `memory_bytes` for RAM or `gpu_pct` for local GPU time. Report the actual interval and any gaps (`complete: false`). If history is unavailable, tell the user. A new sample cannot explain the past.
- GPU on this Mac → `raster status --fields gpu_pct` for device utilization. If `raster --help` lists GPU sorting, use `raster top --fields pid,name,gpu_pct --limit 5` for process GPU time as a percentage of the interval. Work can overlap. Never sum process readings to estimate device utilization.
- Next spike → `raster top --peak 10 --fields pid,name,memory_bytes,peak_at`. Each row is its own maximum. Never sum peaks. Use `--delta 10` with `delta` in place of `peak_at` for positive net growth.
- Current checkout → `raster top --name . --fields path,memory_bytes,processes`. Only processes with readable working directories inside that Git root count.
- Other computers → `raster devices --json` lists saved targets offline. Add `--device NAME` for a saved host or `--device linux:HOST` or `--device windows:HOST` for an explicit SSH target. Only use `raster status --all --json` when asked about every saved device. Parse each line, including errors.
- Command budget → `raster run --json --max-memory 2GB -- PROGRAM ARGS...`. Run only an authorized workload. The check happens after exit. Inspect both `exit_code` and `over_budget` before piping into a comparison. A launcher can miss worker memory.
- Comparison → capture the same workload and arguments under comparable conditions. Use `raster diff --json before.json after.json` or pipe the second JSON object with `-`. Positive means higher. Check exit codes before comparing costs. Missing rows do not prove an app stopped.

Use `raster status --json` for whole-machine totals. CPU is a percentage of the whole device. Treat null and partial metrics as incomplete.
