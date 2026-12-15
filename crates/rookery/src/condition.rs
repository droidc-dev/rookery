//! `Condition*=` and `Assert*=` from `[Unit]` (`systemd.unit(5)`, "Conditions and Asserts").
//!
//! Each assignment may start with `|` (a triggering condition) and then `!` (negated), in that order.
//! An empty assignment resets the list of that kind. A unit's conditions pass when every
//! non-triggering one passes and, if there are triggering ones, at least one of them does. A failed
//! condition skips the unit quietly; a failed assert fails the start.
//!
//! The checks are evaluated against a [`Host`], which the manager fills in from the guest. Checks the
//! stand-in can't answer under droidc pass, with a [`Notice`], so a unit isn't skipped for a reason
//! that has nothing to do with it.

use std::fs;
use std::path::{Path, PathBuf};

use crate::loader::LoadedUnit;
use crate::options::Notice;

/// Facts conditions are checked against.
#[derive(Clone, Debug, Default)]
pub struct Host {
    pub user_name: Option<String>,
    pub uid: Option<u32>,
    /// Names and ids of the groups the manager runs as.
    pub groups: Vec<String>,
    pub gids: Vec<u32>,
    pub environment: Vec<(String, String)>,
    pub kernel_command_line: Option<String>,
    /// The manager booted into a first boot (see [`first_boot_from_machine_id`]). The marker
    /// `/run/systemd/first-boot` under [`Host::root`] also makes it one, checked each time as systemd does.
    pub first_boot: bool,
    /// The guest's root, where `ConditionFirstBoot=` looks for its marker and `ConditionNeedsUpdate=`
    /// for `/usr` and the stamps. `None` answers "not a first boot, no update needed", so a host that
    /// doesn't know its guest's root skips those units.
    pub root: Option<PathBuf>,
    pub architecture: Option<String>,
}

/// Where systemd leaves the mark of a first boot while the system is still coming up.
pub const FIRST_BOOT_MARKER: &str = "/run/systemd/first-boot";

/// The stamp a package manager touches in `/etc` or `/var` once it has updated them for the `/usr` it
/// finds (`systemd.unit(5)`, `ConditionNeedsUpdate=`).
pub const UPDATE_STAMP: &str = ".updated";

/// Whether the guest at `root` is booting for the first time: its `/etc/machine-id` says
/// `uninitialized`, as the image of an ostree or bootc system ships it (`machine-id(5)`). Measured
/// against systemd 262: a missing, empty or valid id makes no first boot (an empty one is filled in
/// quietly), so those answer `false` here too.
pub fn first_boot_from_machine_id(root: &Path) -> bool {
    fs::read_to_string(guest_path(root, "/etc/machine-id"))
        .is_ok_and(|id| id.trim() == "uninitialized")
}

/// Whether the `dir` (`/etc` or `/var`, in practice) of the guest at `root` needs an update: its
/// `.updated` stamp is missing or older (by its modification time, to the nanosecond; the content
/// isn't read) than the guest's `/usr`. A `/usr` that can't be read needs nothing.
pub fn needs_update(root: &Path, dir: &str) -> bool {
    let Ok(usr) = fs::metadata(guest_path(root, "/usr")).and_then(|m| m.modified()) else {
        return false;
    };
    let stamp = guest_path(root, &format!("{dir}/{UPDATE_STAMP}"));
    match fs::metadata(stamp).and_then(|m| m.modified()) {
        Ok(stamp) => usr > stamp,
        Err(_) => true,
    }
}

fn guest_path(root: &Path, guest: &str) -> PathBuf {
    root.join(guest.trim_start_matches('/'))
}

/// `dir` as `ConditionNeedsUpdate=` reads it: slashes and `.` simplified away. `None` for a path that
/// is relative or climbs with `..`: systemd drops such a condition (it passes, negated or not).
fn simplified_dir(dir: &str) -> Option<String> {
    if !dir.starts_with('/') {
        return None;
    }
    let mut out = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            return None;
        }
        out.push('/');
        out.push_str(part);
    }
    Some(out)
}

/// What a check's value says before the host is asked.
enum Value {
    Ask,
    /// The condition doesn't count at all, as if the line weren't there.
    Dropped,
    /// It can't be true, and negating it doesn't help.
    Fails,
}

fn classify(c: &Check) -> Value {
    match c
        .key
        .trim_start_matches("Condition")
        .trim_start_matches("Assert")
    {
        "FirstBoot" if crate::syntax::parse_bool(&c.value).is_none() => Value::Fails,
        "NeedsUpdate" if simplified_dir(&c.value).is_none() => Value::Dropped,
        _ => Value::Ask,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub key: String,
    pub value: String,
    pub trigger: bool,
    pub negate: bool,
    pub assert: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    /// A condition failed: the unit is skipped. Holds the check that decided it.
    ConditionFailed(Check),
    /// An assert failed: the start fails.
    AssertFailed(Check),
}

/// The checks of `unit`, after empty assignments reset their kind.
pub fn checks(unit: &LoadedUnit) -> Vec<Check> {
    let mut keys: Vec<&str> = Vec::new();
    for a in &unit.assignments {
        if a.section == "Unit"
            && (a.key.starts_with("Condition") || a.key.starts_with("Assert"))
            && !keys.contains(&a.key.as_str())
        {
            keys.push(&a.key);
        }
    }
    let mut out = Vec::new();
    for key in keys {
        for a in unit.list("Unit", key) {
            let assert = key.starts_with("Assert");
            let mut v = a.value.as_str();
            let trigger = v.starts_with('|');
            if trigger {
                v = v[1..].trim_start();
            }
            let negate = v.starts_with('!');
            if negate {
                v = v[1..].trim_start();
            }
            out.push(Check {
                key: key.to_string(),
                value: v.to_string(),
                trigger,
                negate,
                assert,
            });
        }
    }
    out
}

/// Evaluates `unit`'s conditions and asserts. Notices are added for checks that couldn't be answered.
pub fn evaluate(unit: &LoadedUnit, host: &Host, notices: &mut Vec<Notice>) -> Outcome {
    let all = checks(unit);
    for (assert, fail) in [
        (false, Outcome::ConditionFailed as fn(Check) -> Outcome),
        (true, Outcome::AssertFailed),
    ] {
        let group: Vec<&Check> = all.iter().filter(|c| c.assert == assert).collect();
        let mut any_trigger = None;
        let mut first_failed_trigger = None;
        for c in &group {
            let ok = match classify(c) {
                Value::Dropped => continue,
                Value::Fails => false,
                Value::Ask => test(c, host, unit, notices) != c.negate,
            };
            if c.trigger {
                if ok {
                    any_trigger = Some(true);
                } else {
                    any_trigger.get_or_insert(false);
                    first_failed_trigger.get_or_insert((*c).clone());
                }
            } else if !ok {
                return fail((*c).clone());
            }
        }
        if any_trigger == Some(false) {
            return fail(first_failed_trigger.expect("a failed trigger was recorded"));
        }
    }
    Outcome::Pass
}

/// The check's raw result, before negation.
fn test(c: &Check, host: &Host, unit: &LoadedUnit, notices: &mut Vec<Notice>) -> bool {
    let kind = c
        .key
        .trim_start_matches("Condition")
        .trim_start_matches("Assert");
    let v = c.value.as_str();
    let p = Path::new(v);
    match kind {
        "PathExists" => fs::symlink_metadata(p).is_ok(),
        "PathExistsGlob" => glob_any(v),
        "PathIsDirectory" => p.is_dir(),
        "PathIsSymbolicLink" => fs::symlink_metadata(p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false),
        "PathIsMountPoint" => is_mount_point(p),
        "PathIsReadWrite" => is_read_write(p),
        "DirectoryNotEmpty" => fs::read_dir(p)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false),
        "FileNotEmpty" => fs::metadata(p)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false),
        "FileIsExecutable" => is_executable(p),
        "User" => match v {
            "@system" => host.uid.is_some_and(|u| u < 1000),
            _ => {
                host.user_name.as_deref() == Some(v)
                    || v.parse::<u32>().is_ok_and(|u| host.uid == Some(u))
            }
        },
        "Group" => {
            host.groups.iter().any(|g| g == v)
                || v.parse().is_ok_and(|g: u32| host.gids.contains(&g))
        }
        "Environment" => match v.split_once('=') {
            Some((k, val)) => host.environment.iter().any(|(ek, ev)| ek == k && ev == val),
            None => host.environment.iter().any(|(ek, _)| ek == v),
        },
        "KernelCommandLine" => {
            let cmdline = host.kernel_command_line.as_deref().unwrap_or("");
            cmdline.split_whitespace().any(|w| {
                if v.contains('=') {
                    w == v
                } else {
                    w == v || w.split_once('=').is_some_and(|(k, _)| k == v)
                }
            })
        }
        "FirstBoot" => {
            let marker = host
                .root
                .as_ref()
                .is_some_and(|r| fs::metadata(guest_path(r, FIRST_BOOT_MARKER)).is_ok());
            crate::syntax::parse_bool(v).is_some_and(|b| b == (host.first_boot || marker))
        }
        "NeedsUpdate" => match (&host.root, simplified_dir(v)) {
            (Some(root), Some(dir)) => needs_update(root, &dir),
            _ => false,
        },
        "Architecture" => host.architecture.as_deref() == Some(v),
        "Virtualization" => virtualization(v),
        // No LSMs, capabilities or cgroup controllers are visible to the guest under droidc.
        "Security" | "Capability" | "ControlGroupController" => false,
        "Host" | "KernelVersion" | "Firmware" | "CPUs" | "CPUFeature" | "Memory" | "OSRelease"
        | "ACPower" | "Credential" | "MemoryPressure" | "CPUPressure" | "IOPressure" => {
            notices.push(Notice::new(
                &unit.id,
                &c.key,
                v,
                "not checked under droidc, assuming it holds",
            ));
            !c.negate
        }
        _ => {
            notices.push(Notice::new(
                &unit.id,
                &c.key,
                v,
                "not recognised by droidc, assuming it holds",
            ));
            !c.negate
        }
    }
}

/// `ConditionVirtualization=` as droidc answers it: the guest is a container that systemd has no name
/// for (`container-other`), never a VM.
fn virtualization(v: &str) -> bool {
    match v {
        "container" | "container-other" => true,
        "vm" | "private-users" => false,
        other => crate::syntax::parse_bool(other).unwrap_or(false),
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn is_read_write(p: &Path) -> bool {
    // Under proot the guest's mounts aren't real; a path counts as read-write when it can be written.
    fs::metadata(p)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false)
}

fn is_mount_point(p: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let target = p.display().to_string();
    mounts
        .lines()
        .any(|l| l.split(' ').nth(4) == Some(target.as_str()))
}

/// A small `*`/`?` glob over one directory level per component, enough for unit conditions.
fn glob_any(pattern: &str) -> bool {
    fn matches(pat: &[u8], s: &[u8]) -> bool {
        match (pat.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => matches(&pat[1..], s) || (!s.is_empty() && matches(pat, &s[1..])),
            (Some(b'?'), Some(_)) => matches(&pat[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => matches(&pat[1..], &s[1..]),
            _ => false,
        }
    }
    let mut paths = vec![std::path::PathBuf::from("/")];
    for comp in pattern.split('/').filter(|c| !c.is_empty()) {
        let mut next = Vec::new();
        for base in &paths {
            if comp.contains(['*', '?']) {
                let Ok(rd) = fs::read_dir(base) else { continue };
                for e in rd.flatten() {
                    if matches(comp.as_bytes(), e.file_name().as_encoded_bytes()) {
                        next.push(e.path());
                    }
                }
            } else {
                let p = base.join(comp);
                if fs::symlink_metadata(&p).is_ok() {
                    next.push(p);
                }
            }
        }
        paths = next;
    }
    !paths.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::loader::Loader;
    use crate::paths::SearchPath;

    fn unit_with(t: &TempDir, body: &str) -> LoadedUnit {
        t.write(
            "units/a.service",
            &format!("[Unit]\n{body}\n[Service]\nExecStart=/x\n"),
        );
        Loader::new(SearchPath::from_dirs([t.path().join("units")]))
            .load_str("a.service")
            .unwrap()
    }

    #[test]
    fn prefixes_and_resets() {
        let t = TempDir::new();
        let u = unit_with(&t, "ConditionPathExists=|!/a\nConditionPathExists=\nConditionPathExists=| ! /b\nAssertUser=k");
        let c = checks(&u);
        assert_eq!(c.len(), 2);
        assert_eq!(
            (c[0].value.as_str(), c[0].trigger, c[0].negate, c[0].assert),
            ("/b", true, true, false)
        );
        assert!(c[1].assert);
    }

    #[test]
    fn paths() {
        let t = TempDir::new();
        let f = t.write("f", "x");
        let empty = t.write("e", "");
        let d = t.path().join("d");
        fs::create_dir(&d).unwrap();
        let u = unit_with(
            &t,
            &format!(
                "ConditionPathExists={f}\nConditionPathIsDirectory={d}\nConditionFileNotEmpty={f}\nConditionPathExists=!{}/nope\nConditionDirectoryNotEmpty=!{d}",
                t.path().display(),
                f = f.display(),
                d = d.display()
            ),
        );
        assert_eq!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::Pass);

        let u = unit_with(&t, &format!("ConditionFileNotEmpty={}", empty.display()));
        assert!(
            matches!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::ConditionFailed(c) if c.key == "ConditionFileNotEmpty")
        );
    }

    #[test]
    fn triggers_need_one() {
        let t = TempDir::new();
        let f = t.write("f", "x");
        let u = unit_with(
            &t,
            &format!(
                "ConditionPathExists=|/nope\nConditionPathExists=|{}",
                f.display()
            ),
        );
        assert_eq!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::Pass);
        let u = unit_with(
            &t,
            "ConditionPathExists=|/nope\nConditionPathExists=|/nope2",
        );
        assert!(
            matches!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::ConditionFailed(c) if c.value == "/nope")
        );
    }

    #[test]
    fn asserts_fail_the_start() {
        let t = TempDir::new();
        let u = unit_with(&t, "AssertPathExists=/nope");
        assert!(matches!(
            evaluate(&u, &Host::default(), &mut vec![]),
            Outcome::AssertFailed(_)
        ));
        // A failed condition wins over a failed assert: the unit is skipped, not failed.
        let u = unit_with(&t, "AssertPathExists=/nope\nConditionPathExists=/nope");
        assert!(matches!(
            evaluate(&u, &Host::default(), &mut vec![]),
            Outcome::ConditionFailed(_)
        ));
    }

    #[test]
    fn host_facts() {
        let t = TempDir::new();
        let host = Host {
            user_name: Some("k".into()),
            uid: Some(10123),
            groups: vec!["wheel".into()],
            environment: vec![("container".into(), "droidc".into())],
            kernel_command_line: Some("quiet root=/dev/x rw".into()),
            first_boot: true,
            ..Default::default()
        };
        let u = unit_with(
            &t,
            "ConditionUser=k\nConditionUser=!@system\nConditionGroup=wheel\nConditionEnvironment=container=droidc\nConditionEnvironment=container\nConditionKernelCommandLine=root\nConditionKernelCommandLine=quiet\nConditionKernelCommandLine=!root=/dev/y\nConditionFirstBoot=yes\nConditionNeedsUpdate=!/etc",
        );
        assert_eq!(evaluate(&u, &host, &mut vec![]), Outcome::Pass);
    }

    #[test]
    fn virtualization_is_an_unnamed_container() {
        let t = TempDir::new();
        let u = unit_with(
            &t,
            "ConditionVirtualization=container\nConditionVirtualization=yes\nConditionVirtualization=!vm\nConditionVirtualization=!docker",
        );
        assert_eq!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::Pass);
    }

    #[test]
    fn no_lsm_caps_or_cgroups() {
        let t = TempDir::new();
        let u = unit_with(&t, "ConditionSecurity=!selinux\nConditionCapability=!CAP_SYS_ADMIN\nConditionControlGroupController=!memory");
        assert_eq!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::Pass);
    }

    #[test]
    fn unanswerable_checks_pass_with_a_notice() {
        let t = TempDir::new();
        let u = unit_with(
            &t,
            "ConditionACPower=true\nConditionKernelVersion=!<4.0\nConditionMadeUp=1",
        );
        let mut notices = Vec::new();
        assert_eq!(evaluate(&u, &Host::default(), &mut notices), Outcome::Pass);
        assert_eq!(notices.len(), 3);
        assert_eq!(
            notices[0].to_string(),
            "a.service: ignoring ConditionACPower=true (not checked under droidc, assuming it holds)"
        );
        assert_eq!(
            notices[2].to_string(),
            "a.service: ignoring ConditionMadeUp=1 (not recognised by droidc, assuming it holds)"
        );
    }

    /// Whether `key=value`, alone in a unit, passes on `host`.
    fn holds(t: &TempDir, key: &str, value: &str, host: &Host) -> bool {
        let u = unit_with(t, &format!("{key}={value}"));
        evaluate(&u, host, &mut vec![]) == Outcome::Pass
    }

    /// Every kind of check can fail. A kind the stand-in forgot would pass, as unknown kinds do.
    #[test]
    fn each_kind_can_fail() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        let root = t.path().display().to_string();
        let file = t.write("f", "x");
        let file = file.display().to_string();
        let empty_dir = t.path().join("empty");
        fs::create_dir(&empty_dir).unwrap();
        let empty_dir = empty_dir.display().to_string();
        let link = t.link("l", &file).display().to_string();
        let ro = t.write("ro", "x");
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
        let ro = ro.display().to_string();
        let tool = t.write("bin/tool", "#!/bin/sh\n");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let plain = t.write("bin/plain", "x");
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        let bin = format!("{root}/bin");
        let host = Host::default();

        let cases: &[(&str, &str, bool)] = &[
            ("ConditionPathExistsGlob", &format!("{bin}/t??l"), true),
            ("ConditionPathExistsGlob", &format!("{bin}/x*"), false),
            ("ConditionPathExistsGlob", &format!("{bin}/*z"), false),
            ("ConditionPathExistsGlob", &format!("{bin}/tool?"), false),
            ("ConditionPathExistsGlob", &format!("{root}/nope*/x"), false),
            ("ConditionPathIsDirectory", &root, true),
            ("ConditionPathIsDirectory", &file, false),
            ("ConditionPathIsSymbolicLink", &link, true),
            ("ConditionPathIsSymbolicLink", &file, false),
            ("ConditionPathIsMountPoint", "/", true),
            ("ConditionPathIsMountPoint", &empty_dir, false),
            ("ConditionPathIsReadWrite", &file, true),
            ("ConditionPathIsReadWrite", &ro, false),
            ("ConditionPathIsReadWrite", &format!("{root}/nope"), false),
            ("ConditionDirectoryNotEmpty", &root, true),
            ("ConditionDirectoryNotEmpty", &empty_dir, false),
            (
                "ConditionFileIsExecutable",
                &tool.display().to_string(),
                true,
            ),
            (
                "ConditionFileIsExecutable",
                &plain.display().to_string(),
                false,
            ),
            ("ConditionFileIsExecutable", &bin, false),
            ("ConditionNeedsUpdate", "/etc", false),
            ("ConditionFirstBoot", "yes", false),
            ("ConditionFirstBoot", "no", true),
            ("ConditionArchitecture", "x86-64", false),
            ("ConditionVirtualization", "container-other", true),
            ("ConditionVirtualization", "vm", false),
            ("ConditionVirtualization", "private-users", false),
            ("ConditionVirtualization", "no", false),
            ("ConditionSecurity", "selinux", false),
            ("ConditionCapability", "CAP_SYS_ADMIN", false),
            ("ConditionControlGroupController", "memory", false),
            ("ConditionUser", "k", false),
            ("ConditionGroup", "wheel", false),
            ("ConditionEnvironment", "container", false),
            ("ConditionKernelCommandLine", "quiet", false),
        ];
        for (key, value, want) in cases {
            assert_eq!(holds(&t, key, value, &host), *want, "{key}={value}");
        }
    }

    #[test]
    fn host_facts_can_fail() {
        let t = TempDir::new();
        let host = Host {
            user_name: Some("k".into()),
            uid: Some(10123),
            groups: vec!["wheel".into()],
            gids: vec![10],
            environment: vec![("container".into(), "droidc".into())],
            kernel_command_line: Some("quiet root=/dev/x rw".into()),
            architecture: Some("arm64".into()),
            ..Default::default()
        };
        let cases: &[(&str, &str, bool)] = &[
            ("ConditionUser", "j", false),
            ("ConditionUser", "10123", true),
            ("ConditionUser", "10124", false),
            ("ConditionUser", "@system", false),
            ("ConditionGroup", "audio", false),
            ("ConditionGroup", "10", true),
            ("ConditionGroup", "11", false),
            ("ConditionEnvironment", "container=other", false),
            ("ConditionEnvironment", "nope", false),
            ("ConditionKernelCommandLine", "splash", false),
            ("ConditionKernelCommandLine", "root=/dev/x", true),
            ("ConditionKernelCommandLine", "root=/dev/y", false),
            ("ConditionArchitecture", "arm64", true),
            ("ConditionArchitecture", "x86-64", false),
        ];
        for (key, value, want) in cases {
            assert_eq!(holds(&t, key, value, &host), *want, "{key}={value}");
        }

        // System users are the ones below 1000.
        for (uid, want) in [(0, true), (999, true), (1000, false)] {
            let h = Host {
                uid: Some(uid),
                ..Default::default()
            };
            assert_eq!(holds(&t, "ConditionUser", "@system", &h), want, "uid {uid}");
        }
    }

    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &Path, t: SystemTime) {
        fs::File::open(path).unwrap().set_modified(t).unwrap();
    }

    /// A guest root whose `/usr` was modified at `usr`.
    fn guest(t: &TempDir, usr: SystemTime) {
        fs::create_dir_all(t.path().join("usr")).unwrap();
        set_mtime(&t.path().join("usr"), usr);
    }

    fn stamp(t: &TempDir, dir: &str, mtime: SystemTime) {
        let p = t.write(&format!("{dir}/.updated"), "");
        set_mtime(&p, mtime);
    }

    fn usr_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 500)
    }

    #[test]
    fn machine_id_says_first_boot() {
        for (id, want) in [
            (Some("uninitialized\n"), true),
            (Some("uninitialized"), true),
            (Some(""), false),
            (Some("0b6656984c524800819ed3e18878ccd7\n"), false),
            (Some("hello\n"), false),
            (None, false),
        ] {
            let t = TempDir::new();
            if let Some(id) = id {
                t.write("etc/machine-id", id);
            }
            assert_eq!(first_boot_from_machine_id(t.path()), want, "{id:?}");
        }
    }

    #[test]
    fn stamps_older_than_usr_need_an_update() {
        let usr = usr_time();
        let t = TempDir::new();
        guest(&t, usr);
        // No stamp yet.
        assert!(needs_update(t.path(), "/etc"));
        for (stamp_at, want) in [
            (usr - Duration::from_secs(100), true),
            (usr - Duration::from_nanos(1), true),
            (usr, false),
            (usr + Duration::from_nanos(1), false),
            (usr + Duration::from_secs(100), false),
        ] {
            stamp(&t, "etc", stamp_at);
            assert_eq!(needs_update(t.path(), "/etc"), want, "{stamp_at:?}");
        }
        // Each directory has its own stamp, and the content of a stamp counts for nothing.
        stamp(&t, "var", usr - Duration::from_secs(1));
        fs::write(
            t.path().join("var/.updated"),
            "TIMESTAMP_NSEC=99999999999999999999\n",
        )
        .unwrap();
        set_mtime(&t.path().join("var/.updated"), usr - Duration::from_secs(1));
        assert!(needs_update(t.path(), "/var"));
        assert!(!needs_update(t.path(), "/etc"));
        // A stamp is followed through a link.
        t.link("srv/.updated", t.path().join("etc/.updated"));
        assert!(!needs_update(t.path(), "/srv"));
    }

    #[test]
    fn no_usr_needs_nothing() {
        let t = TempDir::new();
        assert!(!needs_update(t.path(), "/etc"));
        stamp(&t, "etc", SystemTime::UNIX_EPOCH);
        assert!(!needs_update(t.path(), "/etc"));
    }

    #[test]
    fn first_boot_condition() {
        let t = TempDir::new();
        let none = Host::default();
        let flagged = Host {
            first_boot: true,
            ..Default::default()
        };
        let rooted = Host {
            root: Some(t.path().to_path_buf()),
            ..Default::default()
        };
        for (value, host, want) in [
            ("yes", &none, false),
            ("no", &none, true),
            ("yes", &flagged, true),
            ("no", &flagged, false),
            ("true", &flagged, true),
            ("0", &flagged, false),
            ("yes", &rooted, false),
            ("no", &rooted, true),
        ] {
            assert_eq!(
                holds(&t, "ConditionFirstBoot", value, host),
                want,
                "{value}"
            );
        }
        // The marker is looked at each time, and a link to it counts.
        t.write("run/systemd/first-boot", "");
        assert!(holds(&t, "ConditionFirstBoot", "yes", &rooted));
        assert!(!holds(&t, "ConditionFirstBoot", "no", &rooted));
        assert!(!holds(&t, "ConditionFirstBoot", "yes", &none));
    }

    #[test]
    fn first_boot_needs_a_boolean() {
        let t = TempDir::new();
        // Neither the value nor its negation holds.
        for key in ["ConditionFirstBoot", "AssertFirstBoot"] {
            for value in ["foo", "!foo", "|foo", "|!foo"] {
                let u = unit_with(&t, &format!("{key}={value}"));
                let out = evaluate(&u, &Host::default(), &mut vec![]);
                let failed = if key.starts_with("Assert") {
                    matches!(out, Outcome::AssertFailed(_))
                } else {
                    matches!(out, Outcome::ConditionFailed(_))
                };
                assert!(failed, "{key}={value}: {out:?}");
            }
        }
    }

    #[test]
    fn needs_update_condition() {
        let usr = usr_time();
        let t = TempDir::new();
        guest(&t, usr);
        let host = Host {
            root: Some(t.path().to_path_buf()),
            ..Default::default()
        };
        // No stamp: both need an update, and so does any other directory.
        for (value, want) in [
            ("/etc", true),
            ("/var", true),
            ("!/etc", false),
            ("/usr", true),
        ] {
            assert_eq!(
                holds(&t, "ConditionNeedsUpdate", value, &host),
                want,
                "{value}"
            );
        }
        stamp(&t, "etc", usr);
        stamp(&t, "var", usr - Duration::from_secs(1));
        for (value, want) in [
            ("/etc", false),
            ("!/etc", true),
            ("/var", true),
            // Written another way, the same directory.
            ("//etc", false),
            ("/etc/", false),
            ("/etc/.", false),
            ("/./var", true),
            ("/var//", true),
            ("!/var//", false),
        ] {
            assert_eq!(
                holds(&t, "ConditionNeedsUpdate", value, &host),
                want,
                "{value}"
            );
        }
        // Without a root there is nothing to compare.
        assert!(!holds(&t, "ConditionNeedsUpdate", "/var", &Host::default()));
    }

    #[test]
    fn needs_update_ignores_what_it_cant_read() {
        let t = TempDir::new();
        // Relative paths and `..` drop the condition: it passes either way, and so does a unit
        // whose only triggering conditions are dropped.
        for value in [
            "etc",
            "!etc",
            "/etc/../var",
            "!/etc/../var",
            "|etc",
            "|!/etc/..",
        ] {
            let u = unit_with(&t, &format!("ConditionNeedsUpdate={value}"));
            assert_eq!(
                evaluate(&u, &Host::default(), &mut vec![]),
                Outcome::Pass,
                "{value}"
            );
        }
        let u = unit_with(&t, "ConditionNeedsUpdate=|etc\nConditionNeedsUpdate=|/etc");
        assert!(matches!(
            evaluate(&u, &Host::default(), &mut vec![]),
            Outcome::ConditionFailed(c) if c.value == "/etc"
        ));
    }

    #[test]
    fn executable_and_glob() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        let f = t.write("bin/tool", "#!/bin/sh\n");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        let g = format!("{}/bin/to*", t.path().display());
        let u = unit_with(&t, &format!("ConditionFileIsExecutable={}\nConditionPathExistsGlob={g}\nConditionPathExistsGlob=!{}/bin/x?", f.display(), t.path().display()));
        assert_eq!(evaluate(&u, &Host::default(), &mut vec![]), Outcome::Pass);
    }
}
