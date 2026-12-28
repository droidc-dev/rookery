//! The spawner: what one `Exec*=` command runs as, and starting it (`systemd.exec(5)`,
//! `systemd.service(5)`, "Command lines").
//!
//! [`plan`] works out the program, argument vector, environment, working directory and standard
//! streams from the service's settings and the manager's facts, reading `EnvironmentFile=`s and
//! looking up a bare command name; [`spawn`] starts an [`ExecPlan`] and returns the pid. Keeping
//! the two apart lets the plan be tested without running anything.
//!
//! The environment is built in this order, later entries replacing earlier ones, and then
//! `UnsetEnvironment=` is applied (`systemd.exec(5)`, "Environment variables in spawned
//! processes"):
//!
//! 1. the manager's environment block (`DefaultEnvironment=`, `systemctl set-environment`), with
//!    `$PATH` set to [`DEFAULT_PATH`] if the block has none;
//! 2. what the manager sets itself: `$INVOCATION_ID`, `$MANAGERPID` (user manager only),
//!    `$NOTIFY_SOCKET` (unless `NotifyAccess=none`), `$LISTEN_PID`, `$LISTEN_FDS` and
//!    `$LISTEN_FDNAMES` (with descriptors to pass on, [`spawn_with_fds`]), `$WATCHDOG_PID` and
//!    `$WATCHDOG_USEC` (`ExecStart=` of a service with a watchdog, [`ExecContext::watchdog_usec`]),
//!    `$MAINPID` (control processes, once known), and
//!    `$SERVICE_RESULT`, `$EXIT_CODE`, `$EXIT_STATUS` for `ExecStop=` and `ExecStopPost=`;
//! 3. `PassEnvironment=`, from the manager's own process environment;
//! 4. `Environment=`;
//! 5. `EnvironmentFile=`s, in order.
//!
//! Every process is started in a session of its own (`setsid`), as systemd does, so it has no
//! controlling terminal and isn't in the manager's process group; nothing signals by process group,
//! the tracker signals each process by its pid. `NoNewPrivileges=yes` is applied with `prctl`. A
//! failed `execve` is reported from [`spawn`], so the lifecycle's `after_exec: false` (report
//! the fork alone) can't be honoured: a `Type=simple` service whose program can't be executed fails
//! its start with `Result=resources` here, where systemd lets the start succeed and the service
//! then fail with exit status 203.
//!
//! Descriptors are passed on from fd 3 (`sd_listen_fds(3)`): the stored ones of `FDSTORE=1`
//! ([`crate::fdstore`]) for `ExecStart=` only, as in systemd, and later the sockets of socket
//! activation, which will share this.
//!
//! Not here yet: `$SYSTEMD_EXEC_PID` (the process's own pid), `StandardOutput=journal` (the journal stand-in isn't wired
//! to the manager, so journal output goes to the manager's own stdout and stderr), `tty`, `socket`
//! and `fd:` streams (also the manager's, with a notice), `ExecSearchPath=`, and `User=`/`Group=`
//! (`docs/design/systemd-standin.md`, "Decisions": units run as the app uid).

use std::ffi::CString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::lifecycle::ServiceResult;
use crate::paths::Scope;
use crate::service::{
    is_env_name, signal_name, ExecCommand, NotifyAccess, ServiceConfig, Stdio, WorkingDirectory,
};

/// `$PATH` for services when the manager's environment block has none: the merged-`/usr` default
/// `systemd.exec(5)` documents. A platform whose tools live elsewhere (Android: `/system/bin`)
/// gives the manager a `PATH` in [`ExecContext::manager_environment`] (`DefaultEnvironment=`),
/// which replaces this; the engine hard-codes no other path.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin";

/// Where a bare command name is looked up (`systemd.service(5)`, "Command lines": a fixed search
/// path, with the split `/bin` and `sbin` directories).
const SEARCH_PATH: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// The facts about the manager and this run that a command's process gets.
#[derive(Clone, Debug)]
pub struct ExecContext {
    pub scope: Scope,
    /// The manager's environment block: `DefaultEnvironment=` and `systemctl set-environment`.
    pub manager_environment: Vec<(String, String)>,
    /// The manager's own process environment, which `PassEnvironment=` picks from.
    pub process_environment: Vec<(String, String)>,
    pub manager_pid: u32,
    /// The unit's current `$INVOCATION_ID` ([`new_invocation_id`]).
    pub invocation_id: String,
    /// `$NOTIFY_SOCKET`.
    pub notify_socket: Option<PathBuf>,
    /// The service's main process, for a control process's `$MAINPID`.
    pub main_pid: Option<u32>,
    /// For `ExecStop=` and `ExecStopPost=`: how the service ended.
    pub stop: Option<StopFacts>,
    /// The names of the descriptors passed on from fd 3 (`$LISTEN_FDNAMES`; their number is
    /// `$LISTEN_FDS`). The descriptors themselves go to [`spawn_with_fds`], in the same order.
    pub listen_fds: Vec<String>,
    /// The watchdog interval, for the command that is the service's `ExecStart=` and only it
    /// (`$WATCHDOG_USEC`, and `$WATCHDOG_PID`, which [`spawn_with_fds`] sets in the child).
    pub watchdog_usec: Option<Duration>,
    /// The user's home, for `WorkingDirectory=~` and the user manager's default directory.
    pub home: Option<PathBuf>,
    /// The user's shell, for the `|` prefix. `/bin/sh` if `None`.
    pub shell: Option<String>,
}

/// How a service ended, for `$SERVICE_RESULT`, `$EXIT_CODE` and `$EXIT_STATUS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopFacts {
    pub result: ServiceResult,
    /// The main process's exit, as `(code, signal)`, if it had one.
    pub main_exit: Option<(Option<i32>, Option<i32>)>,
}

/// Where one standard stream goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamPlan {
    Null,
    /// The manager's own stream of the same number.
    Manager,
    /// A file, opened for reading (stdin) or writing (stdout, stderr).
    File {
        path: PathBuf,
        mode: FileMode,
    },
    /// stdout only: whatever stdin is (`StandardOutput=inherit`).
    SameAsStdin,
    /// stderr only: whatever stdout is (`StandardError=inherit`).
    SameAsStdout,
}

/// How an output file is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    /// `file:`: written from the start, not truncated.
    Overwrite,
    /// `append:`.
    Append,
    /// `truncate:`.
    Truncate,
}

/// What [`spawn`] runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecPlan {
    /// The file to execute.
    pub program: PathBuf,
    /// The argument vector, `argv[0]` first.
    pub argv: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub working_directory: PathBuf,
    pub stdin: StreamPlan,
    pub stdout: StreamPlan,
    pub stderr: StreamPlan,
    pub no_new_privileges: bool,
    /// Settings this run doesn't honour, and lines of environment files that were skipped, to be
    /// logged as the unit's.
    pub notices: Vec<String>,
}

/// Why a command can't be run. The lifecycle counts each as a command that couldn't be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    EnvironmentFile {
        path: PathBuf,
        error: String,
    },
    WorkingDirectory {
        path: PathBuf,
        error: String,
    },
    /// `WorkingDirectory=~` without a known home.
    NoHome,
    /// A bare command name not found on the search path.
    NotFound(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::EnvironmentFile { path, error } => {
                write!(f, "environment file {}: {error}", path.display())
            }
            ExecError::WorkingDirectory { path, error } => {
                write!(f, "working directory {}: {error}", path.display())
            }
            ExecError::NoHome => f.write_str("WorkingDirectory=~ but the user's home isn't known"),
            ExecError::NotFound(name) => write!(f, "{name} not found in {}", SEARCH_PATH.join(":")),
        }
    }
}

impl std::error::Error for ExecError {}

/// Works out how `command`, one of `config`'s, runs in `ctx`.
///
/// # Errors
///
/// An [`ExecError`] when a required environment file or working directory is missing, or a bare
/// command name isn't on the search path.
pub fn plan(
    config: &ServiceConfig,
    command: &ExecCommand,
    ctx: &ExecContext,
) -> Result<ExecPlan, ExecError> {
    let mut notices = Vec::new();
    let environment = environment(config, ctx, &mut notices)?;
    let (program, argv) = if command.shell {
        let shell = ctx.shell.clone().unwrap_or_else(|| "/bin/sh".to_string());
        let mut line = vec![command.path.clone()];
        line.extend(command.args.iter().cloned());
        let line = line
            .into_iter()
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        (PathBuf::from(&shell), vec![shell, "-c".to_string(), line])
    } else {
        (resolve(&command.path)?, command.argv(&environment))
    };
    let working_directory = working_directory(config, ctx)?;
    let stdin = match &config.standard_input {
        Stdio::Null => StreamPlan::Null,
        Stdio::File(path) => StreamPlan::File {
            path: path.clone(),
            mode: FileMode::Overwrite,
        },
        other => {
            notices.push(format!(
                "StandardInput={} is not supported; using null",
                stdio_name(other)
            ));
            StreamPlan::Null
        }
    };
    let stdout = output(
        "StandardOutput",
        &config.standard_output,
        StreamPlan::SameAsStdin,
        &mut notices,
    );
    let stderr = output(
        "StandardError",
        &config.standard_error,
        StreamPlan::SameAsStdout,
        &mut notices,
    );
    Ok(ExecPlan {
        program,
        argv,
        environment,
        working_directory,
        stdin,
        stdout,
        stderr,
        no_new_privileges: config.no_new_privileges,
        notices,
    })
}

fn set(env: &mut Vec<(String, String)>, key: &str, value: String) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_string(), value));
}

fn environment(
    config: &ServiceConfig,
    ctx: &ExecContext,
    notices: &mut Vec<String>,
) -> Result<Vec<(String, String)>, ExecError> {
    let mut env: Vec<(String, String)> = Vec::new();
    for (k, v) in &ctx.manager_environment {
        set(&mut env, k, v.clone());
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        set(&mut env, "PATH", DEFAULT_PATH.to_string());
    }
    set(&mut env, "INVOCATION_ID", ctx.invocation_id.clone());
    if ctx.scope == Scope::User {
        set(&mut env, "MANAGERPID", ctx.manager_pid.to_string());
    }
    if config.notify_access != NotifyAccess::None {
        if let Some(socket) = &ctx.notify_socket {
            set(&mut env, "NOTIFY_SOCKET", socket.display().to_string());
        }
    }
    if !ctx.listen_fds.is_empty() {
        // `$LISTEN_PID` is the process's own pid, which [`spawn_with_fds`] sets in the child.
        set(&mut env, "LISTEN_FDS", ctx.listen_fds.len().to_string());
        set(&mut env, "LISTEN_FDNAMES", ctx.listen_fds.join(":"));
    }
    if let Some(interval) = ctx.watchdog_usec {
        // `$WATCHDOG_PID` is the process's own pid, which [`spawn_with_fds`] sets in the child.
        set(&mut env, "WATCHDOG_USEC", interval.as_micros().to_string());
    }
    if let Some(pid) = ctx.main_pid {
        set(&mut env, "MAINPID", pid.to_string());
    }
    if let Some(stop) = &ctx.stop {
        set(&mut env, "SERVICE_RESULT", stop.result.as_str().to_string());
        match stop.main_exit {
            Some((_, Some(signal))) => {
                set(&mut env, "EXIT_CODE", "killed".to_string());
                set(&mut env, "EXIT_STATUS", signal_name(signal));
            }
            Some((Some(code), None)) => {
                set(&mut env, "EXIT_CODE", "exited".to_string());
                set(&mut env, "EXIT_STATUS", code.to_string());
            }
            _ => {}
        }
    }
    for name in &config.pass_environment {
        if let Some((_, v)) = ctx
            .process_environment
            .iter()
            .rev()
            .find(|(k, _)| k == name)
        {
            set(&mut env, name, v.clone());
        }
    }
    for (k, v) in &config.environment {
        set(&mut env, k, v.clone());
    }
    for file in &config.environment_files {
        let text = match std::fs::read_to_string(&file.path) {
            Ok(text) => text,
            Err(e) if file.optional && e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(ExecError::EnvironmentFile {
                    path: file.path.clone(),
                    error: e.to_string(),
                })
            }
        };
        let (pairs, skipped) = parse_environment_file(&text);
        for line in skipped {
            notices.push(format!(
                "{}: ignoring {line:?}: not a variable assignment",
                file.path.display()
            ));
        }
        for (k, v) in pairs {
            set(&mut env, &k, v);
        }
    }
    for unset in &config.unset_environment {
        match unset.split_once('=') {
            Some((k, v)) => env.retain(|(ek, ev)| !(ek == k && ev == v)),
            None => env.retain(|(k, _)| k != unset),
        }
    }
    Ok(env)
}

/// An absolute path as it is; a bare name looked up on [`SEARCH_PATH`].
fn resolve(path: &str) -> Result<PathBuf, ExecError> {
    if path.starts_with('/') {
        return Ok(PathBuf::from(path));
    }
    SEARCH_PATH
        .iter()
        .map(|dir| Path::new(dir).join(path))
        .find(|p| is_executable(p))
        .ok_or_else(|| ExecError::NotFound(path.to_string()))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn working_directory(config: &ServiceConfig, ctx: &ExecContext) -> Result<PathBuf, ExecError> {
    let default = || match ctx.scope {
        Scope::System => PathBuf::from("/"),
        Scope::User => ctx.home.clone().unwrap_or_else(|| PathBuf::from("/")),
    };
    let (path, optional) = match &config.working_directory {
        None => return Ok(default()),
        Some(WorkingDirectory::Path { path, optional }) => (path.clone(), *optional),
        Some(WorkingDirectory::Home { optional }) => match &ctx.home {
            Some(home) => (home.clone(), *optional),
            None if *optional => return Ok(default()),
            None => return Err(ExecError::NoHome),
        },
    };
    match std::fs::metadata(&path) {
        Ok(m) if m.is_dir() => Ok(path),
        _ if optional => Ok(default()),
        Ok(_) => Err(ExecError::WorkingDirectory {
            path,
            error: "not a directory".to_string(),
        }),
        Err(e) => Err(ExecError::WorkingDirectory {
            path,
            error: e.to_string(),
        }),
    }
}

fn output(key: &str, stdio: &Stdio, inherit: StreamPlan, notices: &mut Vec<String>) -> StreamPlan {
    match stdio {
        Stdio::Null => StreamPlan::Null,
        Stdio::Inherit => inherit,
        // No journal yet: the manager's own stream, which is where it logs too.
        Stdio::Journal => StreamPlan::Manager,
        Stdio::File(path) => StreamPlan::File {
            path: path.clone(),
            mode: FileMode::Overwrite,
        },
        Stdio::Append(path) => StreamPlan::File {
            path: path.clone(),
            mode: FileMode::Append,
        },
        Stdio::Truncate(path) => StreamPlan::File {
            path: path.clone(),
            mode: FileMode::Truncate,
        },
        Stdio::Tty | Stdio::Other(_) => {
            notices.push(format!(
                "{key}={} is not supported; using the manager's",
                stdio_name(stdio)
            ));
            StreamPlan::Manager
        }
    }
}

fn stdio_name(stdio: &Stdio) -> String {
    match stdio {
        Stdio::Null => "null".into(),
        Stdio::Inherit => "inherit".into(),
        Stdio::Journal => "journal".into(),
        Stdio::Tty => "tty".into(),
        Stdio::File(p) => format!("file:{}", p.display()),
        Stdio::Append(p) => format!("append:{}", p.display()),
        Stdio::Truncate(p) => format!("truncate:{}", p.display()),
        Stdio::Other(s) => s.clone(),
    }
}

/// Parses an `EnvironmentFile=` (`systemd.exec(5)`): `KEY=VALUE` lines, with `#` and `;` comment
/// lines, empty lines and lines without `=` skipped. Values may be single-quoted (verbatim),
/// double-quoted (with `\"`, `\\`, `` \` ``, `\$` and line continuations) or unquoted (backslash
/// escapes any character, a trailing backslash continues the line, surrounding whitespace is
/// dropped). Returns the assignments and the non-comment lines that weren't assignments.
#[must_use]
pub fn parse_environment_file(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    let mut pairs = Vec::new();
    let mut skipped = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let blank = |c: char| matches!(c, ' ' | '\t' | '\r');
    while i < chars.len() {
        while i < chars.len() && (blank(chars[i]) || chars[i] == '\n') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let line_start = i;
        let line_end = chars[i..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |p| i + p);
        if matches!(chars[i], '#' | ';') {
            i = line_end;
            continue;
        }
        let Some(eq) = chars[i..line_end].iter().position(|&c| c == '=') else {
            skipped.push(chars[line_start..line_end].iter().collect());
            i = line_end;
            continue;
        };
        let key: String = chars[i..i + eq].iter().collect();
        let key = key.trim_matches(blank).to_string();
        i += eq + 1;
        while i < chars.len() && blank(chars[i]) {
            i += 1;
        }
        let mut value = String::new();
        match chars.get(i) {
            Some('\'') => {
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    value.push(chars[i]);
                    i += 1;
                }
                i += 1;
                i = rest_of_line(&chars, i, &mut value);
            }
            Some('"') => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        match chars[i + 1] {
                            '\n' => {}
                            c @ ('"' | '\\' | '`' | '$') => value.push(c),
                            c => {
                                value.push('\\');
                                value.push(c);
                            }
                        }
                        i += 2;
                    } else {
                        value.push(chars[i]);
                        i += 1;
                    }
                }
                i += 1;
                i = rest_of_line(&chars, i, &mut value);
            }
            _ => i = rest_of_line(&chars, i, &mut value),
        }
        if is_env_name(&key) {
            pairs.retain(|(k, _): &(String, String)| *k != key);
            pairs.push((key, value));
        } else {
            let line: String = chars[line_start..i.min(chars.len())].iter().collect();
            skipped.push(line.trim_end_matches('\n').to_string());
        }
    }
    (pairs, skipped)
}

/// Unquoted text up to the end of the line, onto `value`, with backslash escapes and
/// continuations and trailing whitespace dropped. Returns where the next line starts.
fn rest_of_line(chars: &[char], mut i: usize, value: &mut String) -> usize {
    let mut kept = value.len();
    while i < chars.len() && chars[i] != '\n' {
        if chars[i] == '\\' && i + 1 < chars.len() {
            if chars[i + 1] != '\n' {
                value.push(chars[i + 1]);
                kept = value.len();
            }
            i += 2;
            continue;
        }
        value.push(chars[i]);
        if !matches!(chars[i], ' ' | '\t' | '\r') {
            kept = value.len();
        }
        i += 1;
    }
    value.truncate(kept);
    i + 1
}

/// A new `$INVOCATION_ID`: 128 random bits as 32 lowercase hex digits, marked as a version 4,
/// variant 1 UUID as `sd_id128_randomize(3)` does.
///
/// # Errors
///
/// Reading `/dev/urandom` failing.
pub fn new_invocation_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn open_file(path: &Path, mode: FileMode) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    match mode {
        FileMode::Overwrite => {}
        FileMode::Append => {
            options.append(true);
        }
        FileMode::Truncate => {
            options.truncate(true);
        }
    }
    options.open(path)
}

/// The standard streams for `plan`: stdin, stdout, stderr; `None` is the manager's own. Each is
/// numbered past 2, so that putting one in place can't overwrite the next one's source.
fn streams(plan: &ExecPlan) -> io::Result<[Option<OwnedFd>; 3]> {
    fn high(file: File) -> io::Result<OwnedFd> {
        let fd = OwnedFd::from(file);
        if fd.as_raw_fd() > 2 {
            return Ok(fd);
        }
        Ok(rustix::io::fcntl_dupfd_cloexec(&fd, 3)?)
    }
    let null = || {
        high(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/null")?,
        )
    };
    let copy = |fd: &Option<OwnedFd>| fd.as_ref().map(OwnedFd::try_clone).transpose();
    let stdin = Some(match &plan.stdin {
        StreamPlan::File { path, .. } => high(File::open(path)?)?,
        _ => null()?,
    });
    let stdout = match &plan.stdout {
        StreamPlan::File { path, mode } => Some(high(open_file(path, *mode)?)?),
        StreamPlan::Null => Some(null()?),
        StreamPlan::SameAsStdin => copy(&stdin)?,
        _ => None,
    };
    let stderr = match &plan.stderr {
        StreamPlan::File { path, mode } => Some(high(open_file(path, *mode)?)?),
        StreamPlan::Null => Some(null()?),
        StreamPlan::SameAsStdout => copy(&stdout)?,
        StreamPlan::Manager | StreamPlan::SameAsStdin => None,
    };
    Ok([stdin, stdout, stderr])
}

/// Starts `plan` in a session of its own and returns its pid once `execve` has succeeded. The
/// process is the caller's child, to reap ([`crate::track::Tracker`] does).
///
/// # Errors
///
/// Opening a standard stream's file, or the fork or `execve`, failing.
pub fn spawn(plan: &ExecPlan) -> io::Result<u32> {
    spawn_with_fds(plan, &[])
}

/// Room for `WATCHDOG_PID=`, the largest pid (ten digits) and the terminating NUL.
const PID_VAR_LEN: usize = 32;

/// The variables that hold the child's own pid, which only the child knows.
const LISTEN_PID: &str = "LISTEN_PID";
const WATCHDOG_PID: &str = "WATCHDOG_PID";

/// What the child needs, all allocated before it is made: between `clone` and `execve` another
/// thread's locks, the allocator's among them, may be held by nobody who would let them go.
struct Child {
    program: CString,
    /// Owns the strings `argv` points to.
    #[allow(dead_code)]
    args: Vec<CString>,
    argv: Vec<*const c_char>,
    /// Owns the strings `envp` points to.
    #[allow(dead_code)]
    env: Vec<CString>,
    /// The environment block: `env`'s strings, then the pid variables' buffers, then null.
    envp: Vec<*const c_char>,
    /// `NAME=` and room for the pid, one buffer for each variable that holds it.
    pid_vars: Vec<Vec<u8>>,
    working_directory: CString,
    no_new_privileges: bool,
    /// The standard streams, numbered past 2; `None` stays the manager's.
    streams: [Option<OwnedFd>; 3],
    /// The sources, as raw numbers; the child moves each to fd 3 + its index.
    fds: Vec<i32>,
    /// Where the sources are first copied to, out of the way of the targets.
    scratch: Vec<i32>,
    /// Where a failure before or in `execve` is reported; past the targets, closes on exec.
    report: OwnedFd,
}

extern "C" {
    static mut environ: *const *const c_char;
    // The C library's, for what rustix leaves out. `clone` is variadic in all three of them.
    fn clone(
        run: extern "C" fn(*mut c_void) -> c_int,
        stack: *mut c_void,
        flags: c_int,
        arg: *mut c_void,
        ...
    ) -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn signal(signum: c_int, handler: usize) -> usize;
    fn pthread_sigmask(how: c_int, set: *const c_void, old: *mut c_void) -> c_int;
    fn _exit(status: c_int) -> !;
}

const SIG_DFL: usize = 0;
const SIG_SETMASK: c_int = 2;

/// The child's stack until `execve`, in 16-byte units (its alignment): 64 KiB. `execvp` puts a path
/// on it.
const STACK: usize = 4096;

/// The first number the sources are copied to: past the targets, fd 3 up to `count` of them.
fn scratch_base(count: usize) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX).saturating_add(3)
}

impl Child {
    /// The variables that hold the child's pid: `$LISTEN_PID` with descriptors to pass on,
    /// `$WATCHDOG_PID` with `$WATCHDOG_USEC`.
    fn pid_vars(plan: &ExecPlan, fds: &[BorrowedFd<'_>]) -> Vec<&'static str> {
        let mut names = Vec::new();
        if !fds.is_empty() {
            names.push(LISTEN_PID);
        }
        if plan.environment.iter().any(|(k, _)| k == "WATCHDOG_USEC") {
            names.push(WATCHDOG_PID);
        }
        names
    }

    fn new(plan: &ExecPlan, fds: &[BorrowedFd<'_>], report: OwnedFd) -> io::Result<Child> {
        let c = |s: &[u8]| CString::new(s).map_err(io::Error::other);
        let names = Child::pid_vars(plan, fds);
        let args = plan
            .argv
            .iter()
            .map(|a| c(a.as_bytes()))
            .collect::<io::Result<Vec<_>>>()?;
        let env = plan
            .environment
            .iter()
            .filter(|(k, _)| !names.contains(&k.as_str()))
            .map(|(k, v)| c(format!("{k}={v}").as_bytes()))
            .collect::<io::Result<Vec<_>>>()?;
        let mut pid_vars = Vec::new();
        for name in names {
            let mut var = vec![0u8; PID_VAR_LEN];
            var[..name.len()].copy_from_slice(name.as_bytes());
            var[name.len()] = b'=';
            pid_vars.push(var);
        }
        let mut argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());
        let mut envp: Vec<*const c_char> = env.iter().map(|e| e.as_ptr()).collect();
        envp.extend(pid_vars.iter().map(|v| v.as_ptr().cast::<c_char>()));
        envp.push(std::ptr::null());
        Ok(Child {
            program: c(plan.program.as_os_str().as_bytes())?,
            args,
            argv,
            env,
            envp,
            pid_vars,
            working_directory: c(plan.working_directory.as_os_str().as_bytes())?,
            no_new_privileges: plan.no_new_privileges,
            streams: streams(plan)?,
            fds: fds.iter().map(AsRawFd::as_raw_fd).collect(),
            scratch: vec![-1; fds.len()],
            report,
        })
    }

    /// What `clone` runs in the child. Never returns: it becomes the program, or reports why not.
    extern "C" fn run(child: *mut c_void) -> c_int {
        // SAFETY: `spawn_with_fds` passes a `Child` that outlives the call, and this process has
        // its own copy of it.
        let child = unsafe { &mut *child.cast::<Child>() };
        let error = child.exec().raw_os_error().unwrap_or(0);
        let _ = rustix::io::write(&child.report, &error.to_ne_bytes());
        // SAFETY: always sound; no destructor or exit handler of the manager's may run here.
        unsafe { _exit(1) }
    }

    /// Becomes the program; returns only with the reason it couldn't.
    fn exec(&mut self) -> io::Error {
        if let Err(e) = self.apply() {
            return e;
        }
        // SAFETY: the pointers are to null-terminated strings and null-terminated arrays of them,
        // which `self` owns.
        unsafe { execvp(self.program.as_ptr(), self.argv.as_ptr()) };
        io::Error::last_os_error()
    }

    /// Runs in the child, before exec: only async-signal-safe calls, no allocation.
    fn apply(&mut self) -> io::Result<()> {
        for (i, stream) in self.streams.iter().enumerate() {
            let Some(stream) = stream else { continue };
            // SAFETY: wrapped only for the call and never dropped, as below.
            let mut target =
                ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(i32::try_from(i).unwrap_or(0)) });
            rustix::io::dup2(stream, &mut target)?;
        }
        rustix::process::chdir(self.working_directory.as_c_str())?;
        // A Rust program ignores SIGPIPE, and a thread of the manager may block signals; both would
        // outlive the exec. An all-zero set is the empty one, and 128 bytes hold every C library's.
        let empty = [0u64; 16];
        // SAFETY: `signal` gets a valid number and handler, `pthread_sigmask` a set it only reads.
        unsafe {
            signal(rustix::process::Signal::PIPE.as_raw(), SIG_DFL);
            pthread_sigmask(SIG_SETMASK, empty.as_ptr().cast(), std::ptr::null_mut());
        }
        rustix::process::setsid()?;
        if self.no_new_privileges {
            rustix::thread::set_no_new_privs(true)?;
        }
        // `$LISTEN_PID` and `$WATCHDOG_PID` are this process's pid, which only the child knows.
        let mut pid = rustix::process::getpid()
            .as_raw_nonzero()
            .get()
            .unsigned_abs();
        let mut digits = [0u8; 10];
        let mut n = 0;
        loop {
            digits[n] = b'0' + u8::try_from(pid % 10).unwrap_or(0);
            pid /= 10;
            n += 1;
            if pid == 0 {
                break;
            }
        }
        for var in &mut self.pid_vars {
            let start = var.iter().position(|b| *b == b'=').map_or(0, |i| i + 1);
            for (slot, digit) in var[start..].iter_mut().zip(digits[..n].iter().rev()) {
                *slot = *digit;
            }
            var[start + n] = 0;
        }
        // First out of the way of the targets (the sources may sit on them), closing on exec, then
        // into place: `dup2` onto the target clears close-on-exec, which a descriptor sent over a
        // socket has set (and `dup2` onto itself would keep).
        let base = scratch_base(self.fds.len());
        for (src, tmp) in self.fds.iter().zip(self.scratch.iter_mut()) {
            // SAFETY: the source is open in the parent and so here, and outlives this call.
            let src = unsafe { BorrowedFd::borrow_raw(*src) };
            *tmp = rustix::io::fcntl_dupfd_cloexec(src, base)?.into_raw_fd();
        }
        for (i, tmp) in self.scratch.iter().enumerate() {
            let target = 3 + i32::try_from(i).unwrap_or(0);
            // SAFETY: `tmp` was opened just above. The target is wrapped only for the call and
            // never dropped: `dup2` replaces what it holds and whatever the number was stays open.
            let (tmp, mut target) = unsafe {
                (
                    OwnedFd::from_raw_fd(*tmp),
                    ManuallyDrop::new(OwnedFd::from_raw_fd(target)),
                )
            };
            rustix::io::dup2(&tmp, &mut target)?;
            // The copy goes with the exec.
            std::mem::forget(tmp);
        }
        // `execvp` passes `environ` on.
        // SAFETY: the child is single-threaded, and `envp` is null-terminated and owned by `self`.
        unsafe { environ = self.envp.as_ptr() };
        Ok(())
    }
}

/// Like [`spawn`], passing `fds` on as fd 3, 4, ... and `$LISTEN_PID`, which with `$LISTEN_FDS`
/// and `$LISTEN_FDNAMES` (set by [`plan`] from [`ExecContext::listen_fds`]) is what
/// `sd_listen_fds(3)` reads. `fds` are as many descriptors as there are names. A plan with
/// `$WATCHDOG_USEC` ([`ExecContext::watchdog_usec`]) gets `$WATCHDOG_PID` too, the child's own pid
/// (`sd_watchdog_enabled(3)`).
///
/// The child is made with the C library's `clone`, not `std`'s `Command`, which needs `fork` for
/// anything run before `execve`. On x86_64 musl's `fork` is the system call of that name, which
/// Android's app seccomp filter refuses (`ENOSYS`), so no unit would start in a guest there.
///
/// # Errors
///
/// As [`spawn`].
pub fn spawn_with_fds(plan: &ExecPlan, fds: &[BorrowedFd<'_>]) -> io::Result<u32> {
    let (reader, writer) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    // Past the numbers the child puts descriptors on, or one would replace it and get the error.
    let report = rustix::io::fcntl_dupfd_cloexec(&writer, scratch_base(fds.len()))?;
    drop(writer);
    let mut child = Child::new(plan, fds, report)?;
    let mut stack = vec![0u128; STACK];
    // SAFETY: without CLONE_VM the child has a copy of this memory, stack included, so nothing of
    // the manager's is touched; `Child::run` makes only async-signal-safe calls and never returns.
    // The stack grows down from its end, which `u128` aligns.
    let pid = unsafe {
        clone(
            Child::run,
            stack.as_mut_ptr().add(STACK).cast(),
            rustix::process::Signal::CHILD.as_raw(),
            std::ptr::from_mut(&mut child).cast(),
        )
    };
    let error = io::Error::last_os_error();
    // The report's other end with it, or the read below would never end.
    drop(child);
    let Some(pid) = rustix::process::Pid::from_raw(pid).filter(|p| p.as_raw_nonzero().get() > 0)
    else {
        return Err(error);
    };
    // Nothing comes when `execve` succeeds: it closes the child's end.
    let mut report = Vec::new();
    File::from(reader).read_to_end(&mut report)?;
    if let Ok(errno) = <[u8; 4]>::try_from(report.as_slice()) {
        while rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())
            .is_err_and(|e| e == rustix::io::Errno::INTR)
        {}
        return Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno)));
    }
    Ok(pid.as_raw_nonzero().get().unsigned_abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::name::UnitName;
    use crate::specifier::SpecContext;
    use crate::Loader;
    use crate::SearchPath;
    use std::os::fd::AsFd;

    fn config(settings: &str) -> ServiceConfig {
        let dir = TempDir::new();
        dir.write("units/a.service", &format!("[Service]\n{settings}"));
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        let unit = loader.load_str("a.service").unwrap();
        let ctx = SpecContext::for_unit(UnitName::parse("a.service").unwrap(), Scope::System);
        let (config, warnings) = ServiceConfig::read(&unit, &ctx);
        assert_eq!(warnings, [], "{settings}");
        config
    }

    fn ctx() -> ExecContext {
        ExecContext {
            scope: Scope::System,
            manager_environment: Vec::new(),
            process_environment: Vec::new(),
            manager_pid: 1,
            invocation_id: "0123456789abcdef0123456789abcdef".into(),
            notify_socket: Some("/run/systemd/notify".into()),
            listen_fds: Vec::new(),
            watchdog_usec: None,
            main_pid: None,
            stop: None,
            home: None,
            shell: None,
        }
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn env_of(settings: &str, ctx: &ExecContext) -> Vec<(String, String)> {
        let c = config(settings);
        plan(&c, &c.exec_start[0], ctx).unwrap().environment
    }

    #[test]
    fn the_environment_is_layered_in_order_then_unset() {
        let t = TempDir::new();
        let file = t.write("env", "FROM_FILE=file\nBOTH=file\n");
        let mut c = ctx();
        c.manager_environment = pairs(&[
            ("PATH", "/manager/bin"),
            ("LANG", "C.UTF-8"),
            ("BOTH", "manager"),
            ("INVOCATION_ID", "stale"),
            ("GONE", "x"),
            ("PAIR", "a"),
        ]);
        c.process_environment = pairs(&[("PASSED", "yes"), ("NOT_PASSED", "no")]);
        let env = env_of(
            &format!(
                "ExecStart=/bin/true\nPassEnvironment=PASSED MISSING\nEnvironment=BOTH=unit LANG=de_DE.UTF-8\nEnvironmentFile={}\nEnvironmentFile=-/nonexistent\nUnsetEnvironment=GONE PAIR=b\n",
                file.display()
            ),
            &c,
        );
        assert_eq!(
            env,
            pairs(&[
                ("PATH", "/manager/bin"),
                ("PAIR", "a"),
                ("INVOCATION_ID", "0123456789abcdef0123456789abcdef"),
                ("PASSED", "yes"),
                ("LANG", "de_DE.UTF-8"),
                ("FROM_FILE", "file"),
                ("BOTH", "file"),
            ])
        );
    }

    #[test]
    fn the_manager_sets_its_own_variables() {
        let mut c = ctx();
        // The system manager: no $MANAGERPID, and $NOTIFY_SOCKET only where notifying is allowed.
        assert_eq!(
            env_of("ExecStart=/bin/true\n", &c),
            pairs(&[
                ("PATH", DEFAULT_PATH),
                ("INVOCATION_ID", "0123456789abcdef0123456789abcdef"),
            ])
        );
        c.scope = Scope::User;
        c.manager_pid = 42;
        c.main_pid = Some(7);
        c.stop = Some(StopFacts {
            result: ServiceResult::Signal,
            main_exit: Some((None, Some(9))),
        });
        assert_eq!(
            env_of("Type=notify\nExecStart=/bin/true\n", &c),
            pairs(&[
                ("PATH", DEFAULT_PATH),
                ("INVOCATION_ID", "0123456789abcdef0123456789abcdef"),
                ("MANAGERPID", "42"),
                ("NOTIFY_SOCKET", "/run/systemd/notify"),
                ("MAINPID", "7"),
                ("SERVICE_RESULT", "signal"),
                ("EXIT_CODE", "killed"),
                ("EXIT_STATUS", "KILL"),
            ])
        );
        c.stop = Some(StopFacts {
            result: ServiceResult::ExitCode,
            main_exit: Some((Some(3), None)),
        });
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(env.contains(&("EXIT_CODE".into(), "exited".into())));
        assert!(env.contains(&("EXIT_STATUS".into(), "3".into())));
        assert!(env.contains(&("SERVICE_RESULT".into(), "exit-code".into())));
        // No main process exit (an ExecCondition= skip): only the result.
        c.stop = Some(StopFacts {
            result: ServiceResult::Success,
            main_exit: None,
        });
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(!env.iter().any(|(k, _)| k == "EXIT_CODE"));
    }

    #[test]
    fn a_missing_environment_file_fails_unless_optional() {
        let c = config("ExecStart=/bin/true\nEnvironmentFile=/nonexistent/env\n");
        let e = plan(&c, &c.exec_start[0], &ctx()).unwrap_err();
        assert!(matches!(e, ExecError::EnvironmentFile { .. }));
        assert!(e
            .to_string()
            .starts_with("environment file /nonexistent/env: "));
    }

    #[test]
    fn environment_files_parse_as_documented() {
        let (pairs_, skipped) = parse_environment_file(concat!(
            "# a comment\n",
            "; another\n",
            "\n",
            "  PLAIN = some value  \n",
            "ESCAPED=a\\ b\\\\c\\$d\n",
            "CONT=one \\\n",
            "two\n",
            "SINGLE='keeps \\n and \\\\ as is\n",
            "second line'\n",
            "DOUBLE=\"say \\\"hi\\\" \\n \\$HOME \\\n",
            "next\"\n",
            "QUOTE_LATER=a'b\"c\n",
            "no equals sign here\n",
            "bad-name=x\n",
            "EMPTY=\n",
            "PLAIN=again",
        ));
        assert_eq!(
            pairs_,
            pairs(&[
                ("ESCAPED", "a b\\c$d"),
                ("CONT", "one two"),
                ("SINGLE", "keeps \\n and \\\\ as is\nsecond line"),
                ("DOUBLE", "say \"hi\" \\n $HOME next"),
                ("QUOTE_LATER", "a'b\"c"),
                ("EMPTY", ""),
                ("PLAIN", "again"),
            ])
        );
        assert_eq!(skipped, ["no equals sign here", "bad-name=x"]);
    }

    #[test]
    fn commands_resolve_and_expand_with_the_final_environment() {
        let c = config(
            "Type=oneshot\nEnvironment=WORDS=\"x y\" ONE=1\nExecStart=sh -c 'echo $1' $WORDS ${ONE}z\nExecStart=@/bin/sh my-name -c true\nExecStart=|echo $ONE\nExecStart=no-such-command-anywhere\n",
        );
        let p = plan(&c, &c.exec_start[0], &ctx()).unwrap();
        assert!(
            p.program.is_absolute() && p.program.ends_with("sh"),
            "{p:?}"
        );
        assert_eq!(p.argv, ["sh", "-c", "echo $1", "x", "y", "1z"]);
        let p = plan(&c, &c.exec_start[1], &ctx()).unwrap();
        assert_eq!(p.program, Path::new("/bin/sh"));
        assert_eq!(p.argv, ["my-name", "-c", "true"]);
        let mut cx = ctx();
        cx.shell = Some("/bin/bash".into());
        let p = plan(&c, &c.exec_start[2], &cx).unwrap();
        assert_eq!(p.program, Path::new("/bin/bash"));
        assert_eq!(p.argv, ["/bin/bash", "-c", "echo $ONE"]);
        let e = plan(&c, &c.exec_start[3], &ctx()).unwrap_err();
        assert_eq!(e, ExecError::NotFound("no-such-command-anywhere".into()));
        assert!(e.to_string().contains("/usr/bin"));
    }

    #[test]
    fn working_directories() {
        let t = TempDir::new();
        let dir = t.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let wd = |settings: &str, ctx: &ExecContext| {
            let c = config(&format!("ExecStart=/bin/true\n{settings}"));
            plan(&c, &c.exec_start[0], ctx).map(|p| p.working_directory)
        };
        let mut c = ctx();
        assert_eq!(wd("", &c), Ok(PathBuf::from("/")));
        assert_eq!(
            wd(&format!("WorkingDirectory={}\n", dir.display()), &c),
            Ok(dir.clone())
        );
        assert_eq!(wd("WorkingDirectory=-/nonexistent\n", &c), Ok("/".into()));
        assert!(matches!(
            wd("WorkingDirectory=/nonexistent\n", &c),
            Err(ExecError::WorkingDirectory { .. })
        ));
        let file = t.write("file", "");
        assert_eq!(
            wd(&format!("WorkingDirectory={}\n", file.display()), &c)
                .unwrap_err()
                .to_string(),
            format!("working directory {}: not a directory", file.display())
        );
        assert_eq!(wd("WorkingDirectory=~\n", &c), Err(ExecError::NoHome));
        assert_eq!(wd("WorkingDirectory=-~\n", &c), Ok("/".into()));
        c.home = Some(dir.clone());
        assert_eq!(wd("WorkingDirectory=~\n", &c), Ok(dir.clone()));
        // The user manager starts in the home directory.
        c.scope = Scope::User;
        assert_eq!(wd("", &c), Ok(dir));
        assert_eq!(
            ExecError::NoHome.to_string(),
            "WorkingDirectory=~ but the user's home isn't known"
        );
    }

    #[test]
    fn standard_streams() {
        let streams = |settings: &str| {
            let c = config(&format!("ExecStart=/bin/true\n{settings}"));
            let p = plan(&c, &c.exec_start[0], &ctx()).unwrap();
            (p.stdin, p.stdout, p.stderr, p.notices)
        };
        // The defaults: null in, the journal out (the manager's own, for now), errors with output.
        assert_eq!(
            streams(""),
            (
                StreamPlan::Null,
                StreamPlan::Manager,
                StreamPlan::SameAsStdout,
                vec![]
            )
        );
        let (i, o, e, n) = streams(
            "StandardInput=file:/in\nStandardOutput=append:/out\nStandardError=truncate:/err\n",
        );
        assert_eq!(
            (i, o, e, n),
            (
                StreamPlan::File {
                    path: "/in".into(),
                    mode: FileMode::Overwrite
                },
                StreamPlan::File {
                    path: "/out".into(),
                    mode: FileMode::Append
                },
                StreamPlan::File {
                    path: "/err".into(),
                    mode: FileMode::Truncate
                },
                vec![]
            )
        );
        let (_, o, e, _) = streams("StandardOutput=inherit\nStandardError=null\n");
        assert_eq!((o, e), (StreamPlan::SameAsStdin, StreamPlan::Null));
        let (_, o, _, _) = streams("StandardOutput=file:/f\n");
        assert_eq!(
            o,
            StreamPlan::File {
                path: "/f".into(),
                mode: FileMode::Overwrite
            }
        );
        let (i, o, e, n) = streams("StandardInput=tty\nStandardOutput=socket\nStandardError=tty\n");
        assert_eq!(
            (i, o, e),
            (StreamPlan::Null, StreamPlan::Manager, StreamPlan::Manager)
        );
        assert_eq!(
            n,
            [
                "StandardInput=tty is not supported; using null",
                "StandardOutput=socket is not supported; using the manager's",
                "StandardError=tty is not supported; using the manager's",
            ]
        );
    }

    #[test]
    fn invocation_ids_are_random_v4_ids() {
        let a = new_invocation_id().unwrap();
        let b = new_invocation_id().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(&a[12..13], "4");
        assert!(matches!(&a[16..17], "8" | "9" | "a" | "b"));
    }

    /// Waits for `pid`, which this test started, and returns its exit status.
    fn wait(pid: u32) -> rustix::process::WaitStatus {
        let pid = rustix::process::Pid::from_raw(pid.try_into().unwrap()).unwrap();
        rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())
            .unwrap()
            .unwrap()
            .1
    }

    #[test]
    fn a_spawned_command_gets_its_plan() {
        let t = TempDir::new();
        let out = t.path().join("out");
        let c = config(&format!(
            "Environment=FOO=bar\nWorkingDirectory={}\nStandardOutput=file:{}\nNoNewPrivileges=yes\nExecStart=@/bin/sh named -c 'echo \"$0 $FOO $(pwd)\"; cut -d\" \" -f6 /proc/$$$$/stat; echo $$$$; grep NoNewPrivs /proc/self/status; echo oops >&2'\n",
            t.path().display(),
            out.display()
        ));
        let mut cx = ctx();
        if cfg!(target_os = "android") {
            // `cut` and `grep` are in /system/bin, which systemd's default $PATH lacks.
            cx.manager_environment = pairs(&[("PATH", "/system/bin:/system/xbin")]);
        }
        let p = plan(&c, &c.exec_start[0], &cx).unwrap();
        let pid = spawn(&p).unwrap();
        assert_eq!(wait(pid).exit_status(), Some(0));
        let text = std::fs::read_to_string(&out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let dir = t.path().canonicalize().unwrap();
        assert_eq!(lines[0], format!("named bar {}", dir.display()));
        // A session of its own: its session id is its pid.
        assert_eq!(lines[1], lines[2]);
        assert_eq!(lines[2], pid.to_string());
        assert_eq!(
            lines[3].split_whitespace().collect::<Vec<_>>(),
            ["NoNewPrivs:", "1"]
        );
        // StandardError=inherit: with output.
        assert_eq!(lines[4], "oops");
    }

    #[test]
    fn spawning_reports_what_cannot_run() {
        let c = config("ExecStart=/nonexistent/program\n");
        let p = plan(&c, &c.exec_start[0], &ctx()).unwrap();
        assert_eq!(spawn(&p).unwrap_err().kind(), io::ErrorKind::NotFound);
        let c = config("ExecStart=/bin/true\nStandardInput=file:/nonexistent/in\n");
        let p = plan(&c, &c.exec_start[0], &ctx()).unwrap();
        assert!(spawn(&p).is_err());
    }

    #[test]
    fn output_files_are_opened_as_asked() {
        let t = TempDir::new();
        let f = t.write("f", "0123456789\n");
        let run = |mode: &str| {
            let c = config(&format!(
                "ExecStart=/bin/echo ab\nStandardOutput={mode}:{}\nStandardError=null\n",
                f.display()
            ));
            let pid = spawn(&plan(&c, &c.exec_start[0], &ctx()).unwrap()).unwrap();
            wait(pid);
            std::fs::read_to_string(&f).unwrap()
        };
        assert_eq!(run("file"), "ab\n3456789\n");
        assert_eq!(run("append"), "ab\n3456789\nab\n");
        assert_eq!(run("truncate"), "ab\n");
        // Input from a file.
        let input = t.write("in", "from the file\n");
        let out = t.path().join("out");
        let c = config(&format!(
            "ExecStart=/bin/cat\nStandardInput=file:{}\nStandardOutput=file:{}\n",
            input.display(),
            out.display()
        ));
        let pid = spawn(&plan(&c, &c.exec_start[0], &ctx()).unwrap()).unwrap();
        assert_eq!(wait(pid).exit_status(), Some(0));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "from the file\n");
    }

    #[test]
    fn copies_go_past_the_targets() {
        assert_eq!(scratch_base(0), 3);
        assert_eq!(scratch_base(2), 5);
    }

    #[test]
    fn descriptors_to_pass_on_are_named_in_the_environment() {
        let mut c = ctx();
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(!env.iter().any(|(k, _)| k.starts_with("LISTEN_")));
        c.listen_fds = vec!["stored".into(), "db".into()];
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(env.contains(&("LISTEN_FDS".into(), "2".into())));
        assert!(env.contains(&("LISTEN_FDNAMES".into(), "stored:db".into())));
        // `$LISTEN_PID` is the child's own.
        assert!(!env.iter().any(|(k, _)| k == "LISTEN_PID"));
    }

    #[test]
    fn a_watchdog_is_named_in_the_environment_and_its_pid_is_left_to_the_child() {
        let mut c = ctx();
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(!env.iter().any(|(k, _)| k.starts_with("WATCHDOG_")));
        c.watchdog_usec = Some(Duration::from_millis(2500));
        let env = env_of("ExecStart=/bin/true\n", &c);
        assert!(env.contains(&("WATCHDOG_USEC".into(), "2500000".into())));
        assert!(!env.iter().any(|(k, _)| k == "WATCHDOG_PID"));
    }

    #[test]
    fn a_watchdog_pid_is_the_childs_own_with_or_without_descriptors() {
        let t = TempDir::new();
        let a = open_file(&t, "a", "alpha");
        for with_fds in [false, true] {
            let out = t.path().join(format!("out-{with_fds}"));
            let mut cx = ctx();
            cx.watchdog_usec = Some(Duration::from_secs(3));
            if with_fds {
                cx.listen_fds = vec!["first".into()];
            }
            if cfg!(target_os = "android") {
                cx.manager_environment = pairs(&[("PATH", "/system/bin:/system/xbin")]);
            }
            let c = config(&format!(
                "StandardOutput=file:{}\nEnvironment=KEPT=yes WATCHDOG_PID=1\nExecStart=/bin/sh -c 'echo \"$WATCHDOG_PID $$$$ $WATCHDOG_USEC ${{LISTEN_PID-unset}} $LISTEN_FDS $KEPT\"'\n",
                out.display()
            ));
            let p = plan(&c, &c.exec_start[0], &cx).unwrap();
            let fds = if with_fds {
                vec![a.as_fd()]
            } else {
                Vec::new()
            };
            let pid = spawn_with_fds(&p, &fds).unwrap();
            assert_eq!(wait(pid).exit_status(), Some(0));
            let text = std::fs::read_to_string(&out).unwrap();
            let words: Vec<&str> = text.split_whitespace().collect();
            // Its own pid, whatever `Environment=` said; `$LISTEN_PID` only if it has descriptors.
            assert_eq!(words[0], pid.to_string(), "{text}");
            assert_eq!(words[0], words[1], "{text}");
            assert_eq!(words[2], "3000000");
            if with_fds {
                assert_eq!(words[3], pid.to_string(), "{text}");
                assert_eq!(words[4], "1");
            } else {
                assert_eq!(words[3], "unset", "{text}");
            }
            assert_eq!(*words.last().unwrap(), "yes");
        }
    }

    #[test]
    fn no_pid_variable_is_set_for_a_service_with_neither_descriptors_nor_a_watchdog() {
        let t = TempDir::new();
        let out = t.path().join("out");
        let mut cx = ctx();
        if cfg!(target_os = "android") {
            cx.manager_environment = pairs(&[("PATH", "/system/bin:/system/xbin")]);
        }
        let c = config(&format!(
            "StandardOutput=file:{}\nEnvironment=WATCHDOG_PID=mine\nExecStart=/bin/sh -c 'echo \"${{LISTEN_PID-unset}} $WATCHDOG_PID ${{WATCHDOG_USEC-unset}}\"'\n",
            out.display()
        ));
        let p = plan(&c, &c.exec_start[0], &cx).unwrap();
        assert_eq!(wait(spawn(&p).unwrap()).exit_status(), Some(0));
        // What `Environment=` said is left alone.
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "unset mine unset\n");
    }

    /// A file holding `text`, open for reading and writing.
    fn open_file(dir: &TempDir, name: &str, text: &str) -> OwnedFd {
        OwnedFd::from(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.write(name, text))
                .unwrap(),
        )
    }

    #[test]
    fn passed_on_descriptors_are_fd_3_on_and_listen_pid_is_the_childs() {
        let t = TempDir::new();
        let out = t.path().join("out");
        // Sources whose numbers are likely among the targets', and received close-on-exec as
        // `std` opens them.
        let a = open_file(&t, "a", "alpha");
        let b = open_file(&t, "b", "beta");
        let mut cx = ctx();
        cx.listen_fds = vec!["first".into(), "second".into()];
        if cfg!(target_os = "android") {
            cx.manager_environment = pairs(&[("PATH", "/system/bin:/system/xbin")]);
        }
        let c = config(&format!(
            "StandardOutput=file:{}\nExecStart=/bin/sh -c 'echo \"$LISTEN_PID $$$$ $LISTEN_FDS $LISTEN_FDNAMES\"; for n in 3 4 5; do readlink /proc/$$$$/fd/$$n || echo none; done'\n",
            out.display()
        ));
        let p = plan(&c, &c.exec_start[0], &cx).unwrap();
        // Swapped, so that each source sits on the other's target when they are low.
        let pid = spawn_with_fds(&p, &[b.as_fd(), a.as_fd()]).unwrap();
        assert_eq!(wait(pid).exit_status(), Some(0));
        let text = std::fs::read_to_string(&out).unwrap();
        let mut lines = text.lines();
        let first: Vec<&str> = lines.next().unwrap().split(' ').collect();
        assert_eq!(first[0], pid.to_string());
        assert_eq!(first[0], first[1]);
        assert_eq!(&first[2..], ["2", "first:second"]);
        // Where fd 3, 4 and 5 lead (not read: whatever the test runner left open on them might
        // never end).
        let dir = t.path().canonicalize().unwrap();
        let (b_path, a_path) = (dir.join("b"), dir.join("a"));
        let leads: Vec<&str> = lines.collect();
        assert_eq!(
            leads[..2],
            [b_path.to_str().unwrap(), a_path.to_str().unwrap()]
        );
        // Nothing of ours is left on the next number.
        assert!(!leads[2].starts_with(dir.to_str().unwrap()), "{leads:?}");
    }
}
