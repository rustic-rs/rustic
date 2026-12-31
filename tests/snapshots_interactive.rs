//! Runs `rustic snapshots --interactive` in a pseudo terminal.
#![cfg(all(unix, feature = "tui"))]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use rustic_testing::TestResult;
use tempfile::tempdir;

const TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT: &str = "enter repository password: ";

fn pty() -> TestResult<(File, OwnedFd)> {
    let (mut master, mut slave) = (0, 0);
    let mut size = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: all pointers are valid or null, and both descriptors are new and owned by us.
    unsafe {
        let res = libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        );
        if res != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok((File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

/// Reads until `done` accepts the output or the time is over. Returns whether it was accepted.
fn read_until(rx: &Receiver<Vec<u8>>, output: &mut String, done: impl Fn(&str) -> bool) -> bool {
    let end = Instant::now() + TIMEOUT;
    while !done(output) {
        let Ok(bytes) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) else {
            return false;
        };
        output.push_str(&String::from_utf8_lossy(&bytes));
    }
    true
}

/// Waits until the prompt has switched echo off, which discards everything typed before.
fn echo_goes_off(terminal: &File) -> TestResult<bool> {
    let end = Instant::now() + TIMEOUT;
    while Instant::now() < end {
        // SAFETY: the descriptor is open, and all-zero bytes are a valid `termios`.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(terminal.as_raw_fd(), &raw mut termios) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if termios.c_lflag & libc::ECHO == 0 {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

fn exits(child: &mut Child) -> TestResult<bool> {
    let end = Instant::now() + TIMEOUT;
    while Instant::now() < end {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill()?;
    _ = child.wait()?;
    Ok(false)
}

#[test]
fn typed_password_is_asked_for_once() -> TestResult<()> {
    let dir = tempdir()?;
    let profile = dir.path().join("empty.toml");
    std::fs::write(&profile, "")?;
    let rustic = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustic"));
        command
            .env_remove("RUSTIC_PASSWORD")
            .arg("--use-profile")
            .arg(&profile)
            .arg("-r")
            .arg(dir.path().join("repo"))
            .arg("--no-cache");
        command
    };
    assert!(
        rustic()
            .args(["--password", "test", "init"])
            .status()?
            .success()
    );

    let (mut terminal, slave) = pty()?;
    let mut command = rustic();
    _ = command
        .args(["snapshots", "--interactive"])
        .env("TERM", "xterm")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: only async-signal-safe functions are called between fork and exec.
    unsafe {
        _ = command.pre_exec(|| {
            // make the pseudo terminal the controlling one, so that /dev/tty refers to it
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(command);

    let (tx, rx) = channel();
    let mut reader = terminal.try_clone()?;
    _ = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut output = String::new();
    assert!(read_until(&rx, &mut output, |out| out.contains(PROMPT)));
    assert!(
        echo_goes_off(&terminal)?,
        "the password prompt did not switch echo off: {output:?}"
    );
    terminal.write_all(b"test\r")?;

    // Either the TUI draws its frame or the password is asked for again.
    let after_start = |out: &str| {
        out.split_once("\x1b[?1049h")
            .map(|(_, tui)| tui.to_string())
    };
    let started = read_until(&rx, &mut output, |out| {
        after_start(out).is_some_and(|tui| tui.contains(PROMPT) || tui.contains('┌'))
    });
    let asked_again = after_start(&output).is_some_and(|tui| tui.contains(PROMPT));

    // Ctrl-C leaves the TUI
    terminal.write_all(b"\x03")?;
    let exited = exits(&mut child)?;

    assert!(started, "TUI did not start: {output:?}");
    assert!(!asked_again, "password was asked for twice: {output:?}");
    assert!(exited, "Ctrl-C did not end rustic: {output:?}");
    Ok(())
}
