# toshi-stdio-process

Supervised stdio child processes on Unix: start one, talk to it line by line within deadlines, and end it with
everything it started. The only dependency is `libc`.

```rust
use std::collections::BTreeMap;
use std::time::Duration;
use toshi_stdio_process::{StdioChild, StdioSpec};

let mut child = StdioChild::start(&StdioSpec {
    args: vec!["--stdio".to_owned()],
    env: BTreeMap::from([("LANG".to_owned(), "C".to_owned())]),
    ..StdioSpec::new("my-server")
})?;
child.send(b"{\"id\":1}\n", Duration::from_secs(5))?;
if let Some(line) = child.recv(Duration::from_secs(30))? {
    println!("{}", String::from_utf8_lossy(&line));
}
let exit = child.close();
println!("{exit}");
```

## The child

`StdioSpec` holds what to start and its bounds. `StdioSpec::new(program)` fills in the defaults.

| Field | Default | |
| --- | --- | --- |
| `program`, `args` | | An absolute path, or a bare name found on the parent's `PATH`; never a relative path |
| `env` | empty | The child's whole environment; nothing is inherited |
| `strip_env` | empty | Names the child never gets, even when `env` holds them |
| `cwd` | the parent's | An absolute folder |
| `max_line` | 16 MiB | The longest stdout line; a longer one ends the child |
| `grace` | 2 s | How long the child has to exit once its stdin is closed |
| `cgroup_prefix` | `stdio-proc-` | What the name of its cgroup v2 leaf starts with |

`send` and `recv` each take a deadline, and a `StdioWaker` cuts a `recv` short from another thread. Stderr is drained
on its own thread into a 16 KiB tail, so a full pipe never blocks the child.

## The teardown

`close`, or dropping the `StdioChild`:

1. notes the child's descendants from `/proc`, each by pid and start time (Linux);
2. closes stdin and gives the child its `grace` to exit;
3. kills its process group, while the child is unreaped and the group's id is still its own;
4. kills and removes its cgroup v2 leaf, when it has one (Linux);
5. ends each noted descendant still alive under the same pid and start time: SIGTERM and a short wait when the child
   exited in time, then SIGKILL (Linux);
6. reaps the child.

`kill` does the same with no grace. On Linux the child also has `PR_SET_PDEATHSIG` set to SIGKILL. That signal follows
the *thread* that forked the child, so every child is spawned from one thread that lives as long as the process, and a
child outlives the thread that called `start`.

## Platform notes

**Linux.** The cgroup leaf needs cgroup v2, a cgroup delegated to the parent (as in a systemd unit with
`Delegate=yes`) and Linux 5.14 for `cgroup.kill`. Without it the group kill and the `/proc` walk still apply, and what
they miss is a process that left the group and whose own parent has already exited.

**macOS and other Unix.** Only the process group is killed. A descendant that calls `setsid` outlives the teardown,
and a parent killed by SIGKILL leaves its child running until the child sees its stdin end.

**Elsewhere** the crate builds, without `StdioChild` and the `unix` module.

## Building blocks

For a caller that runs its own protocol loop over a `std::process::Child`:

- `command`: `resolve` a program on the parent's `PATH`, and build its `piped` command;
- `pipe`: `Stoppable`, a pipe reader that ends when the child goes down, and `drain`, a bounded tail;
- `unix`: `kill_group`, `exited` and `wait_exit` (which leave the child unreaped), `set_nonblocking`, and `poll` with
  a deadline and a wake pipe.

`unsafe` code is confined to the `unix` module and the private subtree module, each block with its `SAFETY` comment.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
