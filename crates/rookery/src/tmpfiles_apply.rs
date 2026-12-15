//! Carries out a [`crate::tmpfiles_plan`] under a guest root, without root: whatever is made belongs
//! to the user who runs it (the columns for user and group are ignored), and every mode is set with an
//! explicit `chmod`, so the umask doesn't change it.
//!
//! There is no default root: every path is the guest's, resolved inside `root` the way
//! `tmpfiles.rs` resolves configuration, so a link in the guest never leads out of it. The guest is
//! not trusted: its parents are walked one directory at a time with `openat` (a link is read, never
//! opened, and followed as the guest would, an absolute one from the guest's `/`), and what is made,
//! changed or removed is reached through the descriptor of its parent and never through a path, with
//! no link followed at its last component. A guest that swaps a directory for a link while this runs
//! gets an error, and never a file outside `root`. The results were measured against
//! `systemd-tmpfiles --root=` (`tests/tmpfiles.rs`):
//!
//! - what a line would change is only changed when it says so: an existing directory or file keeps its
//!   mode when the mode column is `-`, and an existing file keeps its content;
//! - `d`, `D` and `f` make missing parents (mode 0755) and set the mode of what exists, `f` and `F`
//!   default to 0644, `d` and `D` to 0755;
//! - `L` leaves what exists alone (`L+` replaces it), and links to `/usr/share/factory<path>` without
//!   an argument;
//! - `z` and `Z` leave a link alone, and `Z` does not follow one it meets below its path;
//! - a failure is reported and the next line carries on. A `-` after the type makes a failure while
//!   creating not count (that is all systemd does with it: removing still fails and says so);
//! - a file is made with its mode (less what the umask takes away, never more), so it is never
//!   readable by more than its mode says, even for the moment before the mode is set exactly.
//!
//! Setting the mode of something that exists without following a link goes through `/proc/self/fd`
//! (the way glibc's `fchmodat` does it), so `/proc` has to be mounted.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path};

use rustix::fs::{self as rfs, AtFlags, FileType, Mode, OFlags, CWD};
use rustix::io::Errno;

use crate::tmpfiles::config_files;
use crate::tmpfiles_plan::{parse, plan, Item, Kind, Options, Step};

/// What [`run`] found wrong.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Lines skipped, duplicates ignored, and files that could not be read.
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
        let text = match std::fs::read_to_string(&file.host) {
            Ok(text) => text,
            Err(e) => {
                // Not UTF-8, or not readable: its lines are not applied, and that is said.
                report.warnings.push(format!(
                    "{}: cannot read, skipping: {e}",
                    file.guest.display()
                ));
                continue;
            }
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

/// Runs `steps` under `root`; the failures, one message each, in order. A failure while creating an
/// item whose type has a `-` is not reported, as in systemd; one while removing always is.
pub fn apply(root: &Path, steps: &[Step]) -> Vec<String> {
    let mut failures = Vec::new();
    for step in steps {
        let (item, result, may_fail) = match step {
            Step::Create(i) => (i, create(root, i), i.quiet),
            Step::Remove(i) => (i, remove(root, i), false),
        };
        if let (Err(e), false) = (result, may_fail) {
            failures.push(format!("{}: {}: {e}", item.origin, item.path));
        }
    }
    failures
}

/// How many links [`locate`] follows before it gives up.
const MAX_LINKS: usize = 32;

/// A directory of the guest, held open, and a name in it.
struct Parent {
    dir: OwnedFd,
    name: OsString,
}

fn other(why: &str) -> io::Error {
    io::Error::other(why)
}

/// The parent directory of `guest` inside `root`, held open, and its last component, which is left
/// as it is, so a link there is the link itself. A link met on the way is followed as the guest
/// would, an absolute one from the guest's `/`, and `..` never goes above it, so nothing leads out of
/// `root`. A parent of the path itself that is missing is made (mode 0755) when `make` is set, as
/// systemd does; one that a link leads to is not made (that is an error), and when `make` is not set
/// a missing parent gives `None`.
fn locate(root: &Path, guest: &str, make: bool) -> io::Result<Option<Parent>> {
    let path = Path::new(guest);
    let name = match path.file_name() {
        Some(n)
            if path
                .components()
                .all(|c| !matches!(c, Component::ParentDir)) =>
        {
            n.to_os_string()
        }
        _ => return Err(other("not a path below the root")),
    };
    // The directories from the guest's `/` down to where the walk is, and what is left to walk.
    let mut stack = vec![rfs::openat(
        CWD,
        root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?];
    // And whether each name is a part of the path itself, and not of where a link points.
    let mut todo: Vec<(OsString, bool)> = components_of(path.parent().unwrap_or(Path::new("/")))
        .into_iter()
        .map(|n| (n, true))
        .collect();
    todo.reverse();
    let mut links = 0;
    while let Some((next, own)) = todo.pop() {
        if next == ".." {
            if stack.len() > 1 {
                stack.pop();
            }
            continue;
        }
        let here = stack.last().expect("the root stays").as_fd();
        match rfs::readlinkat(here, next.as_os_str(), Vec::new()) {
            Ok(target) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(other("too many levels of links"));
                }
                let target = Path::new(OsStr::from_bytes(target.to_bytes())).to_path_buf();
                if target.is_absolute() {
                    stack.truncate(1);
                }
                let mut parts = components_of(&target);
                parts.reverse();
                todo.extend(parts.into_iter().map(|n| (n, false)));
            }
            // Not a link: a directory, or something that fails to open as one.
            Err(Errno::INVAL) => {
                let dir = open_dir_path(here, &next)?;
                stack.push(dir);
            }
            Err(Errno::NOENT) if make && own => {
                rfs::mkdirat(here, next.as_os_str(), Mode::from_raw_mode(0o755))?;
                let dir = open_dir_path(here, &next)?;
                chmod_fd(dir.as_fd(), 0o755)?;
                stack.push(dir);
            }
            Err(Errno::NOENT) if !make => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    let dir = stack.pop().expect("the root stays");
    Ok(Some(Parent { dir, name }))
}

/// The names in `path`, with `..` kept and everything else (`/`, `.`) dropped.
fn components_of(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

/// A path-only descriptor on the directory `name` of `dir`; a link there is an error.
fn open_dir_path(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<OwnedFd> {
    Ok(rfs::openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// A descriptor on the directory `name` of `dir` that can be read; a link there is an error.
fn open_dir_read(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<OwnedFd> {
    Ok(rfs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// What `name` of `dir` is, without following a link, or `None` when there is nothing.
fn kind_of(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<Option<FileType>> {
    match rfs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(FileType::from_raw_mode(st.st_mode))),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Sets the mode of what `fd` is a path-only descriptor on (`fchmod` refuses those).
fn chmod_fd(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    Ok(rfs::chmod(
        format!("/proc/self/fd/{}", fd.as_raw_fd()),
        Mode::from_raw_mode(mode),
    )?)
}

/// Sets the mode of `name` in `dir` unless it is a link, which is left alone. What it was, or `None`
/// when it is not there.
fn chmod_nofollow(dir: BorrowedFd<'_>, name: &OsStr, mode: u32) -> io::Result<Option<FileType>> {
    let fd = match rfs::openat(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // Looked at through the descriptor, so what is changed is what was looked at.
    let ty = FileType::from_raw_mode(rfs::fstat(&fd)?.st_mode);
    if ty != FileType::Symlink {
        chmod_fd(fd.as_fd(), mode)?;
    }
    Ok(Some(ty))
}

/// The names in the directory `dir`, not `.` and `..`.
fn names_in(dir: BorrowedFd<'_>) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    let mut entries = rfs::Dir::read_from(dir)?;
    while let Some(entry) = entries.read() {
        let name = entry?.file_name().to_bytes().to_vec();
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name));
        }
    }
    Ok(names)
}

fn create(root: &Path, item: &Item) -> io::Result<()> {
    // A step built by hand: nothing to make, and nothing made on the way to it.
    if matches!(item.kind, Kind::Remove | Kind::RemoveAll) {
        return Err(other("a line that removes does not create"));
    }
    let Some(Parent { dir, name }) = locate(
        root,
        &item.path,
        !matches!(item.kind, Kind::Mode | Kind::ModeAll),
    )?
    else {
        return Ok(());
    };
    let (dir, name) = (dir.as_fd(), name.as_os_str());
    let existing = kind_of(dir, name)?;
    match item.kind {
        Kind::Dir | Kind::CleanDir => match existing {
            Some(ty) if ty != FileType::Directory => Err(other("exists and is not a directory")),
            Some(_) => match item.mode {
                Some(mode) => match chmod_nofollow(dir, name, mode)? {
                    Some(FileType::Directory) => Ok(()),
                    _ => Err(other("exists and is not a directory")),
                },
                None => Ok(()),
            },
            None => {
                let mode = item.mode.unwrap_or(0o755);
                rfs::mkdirat(dir, name, Mode::from_raw_mode(mode & 0o777))?;
                chmod_fd(open_dir_path(dir, name)?.as_fd(), mode)
            }
        },
        Kind::File => {
            let content = item.argument.as_deref().unwrap_or("").as_bytes();
            match existing {
                Some(ty) if ty != FileType::RegularFile => {
                    Err(other("exists and is not a regular file"))
                }
                Some(_) if item.force => {
                    // Not following a link, and not waiting on something that was swapped in.
                    let fd = rfs::openat(
                        dir,
                        name,
                        OFlags::WRONLY
                            | OFlags::NOFOLLOW
                            | OFlags::NONBLOCK
                            | OFlags::NOCTTY
                            | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?;
                    if FileType::from_raw_mode(rfs::fstat(&fd)?.st_mode) != FileType::RegularFile {
                        return Err(other("exists and is not a regular file"));
                    }
                    rfs::ftruncate(&fd, 0)?;
                    if let Some(mode) = item.mode {
                        rfs::fchmod(&fd, Mode::from_raw_mode(mode))?;
                    }
                    Ok(File::from(fd).write_all(content)?)
                }
                Some(_) => match item.mode {
                    Some(mode) => match chmod_nofollow(dir, name, mode)? {
                        Some(FileType::RegularFile) => Ok(()),
                        _ => Err(other("exists and is not a regular file")),
                    },
                    None => Ok(()),
                },
                None => {
                    let mode = item.mode.unwrap_or(0o644);
                    // `O_EXCL` fails on a link, a dangling one too, and `O_NOFOLLOW` says so.
                    let fd = rfs::openat(
                        dir,
                        name,
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::NOFOLLOW
                            | OFlags::NOCTTY
                            | OFlags::CLOEXEC,
                        Mode::from_raw_mode(mode & 0o777),
                    )?;
                    rfs::fchmod(&fd, Mode::from_raw_mode(mode))?;
                    Ok(File::from(fd).write_all(content)?)
                }
            }
        }
        Kind::Link => {
            if existing.is_some() && !item.force {
                return Ok(());
            }
            if let Some(ty) = existing {
                if ty == FileType::Directory {
                    return Err(other("exists and is a directory"));
                }
                rfs::unlinkat(dir, name, AtFlags::empty())?;
            }
            let target = item
                .argument
                .clone()
                .unwrap_or_else(|| format!("/usr/share/factory{}", item.path));
            Ok(rfs::symlinkat(target.as_str(), dir, name)?)
        }
        Kind::Mode | Kind::ModeAll => {
            let Some(mode) = item.mode else {
                return Ok(());
            };
            match existing {
                // A link is not followed, and its own mode is not touched.
                None | Some(FileType::Symlink) => Ok(()),
                Some(ty) => {
                    // Below first: a directory may lose the right to be read.
                    if item.kind == Kind::ModeAll && ty == FileType::Directory {
                        chmod_below(open_dir_read(dir, name)?.as_fd(), mode)?;
                    }
                    chmod_nofollow(dir, name, mode).map(|_| ())
                }
            }
        }
        Kind::Remove | Kind::RemoveAll => Err(other("a line that removes does not create")),
    }
}

/// Sets `mode` on everything below `dir`, a link and what it points to excepted.
fn chmod_below(dir: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    for name in names_in(dir)? {
        match kind_of(dir, &name)? {
            None | Some(FileType::Symlink) => continue,
            Some(FileType::Directory) => chmod_below(open_dir_read(dir, &name)?.as_fd(), mode)?,
            Some(_) => {}
        }
        chmod_nofollow(dir, &name, mode)?;
    }
    Ok(())
}

fn remove(root: &Path, item: &Item) -> io::Result<()> {
    let Some(Parent { dir, name }) = locate(root, &item.path, false)? else {
        return Ok(());
    };
    let (dir, name) = (dir.as_fd(), name.as_os_str());
    let Some(ty) = kind_of(dir, name)? else {
        return Ok(());
    };
    let is_dir = ty == FileType::Directory;
    match item.kind {
        Kind::Remove if is_dir => Ok(rfs::unlinkat(dir, name, AtFlags::REMOVEDIR)?),
        Kind::RemoveAll if is_dir => remove_tree(dir, name),
        Kind::Remove | Kind::RemoveAll => Ok(rfs::unlinkat(dir, name, AtFlags::empty())?),
        // The contents only; a link is not a directory to empty.
        Kind::CleanDir if is_dir => {
            let contents = open_dir_read(dir, name)?;
            for entry in names_in(contents.as_fd())? {
                remove_any(contents.as_fd(), &entry)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Removes `name` of `dir` and, for a directory, all that is in it; a link is removed, not followed.
fn remove_any(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match kind_of(dir, name)? {
        None => Ok(()),
        Some(FileType::Directory) => remove_tree(dir, name),
        Some(_) => Ok(rfs::unlinkat(dir, name, AtFlags::empty())?),
    }
}

fn remove_tree(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    let sub = open_dir_read(dir, name)?;
    for entry in names_in(sub.as_fd())? {
        remove_any(sub.as_fd(), &entry)?;
    }
    drop(sub);
    Ok(rfs::unlinkat(dir, name, AtFlags::REMOVEDIR)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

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
    }

    /// Where a link in the guest points, outside the root or not, nothing at the end of it is changed:
    /// not by `z` on the link, not by `Z` meeting one, and a link is not followed to its content.
    #[test]
    fn links_are_not_followed_by_z_and_z() {
        let t = TempDir::new();
        let outside = TempDir::new();
        let file = outside.write("file", "o");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o604)).unwrap();
        let dir = outside.path().join("dir");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let inner = outside.write("dir/sub/inner", "i");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o705)).unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o606)).unwrap();
        // Links the guest has: relative ones that reach the outside, a dangling one, one to a file
        // in the root.
        t.write("v/tree/real", "r");
        t.write("v/target", "t");
        fs::set_permissions(t.path().join("v/target"), fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&file, t.path().join("v/tree/to_file")).unwrap();
        symlink(&dir, t.path().join("v/tree/to_dir")).unwrap();
        symlink("target", t.path().join("v/tree/to_target")).unwrap();
        symlink(&file, t.path().join("v/lnk")).unwrap();
        symlink("target", t.path().join("v/lnk2")).unwrap();
        let before = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let f = conf(
            &t,
            "Z /v/tree 0700\nz /v/lnk 0600\nz /v/lnk2 0600\nZ /v/lnk 0600",
            true,
            false,
        );
        assert_eq!(f, Vec::<String>::new());
        // What the links lead to, outside and inside, is as it was.
        assert_eq!(before(&file), 0o604);
        assert_eq!(before(&dir), 0o705);
        assert_eq!(before(&inner), 0o606);
        assert_eq!(mode(&t, "v/target"), 0o640);
        // The links themselves are still links, and what is really in the tree changed.
        for l in [
            "v/tree/to_file",
            "v/tree/to_dir",
            "v/tree/to_target",
            "v/lnk",
        ] {
            assert!(fs::symlink_metadata(t.path().join(l))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert_eq!(
            (mode(&t, "v/tree"), mode(&t, "v/tree/real")),
            (0o700, 0o700)
        );
    }

    #[test]
    fn files_are_never_more_open_than_their_mode() {
        // The umask only takes bits away, so a file made with 0600 is never readable by others,
        // not even before its mode is set exactly.
        let t = TempDir::new();
        let dir = Path::new("v");
        fs::create_dir_all(t.path().join(dir)).unwrap();
        let parent = locate(t.path(), "/v/f", false).unwrap().unwrap();
        let fd = rfs::openat(
            parent.dir.as_fd(),
            "f",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o600),
        )
        .unwrap();
        assert_eq!(
            rfs::fstat(&fd).unwrap().st_mode & 0o777 & !0o600,
            0,
            "made with more than the mode says"
        );
        // And an existing link is never written through, wherever it points.
        let outside = TempDir::new();
        let victim = outside.write("victim", "keep");
        symlink(&victim, t.path().join("v/ln")).unwrap();
        symlink(&victim, t.path().join("v/ln2")).unwrap();
        let f = conf(
            &t,
            "f /v/ln 0600 - - - bad\nF /v/ln2 0600 - - - bad",
            true,
            false,
        );
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        // A link that dangles is not created through either.
        symlink(outside.path().join("new"), t.path().join("v/dangling")).unwrap();
        let f = conf(&t, "f /v/dangling 0600 - - - bad", true, false);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(!outside.path().join("new").exists());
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

    /// systemd ignores every failure while creating a line with `-`, and only that: removing a path
    /// it cannot remove is still an error, and so is a line without the `-`.
    #[test]
    fn a_minus_ignores_failures_while_creating_only() {
        let t = TempDir::new();
        t.write("v/file", "x");
        t.write("v/full/a", "a");
        t.write("v/link-target", "t");
        t.link("v/ln", "/link-target");
        // Creating: a directory over a file, a file over a directory, a path below a file, a file
        // over a link.
        let f = conf(
            &t,
            "d- /v/file\nf- /v/full\nd- /v/file/under\nF- /v/ln - - - - x\nd /v/file2/ok",
            true,
            false,
        );
        assert_eq!(f, Vec::<String>::new());
        assert!(t.path().join("v/file2/ok").is_dir());
        // The same lines without the `-` fail.
        let f = conf(
            &t,
            "d /v/file\nf /v/full\nd /v/file/under\nF /v/ln - - - - x",
            true,
            false,
        );
        assert_eq!(f.len(), 4, "{f:?}");
        // Removing: `r-` on a directory that is not empty still fails and says so.
        let f = conf(&t, "r- /v/full\nR- /v/file\nr- /v/missing", false, true);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].starts_with("t:1: /v/full: "), "{f:?}");
        assert!(!t.path().join("v/file").exists());
    }

    #[test]
    fn a_step_that_removes_cannot_be_run_as_a_creation() {
        let t = TempDir::new();
        t.write("v/keep", "k");
        let (items, _) = parse("r /v/keep\nR /v/new/deeper/x", "t");
        let steps: Vec<Step> = items.into_iter().map(Step::Create).collect();
        let f = apply(t.path(), &steps);
        assert_eq!(f.len(), 2, "{f:?}");
        // Nothing was removed, and no parent made on the way to what would not be made.
        assert!(t.path().join("v/keep").exists() && !t.path().join("v/new").exists());
        // And the other way round, a step that makes does nothing when run as a removal.
        let (items, _) = parse("d /v/made", "t");
        let steps: Vec<Step> = items.into_iter().map(Step::Remove).collect();
        assert!(apply(t.path(), &steps).is_empty());
        assert!(!t.path().join("v/made").exists());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_said_and_the_rest_is_still_applied() {
        let t = TempDir::new();
        t.write("usr/lib/tmpfiles.d/a.conf", "d /v/a\n");
        // Not UTF-8: systemd would read it, rookery does not, and says so.
        let bad = t.path().join("usr/lib/tmpfiles.d/b.conf");
        fs::write(&bad, b"d /v/b\n# \xff\xfe\n").unwrap();
        t.write("usr/lib/tmpfiles.d/c.conf", "d /v/c\n");
        let report = run(
            t.path(),
            Options {
                create: true,
                ..Default::default()
            },
        );
        assert_eq!(report.failures, Vec::<String>::new());
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(
            report.warnings[0].starts_with("/usr/lib/tmpfiles.d/b.conf: cannot read, skipping: "),
            "{report:?}"
        );
        assert!(t.path().join("v/a").is_dir() && t.path().join("v/c").is_dir());
        assert!(!t.path().join("v/b").exists());
    }

    #[test]
    fn parents_are_made_but_not_where_a_link_leads() {
        let t = TempDir::new();
        t.link("v/dangling", "/missing/dir");
        t.link("v/ok", "/v/real");
        fs::create_dir_all(t.path().join("v/real")).unwrap();
        let f = conf(
            &t,
            "f /v/dangling/file - - - - x\nd /v/ok/made\nd /v/p/q/r",
            true,
            false,
        );
        // As systemd: the missing directory behind the link is not made, and that is an error.
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].starts_with("t:1: /v/dangling/file: "), "{f:?}");
        assert!(!t.path().join("missing").exists());
        assert!(t.path().join("v/real/made").is_dir() && t.path().join("v/p/q/r").is_dir());
        assert_eq!((mode(&t, "v/p"), mode(&t, "v/p/q")), (0o755, 0o755));
        // A directory is not entered through a link that was swapped in for it.
        let outside = TempDir::new();
        let dir = outside.path().join("d");
        fs::create_dir(&dir).unwrap();
        symlink(&dir, t.path().join("v/swapped")).unwrap();
        let fd = rfs::openat(CWD, t.path(), OFlags::PATH, Mode::empty()).unwrap();
        assert!(open_dir_path(fd.as_fd(), OsStr::new("v")).is_ok());
        let v = open_dir_path(fd.as_fd(), OsStr::new("v")).unwrap();
        assert!(open_dir_path(v.as_fd(), OsStr::new("swapped")).is_err());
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
