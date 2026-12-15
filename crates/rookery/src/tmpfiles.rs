//! `tmpfiles.d(5)` configuration: which files `systemd-tmpfiles` reads, and the one rewrite droidc
//! needs before it hands them to the image's own `systemd-tmpfiles`.
//!
//! A bootc image ships `/var` empty and leaves it to `systemd-tmpfiles-setup.service` to build at boot
//! (#48). Until the stand-in runs that unit itself, droidc runs the image's `systemd-tmpfiles` directly
//! (`droidc::boot`). Without root, every line that names an owner fails with `EPERM` before its mode is
//! applied, although the guest's one user owns every file anyway. [`merged_config`] therefore gives
//! `systemd-tmpfiles` the image's configuration with the user and group columns set to `-` (the
//! invoking user, as the manual defines it), and nothing else changed.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// The configuration directories, highest priority first (`tmpfiles.d(5)`, "Configuration Directories
/// and Precedence"). A file in an earlier directory replaces the file of the same name in a later one.
pub const CONFIG_DIRS: [&str; 4] = [
    "/etc/tmpfiles.d",
    "/run/tmpfiles.d",
    "/usr/local/lib/tmpfiles.d",
    "/usr/lib/tmpfiles.d",
];

/// How many symlinks [`resolve_in_root`] follows before it gives up.
const MAX_LINKS: usize = 32;

/// One configuration file that applies, by its path in the guest and on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigFile {
    /// Where the guest sees it, e.g. `/usr/lib/tmpfiles.d/var.conf`.
    pub guest: PathBuf,
    /// Where it is read from: `guest` under `root`, with symlinks resolved inside `root`.
    pub host: PathBuf,
}

/// The `*.conf` files that apply in the guest rooted at `root`, in the order `systemd-tmpfiles` reads
/// them: sorted by file name, each name taken from the highest-priority directory that has it. A name
/// whose winning file is a symlink to `/dev/null` is masked and left out, as are empty files, which
/// contribute nothing either way.
pub fn config_files(root: &Path) -> Vec<ConfigFile> {
    config_files_in(root, &CONFIG_DIRS)
}

/// [`config_files`] for any `*.d` family that follows the same rules (`sysusers.d(5)` does), given its
/// directories, highest priority first.
pub fn config_files_in(root: &Path, dirs: &[&str]) -> Vec<ConfigFile> {
    let mut by_name: BTreeMap<String, ConfigFile> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(under(root, Path::new(*dir))) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".conf") || name.starts_with('.') || by_name.contains_key(&name) {
                continue;
            }
            let guest = Path::new(*dir).join(&name);
            let host = resolve_in_root(root, &guest);
            // Claimed even when masked: a mask in /etc hides the /usr/lib file of the same name.
            by_name.insert(name, ConfigFile { guest, host });
        }
    }
    by_name
        .into_values()
        .filter(|f| {
            f.host != Path::new("/dev/null")
                && std::fs::metadata(&f.host).is_ok_and(|m| m.is_file() && m.len() > 0)
        })
        .collect()
}

/// `path` (absolute, in the guest) on the host, following symlinks the way the guest would: an
/// absolute target is taken relative to `root`, so nothing resolves outside it. A link to `/dev/null`
/// comes back as `/dev/null` itself, whatever `root` is, so a mask can be told apart.
pub fn resolve_in_root(root: &Path, path: &Path) -> PathBuf {
    let mut guest = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let host = under(root, &guest);
        match std::fs::read_link(&host) {
            Ok(target) => {
                let next = if target.is_absolute() {
                    target
                } else {
                    guest.parent().unwrap_or(Path::new("/")).join(target)
                };
                if next == Path::new("/dev/null") {
                    return next;
                }
                guest = next;
            }
            Err(_) => return host,
        }
    }
    under(root, &guest)
}

fn under(root: &Path, guest: &Path) -> PathBuf {
    root.join(guest.strip_prefix("/").unwrap_or(guest))
}

/// The configuration that applies under `root`, as one text `systemd-tmpfiles` can read from standard
/// input: each file's lines in order, after a comment naming the file (so its warnings can be traced
/// back). With `strip_ownership`, every line goes through [`without_ownership`].
pub fn merged_config(root: &Path, strip_ownership: bool) -> String {
    let mut out = String::new();
    for f in config_files(root) {
        let Ok(text) = std::fs::read_to_string(&f.host) else {
            continue;
        };
        out.push_str("# ");
        out.push_str(&f.guest.display().to_string());
        out.push('\n');
        for line in text.lines() {
            if strip_ownership {
                out.push_str(&without_ownership(line));
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
    }
    out
}

/// `line` with its user and group columns (the fourth and fifth) set to `-`, so `systemd-tmpfiles` gives
/// what it creates to the user who runs it. Comments, blank lines and lines that name no owner come back
/// unchanged, and so does every other column, quoting and spacing included.
pub fn without_ownership(line: &str) -> Cow<'_, str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
        return Cow::Borrowed(line);
    }
    let fields = field_spans(line, 5);
    let owners: Vec<&Range<usize>> = fields
        .iter()
        .skip(3)
        .filter(|r| &line[(*r).clone()] != "-")
        .collect();
    if owners.is_empty() {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    for r in owners {
        out.push_str(&line[at..r.start]);
        out.push('-');
        at = r.end;
    }
    out.push_str(&line[at..]);
    Cow::Owned(out)
}

/// The byte ranges of the first `max` whitespace-separated fields of `line`. A field may be quoted
/// (`"..."` or `'...'`) in whole or in part, and a backslash escapes the next character, as in the
/// manual's C-style quoting; quotes and escapes are part of the range.
pub fn field_spans(line: &str, max: usize) -> Vec<Range<usize>> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < max {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            match (quote, b) {
                (_, b'\\') => i += 1,
                (None, b'"' | b'\'') => quote = Some(b),
                (Some(q), b) if b == q => quote = None,
                (None, b) if b.is_ascii_whitespace() => break,
                _ => {}
            }
            i += 1;
        }
        let end = i.min(bytes.len());
        out.push(start..end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;

    #[test]
    fn owners_become_the_invoking_user() {
        assert_eq!(
            without_ownership("d /var/log/journal 2755 root systemd-journal -"),
            "d /var/log/journal 2755 - - -"
        );
        assert_eq!(
            without_ownership("f /var/log/wtmp 0664 root utmp -"),
            "f /var/log/wtmp 0664 - - -"
        );
        // Only the user column given.
        assert_eq!(
            without_ownership("d /var/lib/x 0700 polkitd"),
            "d /var/lib/x 0700 -"
        );
        // The argument and the spacing are kept as they were.
        assert_eq!(
            without_ownership("L+\t/var/run  -  root root  -  ../run"),
            "L+\t/var/run  -  - -  -  ../run"
        );
    }

    #[test]
    fn lines_without_owners_are_left_alone() {
        for line in [
            "",
            "   ",
            "# d /var/log 0755 root root -",
            "; comment",
            "d /var/opt 0755 - - -",
            "d /var/opt 0755",
            "L /var/lock",
            "x /var/tmp/systemd-private-%b-*",
        ] {
            assert!(matches!(without_ownership(line), Cow::Borrowed(l) if l == line));
        }
    }

    #[test]
    fn quoted_paths_count_as_one_field() {
        let line = r#"d "/var/lib/with space" 0755 root root -"#;
        assert_eq!(
            without_ownership(line),
            r#"d "/var/lib/with space" 0755 - - -"#
        );
        let line = r"d /var/lib/esc\ aped 0755 root wheel";
        assert_eq!(without_ownership(line), r"d /var/lib/esc\ aped 0755 - -");
        let spans = field_spans(r#"w /var/x - - - - "a b""#, 10);
        assert_eq!(spans.len(), 7);
    }

    #[test]
    fn field_spans_stop_at_max() {
        let line = "a b c d e f g";
        let spans = field_spans(line, 3);
        assert_eq!(
            spans.iter().map(|r| &line[r.clone()]).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert!(field_spans("", 5).is_empty());
    }

    #[test]
    fn earlier_directories_win_and_masks_hide() {
        let t = TempDir::new();
        t.write(
            "usr/lib/tmpfiles.d/var.conf",
            "d /var/log 0755 root root -\n",
        );
        t.write(
            "usr/lib/tmpfiles.d/flatpak.conf",
            "d /var/lib/flatpak 0755 root root -\n",
        );
        t.write(
            "usr/lib/tmpfiles.d/masked.conf",
            "d /var/masked 0755 - - -\n",
        );
        t.write("usr/lib/tmpfiles.d/not-conf.txt", "d /var/ignored\n");
        t.write("usr/lib/tmpfiles.d/empty.conf", "");
        t.write("etc/tmpfiles.d/var.conf", "d /var/log 0700 - - -\n");
        t.link("etc/tmpfiles.d/masked.conf", "/dev/null");
        t.write("run/tmpfiles.d/a.conf", "d /var/a\n");
        let files = config_files(t.path());
        let guests: Vec<_> = files.iter().map(|f| f.guest.clone()).collect();
        assert_eq!(
            guests,
            [
                PathBuf::from("/run/tmpfiles.d/a.conf"),
                PathBuf::from("/usr/lib/tmpfiles.d/flatpak.conf"),
                PathBuf::from("/etc/tmpfiles.d/var.conf"),
            ]
        );
        let merged = merged_config(t.path(), false);
        assert!(merged.contains("d /var/log 0700 - - -"));
        assert!(!merged.contains("d /var/log 0755"));
        assert!(!merged.contains("/var/masked"));
        assert!(merged.contains("# /usr/lib/tmpfiles.d/flatpak.conf\nd /var/lib/flatpak"));
    }

    #[test]
    fn merged_config_strips_owners_on_request() {
        let t = TempDir::new();
        t.write(
            "usr/lib/tmpfiles.d/var.conf",
            "# from the image\nd /var/log 0755 root root -\nv /var/tmp 1777 root root 30d\n",
        );
        assert_eq!(
            merged_config(t.path(), true),
            "# /usr/lib/tmpfiles.d/var.conf\n# from the image\nd /var/log 0755 - - -\n\
             v /var/tmp 1777 - - 30d\n"
        );
    }

    #[test]
    fn symlinks_resolve_inside_the_root() {
        let t = TempDir::new();
        t.write("usr/share/factory/x.conf", "d /var/x\n");
        // An absolute link means the guest's /usr, not the host's.
        t.link("etc/tmpfiles.d/x.conf", "/usr/share/factory/x.conf");
        t.link("etc/tmpfiles.d/rel.conf", "../../usr/share/factory/x.conf");
        let files = config_files(t.path());
        assert_eq!(files.len(), 2);
        for f in &files {
            assert_eq!(std::fs::read_to_string(&f.host).unwrap(), "d /var/x\n");
            assert!(f.host.starts_with(t.path()));
        }
        // A loop ends instead of spinning.
        t.link("etc/tmpfiles.d/loop.conf", "/etc/tmpfiles.d/loop.conf");
        assert_eq!(config_files(t.path()).len(), 2);
    }
}
