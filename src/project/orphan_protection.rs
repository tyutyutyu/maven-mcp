//! Keeps a Maven child from outliving a server that ends without running its cleanup, such as
//! after `SIGKILL`, an out-of-memory kill or a crash.
//!
//! Two kernel mechanisms are armed in the child before it executes Maven:
//!
//! - The parent-death signal sends `SIGTERM` to the direct child. It is not inherited by the
//!   processes that the child starts.
//! - A lifeline pipe covers the whole process group: only the server holds its write end, and
//!   the read end, which the group inherits, asks the kernel to send `SIGKILL` to the group
//!   when the write end closes, however the server ended.
//!
//! The parent-death signal follows the thread that spawned the child, not the process. Spawn
//! only on a thread that lives as long as the child, such as a runtime worker thread.

use std::{
    io::{self, PipeReader, PipeWriter},
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
};

use nix::{
    libc,
    sys::{prctl::set_pdeathsig, signal::Signal},
    unistd::{Pid, getpid, getppid},
};
use tokio::process::Command;

/// `F_SETSIG` of the generic Linux ABI, which both supported targets use; `libc` lacks it.
const F_SETSIG: libc::c_int = 10;

/// The child keeps the lifeline at this descriptor or above: POSIX shell redirections address
/// 0 to 9, so a wrapper script does not close or reuse it by accident.
const MIN_LIFELINE_FD: libc::c_int = 10;

/// The server's ends of the lifeline. Dropping it kills what is left of the child's process
/// group, so it must live as long as the run.
pub(super) struct Lifeline {
    reader: Option<PipeReader>,
    _writer: PipeWriter,
}

impl Lifeline {
    /// Closes the server's copy of the read end once the child has inherited its own.
    pub(super) fn release_reader(&mut self) {
        self.reader = None;
    }
}

/// Puts the child of `command` into its own process group and ties that group to the life of
/// this process. Keep the returned value until the run ended.
pub(super) fn protect(command: &mut Command) -> io::Result<Lifeline> {
    // Both ends are close-on-exec, so no other child keeps them.
    let (reader, writer) = io::pipe()?;
    let read_end = reader.as_raw_fd();
    let server = getpid();
    let command = command.as_std_mut();
    command.process_group(0);
    // SAFETY: the closure runs between fork and exec; it only makes async-signal-safe system
    // calls and does not allocate. `read_end` stays open until `release_reader`, which is
    // called after the last spawn.
    unsafe {
        command.pre_exec(move || arm(read_end, server));
    }
    Ok(Lifeline {
        reader: Some(reader),
        _writer: writer,
    })
}

/// Runs in the child, which already leads its own process group.
fn arm(read_end: RawFd, server: Pid) -> io::Result<()> {
    set_pdeathsig(Signal::SIGTERM)?;
    // No signal is sent for a parent that died before the call above.
    if getppid() != server {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    // A duplicate without close-on-exec, which Maven and its descendants inherit.
    let lifeline = fcntl(read_end, libc::F_DUPFD, MIN_LIFELINE_FD)?;
    fcntl(lifeline, libc::F_SETOWN, -getpid().as_raw())?;
    fcntl(lifeline, F_SETSIG, libc::SIGKILL)?;
    fcntl(lifeline, libc::F_SETFL, libc::O_ASYNC)?;
    Ok(())
}

fn fcntl(fd: RawFd, command: libc::c_int, argument: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: every command used here takes an integer argument and accesses no memory.
    let result = unsafe { libc::fcntl(fd, command, argument) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}
