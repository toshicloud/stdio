# toshicloud/stdio

Supervised Unix stdio child process and subtree lifecycle management in Rust.

| Crate | What it is |
| --- | --- |
| [`toshi-stdio-process`](crates/toshi-stdio-process) | Start a child, talk to it line by line within deadlines, and end it with everything it started |

A program that runs helpers over stdin and stdout (a language server, a tool server, an agent binary) has to handle
the ones that hang, flood, ignore their end of input, or leave processes of their own behind. This crate bounds every
wait on the child and ends its whole subtree at the teardown:

- **Process group.** Each child leads a group of its own, killed while its leader is still unreaped, so the group's id
  can't have passed to another process.
- **cgroup v2.** On Linux, where the parent's cgroup is delegated to it, each child gets a private leaf, and
  `cgroup.kill` ends what is in it, processes that left the group and the session included.
- **`/proc` subtree.** On Linux, the child's descendants are found by walking `/proc` and signalled only while their
  pid and start time both still match, through a pidfd where the system has them.
- **`PR_SET_PDEATHSIG`.** On Linux, a child gets a SIGKILL when its parent dies, however the parent dies.

## Platforms

| | Linux | macOS and other Unix |
| --- | --- | --- |
| Bounded line I/O, stderr tail, grace, reaping | yes | yes |
| Process group kill | yes | yes |
| cgroup v2 leaf | where delegated, Linux 5.14 or later | no |
| `/proc` subtree walk | yes | no |
| Child dies with its parent | yes | no |

Outside Linux, a descendant that calls `setsid` outlives the teardown, and a parent killed by SIGKILL leaves its child
running until the child sees its stdin end.

## Development

```sh
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo clippy --workspace --all-targets -- -D warnings
```

One test needs a delegated cgroup, so it is ignored by default. On a systemd machine:

```sh
systemd-run --user --scope -p Delegate=yes cargo test -p toshi-stdio-process -- --ignored
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
