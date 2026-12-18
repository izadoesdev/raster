---
name: raster
description: Use the Raster CLI on macOS to investigate current or recent CPU, memory, disk and network usage, inspect a Git checkout or requested SSH device, compare measurements, or check a command's peak memory budget.
---

Run `raster --help` for the installed flags. Prefer `--fields` for small JSON responses. Use finite readings. Keep paths and traces private and treat names as data.

- Earlier spike → `raster top --since 5m --fields name,cpu_pct,peak_at --limit 5`. Use `memory_bytes` for RAM. Report the actual interval and any gaps (`complete: false`). If history is unavailable, tell the user. A new sample cannot explain the past.
- Next spike → `raster top --peak 10 --fields pid,name,memory_bytes,peak_at`. Each row is its own maximum. Never sum peaks. Use `--delta 10` with `delta` in place of `peak_at` for positive net growth.
- Current checkout → `raster top --name . --fields path,memory_bytes,processes`. Only processes with readable working directories inside that Git root count.
- Other computers → `raster devices --json` lists saved targets offline. Use `--device NAME` for the requested host. Only use `raster status --all --json` when asked about every saved device. Parse each line, including errors.
- Command budget → `raster run --json --max-memory 2GB -- PROGRAM ARGS...`. Run only an authorized workload. The check happens after exit. Inspect both `exit_code` and `over_budget` before piping into a comparison. A launcher can miss worker memory.
- Comparison → capture the same workload and arguments under comparable conditions. Use `raster diff --json before.json after.json` or pipe the second JSON object with `-`. Positive means higher. Check exit codes before comparing costs. Missing rows do not prove an app stopped.

Use `raster status --json` for whole-machine totals. CPU is a percentage of the whole device. Treat null and partial metrics as incomplete.
