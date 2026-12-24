//! `tmpfiles_plan` and `tmpfiles_apply` against `systemd-tmpfiles --root=` (#18).
//!
//! Each `tests/tmpfiles/<name>.fixture` has sections that start with `--- <name>`: `setup` (a shell
//! script that builds the tree under `$ROOT/v`), `flags` (the `systemd-tmpfiles` options), and one
//! `file <path>` per configuration file, relative to the root. `<name>.tree` is what
//! `systemd-tmpfiles --root=$ROOT <flags>` left under `$ROOT/v`: every path with its type, mode and
//! link target, then every file's content.
//!
//! `rookery_matches_systemd` runs the fixtures through rookery and compares the tree with the
//! recording, with no container. `systemd_matches_recording` runs the real `systemd-tmpfiles` in a
//! throwaway container and compares with the recording; it needs `ROOKERY_DIFF_SYSTEMD=1` and the
//! image of the differential test, and `ROOKERY_DIFF_BLESS=1` writes the recordings.
//! `ROOKERY_DIFF_PODMAN` and `ROOKERY_DIFF_IMAGE` are as there.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rookery::tmpfiles_apply::run;
use rookery::tmpfiles_plan::Options;

const DEFAULT_IMAGE: &str = "localhost/rookery-differential-systemd";

/// The tree under `$ROOT/v`, in a form that doesn't depend on who owns it or when it was made.
const DUMP: &str = r#"cd "$ROOT/v" && {
  find . -printf '%p %y %m %l\n' | LC_ALL=C sort
  find . -type f | LC_ALL=C sort | while read -r f; do printf '%s => ' "$f"; tr '\n' '|' < "$f"; echo; done
}
"#;

struct Fixture {
    name: String,
    setup: String,
    flags: Vec<String>,
    files: Vec<(String, String)>,
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tmpfiles")
}

fn fixtures() -> Vec<Fixture> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "fixture"))
        .collect();
    paths.sort();
    let only = std::env::var("ROOKERY_DIFF_CASE").ok();
    paths
        .iter()
        .map(|p| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            let mut sections: Vec<(String, String)> = Vec::new();
            for line in std::fs::read_to_string(p).unwrap().lines() {
                if let Some(h) = line.strip_prefix("--- ") {
                    sections.push((h.trim().to_string(), String::new()));
                } else if let Some((_, body)) = sections.last_mut() {
                    body.push_str(line);
                    body.push('\n');
                }
            }
            let mut f = Fixture {
                name,
                setup: String::new(),
                flags: Vec::new(),
                files: Vec::new(),
            };
            for (h, body) in sections {
                match h.split_once(' ') {
                    Some(("file", path)) => f.files.push((path.to_string(), body)),
                    _ if h == "setup" => f.setup = body,
                    _ if h == "flags" => {
                        f.flags = body.split_whitespace().map(String::from).collect()
                    }
                    _ => panic!("{}: unknown section {h}", f.name),
                }
            }
            f
        })
        .filter(|f| only.as_deref().is_none_or(|o| o == f.name))
        .collect()
}

fn options(flags: &[String]) -> Options {
    let has = |f: &str| flags.iter().any(|x| x == f);
    for f in flags {
        assert!(
            ["--create", "--remove", "--boot"].contains(&f.as_str()),
            "{f}"
        );
    }
    Options {
        create: has("--create"),
        remove: has("--remove"),
        boot: has("--boot"),
    }
}

fn sh(script: &str, root: &Path) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("ROOT", root)
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}");
    String::from_utf8(out.stdout).unwrap()
}

/// The shell that sets a fixture up under `$ROOT` and writes its configuration.
fn prepare(f: &Fixture) -> String {
    let mut s = format!("set -e\nmkdir -p \"$ROOT/v\"\n{}\n", f.setup);
    for (i, (path, body)) in f.files.iter().enumerate() {
        s.push_str(&format!(
            "mkdir -p \"$ROOT/$(dirname {path})\"\ncat > \"$ROOT/{path}\" <<'ROOKERY_EOF_{i}'\n{body}ROOKERY_EOF_{i}\n"
        ));
    }
    s
}

fn recording(name: &str) -> PathBuf {
    dir().join(format!("{name}.tree"))
}

#[test]
fn rookery_matches_systemd() {
    for f in fixtures() {
        let root = std::env::temp_dir().join(format!(
            "rookery-tmpfiles-{}-{}",
            std::process::id(),
            f.name
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(&prepare(&f), &root);
        run(&root, options(&f.flags));
        let tree = sh(DUMP, &root);
        // Leave nothing behind, even where a mode made a directory unreadable.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&root)
            .status();
        let _ = std::fs::remove_dir_all(&root);
        let want = std::fs::read_to_string(recording(&f.name)).unwrap();
        assert_eq!(
            tree, want,
            "{}: rookery's tree differs from systemd's",
            f.name
        );
    }
}

fn podman(args: &[&str]) -> Command {
    let cmd = std::env::var("ROOKERY_DIFF_PODMAN").unwrap_or_else(|_| "podman".into());
    let mut words = cmd.split_whitespace();
    let mut c = Command::new(words.next().unwrap());
    c.args(words).args(args);
    c
}

#[test]
fn systemd_matches_recording() {
    if std::env::var_os("ROOKERY_DIFF_SYSTEMD").is_none() {
        return;
    }
    let image = std::env::var("ROOKERY_DIFF_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.into());
    let name = format!("rookery-tmpfiles-{}", std::process::id());
    assert!(podman(&["run", "-d", "--rm", "--name", &name, &image])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success());
    struct Stop(String);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = podman(&["stop", "-t", "0", &self.0])
                .stdout(Stdio::null())
                .status();
        }
    }
    let _stop = Stop(name.clone());
    for f in fixtures() {
        // Each fixture in a root of its own, as root, as systemd-tmpfiles runs in the container.
        let script = format!(
            "ROOT=/scratch-{n}; export ROOT\n{}systemd-tmpfiles --root=\"$ROOT\" {} >/dev/null 2>&1 || true\n{DUMP}",
            prepare(&f),
            f.flags.join(" "),
            n = f.name
        );
        let mut child = podman(&["exec", "-i", &name, "bash", "-s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}: the script failed", f.name);
        let tree = String::from_utf8(out.stdout).unwrap();
        if std::env::var_os("ROOKERY_DIFF_BLESS").is_some() {
            std::fs::write(recording(&f.name), &tree).unwrap();
        } else {
            let want = std::fs::read_to_string(recording(&f.name)).unwrap();
            assert_eq!(tree, want, "{}: systemd differs from its recording", f.name);
        }
    }
}
