//! The stdout line buffer: its cursor over the lines one read brought, the partial line it keeps for the next read,
//! and its bounds, against real `/bin/sh` children.

use super::tests::sh;
use super::*;

const WAIT: Duration = Duration::from_secs(10);

fn start(script: &str, max_line: usize) -> StdioChild {
    StdioChild::start(&StdioSpec {
        max_line,
        ..sh(script)
    })
    .expect("it starts")
}

/// The next line, which must come within [`WAIT`].
fn line(child: &mut StdioChild) -> Vec<u8> {
    child
        .recv(WAIT)
        .expect("it reads")
        .expect("a line within the wait")
}

/// Let the child's `read -r go` past, once nothing it wrote before is left unread.
fn go(child: &mut StdioChild) {
    assert_eq!(
        child.recv(Duration::from_millis(50)).expect("it reads"),
        None,
        "the line isn't whole yet"
    );
    child.send(b"go\n", WAIT).expect("it takes the line");
}

/// The buffer is empty, its cursor back at the start and its memory within [`LINE_KEEP`].
fn assert_reset(child: &StdioChild) {
    assert_eq!((child.buffer.len(), child.cursor, child.scanned), (0, 0, 0));
    assert!(
        child.buffer.capacity() <= LINE_KEEP,
        "it kept {} bytes",
        child.buffer.capacity()
    );
}

#[test]
fn lines_from_one_read_move_the_cursor_and_the_last_one_resets_it() {
    let mut child = start(
        "printf 'one\\n\\nthree\\r\\nfour\\n'; read -r go",
        STDIO_MAX_LINE,
    );
    assert_eq!(line(&mut child), b"one");
    let held = child.buffer.len();
    assert_eq!(
        (held, child.cursor),
        (b"one\n\nthree\r\nfour\n".len(), 4),
        "one read brought every line"
    );
    assert_eq!(line(&mut child), b"", "an empty line is a line");
    assert_eq!(
        (child.buffer.len(), child.cursor),
        (held, 5),
        "the bytes after a line aren't moved"
    );
    assert_eq!(line(&mut child), b"three\r", "only the newline is left out");
    assert_eq!((child.buffer.len(), child.cursor), (held, 12));
    assert_eq!(line(&mut child), b"four");
    assert_reset(&child);
}

#[test]
fn a_character_split_across_reads_is_whole_in_its_line() {
    // U+20AC is e2 82 ac: its first byte ends one read, after a whole line, and the rest starts the next.
    let mut child = start(
        "printf 'first\\nprice \\342'; read -r go; printf '\\202\\254 5\\nlast\\n'; read -r go",
        STDIO_MAX_LINE,
    );
    assert_eq!(line(&mut child), b"first");
    go(&mut child);
    assert_eq!(
        String::from_utf8(line(&mut child)).expect("whole characters"),
        "price \u{20ac} 5"
    );
    assert_eq!(line(&mut child), b"last");
    assert_reset(&child);
}

#[test]
fn bytes_that_are_no_utf8_pass_as_they_are() {
    let mut child = start("printf 'a\\377\\000b\\nnext\\n'", STDIO_MAX_LINE);
    assert_eq!(line(&mut child), b"a\xff\x00b");
    assert_eq!(line(&mut child), b"next");
}

#[test]
fn the_bound_is_each_lines_own_in_one_read_and_across_two() {
    for (script, split) in [
        (
            "printf 'ab\\n12345678\\n'; printf '123456789\\n'; exec sleep 60",
            false,
        ),
        (
            "printf 'ab\\n1234'; read -r go; printf '5678\\n12345'; read -r go; printf '6789\\n'; exec sleep 60",
            true,
        ),
    ] {
        let mut child = start(script, 8);
        assert_eq!(line(&mut child), b"ab");
        if split {
            go(&mut child);
        }
        assert_eq!(
            line(&mut child),
            b"12345678",
            "a line of max_line bytes is a line, split: {split}"
        );
        if split {
            go(&mut child);
        }
        let over = child.recv(WAIT);
        assert!(
            matches!(over, Err(StdioError::TooLong { limit: 8 })),
            "split {split}: {over:?}"
        );
        assert_eq!(
            (child.buffer.capacity(), child.cursor, child.scanned),
            (0, 0, 0)
        );
        assert!(
            matches!(child.recv(WAIT), Err(StdioError::Closed)),
            "the child is ended"
        );
    }
}

#[test]
fn the_end_of_stdout_returns_a_last_line_with_or_without_its_newline_once() {
    for (script, last) in [
        ("printf 'one\\ntwo\\n'", &b"two"[..]),
        ("printf 'one\\ntwo'", b"two"),
        ("printf 'one\\ntwo\\r'", b"two\r"),
    ] {
        let mut child = start(script, STDIO_MAX_LINE);
        assert_eq!(line(&mut child), b"one");
        assert_eq!(line(&mut child), last, "{script}");
        assert!(
            matches!(child.recv(WAIT), Err(StdioError::Closed)),
            "{script}"
        );
        assert_reset(&child);
    }
}

#[test]
fn many_short_lines_reuse_a_bounded_buffer() {
    let mut child = start(
        "i=0; while [ $i -lt 20000 ]; do echo \"line $i of many short ones\"; i=$((i+1)); done",
        STDIO_MAX_LINE,
    );
    let mut most = 0;
    for i in 0..20_000 {
        assert_eq!(
            line(&mut child),
            format!("line {i} of many short ones").into_bytes()
        );
        assert!(child.cursor <= child.scanned && child.scanned <= child.buffer.len());
        most = most.max(child.buffer.capacity());
    }
    // A partial line ahead of a whole read is the most it holds, which a doubling may round up.
    assert!(
        most <= 2 * (CHUNK + LINE_KEEP),
        "the buffer grew to {most} bytes"
    );
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
    assert_reset(&child);
}

#[test]
fn a_line_longer_than_a_read_leaves_what_follows_it_in_a_small_buffer() {
    let long = 3 * CHUNK + 7;
    let mut child = start(
        &format!("printf 'short\\n%0{long}d\\nafter\\nlast\\n' 0"),
        STDIO_MAX_LINE,
    );
    assert_eq!(line(&mut child), b"short");
    assert_eq!(line(&mut child), vec![b'0'; long]);
    assert!(
        child.buffer.capacity() <= LINE_KEEP,
        "the long line's buffer isn't kept: {}",
        child.buffer.capacity()
    );
    assert_eq!(line(&mut child), b"after");
    assert_eq!(line(&mut child), b"last");
    assert!(matches!(child.recv(WAIT), Err(StdioError::Closed)));
}
