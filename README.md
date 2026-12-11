# rookery
systemd for Android userland

rookery is a service manager for running a Linux guest's systemd units where systemd itself can't
run: inside an unprivileged app on Android, under proot, without cgroups, namespaces or root. It
reads the guest's own unit files and runs them the way systemd would, as far as that is possible
there:

- a unit loader (unit files, drop-ins, specifiers, conditions) and the dependency graph,
- a job engine and unit lifecycle (start, stop, restart, ordering),
- an executor and runner that spawn services, track their processes without cgroups, and handle
  `sd_notify` messages,
- `tmpfiles.d` handling.

It has no Android-specific code and is tested on plain Linux, including against the host's real
systemd. A `systemd1` D-Bus server (`rookery-dbus`) and a manager binary are planned.

## Status

rookery is being moved out of [droidc](https://github.com/droidc-dev/droidc), the engine that runs
bootc images on Android, into this repository (tracking issue #30). The crate itself arrives with
the history-preserving extraction (#25); until then this repository holds the CI, release and
contribution scaffolding only.

It is **not yet wired into droidc** from here: droidc still builds its own in-tree copy of the
crate, and switches to this repository as a pinned dependency later (#28).

## Building and testing

Once the crate is here (#25), from the repository root:

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Some tests compare rookery with the host's running systemd (`systemctl show`, `busctl`); they skip
themselves where no manager is reachable and inside containers, where `systemctl` may reach the
host's manager while the files are the container's.

Static musl and Android builds, as CI does them:

```sh
cargo zigbuild --release --target x86_64-unknown-linux-musl --workspace
cargo ndk -t arm64-v8a -t x86_64 --platform 26 build --release --workspace   # needs ANDROID_NDK_HOME (r27c)
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full checks and how pull requests and releases work,
and [SECURITY.md](SECURITY.md) to report a vulnerability.

## License

[MIT](LICENSE)
