//! `sysusers.d(5)` configuration: which files `systemd-sysusers` reads.
//!
//! Only the resolution is here, the same as for `tmpfiles.d` (`tmpfiles::config_files`): the
//! directories, the override by file name, and the masks. What a one-user guest does with the accounts
//! the lines declare is not decided yet (see the issue "sysusers: what a one-user guest does with
//! sysusers.d accounts"), so nothing parses the lines.

use std::path::Path;

use crate::tmpfiles::{config_files_in, ConfigFile};

/// The configuration directories, highest priority first (`sysusers.d(5)`, "Configuration
/// Directories and Precedence").
pub const CONFIG_DIRS: [&str; 4] = [
    "/etc/sysusers.d",
    "/run/sysusers.d",
    "/usr/local/lib/sysusers.d",
    "/usr/lib/sysusers.d",
];

/// The `*.conf` files that apply in the guest rooted at `root`, in the order `systemd-sysusers` reads
/// them.
pub fn config_files(root: &Path) -> Vec<ConfigFile> {
    config_files_in(root, &CONFIG_DIRS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use std::path::PathBuf;

    #[test]
    fn the_same_rules_as_tmpfiles_with_their_own_directories() {
        let t = TempDir::new();
        t.write("usr/lib/sysusers.d/basic.conf", "u root 0 -\n");
        t.write("usr/lib/sysusers.d/dbus.conf", "u dbus 81 -\n");
        t.write("etc/sysusers.d/basic.conf", "u root 0 \"Root\"\n");
        t.write("run/sysusers.d/a.conf", "g wheel 10\n");
        t.link("etc/sysusers.d/dbus.conf", "/dev/null");
        t.write("usr/lib/sysusers.d/skip.txt", "u x\n");
        // tmpfiles.d is no business of ours.
        t.write("usr/lib/tmpfiles.d/t.conf", "d /x\n");
        let got: Vec<PathBuf> = config_files(t.path())
            .into_iter()
            .map(|f| f.guest)
            .collect();
        assert_eq!(
            got,
            [
                PathBuf::from("/run/sysusers.d/a.conf"),
                PathBuf::from("/etc/sysusers.d/basic.conf"),
            ]
        );
    }
}
