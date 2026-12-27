//! A streaming stdio child: one program started for a caller that speaks its own line protocol on the child's
//! stdin and stdout.
//!
//! [`StdioChild::start`] starts a [`StdioSpec`]. **The environment** is cleared and holds the spec's `env` alone,
//! never the parent's own variables, which may hold keys, and never one the spec's `strip_env` names. **The program** is found before the spawn, never through
//! the child's `PATH`: an absolute path as it is, a bare name on the parent's `PATH` (absolute entries only), and
//! a relative path with a separator not at all. The folder it runs in, when the spec names one, is absolute. The
//! child leads a process group of its own.
//!
//! **No wait on it is unbounded.** The parent's ends of the pipes are non-blocking, and every wait the caller makes
//! on one is a `poll` with a deadline: [`StdioChild::send`] writes one line within its `within`, and
//! [`StdioChild::recv`] takes the next stdout line within its `wait`. A stdout line longer than the spec's
//! `max_line` is never buffered past it. Its stderr is read as it comes, on a thread of its own, into a bounded
//! tail ([`StdioChild::stderr_tail`]), so a full pipe never blocks the child.
//!
//! **A broken bound ends the child.** A line over `max_line` ([`StdioError::TooLong`]) or a write that can't
//! finish within its wait ([`StdioError::Stalled`], whose line may be half written) kills the child's group at
//! once; every later read or write then fails [`StdioError::Closed`].
//!
//! **Teardown** ([`StdioChild::close`], or the drop): the child's descendants are noted, each by its pid and
//! start time; stdin is closed, so the child sees its end of input; the child gets the spec's `grace` to exit;
//! then its whole subtree is ended (`crate::subtree`): its group is killed (what is left of it when the child
//! exited in time, and the child with it when it didn't), on Linux its private cgroup leaf, when the parent's
//! cgroup is delegated, is killed and removed, and each noted descendant still alive under the same pid and start
//! time, one that left the group and the session (`setsid`) included, gets a SIGTERM and a short bound when the
//! child exited in time, then a SIGKILL. The child is reaped last. The stderr thread then reads what its pipe
//! already holds, without waiting, and ends. So the drop waits at most the grace, that short bound and the reap,
//! and leaves no zombie behind. On Linux a child also dies with the parent (`PR_SET_PDEATHSIG`).
//!
//! Not here: whether the program may be started at all, and confinement. Each is the caller's, before
//! [`StdioChild::start`].

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::command::{Unresolved, piped, resolve};
use crate::pipe::{Stoppable, drain, tail_text};
use crate::subtree::{self, CgroupLeaf};
use crate::{LINE_KEEP, STDERR_AFTER_DOWN, unix};

/// The longest stdout line a [`StdioSpec`] allows by default, its newline left out: 16 MiB.
pub const STDIO_MAX_LINE: usize = 16 << 20;

/// How long a [`StdioSpec`]'s child has by default, once its stdin is closed, to exit before it is killed.
pub const STDIO_GRACE: Duration = Duration::from_secs(2);

/// What a [`StdioSpec`]'s cgroup leaf is named by default, before the parent's pid and a counter.
pub const DEFAULT_CGROUP_PREFIX: &str = "stdio-proc-";

/// How often a teardown checks, within its grace, whether the child has exited.
const EXIT_CHECK: Duration = Duration::from_millis(5);

/// The most one read of the child's stdout takes at once.
const CHUNK: usize = 64 * 1024;

/// What to start: the program, its arguments and the whole of its environment, and the bounds it is held to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StdioSpec {
    /// An absolute path, or a bare name found on the parent's `PATH`.
    pub program: String,
    /// Its arguments, the program left out.
    pub args: Vec<String>,
    /// The child's whole environment: nothing of the parent's is added, `PATH` included.
    pub env: BTreeMap<String, String>,
    /// The variables the child never gets, even when `env` holds them, each by the exact name
    /// the child would read ([`piped`]).
    pub strip_env: Vec<String>,
    /// The absolute folder it runs in; the parent's when none.
    pub cwd: Option<PathBuf>,
    /// The longest stdout line, its newline left out, that [`StdioChild::recv`] returns.
    pub max_line: usize,
    /// How long the child has, once its stdin is closed, to exit before its group is killed.
    pub grace: Duration,
    /// What the name of the child's private cgroup v2 leaf starts with, on Linux; the parent's pid and a counter
    /// follow. One that can't start a folder's name (it holds a `/`) leaves the child without a leaf, as a cgroup
    /// that isn't delegated does.
    pub cgroup_prefix: String,
}

impl StdioSpec {
    /// `program` with no arguments, an empty environment, nothing stripped from it, the parent's folder,
    /// [`STDIO_MAX_LINE`], [`STDIO_GRACE`] and [`DEFAULT_CGROUP_PREFIX`].
    pub fn new(program: impl Into<String>) -> StdioSpec {
        StdioSpec {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            strip_env: Vec::new(),
            cwd: None,
            max_line: STDIO_MAX_LINE,
            grace: STDIO_GRACE,
            cgroup_prefix: DEFAULT_CGROUP_PREFIX.to_owned(),
        }
    }
}

/// Why a [`StdioChild`] didn't start.
#[derive(Debug)]
pub enum StartError {
    /// The program is the empty string.
    NoProgram,
    /// The program is a relative path with a separator (`bin/agent`, `./agent`).
    Relative {
        /// The program as the spec names it.
        program: String,
    },
    /// The program is a bare name that no absolute folder on the parent's `PATH` holds as an executable.
    NotFound {
        /// The program as the spec names it.
        program: String,
    },
    /// The folder to run in is a relative path.
    RelativeFolder {
        /// The folder as the spec names it.
        folder: PathBuf,
    },
    /// The OS refused to start it, or to set up its pipes.
    Io {
        /// The program as the spec names it.
        program: String,
        /// The OS's error.
        source: io::Error,
    },
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::NoProgram => write!(f, "the command names no program"),
            StartError::Relative { program } => {
                write!(
                    f,
                    "the command `{program}` is a relative path; give an absolute path or a bare name"
                )
            }
            StartError::NotFound { program } => {
                write!(f, "the command `{program}` is not on the parent's PATH")
            }
            StartError::RelativeFolder { folder } => {
                write!(f, "the folder `{}` is a relative path", folder.display())
            }
            StartError::Io { program, source } => {
                write!(f, "the command `{program}` didn't start: {source}")
            }
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StartError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Why a line couldn't be written to the child or read from it.
#[derive(Debug)]
pub enum StdioError {
    /// The child closed the stream, or it was ended: its stdout reached its end, its stdin's read end is closed,
    /// or a bound it broke ended it.
    Closed,
    /// A stdout line ran past the spec's `max_line`; the child is killed.
    TooLong {
        /// The bound it ran past, in bytes.
        limit: usize,
    },
    /// The child didn't take a line within the write's wait; the child is killed, since the line may be half
    /// written.
    Stalled,
    /// Another read or write error.
    Io(io::Error),
}

impl fmt::Display for StdioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StdioError::Closed => write!(f, "the child closed its stream"),
            StdioError::TooLong { limit } => {
                write!(f, "the child wrote a line over the {limit}-byte bound")
            }
            StdioError::Stalled => write!(f, "the child didn't read its input in time"),
            StdioError::Io(error) => write!(f, "the child's pipe failed: {error}"),
        }
    }
}

impl std::error::Error for StdioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StdioError::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// How a [`StdioChild`] ended, and the last of its stderr.
#[derive(Debug)]
pub struct Exit {
    status: Option<ExitStatus>,
    killed: bool,
    stderr: String,
}

impl Exit {
    /// Its exit code, when it exited rather than being ended by a signal.
    pub fn code(&self) -> Option<i32> {
        self.status.and_then(|status| status.code())
    }

    /// The signal that ended it, when one did.
    pub fn signal(&self) -> Option<i32> {
        self.status.and_then(|status| status.signal())
    }

    /// Whether it exited with code 0, by itself.
    pub fn success(&self) -> bool {
        !self.killed && self.status.is_some_and(|status| status.success())
    }

    /// Whether the parent killed it: a broken bound, or no exit within the grace.
    pub fn killed(&self) -> bool {
        self.killed
    }

    /// The last [`STDERR_TAIL`](crate::STDERR_TAIL) bytes it wrote to stderr, as text.
    pub fn stderr_tail(&self) -> &str {
        &self.stderr
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.killed, self.code(), self.signal()) {
            (true, _, _) => write!(f, "the child was killed")?,
            (false, Some(code), _) => write!(f, "the child exited with status {code}")?,
            (false, None, Some(signal)) => write!(f, "the child was ended by signal {signal}")?,
            (false, None, None) => write!(f, "the child ended with no status")?,
        }
        match self.stderr.trim_end().lines().last() {
            Some(last) if !last.is_empty() => write!(f, ": {last}"),
            _ => Ok(()),
        }
    }
}

/// What the stderr thread shares with the [`StdioChild`] that started it.
struct Shared {
    /// Set when the child is down; the stderr thread then takes what its pipe holds and ends.
    down: AtomicBool,
    /// The wake pipe's read end, which hangs up when the [`StdioChild`] drops its write end.
    woken: io::PipeReader,
    tail: Mutex<VecDeque<u8>>,
}

/// A handle that cuts short a [`StdioChild::recv`] waiting on stdout, from any thread: the wait in progress,
/// or the next one when none is, returns [`None`] at once. Waking a child already dropped does nothing.
#[derive(Clone, Debug)]
pub struct StdioWaker {
    tx: Arc<io::PipeWriter>,
}

impl StdioWaker {
    /// Wake the child's `recv`. Best effort: a full pipe already holds a wake, and a closed one has no reader.
    pub fn wake(&self) {
        let _ = (&*self.tx).write(&[1u8]);
    }
}

/// A running child: its stdin and stdout as one line stream, its stderr as a bounded tail. Dropping it ends
/// the child as [`StdioChild::close`] does.
pub struct StdioChild {
    /// The child, until it is reaped.
    child: Option<Child>,
    pid: u32,
    /// Its stdin, until it is closed.
    stdin: Option<ChildStdin>,
    /// Its stdout, until it ends.
    stdout: Option<ChildStdout>,
    /// What stdout has sent, the lines returned since its last compaction included: never more than `max_line` + 1
    /// bytes.
    buffer: Vec<u8>,
    /// Where the pending bytes start in `buffer`: past the last line returned.
    cursor: usize,
    /// Where the bytes not searched for a newline yet start in `buffer`, never before `cursor`.
    scanned: usize,
    max_line: usize,
    grace: Duration,
    /// Whether the child has been killed.
    killed: bool,
    shared: Arc<Shared>,
    /// The wake pipe's write end; dropped when the child is down.
    wake: Option<io::PipeWriter>,
    /// The cancel pipe's read end, non-blocking: a byte in it ends the [`StdioChild::recv`] waiting.
    cancel_rx: io::PipeReader,
    /// The cancel pipe's write end, non-blocking, which each [`StdioWaker`] shares.
    cancel_tx: Arc<io::PipeWriter>,
    stderr: Option<JoinHandle<()>>,
    /// The child's private cgroup leaf, on Linux when the parent's cgroup is delegated, until it is removed.
    cgroup: Option<CgroupLeaf>,
}

impl StdioChild {
    /// Start `spec`'s program.
    ///
    /// # Errors
    ///
    /// [`StartError`] when its program or folder isn't one the parent starts, or the OS refused.
    pub fn start(spec: &StdioSpec) -> Result<StdioChild, StartError> {
        let program = spec.program.clone();
        if program.is_empty() {
            return Err(StartError::NoProgram);
        }
        let path = resolve(&program).map_err(|unresolved| match unresolved {
            Unresolved::Relative => StartError::Relative {
                program: program.clone(),
            },
            Unresolved::NotFound => StartError::NotFound {
                program: program.clone(),
            },
        })?;
        let mut command = piped(&path, &spec.args, &spec.env, &spec.strip_env);
        if let Some(folder) = &spec.cwd {
            if !folder.is_absolute() {
                return Err(StartError::RelativeFolder {
                    folder: folder.clone(),
                });
            }
            command.current_dir(folder);
        }
        let mut child = subtree::spawn(command).map_err(|source| StartError::Io {
            program: program.clone(),
            source,
        })?;
        let pid = child.id();
        // Moved in right after the spawn: what the child starts from then on is in the leaf.
        let cgroup = CgroupLeaf::create(&spec.cgroup_prefix).filter(|leaf| leaf.attach(pid));
        let fail = |child: &mut Child, source: io::Error| {
            let descendants = subtree::snapshot_descendants(pid);
            unix::kill_group(pid);
            if let Some(leaf) = &cgroup {
                leaf.kill();
            }
            subtree::teardown_descendants(&descendants, false);
            let _ = child.kill();
            let _ = child.wait();
            StartError::Io {
                program: program.clone(),
                source,
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(fail(
                &mut child,
                io::Error::other("the child's pipes are missing"),
            ));
        };
        let ready = [stdin.as_fd(), stdout.as_fd(), stderr.as_fd()]
            .into_iter()
            .try_for_each(unix::set_nonblocking)
            .and_then(|()| io::pipe())
            .and_then(|woke| {
                let cancel = io::pipe()?;
                unix::set_nonblocking(cancel.0.as_fd())?;
                unix::set_nonblocking(cancel.1.as_fd())?;
                Ok((woke, cancel))
            });
        let ((woken, wake), (cancel_rx, cancel_tx)) = match ready {
            Ok(pipe) => pipe,
            Err(source) => return Err(fail(&mut child, source)),
        };
        let shared = Arc::new(Shared {
            down: AtomicBool::new(false),
            woken,
            tail: Mutex::new(VecDeque::new()),
        });
        let drained = thread::Builder::new()
            .name("stdio-stderr".to_owned())
            .spawn({
                let shared = Arc::clone(&shared);
                move || {
                    let stderr = Stoppable {
                        inner: stderr,
                        down: &shared.down,
                        woken: &shared.woken,
                        after_down: STDERR_AFTER_DOWN,
                    };
                    drain(&shared.tail, stderr);
                }
            });
        let drained = match drained {
            Ok(handle) => handle,
            Err(source) => return Err(fail(&mut child, source)),
        };
        Ok(StdioChild {
            child: Some(child),
            pid,
            stdin: Some(stdin),
            stdout: Some(stdout),
            buffer: Vec::new(),
            cursor: 0,
            scanned: 0,
            max_line: spec.max_line,
            grace: spec.grace,
            killed: false,
            shared,
            wake: Some(wake),
            cancel_rx,
            cancel_tx: Arc::new(cancel_tx),
            stderr: Some(drained),
            cgroup,
        })
    }

    /// The child's process id, which is also its group's.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// A [`StdioWaker`] that cuts short this child's [`StdioChild::recv`] from another thread.
    pub fn waker(&self) -> StdioWaker {
        StdioWaker {
            tx: Arc::clone(&self.cancel_tx),
        }
    }

    /// Write `bytes` to the child's stdin, all of them, within `within`. A line's newline is the caller's.
    ///
    /// # Errors
    ///
    /// [`StdioError::Closed`] when stdin is closed, by either side; [`StdioError::Stalled`] when the child
    /// didn't take them in time, which kills it; [`StdioError::Io`] on another write error, which closes stdin.
    pub fn send(&mut self, bytes: &[u8], within: Duration) -> Result<(), StdioError> {
        let deadline = Instant::now().checked_add(within);
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(StdioError::Closed);
        };
        let mut rest = bytes;
        while !rest.is_empty() {
            match stdin.write(rest) {
                Ok(0) => {
                    self.stdin = None;
                    return Err(StdioError::Closed);
                }
                Ok(n) => rest = &rest[n..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        self.break_off();
                        return Err(StdioError::Stalled);
                    }
                    unix::ready(stdin.as_fd(), libc::POLLOUT, deadline);
                }
                Err(error) => {
                    self.stdin = None;
                    return Err(if error.kind() == io::ErrorKind::BrokenPipe {
                        StdioError::Closed
                    } else {
                        StdioError::Io(error)
                    });
                }
            }
        }
        Ok(())
    }

    /// The next stdout line, its newline left out, or [`None`] when none came within `wait` or a [`StdioWaker`]
    /// woke the wait. A last line the child ended without a newline is returned as one.
    ///
    /// # Errors
    ///
    /// [`StdioError::Closed`] once stdout has ended and every line it sent was returned;
    /// [`StdioError::TooLong`] for a line over the spec's `max_line`, which kills the child; [`StdioError::Io`]
    /// on another read error, which ends stdout.
    pub fn recv(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, StdioError> {
        let deadline = Instant::now().checked_add(wait);
        loop {
            if let Some(at) = self.buffer[self.scanned..]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                return Ok(Some(self.take(self.scanned + at - self.cursor, 1)));
            }
            self.scanned = self.buffer.len();
            // No line is left in the buffer: only a partial one, if any, is moved to its front, once a read.
            if self.cursor > 0 {
                self.compact();
            }
            if self.buffer.len() > self.max_line {
                self.break_off();
                return Err(StdioError::TooLong {
                    limit: self.max_line,
                });
            }
            let Some(stdout) = self.stdout.as_mut() else {
                if self.buffer.is_empty() {
                    return Err(StdioError::Closed);
                }
                return Ok(Some(self.take(self.buffer.len(), 0)));
            };
            // Never past one byte over the bound, so a line too long is never held whole. `start` is within the
            // bound here, checked above.
            let start = self.buffer.len();
            let room = (self.max_line - start).saturating_add(1).min(CHUNK);
            self.buffer.resize(start + room, 0);
            let read = stdout.read(&mut self.buffer[start..]);
            self.buffer.truncate(start + *read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) => self.stdout = None,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Ok(None);
                    }
                    if unix::ready_or_wake(
                        stdout.as_fd(),
                        libc::POLLIN,
                        self.cancel_rx.as_fd(),
                        deadline,
                    ) {
                        // Every wake taken, so the next wait doesn't end at once; the buffer is kept as it is.
                        let mut buf = [0u8; 64];
                        while matches!(self.cancel_rx.read(&mut buf), Ok(n) if n > 0) {}
                        return Ok(None);
                    }
                }
                Err(error) => {
                    self.stdout = None;
                    return Err(StdioError::Io(error));
                }
            }
        }
    }

    /// Close the child's stdin, so it sees its end of input, and keep reading what it writes.
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// The last [`STDERR_TAIL`](crate::STDERR_TAIL) bytes the child has written to stderr so far, as text.
    pub fn stderr_tail(&self) -> String {
        tail_text(&self.shared.tail)
    }

    /// End the child: close its stdin, give it the spec's grace to exit, kill its group, reap it.
    pub fn close(mut self) -> Exit {
        let grace = self.grace;
        self.end(grace)
    }

    /// End the child now: kill its group and reap it.
    pub fn kill(mut self) -> Exit {
        self.end(Duration::ZERO)
    }

    /// The next `len` pending bytes as a line, and `newline` more skipped after them. The bytes after the line stay
    /// where they are: only the cursor moves, so many short lines one read brought cost one copy each.
    fn take(&mut self, len: usize, newline: usize) -> Vec<u8> {
        let end = self.cursor + len;
        if self.cursor == 0 && len > LINE_KEEP {
            // A long line is the whole buffer but for the end of its last read: it leaves in the buffer it was read
            // into, and only that end is copied.
            let rest = self.buffer.split_off(end + newline);
            let mut line = std::mem::replace(&mut self.buffer, rest);
            line.truncate(len);
            self.scanned = 0;
            return line;
        }
        let line = self.buffer[self.cursor..end].to_vec();
        self.cursor = end + newline;
        self.scanned = self.cursor;
        if self.cursor == self.buffer.len() {
            self.compact();
        }
        line
    }

    /// Drop the bytes already returned from the front of the buffer, and the room past [`LINE_KEEP`] an earlier line
    /// grew it by when what is pending doesn't need it.
    fn compact(&mut self) {
        self.buffer.drain(..self.cursor);
        self.scanned -= self.cursor;
        self.cursor = 0;
        if self.buffer.capacity() > LINE_KEEP && self.buffer.len() <= LINE_KEEP {
            self.buffer.shrink_to(LINE_KEEP);
        }
    }

    /// The child broke a bound: kill its group now, and drop its stream, so every later read and write is
    /// `Closed`. It is reaped at the teardown, so its group's id stays its own until then.
    fn break_off(&mut self) {
        if let Some(child) = self.child.as_mut() {
            // Noted before the kill, while each descendant's parent is still the one it had.
            let descendants = subtree::snapshot_descendants(self.pid);
            unix::kill_group(self.pid);
            if let Some(leaf) = &self.cgroup {
                leaf.kill();
            }
            subtree::teardown_descendants(&descendants, false);
            let _ = child.kill();
            self.killed = true;
        }
        self.stdin = None;
        self.stdout = None;
        self.buffer = Vec::new();
        self.cursor = 0;
        self.scanned = 0;
    }

    /// The teardown: stdin closed, `grace` to exit, the group killed, the child reaped, the stderr thread ended.
    fn end(&mut self, grace: Duration) -> Exit {
        let mut status = None;
        if let Some(mut child) = self.child.take() {
            // Noted while the child is up: a descendant whose parent exits is handed to another parent, and no
            // later walk from the child finds it.
            let mut descendants = subtree::snapshot_descendants(self.pid);
            self.stdin = None;
            // No deadline when the grace runs past what the clock can name: then only the exit ends the wait.
            let deadline = Instant::now().checked_add(grace);
            while !unix::exited(self.pid) {
                let left = deadline.map_or(EXIT_CHECK, |deadline| {
                    deadline.saturating_duration_since(Instant::now())
                });
                if left.is_zero() {
                    self.killed = true;
                    break;
                }
                thread::sleep(left.min(EXIT_CHECK));
            }
            // Those it started within the grace, when it outlived it. One that exited has already lost its children
            // to another parent, and this finds none: its group and its leaf are what reach those.
            descendants.extend(subtree::snapshot_descendants(self.pid));
            descendants.sort_unstable();
            descendants.dedup();
            // The child is unreaped, so its group's id is still its own: this kills what is left of the group,
            // and the child too when it outlived its grace.
            unix::kill_group(self.pid);
            if let Some(mut leaf) = self.cgroup.take() {
                leaf.kill_and_remove();
            }
            // A descendant that left the group: a SIGTERM first when the child exited in time.
            subtree::teardown_descendants(&descendants, !self.killed && !grace.is_zero());
            status = child.wait().ok();
        }
        self.stdin = None;
        self.stdout = None;
        self.shared.down.store(true, Ordering::SeqCst);
        self.wake = None;
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
        Exit {
            status,
            killed: self.killed,
            stderr: self.stderr_tail(),
        }
    }
}

impl Drop for StdioChild {
    fn drop(&mut self) {
        let grace = self.grace;
        self.end(grace);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod line_tests;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Starts a grandchild that leaves the child's group and session, and writes its pid on the child's stdout.
    const ESCAPE: &str = "setsid /bin/sh -c 'echo $$; exec sleep 60' &";

    pub(super) fn sh(script: &str) -> StdioSpec {
        StdioSpec {
            args: vec!["-c".to_owned(), script.to_owned()],
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            grace: Duration::from_millis(200),
            ..StdioSpec::new("/bin/sh")
        }
    }

    /// [`sh`] with no cgroup leaf, which would end an escaped grandchild too and hide a walk that doesn't.
    fn leafless(script: &str) -> StdioSpec {
        StdioSpec {
            cgroup_prefix: "no/leaf-".to_owned(),
            ..sh(script)
        }
    }

    /// The escaped grandchild's pid and start time, read from the line it wrote; it is in neither the child's
    /// group nor its session.
    #[allow(unsafe_code)]
    fn escaped(child: &mut StdioChild) -> (u32, u64) {
        let line = child
            .recv(Duration::from_secs(10))
            .expect("it reads")
            .expect("the grandchild's pid");
        let pid: u32 = String::from_utf8(line)
            .expect("text")
            .trim()
            .parse()
            .expect("a pid");
        let start = subtree::stat(pid).expect("the grandchild is up").start;
        let (Ok(raw), Ok(leader)) = (
            libc::pid_t::try_from(pid),
            libc::pid_t::try_from(child.pid()),
        ) else {
            panic!("pids fit a pid_t");
        };
        // SAFETY: getpgid and getsid take an integer and touch no memory of ours.
        let (group, session) = unsafe { (libc::getpgid(raw), libc::getsid(raw)) };
        assert!(
            group != leader && session != leader,
            "the grandchild left the child's group and session"
        );
        (pid, start)
    }

    /// Whether the process `pid` that started at `start` is gone within a few seconds.
    fn gone(pid: u32, start: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while subtree::alive(pid, start) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// A grandchild that called `setsid` is out of reach of the group kill, and still ends with a child that
    /// outlived its grace.
    #[test]
    fn a_grandchild_that_left_the_session_ends_with_a_child_that_is_killed() {
        let mut child =
            StdioChild::start(&leafless(&format!("{ESCAPE}\nexec sleep 60"))).expect("it starts");
        let (pid, start) = escaped(&mut child);
        drop(child);
        assert!(
            gone(pid, start),
            "the escaped grandchild {pid} outlived the drop"
        );
    }

    /// The same when the child exits in time at its end of input and leaves the grandchild behind: it is ended,
    /// and the child's exit is still its own.
    #[test]
    fn a_grandchild_that_left_the_session_ends_with_a_child_that_exits_in_time() {
        let mut child = StdioChild::start(&leafless(&format!("{ESCAPE}\nread -r line\nexit 0")))
            .expect("it starts");
        let (pid, start) = escaped(&mut child);
        let exit = child.close();
        assert!(exit.success(), "the child exited by itself: {exit}");
        assert!(
            gone(pid, start),
            "the escaped grandchild {pid} outlived the close"
        );
    }

    /// The death signal is tied to the spawning thread on Linux: a child a short-lived thread started stays
    /// up, and answers, once that thread has ended.
    #[test]
    fn a_child_started_on_a_thread_that_ended_stays_up() {
        let echo = sh("while IFS= read -r line; do printf '%s\\n' \"$line\"; done");
        let mut child = thread::spawn(move || StdioChild::start(&echo).expect("it starts"))
            .join()
            .expect("the thread ends");
        // intentional: allow a delayed parent-death signal to kill the child before checking it survived.
        thread::sleep(Duration::from_millis(100));
        assert!(
            !unix::exited(child.pid()),
            "the child died with the thread that started it"
        );
        child
            .send(b"ping\n", Duration::from_secs(5))
            .expect("it takes the line");
        assert_eq!(
            child.recv(Duration::from_secs(10)).expect("it reads"),
            Some(b"ping".to_vec())
        );
        let exit = child.close();
        assert!(exit.success(), "{exit}");
    }

    const ECHO: &str = "while IFS= read -r line; do printf '%s\\n' \"$line\"; done";

    /// A wake from another thread ends a long `recv` at once, and the next `recv` reads stdout as before.
    #[test]
    fn a_wake_from_another_thread_ends_the_wait_at_once() {
        let mut child = StdioChild::start(&sh(ECHO)).expect("it starts");
        let waker = child.waker();
        let started = Instant::now();
        let woke = thread::spawn(move || {
            // intentional: give recv time to park; a wake before recv is a separate test.
            thread::sleep(Duration::from_millis(5));
            waker.wake();
        });
        assert_eq!(child.recv(Duration::from_secs(10)).expect("it reads"), None);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the wake took {:?}",
            started.elapsed()
        );
        woke.join().expect("the waking thread ends");
        child
            .send(b"ping\n", Duration::from_secs(5))
            .expect("it takes the line");
        assert_eq!(
            child.recv(Duration::from_secs(10)).expect("it reads"),
            Some(b"ping".to_vec())
        );
        assert!(child.close().success());
    }

    /// Wakes made before `recv` end its wait at once, all of them taken, so the next `recv` waits its whole
    /// time.
    #[test]
    fn wakes_before_the_wait_end_it_once_and_are_drained() {
        let mut child = StdioChild::start(&sh(ECHO)).expect("it starts");
        let waker = child.waker();
        waker.wake();
        waker.clone().wake();
        let started = Instant::now();
        assert_eq!(child.recv(Duration::from_secs(10)).expect("it reads"), None);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the wake took {:?}",
            started.elapsed()
        );
        let started = Instant::now();
        assert_eq!(
            child.recv(Duration::from_millis(100)).expect("it reads"),
            None
        );
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "the second wait ended early: {:?}",
            started.elapsed()
        );
        drop(child);
        waker.wake();
    }
}
