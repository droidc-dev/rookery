//! A failed `execve` with descriptors passed on ([`rookery::exec::spawn_with_fds`]) must not write
//! its error into one of them: `std` reports the failure over a pipe of its own, which would be
//! overwritten by a descriptor moved onto its number.
//!
//! Its own test binary, with this one test: the numbers the pipe may take are only free of other
//! threads' descriptors then (a manager spawns from one thread).

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;

use rookery::exec::{spawn_with_fds, ExecPlan, StreamPlan};

#[test]
fn a_failed_exec_with_descriptors_does_not_write_into_them() {
    let dir = std::env::temp_dir().join(format!("rk-spawn-fds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Enough of them to cover the numbers of `std`'s pipe, which is opened after the standard
    // streams, so not on the first free ones. Sources far up, so those numbers are free here.
    let names: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
    let files: Vec<OwnedFd> = names
        .iter()
        .map(|name| {
            let low = OwnedFd::from(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(dir.join(name))
                    .unwrap(),
            );
            rustix::io::fcntl_dupfd_cloexec(&low, 100).unwrap()
        })
        .collect();
    let plan = ExecPlan {
        program: "/nonexistent/program".into(),
        argv: vec!["program".into()],
        environment: Vec::new(),
        working_directory: PathBuf::from("/"),
        stdin: StreamPlan::Null,
        stdout: StreamPlan::Null,
        stderr: StreamPlan::Manager,
        no_new_privileges: false,
        notices: Vec::new(),
    };
    let borrowed: Vec<_> = files.iter().map(AsFd::as_fd).collect();
    let err = spawn_with_fds(&plan, &borrowed).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    // The pipe must not have been one of the targets.
    for name in &names {
        assert_eq!(std::fs::metadata(dir.join(name)).unwrap().len(), 0);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
