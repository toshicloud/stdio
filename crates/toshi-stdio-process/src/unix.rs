//! The calls std has no form of: kill a process group, wait for a child's exit without reaping it, make a pipe
//! non-blocking, and wait on one pipe beside another.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::Instant;

/// Set `O_NONBLOCK` on the parent's end of one of the child's pipes. The child's end is a file of its own,
/// so it keeps blocking.
///
/// # Errors
///
/// The `fcntl` call's own error.
pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fcntl on a descriptor the borrow keeps open, with integer arguments only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait until `fd` is ready for `events`, `wake` reports anything (its write end closed), or `deadline`
/// passes. The caller then retries, and gives up if the child is down or the deadline has passed.
pub fn wait(
    fd: BorrowedFd<'_>,
    events: libc::c_short,
    wake: BorrowedFd<'_>,
    deadline: Option<Instant>,
) {
    poll(
        &mut [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ],
        deadline,
    );
}

/// Wait until `fd` is ready for `events` or `deadline` passes, for a pipe only its one owner waits on.
pub fn ready(fd: BorrowedFd<'_>, events: libc::c_short, deadline: Option<Instant>) {
    poll(
        &mut [libc::pollfd {
            fd: fd.as_raw_fd(),
            events,
            revents: 0,
        }],
        deadline,
    );
}

/// Wait until `fd` is ready for `events`, `wake` is readable or hung up, or `deadline` passes. True when
/// `wake` is what ended the wait, so the caller returns at once rather than retry.
pub fn ready_or_wake(
    fd: BorrowedFd<'_>,
    events: libc::c_short,
    wake: BorrowedFd<'_>,
    deadline: Option<Instant>,
) -> bool {
    let mut fds = [
        libc::pollfd {
            fd: fd.as_raw_fd(),
            events,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    poll(&mut fds, deadline);
    fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

/// One `poll` on `fds` until one is ready or `deadline` passes, retried when a signal interrupts it.
fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) {
    // A slice of one or two: its length fits any nfds_t.
    let count = fds.len() as libc::nfds_t;
    loop {
        // Whole milliseconds, rounded up, so a wait never ends before its deadline.
        let timeout = deadline.map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            libc::c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX)
        });
        // SAFETY: poll reads and writes only `fds`, which outlives the call, and is given its length.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), count, timeout) };
        if result >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Send SIGKILL to the process group `pid` leads. The caller holds the leader unreaped, so the group's id
/// can't have passed to another process. A `pid` that leads no group of a child's (0, which names the caller's own
/// group, or 1, which names every process) is never signalled.
pub fn kill_group(pid: u32) {
    if let Some(pid) = group_leader(pid) {
        // SAFETY: kill takes two integers and touches no memory of ours; `pid` is over 1, so `-pid` names one group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// `pid` as the leader of a group of its own, unless negating it for `kill` would name something else.
fn group_leader(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 1)
}

/// `pid` as `waitid` takes it. The type differs by platform (`u32` on Linux and macOS, `i64` on
/// FreeBSD), and each holds every pid a child can have.
fn id(pid: u32) -> libc::id_t {
    pid as libc::id_t
}

/// Whether the child `pid` has exited, without waiting and leaving it unreaped (`WNOWAIT`), so its pid and its
/// group's id stay its own. A child reaped already, or one that isn't ours, counts as exited.
pub fn exited(pid: u32) -> bool {
    loop {
        // SAFETY: siginfo_t is plain data, for which all zeroes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes only into `info`, which outlives the call.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                id(pid),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return true;
        }
        // With WNOHANG, a child still running leaves `info` as it was: its pid 0.
        // SAFETY: waitid filled `info` for a waitid call, so its pid field is the one to read.
        return unsafe { info.si_pid() } != 0;
    }
}

/// Block until the child `pid` has exited, leaving it unreaped (`WNOWAIT`), so its pid stays its own until
/// `Child::wait` reaps it. Returns at once if it was reaped already.
pub fn wait_exit(pid: u32) {
    loop {
        // SAFETY: siginfo_t is plain data, for which all zeroes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes only into `info`, which outlives the call.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                id(pid),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// 0 and 1 negated name the caller's own group and every process, and a pid over `pid_t` names none.
    #[test]
    fn only_a_childs_pid_leads_a_group_to_kill() {
        assert_eq!(group_leader(0), None);
        assert_eq!(group_leader(1), None);
        assert_eq!(group_leader(u32::MAX), None);
        assert_eq!(group_leader(4321), Some(4321));
    }

    /// Both waits see the exit and leave the child to be reaped, so its status is still there to take.
    #[test]
    fn an_exit_is_seen_without_reaping_the_child() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 0.2; exit 7"])
            .spawn()
            .expect("sh starts");
        assert!(!exited(child.id()), "it is still running");
        wait_exit(child.id());
        assert!(exited(child.id()));
        assert!(exited(child.id()), "asking again finds it still unreaped");
        assert_eq!(child.wait().expect("its status").code(), Some(7));
        assert!(
            exited(child.id()),
            "a child reaped already counts as exited"
        );
    }
}
