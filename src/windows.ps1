& {
    $ErrorActionPreference = 'Stop'
    $out = [IO.StreamWriter]::new([Console]::OpenStandardOutput(), [Text.UTF8Encoding]::new($false))
    $out.AutoFlush = $true
    $drive = [IO.DriveInfo]::new("$env:SystemDrive\")
    $interval = if ($summary -and $samples -eq 0) { 3000 } else { 1000 }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    for ($sample = 1; ; $sample++) {
        $start = $clock.ElapsedMilliseconds
        $os = Get-CimInstance Win32_OperatingSystem -Property LastBootUpTime, TotalVisibleMemorySize,
            FreePhysicalMemory, SizeStoredInPagingFiles, FreeSpaceInPagingFiles
        $cpu = Get-CimInstance Win32_PerfRawData_PerfOS_Processor -Filter "Name='_Total'" -Property PercentProcessorTime,
            Timestamp_Sys100NS
        # This raw counter measures idle time despite its name (PERF_100NSEC_TIMER_INV).
        $idle = $cpu.PercentProcessorTime
        $disk = if ($readDisk) {
            $io = Get-CimInstance Win32_PerfRawData_PerfDisk_PhysicalDisk -Filter "Name='_Total'" -Property DiskReadBytesPerSec,
                DiskWriteBytesPerSec -ErrorAction SilentlyContinue
            if ($null -ne $io.DiskReadBytesPerSec -and $null -ne $io.DiskWriteBytesPerSec) {
                $io.DiskReadBytesPerSec, $io.DiskWriteBytesPerSec
            }
        }
        $network = if ($readNetwork) {
            try {
                $rx = $tx = 0L
                foreach ($nic in [Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
                    if ($nic.OperationalStatus -ne 'Up' -or $nic.NetworkInterfaceType -in 'Loopback', 'Tunnel') { continue }
                    $stats = $nic.GetIPStatistics()
                    $rx += $stats.BytesReceived
                    $tx += $stats.BytesSent
                }
                $rx, $tx
            } catch { $null }
        }
        $processes = if (!$summary) {
            Get-CimInstance Win32_Process -Property ProcessId, Name, CreationDate, UserModeTime,
                KernelModeTime, WorkingSetSize, SessionId
        }
        $frame = @{
            uptime = ([DateTime]::UtcNow - $os.LastBootUpTime.ToUniversalTime()).TotalSeconds
            cores = [Environment]::ProcessorCount
            ram = $os.TotalVisibleMemorySize * 1KB
            used = ($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) * 1KB
            swap = if ($null -ne $os.FreeSpaceInPagingFiles) { ($os.SizeStoredInPagingFiles - $os.FreeSpaceInPagingFiles) * 1KB }
            free = if ($drive.IsReady) { $drive.AvailableFreeSpace }
            cpu = @(($cpu.Timestamp_Sys100NS - $idle), $idle)
            disk = $disk
            network = $network
            processes = @(foreach ($p in $processes) {
                if (!$p.ProcessId -or $p.ProcessId -eq $PID -or !$p.Name -or !$p.CreationDate -or $null -eq $p.KernelModeTime -or
                    $null -eq $p.UserModeTime -or $null -eq $p.WorkingSetSize) { continue }
                $seconds = ($p.KernelModeTime + $p.UserModeTime) / 1e7
                # Windows process I/O includes pipes and sockets, so it can't stand in for disk traffic.
                ,@($p.ProcessId, $p.Name, $p.CreationDate.Ticks, $seconds, $p.WorkingSetSize, $null, ($p.SessionId -gt 0))
            })
        }
        $out.WriteLine((ConvertTo-Json -InputObject $frame -Compress -Depth 4))
        if ($sample -eq $samples) { break }
        $delay = $interval - ($clock.ElapsedMilliseconds - $start)
        if ($delay -gt 0) { Start-Sleep -Milliseconds $delay }
    }
}
