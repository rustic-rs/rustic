//! Broken pipe test: runs the application with stdout connected to a pipe
//! whose reading end is already closed, like `rustic snapshots | head`.

#![cfg(unix)]

use std::{
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
};

#[test]
fn closed_stdout_pipe_terminates_by_sigpipe_without_panic() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let output = Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("version")
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    // terminated by SIGPIPE, or exited with the matching status if SIGPIPE is blocked
    assert!(
        output.status.signal() == Some(libc::SIGPIPE)
            || output.status.code() == Some(128 + libc::SIGPIPE),
        "status: {:?}, stderr: {stderr}",
        output.status
    );
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(!stderr.contains("crashed"), "stderr: {stderr}");
}
