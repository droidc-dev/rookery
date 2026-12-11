# Working in rookery (for agents)

This file is for coding agents (Claude Code reads it through `CLAUDE.md`). Read
[`CONTRIBUTING.md`](CONTRIBUTING.md) as well: its checks and pull-request rules apply to agents too.

## Agent working rules

These are mandatory.

Never install build output into / of the box (no `sudo cp -a ... /`, no unpackaged `make install`); builds that need installs run in a throwaway container (`host-spawn podman run --rm ...`). Don't reinstall or install build dependencies or packages on the box without asking; no sudo. Don't delete the ubuntu-2604-broken container and don't use `distrobox rm ubuntu-2604`. No `pkill -f`, no bare `git stash`, one heavy build at a time, don't prune worktrees. One driver per issue or PR.

## What that means in practice

- Start work on an issue only once it has the `approved` label, and only if no other session or
  person is already driving it or its PR.
- One issue per session and per PR. Work on a branch, never on `main`; `main` only changes through
  the merge queue, so leave merging to the maintainers (or to whoever was explicitly given it).
- If something you need is missing (a toolchain, a system package, a container image), ask, or run
  the build in a throwaway container. Don't install it on the box.

## Before you push

From the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some tests compare rookery against the host's real systemd (`systemctl show`, `busctl`) and skip
themselves inside containers. If you touch the static musl or Android builds, build them the way the
`musl` and `android` jobs in `.github/workflows/ci.yml` do, one build at a time.
