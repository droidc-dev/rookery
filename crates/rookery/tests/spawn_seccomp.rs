//! Android's app seccomp filter refuses x86_64's `fork` and `vfork` system calls with `ENOSYS`
//! ([`rookery::exec::spawn_with_fds`]). musl's `fork()` makes that call, so this test means the most
//! on `x86_64-unknown-linux-musl`, which the guest's droidc is built for.
//!
//! Its own test binary, with this one test: the filter stays for the rest of the process.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::io::Read;
use std::os::raw::{c_int, c_ulong};
use std::path::PathBuf;

use rookery::exec::{spawn, ExecPlan, FileMode, StreamPlan};

#[repr(C)]
struct Filter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct Program {
    len: u16,
    filter: *const Filter,
}

extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
}

/// `fork` (57) and `vfork` (58) answer `ENOSYS` from here on, as in an Android app.
fn refuse_fork() {
    const PR_SET_SECCOMP: c_int = 22;
    const PR_SET_NO_NEW_PRIVS: c_int = 38;
    const SECCOMP_MODE_FILTER: c_ulong = 2;
    let filter = [
        // The system call's number, from the start of `struct seccomp_data`.
        Filter {
            code: 0x20,
            jt: 0,
            jf: 0,
            k: 0,
        },
        Filter {
            code: 0x15,
            jt: 1,
            jf: 0,
            k: 57,
        },
        Filter {
            code: 0x15,
            jt: 0,
            jf: 1,
            k: 58,
        },
        // SECCOMP_RET_ERRNO with ENOSYS, or SECCOMP_RET_ALLOW.
        Filter {
            code: 0x06,
            jt: 0,
            jf: 0,
            k: 0x0005_0000 | 38,
        },
        Filter {
            code: 0x06,
            jt: 0,
            jf: 0,
            k: 0x7fff_0000,
        },
    ];
    let program = Program {
        len: u16::try_from(filter.len()).unwrap(),
        filter: filter.as_ptr(),
    };
    let (zero, one): (c_ulong, c_ulong) = (0, 1);
    // SAFETY: the options' documented arguments; the kernel copies the program.
    unsafe {
        assert_eq!(prctl(PR_SET_NO_NEW_PRIVS, one, zero, zero, zero), 0);
        assert_eq!(
            prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &raw const program),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
    }
}

#[test]
fn a_unit_starts_where_fork_is_refused() {
    let out = std::env::temp_dir().join(format!("rk-spawn-seccomp-{}", std::process::id()));
    refuse_fork();
    let pid = spawn(&ExecPlan {
        program: "/bin/sh".into(),
        argv: vec!["sh".into(), "-c".into(), "echo \"$WHAT in $PWD\"".into()],
        environment: vec![("WHAT".into(), "started".into())],
        working_directory: PathBuf::from("/"),
        stdin: StreamPlan::Null,
        stdout: StreamPlan::File {
            path: out.clone(),
            mode: FileMode::Truncate,
        },
        stderr: StreamPlan::Manager,
        no_new_privileges: true,
        notices: Vec::new(),
    })
    .unwrap();
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap());
    let (_, status) = rustix::process::waitpid(pid, rustix::process::WaitOptions::empty())
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_status(), Some(0));
    let mut text = String::new();
    std::fs::File::open(&out)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "started in /\n");
    let _ = std::fs::remove_file(&out);
}
