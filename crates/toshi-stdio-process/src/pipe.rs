//! Reading a child's pipe that must not be waited on past the child's own end.

use std::collections::VecDeque;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::STDERR_TAIL;
#[cfg(unix)]
use crate::unix;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Read a child's stderr until it ends, or, through a [`Stoppable`] once the child is down, until it has what the
/// pipe already holds, keeping only its last [`STDERR_TAIL`] bytes in `tail`.
pub fn drain(tail: &Mutex<VecDeque<u8>>, mut stderr: impl Read) {
    let mut chunk = [0u8; 8192];
    while let Ok(n) = stderr.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let mut tail = lock(tail);
        tail.extend(&chunk[..n]);
        let over = tail.len().saturating_sub(STDERR_TAIL);
        tail.drain(..over);
    }
}

/// A stderr tail as text, a byte that isn't UTF-8 replaced.
pub fn tail_text(tail: &Mutex<VecDeque<u8>>) -> String {
    let tail = lock(tail);
    let (front, back) = tail.as_slices();
    String::from_utf8_lossy(&[front, back].concat()).into_owned()
}

/// A child's stdout or stderr, read as if it blocked, until the child goes down (`down`, with `woken` hung up).
/// Then it reads only what the pipe already holds, without waiting and at most `after_down` more bytes, and
/// ends: a process outside the group can keep a pipe from ever emptying. On unix `inner` must be non-blocking
/// ([`set_nonblocking`](crate::unix::set_nonblocking)). Elsewhere a read can't be made not to wait, so once the
/// child is down it ends at once.
pub struct Stoppable<'a, R> {
    /// The pipe.
    pub inner: R,
    /// Whether the child is down. Set it before the write end of `woken` is dropped.
    pub down: &'a AtomicBool,
    /// The wake pipe's read end, polled beside every wait on `inner`.
    pub woken: &'a io::PipeReader,
    /// How many more bytes it may read once the child is down.
    pub after_down: usize,
}

#[cfg(unix)]
impl<R: Read + AsFd> Read for Stoppable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.down.load(Ordering::SeqCst) {
                // The pipe is non-blocking: this takes what it holds now, and an empty pipe ends the read.
                let room = buf.len().min(self.after_down);
                if room == 0 {
                    return Ok(0);
                }
                return match self.inner.read(&mut buf[..room]) {
                    Ok(n) => {
                        self.after_down -= n;
                        Ok(n)
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
            }
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    unix::wait(self.inner.as_fd(), libc::POLLIN, self.woken.as_fd(), None);
                }
                other => return other,
            }
        }
    }
}

#[cfg(not(unix))]
impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.down.load(Ordering::SeqCst) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;

    /// Once the child is down, a pipe whose write end is still held is read for what it has, up to the bound, and
    /// then ends rather than waits.
    #[test]
    fn a_pipe_still_held_ends_at_its_bound_once_the_child_is_down() {
        for (after_down, kept) in [(1024, "last words"), (4, "last"), (0, "")] {
            let (inner, mut held) = io::pipe().expect("a pipe");
            unix::set_nonblocking(inner.as_fd()).expect("non-blocking");
            held.write_all(b"last words").expect("the pipe takes it");
            let (woken, wake) = io::pipe().expect("a pipe");
            let down = AtomicBool::new(true);
            drop(wake);
            let tail = Mutex::new(VecDeque::new());
            drain(
                &tail,
                Stoppable {
                    inner,
                    down: &down,
                    woken: &woken,
                    after_down,
                },
            );
            assert_eq!(tail_text(&tail), kept, "after_down {after_down}");
            drop(held);
        }
    }

    #[test]
    fn a_tail_keeps_only_the_last_bytes() {
        let mut written = vec![b'a'; STDERR_TAIL];
        written.extend_from_slice(b"the end");
        let tail = Mutex::new(VecDeque::new());
        drain(&tail, &written[..]);
        let text = tail_text(&tail);
        assert_eq!(text.len(), STDERR_TAIL);
        assert!(text.ends_with("athe end"));
    }
}
