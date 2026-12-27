//! A child's whole subtree, and its end: what this process does so that nothing a child started outlives the
//! teardown, or this process.
//!
//! **At the start**, a child leads a process group of its own ([`piped`](crate::command::piped)). One started with
//! [`spawn`] on Linux also gets `PR_SET_PDEATHSIG(SIGKILL)`, so it dies with this process however this process ends,
//! and exits at once when this process was already gone before the `prctl`. Linux sends that signal when the
//! *thread* that forked the child exits, not the process, so [`spawn`] sets it only on a spawn it runs on its own
//! thread, which lives as long as the process (`stdio-spawner`): a child a call's short-lived thread starts
//! outlives that thread.
//!
//! **At the end**, three layers, each best-effort, each catching what the others miss:
//! - the process group, killed by its leader's id while the leader is unreaped
//!   ([`kill_group`](crate::unix::kill_group));
//! - on Linux, a private cgroup v2 leaf the child is moved into right after the spawn ([`CgroupLeaf`]), when
//!   this process's own cgroup is delegated to it: `cgroup.kill` then ends everything the child started after the
//!   move, a process that left its group and its session (`setsid`) too;
//! - on Linux, a walk of `/proc` from the child's pid ([`snapshot_descendants`]), each descendant kept as its
//!   pid and its start time, and signalled only while that pair still names it ([`teardown_descendants`]), so a
//!   reused pid is never signalled.
//!
//! Elsewhere on unix the last two are no-ops.

use std::process::Command;

/// Spawn `command` to die with this process: with `PR_SET_PDEATHSIG(SIGKILL)`, on the spawner thread, which lives
/// as long as the process, so the signal fires when the process dies and never when the calling thread does.
///
/// # Errors
///
/// The spawn's own error, or one saying the spawner thread couldn't be started.
#[cfg(target_os = "linux")]
pub(crate) fn spawn(mut command: Command) -> std::io::Result<std::process::Child> {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Child;
    use std::sync::mpsc::{self, Sender, SyncSender};
    use std::sync::{Mutex, PoisonError};

    type Request = (Command, SyncSender<io::Result<Child>>);
    static SPAWNER: Mutex<Option<Sender<Request>>> = Mutex::new(None);

    // SAFETY: getpid takes nothing and touches no memory of ours.
    let parent = unsafe { libc::getpid() };
    let signal = libc::c_ulong::try_from(libc::SIGKILL).unwrap_or(9);
    let unused: libc::c_ulong = 0;
    // SAFETY: the hook runs in the forked child before exec, and calls only prctl, getppid and _exit, and reads
    // errno, which are async-signal-safe; it allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(move || {
            // A child without its death signal could outlive this process: fail the spawn instead.
            // prctl is variadic and a libc may read all four arguments after the option, so all four are given.
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal, unused, unused, unused) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent died between the fork and the prctl: the signal will never come, so go now.
            if libc::getppid() != parent {
                libc::_exit(128 + libc::SIGKILL);
            }
            Ok(())
        });
    }
    let (reply, answer) = mpsc::sync_channel(1);
    {
        let mut spawner = SPAWNER.lock().unwrap_or_else(PoisonError::into_inner);
        if spawner.is_none() {
            let (requests, incoming) = mpsc::channel::<Request>();
            std::thread::Builder::new()
                .name("stdio-spawner".to_owned())
                .spawn(move || {
                    for (mut command, reply) in incoming {
                        let _ = reply.send(command.spawn());
                    }
                })?;
            *spawner = Some(requests);
        }
        if !spawner
            .as_ref()
            .is_some_and(|requests| requests.send((command, reply)).is_ok())
        {
            // The thread is gone; the next spawn starts another.
            *spawner = None;
            return Err(io::Error::other("the process spawner thread is gone"));
        }
    }
    answer
        .recv()
        .unwrap_or_else(|_| Err(io::Error::other("the process spawner thread is gone")))
}

/// Spawn `command`: off Linux there is no death signal to set, so on the caller's thread.
///
/// # Errors
///
/// The spawn's own error.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn spawn(mut command: Command) -> std::io::Result<std::process::Child> {
    command.spawn()
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) use fallback::{CgroupLeaf, snapshot_descendants, teardown_descendants};
#[cfg(target_os = "linux")]
pub(crate) use linux::{CgroupLeaf, snapshot_descendants, teardown_descendants};

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::fs;
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Where the cgroup v2 hierarchy is mounted.
    const CGROUP_ROOT: &str = "/sys/fs/cgroup";

    /// How long a leaf's removal waits, after its `cgroup.kill`, for its processes to be gone.
    const CGROUP_EMPTY_WAIT: Duration = Duration::from_millis(200);

    /// How long a descendant has, after a SIGTERM, to exit before it gets a SIGKILL.
    const TERM_GRACE: Duration = Duration::from_millis(200);

    /// How often a wait above checks again.
    const POLL: Duration = Duration::from_millis(2);

    /// A private cgroup v2 leaf one child is moved into, so `cgroup.kill` ends everything it started. Dropping
    /// it kills what is left in it and removes it.
    pub(crate) struct CgroupLeaf {
        /// The leaf's folder, until it is removed.
        dir: Option<PathBuf>,
    }

    impl CgroupLeaf {
        /// A new leaf under this process's own cgroup, named `prefix`, this process's pid and a counter
        /// ([`leaf_name`]), or [`None`] when there is no cgroup v2, the cgroup isn't delegated to this process, the
        /// leaf lacks `cgroup.kill` (Linux before 5.14), or `prefix` can't start a folder's name.
        pub(crate) fn create(prefix: &str) -> Option<CgroupLeaf> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let own = fs::read_to_string("/proc/self/cgroup").ok()?;
            let relative = own
                .lines()
                .find_map(|line| line.strip_prefix("0::"))?
                .trim();
            let base = Path::new(CGROUP_ROOT).join(relative.trim_start_matches('/'));
            if !base.join("cgroup.procs").is_file() {
                return None;
            }
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(leaf_name(prefix, std::process::id(), n)?);
            fs::create_dir(&dir).ok()?;
            let leaf = CgroupLeaf { dir: Some(dir) };
            let usable = ["cgroup.procs", "cgroup.kill"]
                .iter()
                .all(|name| leaf.file(name).is_some_and(|path| path.is_file()));
            usable.then_some(leaf)
        }

        /// Move the child `pid` into the leaf; false when it can't be moved (not delegated, or already gone),
        /// and the leaf is then of no use.
        pub(crate) fn attach(&self, pid: u32) -> bool {
            self.write("cgroup.procs", format!("{pid}\n").as_bytes())
                .is_ok()
        }

        /// Kill everything in the leaf, leaving it in place.
        pub(crate) fn kill(&self) {
            let _ = self.write("cgroup.kill", b"1");
        }

        /// Kill everything in the leaf and remove it, waiting a short bound for it to empty. Never fails: a
        /// leaf that can't be removed is left behind.
        pub(crate) fn kill_and_remove(&mut self) {
            let Some(dir) = self.dir.take() else {
                return;
            };
            let deadline = Instant::now() + CGROUP_EMPTY_WAIT;
            loop {
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .open(dir.join("cgroup.kill"))
                    .and_then(|mut file| file.write_all(b"1"));
                match fs::remove_dir(&dir) {
                    Ok(()) => return,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                    // Busy while a killed process is still on its way out.
                    Err(_) if Instant::now() < deadline => thread::sleep(POLL),
                    Err(_) => return,
                }
            }
        }

        fn file(&self, name: &str) -> Option<PathBuf> {
            self.dir.as_ref().map(|dir| dir.join(name))
        }

        fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
            let path = self
                .file(name)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .write_all(bytes)
        }
    }

    impl Drop for CgroupLeaf {
        fn drop(&mut self) {
            self.kill_and_remove();
        }
    }

    /// The `n`th leaf's name for the process `pid`, or [`None`] when `prefix` holds a `/`: the leaf is always a
    /// folder right under the process's own cgroup.
    pub(super) fn leaf_name(prefix: &str, pid: u32, n: u64) -> Option<String> {
        (!prefix.contains('/')).then(|| format!("{prefix}{pid}-{n}"))
    }

    /// What `/proc/<pid>/stat` says of one process.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Stat {
        /// Its state (field 3): `Z` for a zombie, `X` for one being reaped.
        pub(super) state: u8,
        /// Its parent's pid (field 4).
        pub(super) ppid: u32,
        /// When it started, in clock ticks since boot (field 22): with its pid, the one name a reused pid can't
        /// take.
        pub(crate) start: u64,
    }

    /// One `/proc/<pid>/stat` line, read. Its second field, the command name in parentheses, may itself hold
    /// spaces and parentheses, so the fields after it are counted from the last `)`.
    pub(super) fn parse_stat(line: &str) -> Option<Stat> {
        let (_, rest) = line.rsplit_once(')')?;
        let mut fields = rest.split_ascii_whitespace();
        let state = *fields.next()?.as_bytes().first()?;
        let ppid = fields.next()?.parse().ok()?;
        // Field 22, the 20th after the name: state and ppid are taken, so 17 more go before it.
        let start = fields.nth(17)?.parse().ok()?;
        Some(Stat { state, ppid, start })
    }

    /// What `/proc/<pid>/stat` says of `pid`, when it is there and reads.
    pub(crate) fn stat(pid: u32) -> Option<Stat> {
        parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// Whether `pid` still names the process that started at `start`, and it hasn't exited.
    pub(crate) fn alive(pid: u32, start: u64) -> bool {
        stat(pid).is_some_and(|stat| stat.start == start && !matches!(stat.state, b'Z' | b'X'))
    }

    /// Every live descendant of `root`, as its pid and start time, `root` left out: children, theirs and so on,
    /// a descendant that left `root`'s group or session included. One whose parent already exited was handed to
    /// another parent and isn't found, so the caller takes this while `root` is up.
    pub(crate) fn snapshot_descendants(root: u32) -> Vec<(u32, u64)> {
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut children: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some(stat) = stat(pid).filter(|stat| !matches!(stat.state, b'Z' | b'X')) {
                children
                    .entry(stat.ppid)
                    .or_default()
                    .push((pid, stat.start));
            }
        }
        let mut found = Vec::new();
        let mut seen = HashSet::from([root]);
        let mut next = VecDeque::from([root]);
        while let Some(parent) = next.pop_front() {
            for &(pid, start) in children.get(&parent).into_iter().flatten() {
                if seen.insert(pid) {
                    found.push((pid, start));
                    next.push_back(pid);
                }
            }
        }
        found
    }

    /// Send `signal` to each descendant whose pid still names the process the snapshot saw.
    pub(crate) fn kill_verified(descendants: &[(u32, u64)], signal: libc::c_int) {
        for &(pid, start) in descendants {
            signal_verified(pid, start, signal);
        }
    }

    /// End `descendants`: when `graceful`, a SIGTERM and a short bound to exit first; then a SIGKILL to each
    /// still alive.
    pub(crate) fn teardown_descendants(descendants: &[(u32, u64)], graceful: bool) {
        if descendants.is_empty() {
            return;
        }
        if graceful {
            kill_verified(descendants, libc::SIGTERM);
            let deadline = Instant::now() + TERM_GRACE;
            while Instant::now() < deadline
                && descendants.iter().any(|&(pid, start)| alive(pid, start))
            {
                thread::sleep(POLL);
            }
        }
        kill_verified(descendants, libc::SIGKILL);
    }

    /// Signal `pid` only while it is the process that started at `start`. A pidfd taken first pins the process,
    /// so the check and the signal name the same one; without pidfds (Linux before 5.3, or blocked), a plain
    /// `kill` after the check.
    fn signal_verified(pid: u32, start: u64, signal: libc::c_int) -> bool {
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw <= 0 {
            return false;
        }
        // SAFETY: pidfd_open takes two integers and touches no memory of ours.
        let fd =
            RawFd::try_from(unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) }).unwrap_or(-1);
        if fd < 0 {
            // Only a kernel without pidfds, or one that blocks them, gets the plain kill; ESRCH or any other error
            // means there is nothing safe to signal.
            let unsupported = matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOSYS | libc::EPERM | libc::EACCES)
            );
            // SAFETY: kill takes two integers and touches no memory of ours.
            return unsupported && alive(pid, start) && unsafe { libc::kill(raw, signal) } == 0;
        }
        // SAFETY: pidfd_open returned a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if !alive(pid, start) {
            return false;
        }
        // SAFETY: pidfd_send_signal reads only the descriptor the OwnedFd keeps open, with no siginfo.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            ) == 0
        }
    }
}

/// Off Linux: no cgroups and no `/proc` to walk, so only the process group ends a child's subtree.
#[cfg(all(unix, not(target_os = "linux")))]
mod fallback {
    /// No cgroup off Linux: [`CgroupLeaf::create`] is always [`None`].
    pub(crate) struct CgroupLeaf;

    impl CgroupLeaf {
        pub(crate) fn create(_prefix: &str) -> Option<CgroupLeaf> {
            None
        }

        pub(crate) fn attach(&self, _pid: u32) -> bool {
            false
        }

        pub(crate) fn kill(&self) {}

        pub(crate) fn kill_and_remove(&mut self) {}
    }

    pub(crate) fn snapshot_descendants(_root: u32) -> Vec<(u32, u64)> {
        Vec::new()
    }

    pub(crate) fn teardown_descendants(_descendants: &[(u32, u64)], _graceful: bool) {}
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::{alive, stat};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::linux::{Stat, leaf_name, parse_stat, stat};

    /// The prefix leads the name, and one that would name another folder than a child of the cgroup names none.
    #[test]
    fn a_leafs_name_starts_with_its_prefix_and_stays_in_its_folder() {
        assert_eq!(leaf_name("agent-", 42, 7).as_deref(), Some("agent-42-7"));
        assert_eq!(leaf_name("", 42, 7).as_deref(), Some("42-7"));
        for prefix in ["/abs-", "../up-", "a/b-"] {
            assert_eq!(leaf_name(prefix, 42, 7), None, "{prefix}");
        }
    }

    /// The fields after the command name are counted from its last `)`, so a name holding spaces and
    /// parentheses reads the same: state is field 3, the parent field 4 and the start time field 22.
    #[test]
    fn a_stat_line_is_read_past_a_name_with_spaces_and_parentheses() {
        let tail = "S 77 1234 1234 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 200";
        for name in ["(sleep)", "((my ) weird (proc))", "( )", "())"] {
            let line = format!("1234 {name} {tail}\n");
            assert_eq!(
                parse_stat(&line),
                Some(Stat {
                    state: b'S',
                    ppid: 77,
                    start: 987_654
                }),
                "{line}"
            );
        }
        assert_eq!(
            parse_stat("1234 (cut) S 77 1 2"),
            None,
            "a line cut short reads as nothing"
        );
        assert_eq!(parse_stat("no name here"), None);
    }

    /// The twin, on a live process: a child's parent is this process, and its start time is a fixed number.
    #[test]
    fn a_live_childs_stat_names_this_process_as_its_parent() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("sh starts");
        let read = stat(child.id()).expect("its stat");
        assert_eq!(read.ppid, std::process::id());
        assert_eq!(stat(child.id()).map(|again| again.start), Some(read.start));
        let _ = child.kill();
        let _ = child.wait();
    }
}
