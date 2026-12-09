//! Pipe-stdio child creation: session isolation (issue #132), descriptor
//! wiring, environment and working-directory semantics, output draining,
//! and the `posix_spawn` engine selection.

use super::{ChildCommand, ChildStdio, SpawnedChildIo};
use std::io::{Read, Write};

fn sh(script: &str) -> ChildCommand {
    let mut command = ChildCommand::new("sh");
    command.arg("-c").arg(script);
    command
}

/// Regression test for issue #132: every spawned pipe-stdio child must live
/// in its own *session* (`setsid`) -- its own process group AND no
/// controlling terminal.  The process group stops a child's SIGTSTP/SIGTTOU
/// from suspending the editor (the suspend); the lack of a controlling
/// terminal stops an interactive `bash -i` from being SIGTTOU/SIGTTIN-stopped
/// as a background process group, which would wedge a synchronous
/// `call-process` forever (the hang).
#[test]
fn child_runs_in_its_own_session() {
    let parent_pgid = unsafe { libc::getpgrp() };
    let parent_sid = unsafe { libc::getsid(0) };
    let mut child = sh("sleep 1")
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn child");
    let pid = child.id() as libc::pid_t;
    // Read the child's process group + session while it is still alive.
    let child_pgid = unsafe { libc::getpgid(pid) };
    let child_sid = unsafe { libc::getsid(pid) };
    let _ = child.kill();
    let _ = child.wait();
    assert!(child_pgid > 0, "getpgid failed for live child");
    assert_ne!(
        child_pgid, parent_pgid,
        "child shares the editor's process group; its SIGTSTP/SIGTTOU could suspend neomacs (#132 suspend)"
    );
    assert_eq!(
        child_pgid, pid,
        "isolated child should lead its own process group"
    );
    assert!(child_sid > 0, "getsid failed for live child");
    assert_eq!(
        child_sid, pid,
        "isolated child should lead its own session (setsid)"
    );
    assert_ne!(
        child_sid, parent_sid,
        "child shares the editor's session/controlling terminal (#132 hang)"
    );
}

/// The `fork` fallback used for pty children carries the same isolation.
#[test]
fn forking_command_keeps_the_session_isolation() {
    let parent_sid = unsafe { libc::getsid(0) };
    let mut command = sh("sleep 1");
    command
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null);
    let mut child = command
        .into_forking_command()
        .expect("retain child exit status")
        .spawn()
        .expect("spawn forked child");
    let pid = child.id() as libc::pid_t;
    let child_sid = unsafe { libc::getsid(pid) };
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(child_sid, pid, "forked child should lead its own session");
    assert_ne!(child_sid, parent_sid);
}

#[test]
fn glibc_linux_and_macos_spawn_without_forking() {
    assert_eq!(
        ChildCommand::uses_posix_spawn(),
        cfg!(any(
            all(target_os = "linux", target_env = "gnu"),
            target_os = "macos"
        )),
        "posix_spawn engine selection must follow the platform gate"
    );
}

/// The gate and the engine that actually ran agree: a `posix_spawn` child
/// is pid-backed, a forked one is a `std::process::Child`.
#[test]
fn spawn_takes_the_engine_the_gate_selects() {
    use neovm_eval::emacs_core::eval::data::process_spawn::ChildBackend;

    let mut child = sh("exit 0")
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn child");
    let forked = matches!(child.backend, ChildBackend::Std(_));
    child.wait().expect("wait child");
    assert_eq!(!forked, ChildCommand::uses_posix_spawn());
}

#[test]
fn output_captures_both_streams_and_the_exit_status() {
    let output = sh("printf out; printf err >&2; exit 3")
        .output()
        .expect("run child");
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
#[cfg(unix)]
fn externally_reaped_child_permanently_revokes_signal_authority() {
    // A competing exact-PID reaper violates the owner contract. Subsequent
    // waits must not revive a handle whose loss has already been observed.
    for fork in [false, true] {
        let mut command = sh("exit 0");
        let mut child = if fork {
            super::super::SpawnedChild::from_std(
                command.into_forking_command().unwrap().spawn().unwrap(),
            )
        } else {
            command.spawn().unwrap()
        };
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(child.id() as i32, &mut status, 0) },
            child.id() as i32
        );
        assert_eq!(
            child.try_wait().unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(child.kill().unwrap_err().raw_os_error(), Some(libc::ECHILD));
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
        assert_eq!(child.kill().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    }
}

#[test]
#[cfg(unix)]
fn interruptible_output_reaps_the_exact_child_even_without_open_output_pipes() {
    for script in ["exec sleep 3600", "exec 1>&- 2>&-; exec sleep 3600"] {
        for piped in [false, true] {
            let mut command = sh(script);
            command
                .stdin(ChildStdio::Null)
                .stdout(if piped {
                    ChildStdio::Piped
                } else {
                    ChildStdio::Null
                })
                .stderr(if piped {
                    ChildStdio::Piped
                } else {
                    ChildStdio::Null
                });
            let child = command.spawn().unwrap();
            let pid = child.id() as libc::pid_t;
            let mut polls = 0;
            let start = std::time::Instant::now();
            let error = child
                .wait_with_output_interruptible(|| {
                    polls += 1;
                    if polls < 2 {
                        Ok(())
                    } else {
                        Err(std::io::ErrorKind::Interrupted.into())
                    }
                })
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            let mut status = 0;
            // SAFETY: this read-only WNOHANG probe must find no waitable child;
            // the synchronous owner already killed AND reaped it.
            assert_eq!(
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }
}

/// The synchronous wait wakes on the child's exit, not on a timer: a fixed
/// nap after the pipes closed charged every `call-process` its full length
/// (magit-status ran ~23 of them per refresh, 10 ms each).
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exit_wake_fd_becomes_readable_when_the_child_exits() {
    use std::os::fd::AsRawFd;

    let poll = |fd: libc::c_int, timeout: libc::c_int| {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd.
        unsafe { libc::poll(&mut pfd, 1, timeout) }
    };
    let mut child = ChildCommand::new("cat")
        .stdin(ChildStdio::Piped)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn cat");
    assert!(child.try_wait().expect("try_wait").is_none());
    let exit = super::exit_wake_fd(&child).expect("exit descriptor for an unreaped child");
    assert_eq!(poll(exit.as_raw_fd(), 0), 0, "cat is still running");
    drop(child.stdin.take());
    assert_eq!(poll(exit.as_raw_fd(), 10_000), 1, "exit wakes the poll");
    // A pidfd turns readable only once the child is waitable.
    #[cfg(target_os = "linux")]
    assert!(child.try_wait().expect("try_wait").unwrap().success());
    // XNU posts NOTE_EXIT a moment before the child is waitable.
    #[cfg(target_os = "macos")]
    assert!(child.wait().expect("wait").success());
}

/// The wait reports a fired exit descriptor, so the caller can stop polling
/// one that stays readable (a kqueue keeps its event pending) instead of
/// spinning until the child is waitable.
#[test]
#[cfg(unix)]
fn wait_for_exit_or_wake_reports_whether_the_exit_fired() {
    use std::io::Write;
    use std::os::fd::OwnedFd;

    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let exit = OwnedFd::from(reader);
    assert!(!super::wait_for_exit_or_wake(Some(&exit), None, 0).expect("idle poll"));
    writer.write_all(b"x").expect("write");
    assert!(super::wait_for_exit_or_wake(Some(&exit), None, 0).expect("ready poll"));
    assert!(!super::wait_for_exit_or_wake(None, None, 0).expect("no descriptor"));
}

#[test]
#[cfg(unix)]
fn interruptible_output_collects_a_child_that_outlives_its_pipes() {
    let child = sh("exec 1>&- 2>&-; sleep 0.2; exit 7")
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Piped)
        .stderr(ChildStdio::Piped)
        .spawn()
        .unwrap();
    let output = child.wait_with_output_interruptible(|| Ok(())).unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn output_defaults_stdin_to_closed() {
    // `cat` sees immediate EOF on a closed stdin instead of blocking.
    let output = ChildCommand::new("cat").output().expect("run cat");
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn piped_stdin_reaches_the_child() {
    let mut child = ChildCommand::new("cat")
        .stdin(ChildStdio::Piped)
        .stdout(ChildStdio::Piped)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn cat");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(b"hello through the pipe")
        .expect("write stdin");
    drop(stdin);
    let output = child.wait_with_output().expect("collect output");
    assert_eq!(output.stdout, b"hello through the pipe");
    assert!(output.status.success());
}

/// Both pipes are drained concurrently: a child that fills stderr past the
/// pipe buffer while stdout is still being read must not deadlock.
#[test]
fn wait_with_output_drains_both_pipes_past_the_pipe_buffer() {
    let chunk = "x".repeat(4096);
    let script = format!(
        "i=0; while [ $i -lt 64 ]; do printf '{chunk}' >&2; printf '{chunk}'; i=$((i+1)); done"
    );
    let output = sh(&script).output().expect("run child");
    assert_eq!(output.stdout.len(), 64 * 4096);
    assert_eq!(output.stderr.len(), 64 * 4096);
    assert!(output.status.success());
}

#[test]
fn stdout_can_be_redirected_to_a_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("captured");
    let file = std::fs::File::create(&path).expect("create capture file");
    let status = sh("printf into-file")
        .stdout(ChildStdio::from(file))
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn")
        .wait()
        .expect("wait");
    assert!(status.success());
    assert_eq!(
        std::fs::read(&path).expect("read capture file"),
        b"into-file"
    );
}

#[test]
fn stdout_can_be_a_pipe_writer_shared_with_stderr() {
    let (mut reader, writer) = os_pipe::pipe().expect("pipe");
    let stderr_writer = writer.try_clone().expect("dup writer");
    let mut child = sh("printf one; printf two >&2")
        .stdout(writer)
        .stderr(stderr_writer)
        .spawn()
        .expect("spawn");
    // The child holds the only remaining write ends; EOF follows its exit.
    let mut collected = String::new();
    reader
        .read_to_string(&mut collected)
        .expect("read shared pipe");
    assert!(child.wait().expect("wait").success());
    assert_eq!(collected, "onetwo");
}

#[test]
fn working_directory_is_honored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let canonical = dir.path().canonicalize().expect("canonical tempdir");
    let output = sh("pwd").current_dir(&canonical).output().expect("run pwd");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        canonical.to_string_lossy()
    );
}

#[test]
fn missing_working_directory_is_a_spawn_error() {
    let error = sh("true")
        .current_dir("/nonexistent/neomacs-spawn-test")
        .output()
        .expect_err("spawn into a missing directory must fail");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn environment_is_inherited_unless_cleared() {
    // SAFETY: test-only; no other thread reads the environment concurrently.
    unsafe { std::env::set_var("NEOMACS_SPAWN_TEST_INHERITED", "yes") };
    let output = sh("printf \"$NEOMACS_SPAWN_TEST_INHERITED\"")
        .output()
        .expect("run child");
    assert_eq!(output.stdout, b"yes");

    let output = sh("printf \"[$NEOMACS_SPAWN_TEST_INHERITED]\"")
        .env_clear()
        .output()
        .expect("run child");
    assert_eq!(output.stdout, b"[]");
}

#[test]
fn environment_edits_apply_over_the_inherited_environment() {
    // SAFETY: test-only; no other thread reads the environment concurrently.
    unsafe { std::env::set_var("NEOMACS_SPAWN_TEST_REMOVED", "still-here") };
    let output = sh("printf \"$NEOMACS_SPAWN_TEST_SET|$NEOMACS_SPAWN_TEST_REMOVED\"")
        .env("NEOMACS_SPAWN_TEST_SET", "set-value")
        .env_remove("NEOMACS_SPAWN_TEST_REMOVED")
        .output()
        .expect("run child");
    assert_eq!(output.stdout, b"set-value|");
}

#[test]
fn a_cleared_environment_only_contains_the_edits() {
    let output = ChildCommand::new("env")
        .env_clear()
        .env("ONLY_ONE", "1")
        .env("ONLY_TWO", "2")
        .output()
        .expect("run env");
    let mut lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .expect("utf8")
        .lines()
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, ["ONLY_ONE=1", "ONLY_TWO=2"]);
}

/// A `PATH` set for the child resolves a bare program name, as it does with
/// `std::process::Command`.
#[test]
fn a_child_path_resolves_a_bare_program_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("neomacs-spawn-probe");
    std::fs::write(&script, "#!/bin/sh\nprintf found-on-child-path\n").expect("write script");
    let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&script, permissions).expect("chmod");

    let output = ChildCommand::new("neomacs-spawn-probe")
        .env("PATH", dir.path())
        .output()
        .expect("run probe via child PATH");
    assert_eq!(output.stdout, b"found-on-child-path");
}

#[test]
fn a_missing_program_is_not_found_and_leaves_no_child() {
    let error = ChildCommand::new("/nonexistent/neomacs-spawn-missing")
        .output()
        .expect_err("missing program must fail to spawn");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn an_argument_with_an_interior_nul_is_rejected() {
    let error = ChildCommand::new("sh")
        .arg("-c")
        .arg("printf a\0b")
        .output()
        .expect_err("interior NUL must be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn try_wait_reports_running_then_exited() {
    let mut child = ChildCommand::new("cat")
        .stdin(ChildStdio::Piped)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn cat");
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "cat waiting on stdin must still be running"
    );
    drop(child.stdin.take());
    let status = child.wait().expect("wait");
    assert!(status.success());
    assert_eq!(
        child.try_wait().expect("try_wait after wait"),
        Some(status),
        "a reaped child reports its cached status"
    );
}

#[test]
fn kill_after_reaping_is_a_no_op() {
    let mut child = sh("exit 0")
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null)
        .spawn()
        .expect("spawn");
    child.wait().expect("wait");
    child
        .kill()
        .expect("kill after wait must not signal a possibly reused pid");
}

#[test]
fn signals_the_editor_ignores_are_default_in_the_child() {
    // The editor ignores SIGPIPE (Rust's runtime does so at startup); the
    // child must not inherit that or `yes | head` style pipelines never end.
    let output = sh("trap - PIPE; yes | head -c 1 >/dev/null; printf done")
        .output()
        .expect("run child");
    assert_eq!(output.stdout, b"done");
    assert!(output.status.success());
}

struct SigActionGuard {
    saved: Vec<(libc::c_int, libc::sigaction)>,
}

impl SigActionGuard {
    fn ignore(signals: &[libc::c_int]) -> Self {
        let mut saved = Vec::with_capacity(signals.len());
        // SAFETY: `libc::sigaction` is a C POD struct; zero-init clears `sa_flags`.
        let mut ign: libc::sigaction = unsafe { std::mem::zeroed() };
        ign.sa_sigaction = libc::SIG_IGN;
        // SAFETY: `ign.sa_mask` is a valid writable `sigset_t`.
        assert_eq!(unsafe { libc::sigemptyset(&mut ign.sa_mask) }, 0);
        for &sig in signals {
            // SAFETY: `old` is a C POD out-pointer initialized by `sigaction`.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: `sig` is a valid catchable signal; `&ign` and `&mut old` are valid.
            assert_eq!(unsafe { libc::sigaction(sig, &ign, &mut old) }, 0);
            saved.push((sig, old));
        }
        Self { saved }
    }
}

impl Drop for SigActionGuard {
    fn drop(&mut self) {
        for (sig, old) in self.saved.drain(..).rev() {
            // SAFETY: restoring previously queried `sigaction` for `sig`.
            unsafe {
                libc::sigaction(sig, &old, std::ptr::null_mut());
            }
        }
    }
}

struct SigMaskGuard {
    old: libc::sigset_t,
}

impl SigMaskGuard {
    fn block(signals: &[libc::c_int]) -> Self {
        let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        let mut old = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `set` and `old` are valid stack `sigset_t` buffers;
        // `pthread_sigmask` is well-defined even in multithreaded processes.
        unsafe {
            assert_eq!(libc::sigemptyset(set.as_mut_ptr()), 0);
            for &sig in signals {
                assert_eq!(libc::sigaddset(set.as_mut_ptr(), sig), 0);
            }
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), old.as_mut_ptr()),
                0
            );
            Self {
                old: old.assume_init(),
            }
        }
    }
}

impl Drop for SigMaskGuard {
    fn drop(&mut self) {
        // SAFETY: `self.old` was initialized by `pthread_sigmask` in `block`.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.old, std::ptr::null_mut());
        }
    }
}

fn assert_child_dies_from_signal(use_fork: bool, sig: libc::c_int) {
    use std::os::unix::process::ExitStatusExt;

    let mut command = ChildCommand::new("sleep");
    command
        .arg("60")
        .stdin(ChildStdio::Null)
        .stdout(ChildStdio::Null)
        .stderr(ChildStdio::Null);
    let mut child = if use_fork {
        super::super::SpawnedChild::from_std(
            command
                .into_forking_command()
                .expect("retain child exit status")
                .spawn()
                .expect("spawn forked sleep"),
        )
    } else {
        command.spawn().expect("spawn sleep")
    };
    let pid = child.id() as libc::pid_t;
    // SAFETY: `pid` is our newly spawned child process.
    assert_eq!(unsafe { libc::kill(pid, sig) }, 0, "kill({pid}, {sig})");

    let mut exited = None;
    for _ in 0..40 {
        if let Some(status) = child.try_wait().expect("try_wait") {
            exited = Some(status);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let Some(status) = exited else {
        let _ = child.kill();
        let _ = child.wait();
        let mode = if use_fork {
            "into_forking_command"
        } else {
            "ChildCommand::spawn"
        };
        panic!(
            "child ({mode}) did not terminate on signal {sig}; likely inherited SIG_IGN or blocked mask"
        );
    };
    assert_eq!(
        status.signal(),
        Some(sig),
        "child should terminate with signal {sig}, got {status:?}"
    );
}

#[test]
fn child_resets_ignored_signals_to_default() {
    let signals = [libc::SIGINT, libc::SIGQUIT, libc::SIGPROF];
    let _guard = SigActionGuard::ignore(&signals);
    for use_fork in [false, true] {
        for sig in signals {
            assert_child_dies_from_signal(use_fork, sig);
        }
    }
    for sig in signals {
        // SAFETY: querying current disposition into a zeroed C POD struct.
        let mut cur: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(sig, std::ptr::null(), &mut cur) },
            0
        );
        assert_eq!(
            cur.sa_sigaction,
            libc::SIG_IGN,
            "spawning child mutated parent disposition for signal {sig}"
        );
    }
}

#[test]
fn child_unblocks_blocked_signals() {
    let signals = [libc::SIGINT, libc::SIGQUIT];
    let _guard = SigMaskGuard::block(&signals);
    for use_fork in [false, true] {
        for sig in signals {
            assert_child_dies_from_signal(use_fork, sig);
        }
    }
    let mut cur = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: querying current thread signal mask into valid `sigset_t`.
    let cur = unsafe {
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), cur.as_mut_ptr()),
            0
        );
        cur.assume_init()
    };
    for sig in signals {
        // SAFETY: `cur` was initialized by `pthread_sigmask`.
        assert_eq!(
            unsafe { libc::sigismember(&cur, sig) },
            1,
            "spawning child mutated parent signal mask for signal {sig}"
        );
    }
}

/// A fresh pty pair and the slave's path.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
fn open_pty() -> (
    std::os::fd::OwnedFd,
    std::os::fd::OwnedFd,
    std::path::PathBuf,
) {
    use std::ffi::{CStr, OsStr};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let (mut master, mut slave) = (-1, -1);
    // `openpty` writes the slave's name into a buffer the caller sizes;
    // every libc's names fit in 128 bytes (glibc and XNU use far less).
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: valid out-pointers; the termios and winsize arguments are NULL.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            name.as_mut_ptr(),
            // `*mut` on Apple targets, `*const` on glibc: a null `*mut`
            // coerces to either.
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: `openpty` succeeded, so both descriptors are open and ours.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: `openpty` wrote a NUL-terminated name into `name`.
    let slave_path = std::path::Path::new(OsStr::from_bytes(
        unsafe { CStr::from_ptr(name.as_ptr()) }.to_bytes(),
    ))
    .to_path_buf();
    (master, slave, slave_path)
}

/// Read the pty master until the slave side is gone, on a thread.  XNU keeps
/// an exiting pty child in its final close until its output is read, so a test
/// that waits for the child must drain the master meanwhile (the editor always
/// does).  Drop every slave descriptor the test holds before joining.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
fn drain_master(master: std::os::fd::OwnedFd) -> std::thread::JoinHandle<Vec<u8>> {
    use std::io::Read;
    std::thread::spawn(move || {
        let mut master = std::fs::File::from(master);
        let mut output = Vec::new();
        let mut chunk = [0u8; 4096];
        // EIO (Linux) or 0 (XNU) once the last slave descriptor closes.
        while let Ok(n) = master.read(&mut chunk) {
            if n == 0 {
                break;
            }
            output.extend_from_slice(&chunk[..n]);
        }
        output
    })
}

/// A `:stderr` descriptor the editor holds as fd 0 (it runs with stdin
/// closed) must still be the pty child's stderr, not be replaced by the slave
/// opened onto fd 0.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
#[test]
fn a_pty_child_s_stderr_held_as_fd_0_stays_its_stderr() {
    use std::os::fd::AsRawFd;

    let (master, slave, slave_path) = open_pty();
    let drained = drain_master(master);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("stderr");
    // SAFETY: plain FFI; stdin is restored below before any assertion.
    let saved_stdin = unsafe { libc::dup(libc::STDIN_FILENO) };
    assert!(saved_stdin > libc::STDERR_FILENO, "dup stdin");
    unsafe { libc::close(libc::STDIN_FILENO) };
    let file = std::fs::File::create(&path).expect("create stderr file");
    let file_fd = file.as_raw_fd();
    let spawned = sh("echo out; echo err >&2")
        .stderr(ChildStdio::from(file))
        .spawn_on_pty(&slave_path);
    // SAFETY: `saved_stdin` is open and ours.
    unsafe {
        libc::dup2(saved_stdin, libc::STDIN_FILENO);
        libc::close(saved_stdin);
    }
    assert_eq!(file_fd, libc::STDIN_FILENO, "the stderr file took fd 0");

    let status = spawned.expect("spawn on pty").wait().expect("wait");
    drop(slave);
    let output = drained.join().expect("drain thread");
    assert!(status.success());
    assert!(String::from_utf8_lossy(&output).contains("out"), "pty output {output:?}");
    assert_eq!(std::fs::read(&path).expect("read stderr file"), b"err\n");
}

/// A pty child resets the same signals whether or not its stderr is the
/// slave: GNU's set, as the forking pty start's `isolate_child_command`
/// does.  Any other signal the editor ignores stays ignored, as in GNU's
/// `vfork` child.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_pty_child_resets_the_same_signals_wherever_its_stderr_goes() {
    let (_master, _slave, slave_path) = open_pty();
    // SAFETY: plain FFI on this test process's own dispositions.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let ignored_by = |stderr: Option<std::fs::File>, name: &str| {
        let report = dir.path().join(name);
        let mut command = sh(&format!(
            "while read -r line; do \
               case $line in SigIgn:*) echo \"${{line#SigIgn:}}\" > '{}';; esac; \
             done < /proc/self/status",
            report.display()
        ));
        if let Some(file) = stderr {
            command.stderr(ChildStdio::from(file));
        }
        let status = command
            .spawn_on_pty(&slave_path)
            .expect("spawn on pty")
            .wait()
            .expect("wait");
        assert!(status.success());
        let mask = std::fs::read_to_string(&report).expect("read report");
        u64::from_str_radix(mask.trim(), 16).expect("SigIgn mask")
    };
    let bit = |signal: libc::c_int| 1u64 << (signal - 1);

    let separate = ignored_by(
        Some(std::fs::File::create(dir.path().join("stderr")).expect("stderr file")),
        "separate",
    );
    let merged = ignored_by(None, "merged");
    // SAFETY: as above.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    assert_eq!(
        separate,
        bit(libc::SIGHUP),
        "separate stderr: SIGHUP stays ignored, SIGINT is reset"
    );
    assert_eq!(
        merged,
        bit(libc::SIGHUP),
        "stderr on the slave: SIGHUP stays ignored, SIGINT is reset"
    );
}

/// A pty child has the slave as controlling terminal and as stdin and
/// stdout: it can open `/dev/tty`.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
#[test]
fn a_pty_child_has_the_slave_as_controlling_terminal() {
    let (master, slave, slave_path) = open_pty();
    let drained = drain_master(master);
    // Only a process with a controlling terminal can open `/dev/tty`.
    let status = sh("[ -t 0 ] && [ -t 1 ] && exec 3<>/dev/tty && echo CTTY_OK")
        .spawn_on_pty(&slave_path)
        .expect("spawn on pty")
        .wait()
        .expect("wait");
    drop(slave);
    let output = drained.join().expect("drain thread");
    let output = String::from_utf8_lossy(&output);
    assert!(status.success(), "child failed: {status:?}, output {output:?}");
    assert!(output.contains("CTTY_OK"), "output {output:?}");
}
