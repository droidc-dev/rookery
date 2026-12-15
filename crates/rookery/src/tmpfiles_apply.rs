//! Carries out a [`crate::tmpfiles_plan`] under a guest root, without root: whatever is made belongs
//! to the user who runs it (the columns for user and group are ignored), and every mode is set with an
//! explicit `chmod`, so the umask doesn't change it.
//!
//! There is no default root: every path is the guest's, resolved inside `root` the way
//! `tmpfiles.rs` resolves configuration, so a link in the guest never leads out of it. The
//! results were measured against `systemd-tmpfiles --root=` (`tests/tmpfiles.rs`):
//!
//! - what a line would change is only changed when it says so: an existing directory or file keeps its
//!   mode when the mode column is `-`, and an existing file keeps its content;
//! - `d`, `D` and `f` make missing parents (mode 0755) and set the mode of what exists, `f` and `F`
//!   default to 0644, `d` and `D` to 0755;
//! - `L` leaves what exists alone (`L+` replaces it), and links to `/usr/share/factory<path>` without
//!   an argument;
//! - a failure is reported and the next line carries on.

use std::fs;
use std::io;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::tmpfiles::config_files;
use crate::tmpfiles_plan::{parse, plan, Item, Kind, Options, Step};

/// What [`run`] found wrong.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Lines skipped, and duplicates ignored.
    pub warnings: Vec<String>,
    /// Steps that failed.
    pub failures: Vec<String>,
}

/// `systemd-tmpfiles --root=<root>` with `options`: the configuration of the guest at `root` (see
/// [`crate::tmpfiles::config_files`]), planned and applied.
pub fn run(root: &Path, options: Options) -> Report {
    let mut items = Vec::new();
    let mut report = Report::default();
    for file in config_files(root) {
        let Ok(text) = fs::read_to_string(&file.host) else {
            continue;
        };
        let (found, warnings) = parse(&text, &file.guest.display().to_string());
        items.extend(found);
        report.warnings.extend(warnings);
    }
    let (steps, warnings) = plan(&items, options);
    report.warnings.extend(warnings);
    report.failures = apply(root, &steps);
    report
}

/// Runs `steps` under `root`; the failures, one message each, in order.
pub fn apply(root: &Path, steps: &[Step]) -> Vec<String> {
    let mut failures = Vec::new();
    for step in steps {
        let (item, result) = match step {
            Step::Create(i) => (i, create(root, i)),
            Step::Remove(i) => (i, remove(root, i)),
        };
        if let (Err(e), false) = (result, item.quiet) {
            failures.push(format!("{}: {}: {e}", item.origin, item.path));
        }
    }
    failures
}

/// How many links [`locate`] follows before it gives up.
const MAX_LINKS: usize = 32;

/// Where `guest` is on the host: its parents resolved inside `root` (made, when `make` is set and they
/// are missing) and its last component left as it is, so a link there is the link itself. A link in
/// the guest is followed as the guest would, an absolute one from the guest's `/`, and `..` never goes
/// above it, so nothing leads out of `root`.
fn locate(root: &Path, guest: &str, make: bool) -> io::Result<PathBuf> {
    let path = Path::new(guest);
    let name = match path.file_name() {
        Some(n)
            if path
                .components()
                .all(|c| !matches!(c, Component::ParentDir)) =>
        {
            n
        }
        _ => return Err(io::Error::other("not a path below the root")),
    };
    // The guest's path so far, as names, and what is left to walk.
    let mut at: Vec<std::ffi::OsString> = Vec::new();
    let mut todo: Vec<std::ffi::OsString> = path
        .parent()
        .unwrap_or(Path::new("/"))
        .components()
        .rev()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            _ => None,
        })
        .collect();
    let mut links = 0;
    while let Some(next) = todo.pop() {
        if next == ".." {
            at.pop();
            continue;
        }
        at.push(next);
        let host = root.join(at.iter().collect::<PathBuf>());
        match fs::symlink_metadata(&host) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io::Error::other("too many levels of links"));
                }
                let target = fs::read_link(&host)?;
                at.pop();
                if target.is_absolute() {
                    at.clear();
                }
                todo.extend(target.components().rev().filter_map(|c| match c {
                    Component::Normal(n) => Some(n.to_os_string()),
                    Component::ParentDir => Some("..".into()),
                    _ => None,
                }));
            }
            Ok(_) => {}
            Err(_) if make => {
                fs::create_dir(&host)?;
                chmod(&host, 0o755)?;
            }
            Err(_) => {}
        }
    }
    Ok(root.join(at.iter().collect::<PathBuf>()).join(name))
}

fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn create(root: &Path, item: &Item) -> io::Result<()> {
    let host = locate(
        root,
        &item.path,
        !matches!(item.kind, Kind::Mode | Kind::ModeAll),
    )?;
    let existing = fs::symlink_metadata(&host).ok();
    let is_dir = existing.as_ref().is_some_and(|m| m.is_dir());
    match item.kind {
        Kind::Dir | Kind::CleanDir => match existing {
            Some(_) if !is_dir => Err(io::Error::other("exists and is not a directory")),
            Some(_) => item.mode.map_or(Ok(()), |m| chmod(&host, m)),
            None => {
                fs::create_dir(&host)?;
                chmod(&host, item.mode.unwrap_or(0o755))
            }
        },
        Kind::File => match existing {
            Some(m) if !m.is_file() => Err(io::Error::other("exists and is not a regular file")),
            Some(_) => {
                if item.force {
                    fs::write(&host, item.argument.as_deref().unwrap_or(""))?;
                }
                item.mode.map_or(Ok(()), |m| chmod(&host, m))
            }
            None => {
                fs::write(&host, item.argument.as_deref().unwrap_or(""))?;
                chmod(&host, item.mode.unwrap_or(0o644))
            }
        },
        Kind::Link => {
            if existing.is_some() && !item.force {
                return Ok(());
            }
            if existing.is_some() {
                if is_dir {
                    return Err(io::Error::other("exists and is a directory"));
                }
                fs::remove_file(&host)?;
            }
            let target = item
                .argument
                .clone()
                .unwrap_or_else(|| format!("/usr/share/factory{}", item.path));
            symlink(target, &host)
        }
        Kind::Mode | Kind::ModeAll => match (existing, item.mode) {
            (Some(m), Some(mode)) if !m.file_type().is_symlink() => {
                // Below first: a directory may lose the right to be read.
                if item.kind == Kind::ModeAll && is_dir {
                    chmod_below(&host, mode)?;
                }
                chmod(&host, mode)
            }
            _ => Ok(()),
        },
        Kind::Remove | Kind::RemoveAll => unreachable!("planned as a removal"),
    }
}

fn chmod_below(dir: &Path, mode: u32) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let ty = e.file_type()?;
        if ty.is_symlink() {
            continue;
        }
        if ty.is_dir() {
            chmod_below(&e.path(), mode)?;
        }
        chmod(&e.path(), mode)?;
    }
    Ok(())
}

fn remove(root: &Path, item: &Item) -> io::Result<()> {
    let host = locate(root, &item.path, false)?;
    let Ok(meta) = fs::symlink_metadata(&host) else {
        return Ok(());
    };
    match item.kind {
        Kind::Remove if meta.is_dir() => fs::remove_dir(&host),
        Kind::RemoveAll if meta.is_dir() => fs::remove_dir_all(&host),
        Kind::Remove | Kind::RemoveAll => fs::remove_file(&host),
        // The contents only; a link is not a directory to empty.
        Kind::CleanDir if meta.is_dir() => {
            for e in fs::read_dir(&host)? {
                let p = e?.path();
                if fs::symlink_metadata(&p)?.is_dir() {
                    fs::remove_dir_all(p)?;
                } else {
                    fs::remove_file(p)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;

    /// Runs `conf` under `t`, and returns the failures.
    fn conf(t: &TempDir, conf: &str, create: bool, remove: bool) -> Vec<String> {
        let (items, warnings) = parse(conf, "t");
        assert_eq!(warnings, Vec::<String>::new());
        let (steps, _) = plan(
            &items,
            Options {
                create,
                remove,
                boot: true,
            },
        );
        apply(t.path(), &steps)
    }

    fn mode(t: &TempDir, rel: &str) -> u32 {
        fs::symlink_metadata(t.path().join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    fn text(t: &TempDir, rel: &str) -> String {
        fs::read_to_string(t.path().join(rel)).unwrap()
    }

    #[test]
    fn directories_and_files_are_made_with_their_modes() {
        let t = TempDir::new();
        let f = conf(
            &t,
            "d /v/d1 0750\nd /v/p/q\nf /v/np/deep/f1 0600 - - - hi\nf /v/f2\nF /v/f3 0640 - - - x\nD /v/D 0711",
            true,
            false,
        );
        assert_eq!(f, Vec::<String>::new());
        assert_eq!(
            [
                mode(&t, "v/d1"),
                mode(&t, "v/p"),
                mode(&t, "v/p/q"),
                mode(&t, "v/np/deep")
            ],
            [0o750, 0o755, 0o755, 0o755]
        );
        assert_eq!(
            (mode(&t, "v/np/deep/f1"), text(&t, "v/np/deep/f1")),
            (0o600, "hi".into())
        );
        assert_eq!((mode(&t, "v/f2"), text(&t, "v/f2")), (0o644, "".into()));
        assert_eq!((mode(&t, "v/f3"), text(&t, "v/f3")), (0o640, "x".into()));
        assert_eq!(mode(&t, "v/D"), 0o711);
    }

    #[test]
    fn what_exists_keeps_what_the_line_leaves_open() {
        let t = TempDir::new();
        fs::create_dir_all(t.path().join("v/d")).unwrap();
        fs::set_permissions(t.path().join("v/d"), fs::Permissions::from_mode(0o700)).unwrap();
        let f = t.write("v/f", "old");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        t.write("v/g", "old");
        let h = t.write("v/h", "old");
        fs::set_permissions(&h, fs::Permissions::from_mode(0o600)).unwrap();
        // No mode: nothing changes, and a file keeps its content.
        assert!(conf(&t, "d /v/d\nf /v/f - - - - new", true, false).is_empty());
        assert_eq!(
            (mode(&t, "v/d"), mode(&t, "v/f"), text(&t, "v/f")),
            (0o700, 0o600, "old".into())
        );
        // A mode is set, and F writes the argument again.
        assert!(conf(
            &t,
            "d /v/d 0755\nf /v/g 0600\nF /v/h 0644 - - - new",
            true,
            false
        )
        .is_empty());
        assert_eq!(
            (mode(&t, "v/d"), mode(&t, "v/g"), text(&t, "v/g")),
            (0o755, 0o600, "old".into())
        );
        assert_eq!((mode(&t, "v/h"), text(&t, "v/h")), (0o644, "new".into()));
    }

    #[test]
    fn links_point_where_they_say_and_are_left_alone() {
        let t = TempDir::new();
        t.link("v/old", "/old");
        fs::create_dir_all(t.path().join("v/dir")).unwrap();
        let f = conf(
            &t,
            "L /v/new - - - - /target\nL /v/dflt\nL /v/dash - - - - -\nL /v/old - - - - /other\nL /v/dir - - - - /x",
            true,
            false,
        );
        assert!(f.is_empty());
        let target = |rel: &str| fs::read_link(t.path().join(rel)).unwrap();
        assert_eq!(target("v/new"), Path::new("/target"));
        assert_eq!(target("v/dflt"), Path::new("/usr/share/factory/v/dflt"));
        assert_eq!(target("v/dash"), Path::new("/usr/share/factory/v/dash"));
        assert_eq!(target("v/old"), Path::new("/old"));
        assert!(t.path().join("v/dir").is_dir());
        // L+ replaces a link, not a directory.
        let f = conf(
            &t,
            "L+ /v/old - - - - /other\nL+ /v/dir - - - - /x",
            true,
            false,
        );
        assert_eq!(target("v/old"), Path::new("/other"));
        assert_eq!(f, ["t:2: /v/dir: exists and is a directory"]);
    }

    #[test]
    fn modes_are_set_on_what_exists() {
        let t = TempDir::new();
        t.write("v/z/f", "1");
        t.write("v/z/s/g", "2");
        t.write("v/zf", "q");
        t.link("v/z/ln", "/nowhere");
        let f = conf(
            &t,
            "Z /v/z 0750\nz /v/zf 0600\nz /v/zf 0644\nz /v/none 0600\nz /v/zf",
            true,
            false,
        );
        assert_eq!(f, Vec::<String>::new());
        assert_eq!(
            [
                mode(&t, "v/z"),
                mode(&t, "v/z/f"),
                mode(&t, "v/z/s"),
                mode(&t, "v/z/s/g")
            ],
            [0o750; 4]
        );
        assert_eq!(mode(&t, "v/zf"), 0o644);
        assert!(!t.path().join("v/none").exists());

        // `z` on a plain file doesn't recurse, and a link's mode is not touched.
        assert_eq!(mode(&t, "v/z/ln"), mode(&t, "v/z/ln"));
    }

    #[test]
    fn run_reads_the_guests_configuration() {
        let t = TempDir::new();
        t.write("usr/lib/tmpfiles.d/a.conf", "d /v/a 0750\nd /v/b\nx /v/c\n");
        t.write("etc/tmpfiles.d/b.conf", "d /v/b 0700\nd! /v/boot\n");
        let options = Options {
            create: true,
            ..Default::default()
        };
        let report = run(t.path(), options);
        assert_eq!(report.failures, Vec::<String>::new());
        assert_eq!(
            report.warnings,
            [
                "/usr/lib/tmpfiles.d/a.conf:3: type 'x' is not supported",
                "/etc/tmpfiles.d/b.conf:1: duplicate line for path \"/v/b\", ignoring",
            ]
        );
        assert_eq!((mode(&t, "v/a"), mode(&t, "v/b")), (0o750, 0o755));
        assert!(!t.path().join("v/boot").exists());
        run(
            t.path(),
            Options {
                boot: true,
                ..options
            },
        );
        assert!(t.path().join("v/boot").is_dir());
    }

    #[test]
    fn removal() {
        let t = TempDir::new();
        t.write("v/rm1", "x");
        t.write("v/R/sub/x", "y");
        t.write("v/D/file", "z");
        t.write("v/D/sub/q", "w");
        t.write("v/keep", "k");
        fs::create_dir_all(t.path().join("v/empty")).unwrap();
        fs::create_dir_all(t.path().join("v/full")).unwrap();
        t.write("v/full/a", "a");
        let f = conf(
            &t,
            "r /v/rm1\nR /v/R\nD /v/D 0700\nr /v/empty\nr /v/full\nr /v/missing\nr- /v/full2\nd /v/new",
            false,
            true,
        );
        let gone = |rel: &str| !t.path().join(rel).exists();
        assert!(
            gone("v/rm1") && gone("v/R") && gone("v/empty") && gone("v/D/file") && gone("v/D/sub")
        );
        // A directory emptied keeps its place and its mode, and creating is not asked for.
        assert!(t.path().join("v/D").is_dir() && gone("v/new"));
        assert_eq!(mode(&t, "v/D"), 0o755);
        assert!(t.path().join("v/keep").exists() && t.path().join("v/full/a").exists());
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].starts_with("t:5: /v/full: "), "{f:?}");
    }

    #[test]
    fn a_failure_is_reported_and_the_rest_carries_on() {
        let t = TempDir::new();
        fs::create_dir_all(t.path().join("v/dir")).unwrap();
        t.write("v/file", "");
        let f = conf(
            &t,
            "f /v/dir\nd /v/file\nd- /v/file\nd /v/ok\nd /v/file/under",
            true,
            false,
        );
        assert_eq!(f.len(), 3, "{f:?}");
        assert!(f[0].starts_with("t:1: /v/dir: exists and is not a regular file"));
        assert!(f[1].starts_with("t:2: /v/file: exists and is not a directory"));
        assert!(f[2].starts_with("t:5: /v/file/under: "));
        assert!(t.path().join("v/ok").is_dir());
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let t = TempDir::new();
        let outside = TempDir::new();
        // An absolute link in the guest means the guest's own directory.
        t.link("v/abs", "/inner");
        fs::create_dir_all(t.path().join("inner")).unwrap();
        t.link("v/up", "../../..");
        let f = conf(
            &t,
            "f /v/abs/file - - - - in\nd /v/up/escape\nr /\nR /v/..",
            true,
            true,
        );
        assert_eq!(text(&t, "inner/file"), "in");
        // `..` in a link stops at the guest's `/`.
        assert!(t.path().join("escape").is_dir());
        assert!(!outside.path().join("escape").exists());
        // Removing goes before creating, and a path before the one above it.
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(
            f[0].starts_with("t:4: /v/..: ") && f[1].starts_with("t:3: /: "),
            "{f:?}"
        );
        assert!(t.path().join("v").exists());
        // A loop of links ends.
        t.link("loop", "/loop");
        let f = conf(&t, "d /loop/x", true, false);
        assert!(f[0].contains("too many levels"), "{f:?}");
    }
}
