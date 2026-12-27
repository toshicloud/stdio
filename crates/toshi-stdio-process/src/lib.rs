//! Supervised stdio child processes on Unix: start one, talk to it line by line within deadlines, and end it with
//! everything it started.
//!
//! [`StdioChild`] is the whole of it for most callers. It starts the program a [`StdioSpec`] names, in a process
//! group of its own and with only the environment the spec gives it, and holds its stdin and stdout as one line
//! stream whose every wait has a bound. Closing or dropping it ends the child's subtree:
//!
//! | Layer | Linux | macOS and other Unix |
//! | --- | --- | --- |
//! | The process group is killed while its leader is unreaped | yes | yes |
//! | A private cgroup v2 leaf is killed with `cgroup.kill` | where the cgroup is delegated | no |
//! | Descendants found in `/proc` are signalled, each checked by pid and start time | yes | no |
//! | The child dies with its parent (`PR_SET_PDEATHSIG`) | yes | no |
//!
//! So elsewhere than Linux a descendant that leaves the group (`setsid`) outlives the teardown, and a parent that is
//! killed leaves its child running until the child sees its stdin end.
//!
//! ```
//! # #[cfg(unix)]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::collections::BTreeMap;
//! use std::time::Duration;
//! use toshi_stdio_process::{StdioChild, StdioSpec};
//!
//! let mut child = StdioChild::start(&StdioSpec {
//!     env: BTreeMap::from([("LANG".to_owned(), "C".to_owned())]),
//!     ..StdioSpec::new("cat")
//! })?;
//! child.send(b"hello\n", Duration::from_secs(5))?;
//! assert_eq!(child.recv(Duration::from_secs(5))?, Some(b"hello".to_vec()));
//! assert!(child.close().success());
//! # Ok(())
//! # }
//! # #[cfg(not(unix))]
//! # fn main() {}
//! ```
//!
//! The parts it is made of are public for a caller that runs its own protocol loop over a [`std::process::Child`]:
//! [`command`] resolves a program and builds its piped command, [`pipe`] reads a pipe that must not outlive its
//! child, and `unix` (on Unix) has the calls std has no form of.
//!
//! `unsafe` code is confined to the `unix` module and the private subtree module; the rest of the crate denies it.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod command;
pub mod pipe;
#[cfg(unix)]
mod stdio;
#[cfg(unix)]
#[allow(unsafe_code)]
mod subtree;
#[cfg(unix)]
#[allow(unsafe_code)]
pub mod unix;

#[cfg(unix)]
pub use stdio::{
    DEFAULT_CGROUP_PREFIX, Exit, STDIO_GRACE, STDIO_MAX_LINE, StartError, StdioChild, StdioError,
    StdioSpec, StdioWaker,
};

/// How much of a child's stderr is kept as its tail: the last 16 KiB.
pub const STDERR_TAIL: usize = 16 * 1024;

/// The most of a child's stderr read once the child is down, without waiting: what the pipe already holds, so a
/// crash keeps the last lines it wrote, up to 1 MiB, Linux's largest pipe by default, so a pipe kept full from
/// outside the group still ends. A buffer size, not a refusal.
pub const STDERR_AFTER_DOWN: usize = 1 << 20;

/// The most room a line buffer keeps between lines, 64 KiB; a longer line's room is given back. A buffer size, not a
/// refusal.
pub const LINE_KEEP: usize = 64 * 1024;
