// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    process::{Child, Command, ExitStatus, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

/// A probe must not wait indefinitely for an R runtime or package manager.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

mod supervisor;
mod tree;
use supervisor::Supervisor;
use tree::ProcessTree;

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
static PROBES: Supervisor = Supervisor::new();

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Probe service is shutting down")
}

pub fn shutdown_probes() -> io::Result<()> {
    PROBES.shutdown(Duration::from_secs(3))
}

pub fn probe_output(command: &mut Command) -> io::Result<Output> {
    output_with_timeout(command, PROBE_TIMEOUT)
}

/// Capture output without pipe-reader threads that could outlive the deadline
/// when a descendant inherits stdout/stderr. Temporary files are removed on drop.
pub fn output_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let started = Instant::now();
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?));
    let admission = PROBES.admit()?;
    let mut tree = ProcessTree::prepare(command)?;
    let spawned = command.spawn();
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = spawned?;
    let result = (|| {
        tree.attach(&child)?;
        loop {
            if admission.is_cancelled() {
                return Err(cancelled());
            }
            if stdout.metadata()?.len() > MAX_OUTPUT_BYTES
                || stderr.metadata()?.len() > MAX_OUTPUT_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Probe output exceeds size limit",
                ));
            }
            if let Some(status) = tree.poll(&mut child)? {
                return Ok(Output {
                    status,
                    stdout: read_output(&mut stdout)?,
                    stderr: read_output(&mut stderr)?,
                });
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "Probe timed out"));
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
    })();
    let cleanup = cleanup(child, &mut tree);
    let shutting_down = admission.finish(&cleanup);
    match (result, cleanup) {
        (Err(primary), Err(error)) => Err(io::Error::new(
            primary.kind(),
            format!("{primary}. Cleanup failed with {error}"),
        )),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(_), _) if shutting_down => Err(cancelled()),
        (Ok(output), _) => Ok(output),
    }
}

fn read_output(file: &mut File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(MAX_OUTPUT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Probe output exceeds size limit",
        ));
    }
    Ok(bytes)
}

fn poll_child(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    match child.try_wait() {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
        result => result,
    }
}

fn cleanup(child: Child, tree: &mut ProcessTree) -> io::Result<()> {
    let started = Instant::now();
    let termination = tree.terminate();
    let reaping = terminate_and_reap(child, started);
    let descendants = tree.finish(started);
    // Always attempt reaping even when group/job termination failed.
    termination.and(reaping).and(descendants)
}

fn terminate_and_reap(mut child: Child, started: Instant) -> io::Result<()> {
    match poll_child(&mut child) {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(error) => {
            if let Err(kill_error) = child.kill() {
                log::error!("Failed to kill probe child after wait failure: {kill_error}");
            }
            reap_later(child);
            return Err(error);
        }
    }
    let kill_error = child.kill().err();
    loop {
        match poll_child(&mut child) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) => {
                reap_later(child);
                return Err(error);
            }
        }
        if started.elapsed() >= CLEANUP_TIMEOUT {
            reap_later(child);
            return Err(kill_error.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "direct child did not exit within cleanup allowance",
                )
            }));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn reap_later(mut child: Child) {
    let pid = child.id();
    // Only exceptional OS cleanup failures use a waiter; it owns no output pipes.
    if let Err(error) = thread::Builder::new()
        .name("ret-child-reaper".into())
        .spawn(move || {
            if let Err(error) = child.wait() {
                log::error!("Failed to reap probe child: {error}");
            }
        })
    {
        log::error!("Failed to start probe child reaper for PID {pid}; reaping cannot be guaranteed: {error}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn captures_both_streams_and_preserves_exit_status() {
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "printf hello; printf problem >&2; exit 7"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"problem");
        assert_eq!(output.status.code(), Some(7));
    }

    #[test]
    fn terminates_a_hanging_probe_and_its_shell_child() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("child.pid");
        let started = Instant::now();
        let error = output_with_timeout(
            Command::new("sh")
                .args(["-c", "sleep 30 & echo $! > \"$1\"; wait", "probe"])
                .arg(&pid_file),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_terminated(pid);
    }

    fn assert_terminated(pid: i32) {
        // kill -0 can see a terminated zombie; ps distinguishes it from a live child.
        let cleanup_started = Instant::now();
        loop {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                break;
            }
            assert!(
                cleanup_started.elapsed() < Duration::from_secs(5),
                "child is still alive: {state}"
            );
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn inherited_output_handles_do_not_delay_completion() {
        // A successful probe must not wait for a background descendant's handles.
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "sleep 30 & printf '%s' \"$!\""]),
            Duration::from_secs(5),
        )
        .unwrap();
        let pid: i32 = String::from_utf8(output.stdout).unwrap().parse().unwrap();
        assert_terminated(pid);
        assert!(output.status.success());
    }

    #[test]
    fn drains_both_streams_on_success() {
        let output = probe_output(Command::new("sh").args([
            "-c",
            "head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2",
        ]))
        .unwrap();
        assert_eq!((output.stdout.len(), output.stderr.len()), (131072, 131072));
    }

    #[test]
    fn closes_stdin_and_rejects_excessive_output() {
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "cat; printf done"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.stdout, b"done");
        let error = output_with_timeout(
            Command::new("sh").args(["-c", "head -c 16777217 /dev/zero"]),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::executable::new_silent_command;

    #[test]
    fn captures_windows_probe_output_and_failure_status() {
        let output = output_with_timeout(
            new_silent_command("cmd").args(["/C", "echo output& echo problem 1>&2& exit /b 7"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("output"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("problem"));
        assert_eq!(output.status.code(), Some(7));
    }

    #[test]
    fn hanging_windows_wrapper_is_terminated() {
        let started = Instant::now();
        let error = output_with_timeout(
            new_silent_command("cmd").args(["/C", "ping -n 30 127.0.0.1 > nul"]),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
