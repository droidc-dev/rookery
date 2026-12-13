# Contributing to rookery

rookery is the service manager droidc uses to run a guest's systemd units on Android without
cgroups or namespaces. It follows droidc's conventions (droidc-dev/droidc); where this file is
silent, do what droidc does.

## Picking up work

- Issues are triaged with `priority:`, `complexity:`, `risk:` and `area:` labels. Work starts once a
  maintainer adds the `approved` label, which is the go-ahead. Ask on the issue if you want to take
  one that isn't approved yet.
- One driver per issue or PR: if someone is already on it, coordinate there instead of opening a
  second PR.
- Security problems go through a private advisory, not an issue: see [SECURITY.md](SECURITY.md).

## Before you push

Run these from the repository root and fix what they report:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some tests compare rookery with the host's real systemd (`systemctl show`, `busctl`) and skip
themselves where no manager is reachable or inside containers. The differential test
(`crates/rookery/tests/differential.rs`) runs small cases under rookery and compares them with
traces recorded from real systemd, next to each case in `crates/rookery/tests/differential/`;
differences rookery is allowed to have are listed, each with its reason or issue, in
`allowed-differences` there. To record or re-check the systemd side, run it in a throwaway
container, never on the host:

```sh
podman build -t localhost/rookery-differential-systemd crates/rookery/tests/differential
ROOKERY_DIFF_SYSTEMD=1 cargo test -p rookery --test differential    # compare with the recordings
ROOKERY_DIFF_SYSTEMD=1 ROOKERY_DIFF_BLESS=1 cargo test -p rookery --test differential  # re-record
```

Inside a distrobox, set `ROOKERY_DIFF_PODMAN="distrobox-host-exec podman"`. The minimum supported Rust version is
1.85 (`rust-version` in `Cargo.toml`; the `msrv` job checks it).

CI (`.github/workflows/ci.yml`) also builds static musl binaries for x86_64 and aarch64 with
`cargo zigbuild`, cross-compiles for `aarch64-linux-android` and `x86_64-linux-android` with
`cargo ndk` (NDK r27c, API 26; the library, its binaries and its tests compile for both),
and runs `cargo deny check` against [`deny.toml`](deny.toml). If you
touch those builds or add a dependency, run the matching job's commands. CodeQL, OpenSSF Scorecard,
the PR title and workflow lint (`qa.yml`) and mutation testing on changed lines also run on PRs;
fuzzing, a full mutation run and the tests in an Android x86_64 emulator (report-only) are nightly; the first two file their findings as `nightly` issues.

## Pull requests

- The PR title must be a [Conventional Commit](https://www.conventionalcommits.org/en/v1.0.0/), such
  as `fix(runner): reap a service's orphans`. Squash merges use the title as the commit, and
  semantic-release reads it to choose the next version: `feat` is a minor release, `fix`, `perf`
  and `revert` a patch. Allowed types: build, chore, ci, docs, feat, fix, perf, refactor, revert,
  style, test.
- One issue per PR. Don't add unrelated fixes, even small ones; open or mention a separate issue.
- Before you start, check the open PRs for one that already fixes the same root cause. If several
  issues share one cause, fix it once and list every issue it closes (`Fixes #1, fixes #2`).
- For a tracking issue (one that lists several pieces of work), write `Part of #N` (or `Refs #N`),
  not `Fixes #N`, so it stays open until all of it is done.
- In a PR that adds tests for missed mutants, list which mutants each new test kills and which are
  still missed.
- Keep the PR a draft until CI passes.
- `main` only changes through the merge queue, so leave merging to the maintainers. Queue a PR with
  `gh pr merge --auto` (no `--squash`: the queue sets the method).

## Rules for the code

- Follow existing Linux standards wherever possible: systemd's documented unit semantics for what
  rookery implements, and the XDG Base Directory spec, FHS and LSB for paths.
- Never weaken a CI, lint or test gate to get a green run: don't skip, ignore or delete tests, don't
  add `#[allow]` to silence a lint without a reason in a comment, and don't flip `ENFORCE` in the
  workflows.
- Pin new GitHub Actions to a full commit SHA with the version in a comment, like the existing ones.
- New dependencies must pass `deny.toml`, and the engine stays dependency-light. Renovate handles
  version bumps, so don't bump unrelated dependencies in a PR.
- Add or update tests with every behaviour change.

## Releases

Releases are automatic: once `ci` passes on `main`, `release.yml` runs semantic-release, which tags
`vX.Y.Z` from the Conventional Commits since the last tag and publishes a GitHub release with notes
and static musl binaries (once the workspace has binaries). The version lives only in the tag; the
build stamps it into `Cargo.toml`.

## License

By contributing you agree that your contributions are licensed under the [MIT License](LICENSE).
