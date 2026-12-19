use crate::stats::Sample;
use smol::{
    Timer, future,
    io::BufReader,
    prelude::*,
    process::{Child, ChildStdout, Command, Stdio},
};
use std::{
    ffi::{CStr, CString, c_char},
    os::unix::ffi::OsStrExt,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub target: String,
    pub windows: bool,
    pub on_switch: OnSwitch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnSwitch {
    Monitor,
    Shell,
    Tmux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Stream,
    Once,
    Rates,
    Meminfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sampling {
    pub mode: Mode,
    pub summary: bool,
    pub disk: bool,
    pub network: bool,
    pub process_io: bool,
}

impl Sampling {
    pub fn dashboard(summary: bool) -> Self {
        Self {
            mode: Mode::Stream,
            summary,
            disk: !summary,
            network: !summary,
            process_io: !summary,
        }
    }
}

// Parse a destination, never a command line. Let OpenSSH resolve aliases and keys.
fn destination(input: &str) -> Option<(&str, Option<u16>)> {
    let (address, port) = match input.rsplit_once(':') {
        Some((address, port)) if !input.ends_with(']') => {
            let port = port.parse::<u16>().ok().filter(|p| *p != 0)?;
            (address, Some(port))
        }
        _ => (input, None),
    };
    let safe = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    };
    let host = if let Some((user, host)) = address.split_once('@') {
        if !safe(user) {
            return None;
        }
        host
    } else {
        address
    };
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        ip.parse::<std::net::Ipv6Addr>().ok()?;
    } else if !safe(host) {
        return None;
    }
    Some((address, port))
}

unsafe extern "C" {
    fn raster_saved_devices(
        context: *mut std::ffi::c_void,
        add: extern "C" fn(*mut std::ffi::c_void, *const c_char, i32),
    );
    fn raster_device_menu(
        target: *mut c_char,
        capacity: usize,
        add: bool,
        terminal: *mut i32,
        forget: *mut bool,
    ) -> i32;
    fn raster_terminal_prepare(argv: *const *const c_char, count: usize);
    fn raster_terminal_hide(disconnect: bool);
}

pub fn hide_terminal(disconnect: bool) {
    unsafe { raster_terminal_hide(disconnect) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn raster_valid_target(target: *const c_char) -> bool {
    unsafe { CStr::from_ptr(target) }
        .to_str()
        .ok()
        .and_then(destination)
        .is_some()
}

pub fn choose(current: Option<&Device>, add: bool) -> Option<(Option<Device>, bool)> {
    let mut target = [0u8; 512];
    if let Some(d) = current {
        target[..d.target.len()].copy_from_slice(d.target.as_bytes());
    }
    let mut terminal = 0;
    let mut forget = false;
    let choice = unsafe {
        raster_device_menu(
            target.as_mut_ptr().cast(),
            target.len(),
            add,
            &mut terminal,
            &mut forget,
        )
    };
    if choice == 0 {
        return Some((None, forget));
    }
    if !matches!(choice, 1 | 2) {
        return None;
    }
    let device = Device {
        target: CStr::from_bytes_until_nul(&target)
            .ok()?
            .to_str()
            .ok()?
            .to_owned(),
        windows: choice == 2,
        on_switch: match terminal {
            1 => OnSwitch::Shell,
            2 if choice == 1 => OnSwitch::Tmux,
            _ => OnSwitch::Monitor,
        },
    };
    destination(&device.target)?;
    Some((Some(device), forget))
}

pub struct Session {
    sampling: Sampling,
    child: Child,
    output: BufReader<ChildStdout>,
    frame: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Retry(&'static str),
    Stop(&'static str),
}

use Failure::{Retry, Stop};

impl Device {
    pub fn monitor(name: &str) -> Result<Self, &'static str> {
        // Only valid destinations can be saved. A name like linux:22 still wins.
        if destination(name).is_some()
            && let Some(device) = Self::saved().into_iter().find(|d| d.target == name)
        {
            return Ok(device);
        }
        // Unsaved SSH targets require an explicit platform. Never guess after a typo.
        if let Some((os, target)) = name.split_once(':')
            && matches!(os, "linux" | "windows")
        {
            destination(target).ok_or("Invalid SSH target")?;
            return Ok(Self {
                target: target.into(),
                windows: os == "windows",
                on_switch: OnSwitch::Monitor,
            });
        }
        Err("Unknown device. Use raster devices or specify linux:HOST or windows:HOST")
    }

    pub fn saved() -> Vec<Self> {
        extern "C" fn add(context: *mut std::ffi::c_void, host: *const c_char, os: i32) {
            if host.is_null() || !matches!(os, 1 | 2) {
                return;
            }
            // The callback is synchronous and the host string belongs to the preferences dictionary.
            let devices = unsafe { &mut *context.cast::<Vec<Device>>() };
            if let Ok(target) = unsafe { CStr::from_ptr(host) }.to_str()
                && destination(target).is_some()
            {
                devices.push(Device {
                    target: target.into(),
                    windows: os == 2,
                    on_switch: OnSwitch::Monitor,
                });
            }
        }
        let mut devices = Vec::<Self>::new();
        unsafe { raster_saved_devices((&raw mut devices).cast(), add) };
        devices.sort_unstable_by(|a, b| a.target.cmp(&b.target));
        devices
    }

    fn ssh(&self, interactive: bool, reuse: bool) -> Option<Command> {
        let (address, port) = destination(&self.target)?;
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.args([
            if interactive { "-t" } else { "-T" },
            "-x",
            "-oBatchMode=yes",
            "-oLogLevel=ERROR",
            "-oStrictHostKeyChecking=yes",
            "-oForwardAgent=no",
            "-oClearAllForwardings=yes",
            "-oPermitLocalCommand=no",
            "-oConnectTimeout=6",
            "-oConnectionAttempts=1",
        ]);
        if reuse {
            // Attach to the configured ControlPath if available, never start a master.
            ssh.args(["-oControlMaster=no", "-oControlPersist=no"]);
        } else {
            ssh.args(["-S", "none"]);
        }
        if interactive {
            ssh.args(["-oServerAliveInterval=15", "-oServerAliveCountMax=2"]);
        }
        if let Some(port) = port {
            ssh.arg("-p").arg(port.to_string());
        }
        ssh.arg("--").arg(address.replace(['[', ']'], ""));
        Some(ssh)
    }

    pub fn tmux(&self) -> bool {
        !self.windows && self.on_switch != OnSwitch::Shell
    }

    fn terminal_command(&self) -> Option<Command> {
        let mut ssh = self.ssh(true, false)?;
        if self.tmux() {
            ssh.arg(concat!(
                "command -v tmux >/dev/null || { ",
                "echo 'Install tmux on this device or select Open SSH shell in Edit Device.'; exit 1; }; ",
                "exec tmux new-session -A -s raster"
            ));
        }
        Some(ssh)
    }

    pub fn open_terminal(&self) -> bool {
        let Some(ssh) = self.terminal_command() else {
            return false;
        };
        let args: Vec<_> = std::iter::once(ssh.get_program())
            .chain(ssh.get_args())
            .map(|s| CString::new(s.as_bytes()).expect("validated SSH argument"))
            .collect();
        let argv: Vec<_> = args.iter().map(|s| s.as_ptr()).collect();
        unsafe { raster_terminal_prepare(argv.as_ptr(), argv.len()) };
        true
    }

    async fn connect(&self, sampling: Sampling) -> Result<Session, Failure> {
        let Sampling {
            mode,
            summary,
            disk,
            network,
            process_io,
        } = sampling;
        let mut ssh = self
            .ssh(false, !self.windows && mode != Mode::Stream)
            .ok_or(Stop("Invalid SSH address"))?;
        let powershell;
        let source = if self.windows {
            // PowerShell's stdin parser needs a blank line after the script block.
            ssh.arg("powershell.exe -NoLogo -NoProfile -NonInteractive -Command -");
            let samples = match mode {
                Mode::Stream => 0,
                Mode::Rates => 2,
                _ => 1,
            };
            powershell = format!(
                "$summary = ${summary}\n$samples = {samples}\n$readDisk = ${disk}\n$readNetwork = ${network}\n{}\n",
                include_str!("windows.ps1")
            );
            powershell.as_str()
        } else if mode == Mode::Meminfo {
            ssh.arg("cat /proc/meminfo");
            ""
        } else {
            let mut command = String::from("python3 -Su -");
            for (enabled, flag) in [
                (summary, " --summary"),
                (mode == Mode::Once, " --once"),
                (mode == Mode::Rates, " --rates"),
                (!disk, " --no-disk"),
                (!network, " --no-network"),
                (!process_io, " --no-process-io"),
            ] {
                if enabled {
                    command.push_str(flag);
                }
            }
            ssh.arg(command);
            include_str!("linux.py")
        };
        let mut child = ssh
            .stdin(if source.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Stop("Cannot start SSH"))?;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut session = Session {
            sampling,
            child,
            output,
            frame: Vec::new(),
        };
        if let Some(mut input) = session.child.stdin.take()
            && input.write_all(source.as_bytes()).await.is_err()
        {
            drop(input);
            return Err(session.reason().await);
        }
        Ok(session)
    }

    pub async fn sample(
        &self,
        session: Option<Session>,
        sampling: Sampling,
    ) -> Result<(Option<Session>, Sample), Failure> {
        future::or(
            async {
                let mut stream = match session.filter(|s| s.sampling == sampling) {
                    Some(stream) => stream,
                    None => self.connect(sampling).await?,
                };
                let reading = stream.read().await?;
                Ok((Some(stream), reading))
            },
            async {
                Timer::after(Duration::from_secs(12)).await;
                Err(Retry("SSH timed out"))
            },
        )
        .await
    }
}

impl Session {
    async fn reason(&mut self) -> Failure {
        let mut bytes = Vec::new();
        let stderr = self.child.stderr.take().unwrap();
        let _ = stderr.take(8192).read_to_end(&mut bytes).await;
        let message = String::from_utf8_lossy(&bytes);
        if message.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
            Stop("SSH host key changed. Verify the device")
        } else if message.contains("Host key verification failed") {
            Stop("Verify the SSH host key in Terminal first")
        } else if message.contains("Permission denied") {
            Stop("SSH denied access. Check your login and key")
        } else if message.contains("Could not resolve hostname") {
            Stop("Unknown SSH host or alias")
        } else if message.contains("Connection refused") {
            Retry("Connection refused. Check SSH and port")
        } else if message.contains("python3") || message.contains("powershell") {
            Stop("Check the OS and remote interpreter")
        } else if message.contains("Operation not permitted") {
            Stop("Check Local Network in Privacy & Security")
        } else {
            Retry("SSH disconnected")
        }
    }

    async fn read(&mut self) -> Result<Sample, Failure> {
        self.frame.clear();
        if self.sampling.mode == Mode::Meminfo {
            (&mut self.output)
                .take(65537)
                .read_to_end(&mut self.frame)
                .await
                .map_err(|_| Retry("Cannot read SSH output"))?;
            if self.frame.len() > 65536 {
                return Err(Stop("Oversized memory reading"));
            }
            if !self.child.status().await.is_ok_and(|s| s.success()) {
                return Err(self.reason().await);
            }
            return Sample::linux_memory(&self.frame)
                .ok_or(Stop("Invalid reading. Check the device OS"));
        }
        // Bound malformed or unterminated input from the other machine.
        (&mut self.output)
            .take(4 * 1024 * 1024)
            .read_until(b'\n', &mut self.frame)
            .await
            .map_err(|_| Retry("Cannot read SSH output"))?;
        if self.frame.is_empty() {
            return Err(self.reason().await);
        }
        if !self.frame.ends_with(b"\n") {
            return Err(Stop("Incomplete or oversized reading"));
        }
        Sample::remote(&self.frame).ok_or(Stop("Invalid reading. Check the device OS"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_preserves_the_destination_and_keeps_sampling_separate() {
        let mut device = Device {
            target: "dev@[::1]:2222".into(),
            windows: false,
            on_switch: OnSwitch::Tmux,
        };
        let ssh = device.terminal_command().unwrap();
        let args: Vec<_> = ssh.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.contains(&"-t"));
        assert!(args.windows(2).any(|w| w == ["-S", "none"]));
        let one = device.ssh(false, true).unwrap();
        let opts: Vec<_> = one.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(!opts.contains(&"-S"));
        for flag in [
            "-oStrictHostKeyChecking=yes",
            "-oControlMaster=no",
            "-oControlPersist=no",
            "-oForwardAgent=no",
        ] {
            assert!(opts.contains(&flag));
        }
        assert_eq!(
            &args[args.len() - 5..args.len() - 1],
            ["-p", "2222", "--", "dev@::1"]
        );
        assert!(
            args.last()
                .unwrap()
                .ends_with("exec tmux new-session -A -s raster")
        );
        let sampler = device.ssh(false, false).unwrap();
        assert!(sampler.get_args().any(|s| s == "-T"));
        assert_eq!(sampler.get_args().last().unwrap(), "dev@::1");
        for windows in [false, true] {
            device.windows = windows;
            device.on_switch = if windows {
                OnSwitch::Monitor
            } else {
                OnSwitch::Shell
            };
            let shell = device.terminal_command().unwrap();
            assert_eq!(shell.get_args().last().unwrap(), "dev@::1");
        }
        device.target = "dev'; touch never; #".into();
        assert!(device.terminal_command().is_none());
    }

    #[test]
    fn ssh_target_is_one_destination() {
        assert_eq!(destination("linux:22"), Some(("linux", Some(22))));
        let device = Device::monitor("windows:u@host:22").unwrap();
        assert!(device.windows && device.target == "u@host:22");
        assert!(Device::monitor("linux:-V").is_err());
        assert_eq!(
            destination("ubuntu@box.local:2222"),
            Some(("ubuntu@box.local", Some(2222)))
        );
        assert_eq!(destination("devbox"), Some(("devbox", None)));
        assert_eq!(destination("a@[::1]:22"), Some(("a@[::1]", Some(22))));
        for bad in [
            "",
            "-V",
            "-oProxyCommand=id",
            "name@-x",
            "a@b@c",
            "host;id",
            "user:pass@host",
            "box:0",
            "box:65536",
            "host\nother",
            "ssh user@host",
        ] {
            assert!(destination(bad).is_none(), "{bad}");
        }
    }
}
