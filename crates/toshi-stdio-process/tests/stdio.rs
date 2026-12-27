//! The streaming stdio child against real `/bin/sh` children: its line stream, its exit and stderr, its
//! teardown's bounds, its cleared environment and its line cap.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use toshi_stdio_process::{StartError, StdioChild, StdioError, StdioSpec};

/// A `/bin/sh -c script` spec with `PATH` set for the script's own commands and a short grace.
fn sh(script: &str) -> StdioSpec {
    StdioSpec {
        args: vec!["-c".to_owned(), script.to_owned()],
        env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        grace: Duration::from_millis(500),
        ..StdioSpec::new("/bin/sh")
    }
}

const WAIT: Duration = Duration::from_secs(5);

/// The next line, which must come within [`WAIT`].
fn line(child: &mut StdioChild) -> Vec<u8> {
    child
        .recv(WAIT)
        .expect("a line, not an error")
        .expect("a line within the wait")
}

/// Whether `pid` has ended: no such process, or a zombie its new parent has yet to reap.
fn gone(pid: u32) -> bool {
    let pid = libc::pid_t::try_from(pid).expect("a pid");
    // SAFETY: kill with signal 0 only checks that the process exists; it touches no memory of ours.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z'))
    })
}

#[test]
fn lines_round_trip_both_ways_and_the_child_exits_zero_at_the_end_of_its_input() {
    // An NDJSON peer: one JSON answer per line it reads, and a last line once its stdin ends.
    let script = r#"while IFS= read -r line; do printf '{"echo":%s}\n' "$line"; done; printf '{"done":true}\n'"#;
    let mut child = StdioChild::start(&sh(script)).expect("sh starts");
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        r#"{"id":2,"text":"two words"}"#,
        "[1,2,3]",
    ];
    for request in requests {
        child
            .send(format!("{request}\n").as_bytes(), WAIT)
            .expect("the child reads its input");
    }
    for request in requests {
        assert_eq!(
            line(&mut child),
            format!("{{\"echo\":{request}}}").into_bytes(),
            "one answer a line"
        );
    }
    // Its stdin closed, the child sends its last line and ends its stream.
    child.close_stdin();
    assert!(matches!(
        child.send(b"late\n", WAIT),
        Err(StdioError::Closed)
    ));
    assert_eq!(line(&mut child), br#"{"done":true}"#);
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
    let exit = child.close();
    assert!(exit.success() && !exit.killed(), "{exit}");
    assert_eq!(exit.code(), Some(0));
}

#[test]
fn no_line_within_the_wait_is_none_and_a_last_line_without_a_newline_is_still_a_line() {
    let mut child = StdioChild::start(&sh("read -r go; printf 'no newline'")).expect("sh starts");
    let started = Instant::now();
    assert!(
        child
            .recv(Duration::from_millis(100))
            .expect("no error")
            .is_none(),
        "nothing yet"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "the wait is waited out"
    );
    child.send(b"go\n", WAIT).expect("the write");
    assert_eq!(line(&mut child), b"no newline");
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
}

#[test]
fn a_failing_child_reports_its_exit_code_and_its_stderr() {
    let mut child = StdioChild::start(&sh(
        "echo 'first' >&2; echo 'it broke: no such model' >&2; exit 3",
    ))
    .expect("sh starts");
    assert!(
        matches!(child.recv(WAIT), Err(StdioError::Closed)),
        "its stdout ends with nothing on it"
    );
    let exit = child.close();
    assert_eq!(exit.code(), Some(3));
    assert!(!exit.success() && !exit.killed());
    assert_eq!(exit.stderr_tail(), "first\nit broke: no such model\n");
    // The error a caller maps it to names the status and the last stderr line.
    assert_eq!(
        exit.to_string(),
        "the child exited with status 3: it broke: no such model"
    );
}

#[test]
fn a_child_that_ignores_its_end_of_input_is_killed_after_the_grace_with_its_group_and_reaped() {
    // It ignores SIGTERM and EOF alike, and starts a grandchild in its group that would outlive it.
    let mut child = StdioChild::start(&sh(
        "trap '' TERM HUP INT; sleep 1000 & echo $!; while :; do sleep 1; done",
    ))
    .expect("sh starts");
    let pid = child.pid();
    let grandchild: u32 = String::from_utf8(line(&mut child))
        .expect("text")
        .trim()
        .parse()
        .expect("its pid");
    let started = Instant::now();
    let exit = child.close();
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(500),
        "the grace is given: {took:?}"
    );
    assert!(
        took < Duration::from_secs(3),
        "the teardown is bounded: {took:?}"
    );
    assert!(exit.killed() && !exit.success(), "{exit}");
    assert_eq!(exit.signal(), Some(libc::SIGKILL));
    assert!(gone(pid), "the child is reaped");
    assert!(within(|| gone(grandchild)), "its group is killed with it");
}

#[test]
fn dropping_a_hanging_child_kills_and_reaps_it_within_the_grace() {
    let mut child = StdioChild::start(&StdioSpec {
        grace: Duration::from_millis(200),
        ..sh("trap '' TERM; echo up; while :; do sleep 1; done")
    })
    .expect("sh starts");
    assert_eq!(line(&mut child), b"up");
    let pid = child.pid();
    let started = Instant::now();
    drop(child);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the drop is bounded: {:?}",
        started.elapsed()
    );
    assert!(gone(pid), "the child is reaped, not left a zombie");
    let raw = libc::pid_t::try_from(pid).expect("a pid");
    // SAFETY: waitpid takes a null status pointer, so it writes to no memory of ours. The pid was reaped, so there is
    // no child left to wait on.
    let waited = unsafe { libc::waitpid(raw, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(waited, -1);
}

#[test]
fn a_child_that_exits_in_its_grace_is_not_killed() {
    // Long enough that a slow machine never meets it.
    let mut child = StdioChild::start(&StdioSpec {
        grace: WAIT,
        ..sh("cat >/dev/null; exit 0")
    })
    .expect("sh starts");
    child.send(b"some input\n", WAIT).expect("the write");
    let started = Instant::now();
    let exit = child.close();
    assert!(exit.success() && !exit.killed(), "{exit}");
    assert!(started.elapsed() < WAIT, "it doesn't wait out the grace");
}

#[test]
fn a_write_the_child_never_reads_stalls_within_its_wait_and_ends_the_child() {
    let mut child = StdioChild::start(&sh("sleep 1000")).expect("sh starts");
    let started = Instant::now();
    // More than a pipe holds, to a child that never reads.
    let result = child.send(&vec![b'x'; 4 << 20], Duration::from_millis(200));
    assert!(matches!(result, Err(StdioError::Stalled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        child.send(b"more\n", WAIT),
        Err(StdioError::Closed)
    ));
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
    assert!(child.kill().killed());
}

#[test]
fn the_child_gets_only_the_environment_it_is_given() {
    // The test process has variables of its own (cargo's, the runner's, `PATH`); the child must see none of them.
    let parent: Vec<(String, String)> = std::env::vars().collect();
    assert!(!parent.is_empty());
    // A bare name, found on the parent's PATH: the child itself has no PATH.
    let spec = StdioSpec {
        env: BTreeMap::from([(
            "STDIO_TEST_SECRET".to_owned(),
            "passed-on-purpose".to_owned(),
        )]),
        ..StdioSpec::new("env")
    };
    let mut child = StdioChild::start(&spec).expect("env is on the parent's PATH");
    let mut seen = Vec::new();
    while let Ok(Some(line)) = child.recv(WAIT) {
        seen.push(String::from_utf8(line).expect("text"));
    }
    assert_eq!(
        seen,
        ["STDIO_TEST_SECRET=passed-on-purpose"],
        "exactly what was passed, nothing of the parent's"
    );
    assert!(child.close().success());
}

#[test]
fn a_stripped_variable_never_reaches_the_child_even_when_passed() {
    let spec = StdioSpec {
        env: BTreeMap::from(
            ["KEPT", "RESERVED_A", "RESERVED_B"].map(|name| (name.to_owned(), "1".to_owned())),
        ),
        strip_env: vec!["RESERVED_A".to_owned(), "RESERVED_B".to_owned()],
        ..StdioSpec::new("env")
    };
    let mut child = StdioChild::start(&spec).expect("env starts");
    assert_eq!(line(&mut child), b"KEPT=1");
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
}

/// std joins a name and its value with `=` and lets a name hold one, so such a name reaches the child as another
/// variable. The names stripped are the ones the child would read.
#[test]
fn a_stripped_variable_is_not_smuggled_in_by_a_name_that_holds_an_equals_sign() {
    let env = [
        "RESERVED=1",
        "RESERVED=",
        "RESERVED",
        "RESERVED_NOT",
        "KEPT=1",
    ];
    let spec = StdioSpec {
        env: BTreeMap::from(env.map(|name| (name.to_owned(), "x".to_owned()))),
        strip_env: vec!["RESERVED".to_owned()],
        ..StdioSpec::new("env")
    };
    let mut child = StdioChild::start(&spec).expect("env starts");
    let mut seen = Vec::new();
    while let Ok(Some(line)) = child.recv(WAIT) {
        seen.push(String::from_utf8(line).expect("text"));
    }
    seen.sort_unstable();
    assert_eq!(seen, ["KEPT=1=x", "RESERVED_NOT=x"]);
}

/// A NUL would end the name early in the child, so nothing starts.
#[test]
fn a_variable_that_holds_a_nul_starts_no_child() {
    for (name, value) in [
        ("RESERVED\0", "x"),
        ("KEPT\0", "x"),
        ("KEPT", "x\0RESERVED=1"),
    ] {
        let spec = StdioSpec {
            env: BTreeMap::from([(name.to_owned(), value.to_owned())]),
            strip_env: vec!["RESERVED".to_owned()],
            ..StdioSpec::new("env")
        };
        let started = StdioChild::start(&spec).map(|child| child.pid());
        assert!(
            matches!(&started, Err(StartError::Io { source, .. }) if source.kind() == std::io::ErrorKind::InvalidInput),
            "{name:?}={value:?}: {started:?}"
        );
    }
}

#[test]
fn a_line_at_the_bound_passes_and_one_past_it_is_refused_and_ends_the_child() {
    let spec = |script: &str| StdioSpec {
        max_line: 1024,
        ..sh(script)
    };
    let mut child = StdioChild::start(&spec("printf '%01024d\\n' 0")).expect("sh starts");
    assert_eq!(
        line(&mut child),
        vec![b'0'; 1024],
        "a line of exactly max_line bytes is a line"
    );
    drop(child);

    // One that never ends: it is refused once it is a byte past the bound, never held whole.
    let mut child =
        StdioChild::start(&spec("while :; do printf '%04096d' 0; done")).expect("sh starts");
    assert!(matches!(
        child.recv(WAIT),
        Err(StdioError::TooLong { limit: 1024 })
    ));
    assert!(
        matches!(child.recv(WAIT), Err(StdioError::Closed)),
        "the child is ended"
    );
    assert!(matches!(child.send(b"x\n", WAIT), Err(StdioError::Closed)));
    let exit = child.close();
    assert!(exit.killed(), "{exit}");
}

#[test]
fn a_program_is_never_found_through_a_relative_path_or_folder() {
    assert!(matches!(
        StdioChild::start(&StdioSpec::new("")),
        Err(StartError::NoProgram)
    ));
    assert!(matches!(
        StdioChild::start(&StdioSpec::new("./agent")),
        Err(StartError::Relative { .. })
    ));
    assert!(matches!(
        StdioChild::start(&StdioSpec::new("bin/agent")),
        Err(StartError::Relative { .. })
    ));
    assert!(matches!(
        StdioChild::start(&StdioSpec::new("stdio-no-such-program")),
        Err(StartError::NotFound { .. })
    ));
    let relative = StdioSpec {
        cwd: Some("some/folder".into()),
        ..sh("true")
    };
    assert!(matches!(
        StdioChild::start(&relative),
        Err(StartError::RelativeFolder { .. })
    ));
    let absolute = StdioSpec {
        cwd: Some("/".into()),
        ..sh("pwd")
    };
    let mut child = StdioChild::start(&absolute).expect("sh starts in /");
    assert_eq!(line(&mut child), b"/");
}

/// A process whose own parent is gone, so no walk from the child finds it, still ends with the group it stayed in. The
/// child has no cgroup leaf here, which would end the process too and hide a group that isn't killed.
#[test]
fn an_orphan_left_in_the_group_ends_with_a_child_that_exits_in_time() {
    let spec = StdioSpec {
        cgroup_prefix: "no/leaf-".to_owned(),
        ..sh("( sleep 60 & echo $! ); read -r end; exit 0")
    };
    let mut child = StdioChild::start(&spec).expect("sh starts");
    let orphan: u32 = String::from_utf8(line(&mut child))
        .expect("text")
        .parse()
        .expect("its pid");
    assert!(!gone(orphan));
    let exit = child.close();
    assert!(exit.success(), "{exit}");
    assert!(
        within(|| gone(orphan)),
        "the orphan {orphan} outlived its group"
    );
}

/// The leaf is named by the spec's prefix, holds what the child starts, and is what ends an orphan: a process that
/// left the group and the session and whose parent is gone, so no walk from the child finds it. Without a leaf the
/// same orphan outlives the teardown.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a delegated cgroup v2; run it under `systemd-run --user --scope -p Delegate=yes`"]
fn the_cgroup_leaf_takes_the_specs_prefix_and_ends_an_orphan() {
    // The leaf holds the child once `start` returns, so the script waits for a line before it starts anything.
    let script = "read -r go; ( setsid /bin/sh -c 'echo $$; exec sleep 60' & ); echo ready; read -r end; exit 0";
    let orphan = |prefix: &str| {
        let spec = StdioSpec {
            cgroup_prefix: prefix.to_owned(),
            ..sh(script)
        };
        let mut child = StdioChild::start(&spec).expect("sh starts");
        child.send(b"go\n", WAIT).expect("the write");
        let mut lines =
            [line(&mut child), line(&mut child)].map(|line| String::from_utf8(line).expect("text"));
        lines.sort_unstable();
        let pid: u32 = lines[0]
            .parse()
            .expect("the orphan's pid sorts before `ready`");
        let group = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("its cgroup");
        let group = group
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .expect("a cgroup v2 path")
            .to_owned();
        assert!(child.close().success());
        (pid, group)
    };

    for prefix in ["custom-leaf-", toshi_stdio_process::DEFAULT_CGROUP_PREFIX] {
        let (pid, group) = orphan(prefix);
        let name = group.rsplit('/').next().expect("a name");
        assert!(
            name.starts_with(&format!("{prefix}{}-", std::process::id())),
            "the leaf is {group}"
        );
        assert!(within(|| gone(pid)), "the orphan ends with its leaf");
        assert!(
            !std::path::Path::new(&format!("/sys/fs/cgroup{group}")).exists(),
            "the leaf is removed"
        );
    }

    let (pid, group) = orphan("not/a-name-");
    assert!(!group.contains("a-name-"), "no leaf is made: {group}");
    assert!(!gone(pid), "nothing else reaches the orphan");
    // SAFETY: kill takes two integers and touches no memory of ours.
    unsafe { libc::kill(libc::pid_t::try_from(pid).expect("a pid"), libc::SIGKILL) };
}

/// The variable that makes [`a_parent_that_is_killed`] a parent rather than a test that does nothing.
#[cfg(target_os = "linux")]
const PARENT: &str = "STDIO_TEST_PARENT";

/// Not a test of its own: the parent [`a_child_dies_with_a_parent_that_is_killed`] runs and kills.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by a_child_dies_with_a_parent_that_is_killed"]
fn a_parent_that_is_killed() {
    if std::env::var_os(PARENT).is_none() {
        return;
    }
    let child = StdioChild::start(&sh("exec sleep 60")).expect("sh starts");
    println!("\nchild={}", child.pid());
    std::thread::sleep(Duration::from_secs(60));
}

/// A SIGKILL leaves the parent no teardown to run, and the child reads no end of input: only its death signal ends
/// it.
#[cfg(target_os = "linux")]
#[test]
fn a_child_dies_with_a_parent_that_is_killed() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let mut parent = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "--exact",
            "a_parent_that_is_killed",
            "--ignored",
            "--nocapture",
        ])
        .env(PARENT, "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("the parent starts");
    let pid: u32 = BufReader::new(parent.stdout.take().expect("its stdout"))
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("child=")?.parse().ok())
        .expect("the child's pid");
    assert!(!gone(pid), "the child is up while its parent is");
    parent.kill().expect("the kill");
    parent.wait().expect("the parent is reaped");
    assert!(within(|| gone(pid)), "the child {pid} outlived its parent");
}

/// Bounds no clock or buffer can hold are no bounds, not a panic: a grace past the clock's end waits for the exit.
#[test]
fn the_largest_grace_wait_and_line_bound_are_no_bound() {
    let spec = StdioSpec {
        grace: Duration::MAX,
        max_line: usize::MAX,
        ..sh("read -r line; echo \"$line\"; read -r end")
    };
    let mut child = StdioChild::start(&spec).expect("sh starts");
    child.send(b"hello\n", Duration::MAX).expect("the write");
    assert_eq!(
        child.recv(Duration::MAX).expect("it reads"),
        Some(b"hello".to_vec())
    );
    let exit = child.close();
    assert!(!exit.killed(), "{exit}");
    assert_eq!(
        exit.code(),
        Some(1),
        "its last read met the end of its input"
    );
}

/// Whether `check` holds within [`WAIT`], checked every few milliseconds.
fn within(check: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    check()
}
