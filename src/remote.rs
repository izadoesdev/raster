use crate::stats::Sample;
use smol::{
    Timer, future,
    io::BufReader,
    prelude::*,
    process::{Child, ChildStdout, Command, Stdio},
};
use std::{
    ffi::{CStr, c_char},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub target: String,
    pub windows: bool,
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
    fn raster_device_menu(target: *mut c_char, capacity: usize, add: bool) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn raster_valid_target(target: *const c_char) -> bool {
    unsafe { CStr::from_ptr(target) }
        .to_str()
        .ok()
        .and_then(destination)
        .is_some()
}

pub fn choose(current: Option<&Device>, add: bool) -> Option<Option<Device>> {
    let mut target = [0u8; 512];
    if let Some(d) = current {
        target[..d.target.len()].copy_from_slice(d.target.as_bytes());
    }
    // The native menu returns a NUL-terminated destination or a local/cancel choice.
    let choice = unsafe { raster_device_menu(target.as_mut_ptr().cast(), target.len(), add) };
    match choice {
        0 => Some(None),
        1 | 2 => {
            let target = CStr::from_bytes_until_nul(&target)
                .ok()?
                .to_str()
                .ok()?
                .to_owned();
            Some(Some(Device {
                target,
                windows: choice == 2,
            }))
        }
        _ => None,
    }
}

pub struct Session {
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
    async fn connect(&self) -> Result<Session, Failure> {
        let (address, port) = destination(&self.target).ok_or(Stop("Invalid SSH address"))?;
        let (command, source) = if self.windows {
            // PowerShell's stdin parser needs a blank line after the script block.
            (
                "powershell.exe -NoLogo -NoProfile -NonInteractive -Command -",
                concat!(include_str!("windows.ps1"), "\n"),
            )
        } else {
            ("python3 -u -", include_str!("linux.py"))
        };
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.args([
            "-T",
            "-x",
            "-S",
            "none",
            "-oBatchMode=yes",
            "-oLogLevel=ERROR",
            "-oStrictHostKeyChecking=yes",
            "-oForwardAgent=no",
            "-oClearAllForwardings=yes",
            "-oPermitLocalCommand=no",
            "-oConnectTimeout=6",
            "-oConnectionAttempts=1",
        ]);
        if let Some(port) = port {
            ssh.arg("-p").arg(port.to_string());
        }
        let mut child = ssh
            .arg("--")
            .arg(address.replace(['[', ']'], ""))
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Stop("Cannot start SSH"))?;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut session = Session {
            child,
            output,
            frame: Vec::new(),
        };
        let mut input = session.child.stdin.take().unwrap();
        let sent = input.write_all(source.as_bytes()).await;
        drop(input);
        if sent.is_err() {
            return Err(session.reason().await);
        }
        Ok(session)
    }

    pub async fn sample(
        &self,
        session: Option<Session>,
    ) -> Result<(Option<Session>, Sample), Failure> {
        future::or(
            async {
                let mut stream = match session {
                    Some(stream) => stream,
                    None => self.connect().await?,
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
        let _ = self
            .child
            .stderr
            .take()
            .unwrap()
            .take(8192)
            .read_to_end(&mut bytes)
            .await;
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
    fn ssh_target_is_one_destination() {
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
