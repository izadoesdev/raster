import json
import os
import sys
import time

TICKS = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")
LOGIN_UID = os.getuid()
ONCE = "--once" in sys.argv
PROCESS_IO = not ONCE and "--no-process-io" not in sys.argv
DISK = not ONCE and "--no-disk" not in sys.argv
NETWORK = not ONCE and "--no-network" not in sys.argv


def read(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read()


def processes():
    observer = str(os.getpid())
    for pid in os.listdir("/proc"):
        if pid == observer or not pid.isdigit():
            continue
        path = "/proc/" + pid
        try:
            with open(path + "/stat", "rb", buffering=0) as f:
                uid = os.fstat(f.fileno()).st_uid
                # comm may contain spaces, newlines and closing parentheses.
                name, _, rest = f.read().partition(b"(")[2].rpartition(b")")
            fields = rest.split(None, 22)  # fields 3 (state) through 24 (RSS)
            cpu = (int(fields[11]) + int(fields[12])) / TICKS
            start = int(fields[19])
            rss = max(0, int(fields[21])) * PAGE
        except (OSError, ValueError, IndexError):
            continue  # Process exited or is hidden by procfs.
        disk = None
        if PROCESS_IO:
            try:
                io = dict(line.split() for line in read(path + "/io").splitlines())
                disk = [int(io["read_bytes:"]), int(io["write_bytes:"])]
            except (OSError, KeyError, ValueError):
                pass
        # Kernel workers use slashes within their names, e.g. kworker/0:1.
        name = " ".join(name.decode("utf-8", "replace").replace("/", "∕").split()) or pid
        # Lima can mirror a Mac login below the usual Linux UID range.
        user = 1000 <= uid <= 60000 or (uid == LOGIN_UID and uid != 0)
        yield [int(pid), name, start, cpu, rss, disk, user]


def disk_totals():
    # Whole hardware-backed disks only, excluding partitions and stacked volumes.
    data = []
    try:
        for dev in os.listdir("/sys/block"):
            base = "/sys/block/" + dev
            if os.path.exists(base + "/device"):
                fields = read(base + "/stat").split()
                data.append((int(fields[2]), int(fields[6])))
    except (OSError, IndexError, ValueError):
        return None
    return [sum(column) * 512 for column in zip(*data)] if data else None


def network_totals():
    # Prefer the underlying interfaces to avoid counting bridges and tunnels twice.
    data, hardware = [], []
    try:
        for row in read("/proc/net/dev").splitlines()[2:]:
            name, _, counters = row.rpartition(":")
            name = name.strip()
            if name != "lo":
                fields = counters.split()
                pair = (int(fields[0]), int(fields[8]))
                data.append(pair)
                if os.path.exists("/sys/class/net/" + name + "/device"):
                    hardware.append(pair)
    except (OSError, IndexError, ValueError):
        return None
    return [sum(column) for column in zip(*(hardware or data))] if data else None


def sample(summary=False):
    uptime = float(read("/proc/uptime").split()[0])
    # Guest ticks are already included in user/nice. Count I/O wait as idle.
    with open("/proc/stat") as f:
        ticks = list(map(int, f.readline().split()[1:9]))
    idle = ticks[3] + ticks[4]
    mem = {key: int(value) * 1024 for key, value, *_ in map(str.split, read("/proc/meminfo").splitlines())}
    swap = mem["SwapTotal:"] - mem["SwapFree:"] if "SwapTotal:" in mem and "SwapFree:" in mem else None
    try:
        fs = os.statvfs("/")
        free = fs.f_bavail * fs.f_frsize
    except OSError:
        free = None
    return dict(
        uptime=uptime, cores=os.cpu_count(), ram=mem["MemTotal:"],
        used=mem["MemTotal:"] - mem["MemAvailable:"], swap=swap, free=free,
        cpu=[sum(ticks) - idle, idle], disk=disk_totals() if DISK else None,
        network=network_totals() if NETWORK else None, processes=[] if summary else list(processes()),
    )


if __name__ == "__main__":
    summary = "--summary" in sys.argv
    remaining = 1 if ONCE else 2 if "--rates" in sys.argv else None
    interval = 0.4 if remaining else 3 if summary else 1
    try:
        while True:
            started = time.monotonic()
            print(json.dumps(sample(summary), separators=(",", ":")), flush=True)
            if remaining is not None:
                remaining -= 1
                if not remaining:
                    break
            time.sleep(max(0, interval - (time.monotonic() - started)))
    except BrokenPipeError:
        pass
