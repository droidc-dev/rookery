//! A service's `[Service]` and exec settings, read into what the supervisor acts on
//! (`systemd.service(5)`, `systemd.exec(5)`, `systemd.kill(5)`).
//!
//! [`ServiceConfig::read`] turns a [`LoadedUnit`] into typed settings, expanding specifiers in
//! command lines, paths and environment assignments, and returns a [`ServiceWarning`] for every
//! value it couldn't use, as systemd logs and ignores a bad assignment. Settings the stand-in won't
//! honour at all are [`crate::options`]'s business, not this module's.
//!
//! Environment variables in command lines (`$FOO`, `${FOO}`) are expanded when the command runs,
//! with the environment of that run: [`ExecCommand::argv`].

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::limits::StartLimit;
use crate::loader::LoadedUnit;
use crate::name::UnitType;
use crate::specifier::{self, SpecContext};
use crate::syntax;
use crate::time;

/// `DefaultTimeoutStartSec=` and `DefaultTimeoutStopSec=` of `systemd-system.conf(5)`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
/// `RestartSec=`'s default.
pub const DEFAULT_RESTART_SEC: Duration = Duration::from_millis(100);

/// `Type=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceType {
    Simple,
    Exec,
    Forking,
    Oneshot,
    Dbus,
    Notify,
    NotifyReload,
    Idle,
}

impl ServiceType {
    fn parse(value: &str) -> Option<ServiceType> {
        Some(match value {
            "simple" => ServiceType::Simple,
            "exec" => ServiceType::Exec,
            "forking" => ServiceType::Forking,
            "oneshot" => ServiceType::Oneshot,
            "dbus" => ServiceType::Dbus,
            "notify" => ServiceType::Notify,
            "notify-reload" => ServiceType::NotifyReload,
            "idle" => ServiceType::Idle,
            _ => return None,
        })
    }

    /// Whether readiness comes from `sd_notify` `READY=1`.
    #[must_use]
    pub fn notifies(self) -> bool {
        matches!(self, ServiceType::Notify | ServiceType::NotifyReload)
    }
}

/// `Restart=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    No,
    OnSuccess,
    OnFailure,
    OnAbnormal,
    OnWatchdog,
    OnAbort,
    Always,
}

/// Why a service's process ended or was given up on, for [`Restart::applies`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCause {
    /// Exited with a status (`clean` if 0 or in `SuccessExitStatus=`).
    Code { clean: bool },
    /// Killed by a signal (`clean` for `SIGHUP`, `SIGINT`, `SIGTERM`, `SIGPIPE` except for
    /// `Type=oneshot`, or one in `SuccessExitStatus=`).
    Signal { clean: bool },
    /// A start, stop or reload timeout.
    Timeout,
    /// The watchdog deadline passed.
    Watchdog,
}

impl Restart {
    fn parse(value: &str) -> Option<Restart> {
        Some(match value {
            "no" => Restart::No,
            "on-success" => Restart::OnSuccess,
            "on-failure" => Restart::OnFailure,
            "on-abnormal" => Restart::OnAbnormal,
            "on-watchdog" => Restart::OnWatchdog,
            "on-abort" => Restart::OnAbort,
            "always" => Restart::Always,
            _ => return None,
        })
    }

    /// The table in `systemd.service(5)`, "Exit causes and the effect of the Restart= settings".
    /// `RestartPreventExitStatus=` and `RestartForceExitStatus=` are applied by the caller.
    #[must_use]
    pub fn applies(self, cause: ExitCause) -> bool {
        use ExitCause::{Code, Signal, Timeout, Watchdog};
        match self {
            Restart::No => false,
            Restart::Always => true,
            Restart::OnSuccess => {
                matches!(cause, Code { clean: true } | Signal { clean: true })
            }
            Restart::OnFailure => !matches!(cause, Code { clean: true } | Signal { clean: true }),
            Restart::OnAbnormal => matches!(cause, Signal { clean: false } | Timeout | Watchdog),
            Restart::OnAbort => matches!(cause, Signal { clean: false }),
            Restart::OnWatchdog => matches!(cause, Watchdog),
        }
    }
}

/// `NotifyAccess=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyAccess {
    None,
    Main,
    Exec,
    All,
}

/// `FileDescriptorStorePreserve=`: when the descriptors a service stored with `FDSTORE=1` are
/// released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FdStorePreserve {
    /// `no`: whenever the service goes down, a restart included.
    No,
    /// `yes`: not before the unit is unloaded or cleaned; a stop keeps them.
    Yes,
    /// `restart`, the default: kept across `systemctl restart` and `Restart=`, released when the
    /// service stops or fails for good.
    Restart,
}

impl FdStorePreserve {
    /// A boolean, or `restart`.
    fn parse(value: &str) -> Option<FdStorePreserve> {
        if value == "restart" {
            return Some(FdStorePreserve::Restart);
        }
        syntax::parse_bool(value).map(|yes| {
            if yes {
                FdStorePreserve::Yes
            } else {
                FdStorePreserve::No
            }
        })
    }
}

/// `KillMode=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillMode {
    ControlGroup,
    Mixed,
    Process,
    None,
}

/// Where a standard stream goes (`StandardInput=`, `StandardOutput=`, `StandardError=`). Kinds the
/// stand-in doesn't handle yet stay [`Stdio::Other`], with their text, for the supervisor to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stdio {
    Null,
    Inherit,
    Journal,
    Tty,
    File(PathBuf),
    Append(PathBuf),
    Truncate(PathBuf),
    Other(String),
}

impl Stdio {
    fn parse(value: &str) -> Stdio {
        if let Some(p) = value.strip_prefix("file:") {
            return Stdio::File(p.into());
        }
        if let Some(p) = value.strip_prefix("append:") {
            return Stdio::Append(p.into());
        }
        if let Some(p) = value.strip_prefix("truncate:") {
            return Stdio::Truncate(p.into());
        }
        match value {
            "null" => Stdio::Null,
            "inherit" => Stdio::Inherit,
            "journal" | "journal+console" | "kmsg" | "kmsg+console" | "syslog"
            | "syslog+console" => Stdio::Journal,
            "tty" | "tty-force" | "tty-fail" => Stdio::Tty,
            other => Stdio::Other(other.to_string()),
        }
    }
}

/// One `Exec*=` command line, unquoted, with its prefixes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecCommand {
    /// The executable: an absolute path, or a bare name looked up on the fixed search path.
    pub path: String,
    /// Every word after the executable. With `@`, the first is `argv[0]`.
    pub args: Vec<String>,
    /// `-`: a failure is recorded but counts as success.
    pub ignore_failure: bool,
    /// `@`: the first argument is `argv[0]`.
    pub argv0: bool,
    /// `:`: no environment variable expansion.
    pub no_env_expansion: bool,
    /// `+` or `!`: full privileges. Under droidc nothing is dropped anyway, so this is recorded only.
    pub privileged: bool,
    /// `|`: run through the user's shell with `-c`.
    pub shell: bool,
}

impl ExecCommand {
    /// The argument vector for `execve`, with `$FOO` and `${FOO}` expanded from `env` unless the
    /// command has the `:` prefix (`systemd.service(5)`, "Command lines"):
    ///
    /// - `${FOO}` in a word is replaced by the value as it is, and the word stays one argument.
    /// - `$FOO` as a word of its own becomes the value split into words, quotes respected.
    /// - `$$` is a literal `$`. An unset variable is empty.
    #[must_use]
    pub fn argv(&self, env: &[(String, String)]) -> Vec<String> {
        let mut out = Vec::new();
        let mut words = self.args.iter();
        if self.argv0 {
            out.push(words.next().cloned().unwrap_or_else(|| self.path.clone()));
        } else {
            out.push(self.path.clone());
        }
        for word in words {
            if self.no_env_expansion {
                out.push(word.clone());
                continue;
            }
            if let Some(name) = word.strip_prefix('$').filter(|n| is_env_name(n)) {
                let value = lookup(env, name);
                out.extend(syntax::split_words(value).unwrap_or_default());
                continue;
            }
            out.push(expand_braced(word, env));
        }
        out
    }
}

pub(crate) fn is_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn lookup<'a>(env: &'a [(String, String)], name: &str) -> &'a str {
    env.iter()
        .rev()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

/// `${FOO}` replaced in place, `$$` made a `$`; anything else is left as written.
fn expand_braced(word: &str, env: &[(String, String)]) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(after) = rest.strip_prefix("$$") {
            out.push('$');
            rest = after;
        } else if let Some(end) = rest.strip_prefix("${").and_then(|r| r.find('}')) {
            let name = &rest[2..2 + end];
            if is_env_name(name) {
                out.push_str(lookup(env, name));
            } else {
                out.push_str(&rest[..3 + end]);
            }
            rest = &rest[3 + end..];
        } else {
            out.push('$');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// `EnvironmentFile=`: a path, and whether a missing file is fine (`-` prefix).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentFile {
    pub path: PathBuf,
    pub optional: bool,
}

/// `WorkingDirectory=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkingDirectory {
    Path {
        path: PathBuf,
        optional: bool,
    },
    /// `~`: the user's home.
    Home {
        optional: bool,
    },
}

/// Exit statuses and signals counted as success (`SuccessExitStatus=`) or used by
/// `RestartPreventExitStatus=` and `RestartForceExitStatus=`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitStatusSet {
    pub codes: BTreeSet<i32>,
    pub signals: BTreeSet<i32>,
}

impl ExitStatusSet {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.codes.is_empty() && self.signals.is_empty()
    }
}

/// A `[Service]` or exec setting whose value couldn't be used; the setting keeps its default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceWarning {
    pub key: String,
    pub value: String,
    pub message: String,
}

impl fmt::Display for ServiceWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}: {}", self.key, self.value, self.message)
    }
}

/// What the supervisor needs from a service unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    pub service_type: ServiceType,
    pub remain_after_exit: bool,
    pub guess_main_pid: bool,
    pub pid_file: Option<PathBuf>,
    pub bus_name: Option<String>,
    pub exec_condition: Vec<ExecCommand>,
    pub exec_start_pre: Vec<ExecCommand>,
    pub exec_start: Vec<ExecCommand>,
    pub exec_start_post: Vec<ExecCommand>,
    pub exec_reload: Vec<ExecCommand>,
    pub exec_stop: Vec<ExecCommand>,
    pub exec_stop_post: Vec<ExecCommand>,
    pub restart: Restart,
    pub restart_sec: Duration,
    /// `None` is `infinity`.
    pub timeout_start: Option<Duration>,
    pub timeout_stop: Option<Duration>,
    /// `TimeoutAbortSec=`: how long a service killed for missing its watchdog has to end, as
    /// `TimeoutStopSec=` unless set. `None` is `infinity`.
    pub timeout_abort: Option<Duration>,
    /// `RuntimeMaxSec=`: how long the service may run once started. Only `infinity` turns it off;
    /// `0` is taken as written (systemd parses it as a plain time span, unlike `TimeoutSec=`).
    pub runtime_max: Option<Duration>,
    /// `WatchdogSec=`: how often the service must send `WATCHDOG=1`; `None` for none (`0` and
    /// `infinity`).
    pub watchdog: Option<Duration>,
    /// `StartLimitIntervalSec=` and `StartLimitBurst=` (in `[Unit]`, or under their old names
    /// `StartLimitInterval=` and `StartLimitBurst=` in `[Service]`, as before).
    pub start_limit: StartLimit,
    /// `CollectMode=inactive-or-failed` (in `[Unit]`): a failed service may be unloaded too, not
    /// only an inactive one (`inactive`, the default).
    pub collect_failed: bool,
    pub success_exit_status: ExitStatusSet,
    pub restart_prevent_exit_status: ExitStatusSet,
    pub restart_force_exit_status: ExitStatusSet,
    pub notify_access: NotifyAccess,
    /// `FileDescriptorStoreMax=`: how many descriptors the manager keeps for the service
    /// (`FDSTORE=1`); `0`, the default, keeps none.
    pub fd_store_max: usize,
    pub fd_store_preserve: FdStorePreserve,
    pub kill_mode: KillMode,
    pub kill_signal: i32,
    pub restart_kill_signal: Option<i32>,
    pub final_kill_signal: i32,
    pub watchdog_signal: i32,
    pub reload_signal: i32,
    pub send_sigkill: bool,
    pub send_sighup: bool,
    pub environment: Vec<(String, String)>,
    pub environment_files: Vec<EnvironmentFile>,
    pub pass_environment: Vec<String>,
    pub unset_environment: Vec<String>,
    pub working_directory: Option<WorkingDirectory>,
    pub standard_input: Stdio,
    pub standard_output: Stdio,
    pub standard_error: Stdio,
    pub no_new_privileges: bool,
}

impl ServiceConfig {
    /// Reads `unit`'s settings, expanding specifiers with `ctx` (whose `unit` should be the unit's).
    #[must_use]
    pub fn read(unit: &LoadedUnit, ctx: &SpecContext) -> (ServiceConfig, Vec<ServiceWarning>) {
        let mut r = Reader {
            unit,
            ctx,
            warnings: Vec::new(),
        };
        let config = r.config();
        (config, r.warnings)
    }

    /// Whether a main process ending this way counts as success (`systemd.service(5)`,
    /// `SuccessExitStatus=`).
    #[must_use]
    pub fn is_clean_exit(&self, code: Option<i32>, signal: Option<i32>) -> bool {
        match (code, signal) {
            (_, Some(sig)) => {
                self.success_exit_status.signals.contains(&sig)
                    || (self.service_type != ServiceType::Oneshot
                        && [SIGHUP, SIGINT, SIGTERM, SIGPIPE].contains(&sig))
            }
            (Some(code), None) => code == 0 || self.success_exit_status.codes.contains(&code),
            (None, None) => false,
        }
    }

    /// Whether to restart after the main process ended for `cause` with this exit `code` or
    /// `signal`, applying `RestartPreventExitStatus=` before `RestartForceExitStatus=`.
    #[must_use]
    pub fn should_restart(&self, cause: ExitCause, code: Option<i32>, signal: Option<i32>) -> bool {
        let matches = |set: &ExitStatusSet| {
            code.is_some_and(|c| set.codes.contains(&c))
                || signal.is_some_and(|s| set.signals.contains(&s))
        };
        if matches(&self.restart_prevent_exit_status) {
            return false;
        }
        matches(&self.restart_force_exit_status) || self.restart.applies(cause)
    }
}

/// Whether a reload job applies to `unit` (`CanReload`): a service with `ExecReload=` commands, or
/// with `Type=notify-reload`, whose reload is a signal and a notification.
#[must_use]
pub fn can_reload(unit: &LoadedUnit) -> bool {
    unit.id.ty() == UnitType::Service
        && (unit.value("Service", "Type") == Some("notify-reload")
            || !unit.list("Service", "ExecReload").is_empty())
}

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGABRT: i32 = 6;
const SIGKILL: i32 = 9;
const SIGTERM: i32 = 15;
const SIGPIPE: i32 = 13;

/// Signal names of Linux on x86-64 and arm64 (`signal(7)`), with and without `SIG`.
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("IOT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("USR1", 10),
    ("SEGV", 11),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("STKFLT", 16),
    ("CHLD", 17),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 23),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
    ("IO", 29),
    ("POLL", 29),
    ("PWR", 30),
    ("SYS", 31),
];
/// The highest signal number the kernel has (`_NSIG - 1`).
pub const KERNEL_SIGMAX: i32 = 64;
/// The first number of the kernel's real-time range (the C library keeps some of it, see
/// [`rt_range`]).
pub const KERNEL_SIGRTMIN: i32 = 32;

#[cfg(any(target_os = "linux", target_os = "android"))]
extern "C" {
    fn __libc_current_sigrtmin() -> std::ffi::c_int;
    fn __libc_current_sigrtmax() -> std::ffi::c_int;
}

/// The real-time signals as this C library numbers them: `SIGRTMIN` and `SIGRTMAX`, as
/// `libc::SIGRTMIN()` and `SIGRTMAX()` read them. The kernel's range is 32 to 64, but the C
/// library keeps the first few for itself (glibc 2, so 34; musl 3, so 35; bionic its own), so
/// `RTMIN+n` is a different number on each, the way it is for `systemd`.
#[must_use]
pub fn rt_range() -> (i32, i32) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: both are plain functions of glibc, musl and bionic that take no arguments,
        // touch no state of ours and return a number.
        let (min, max) = unsafe { (__libc_current_sigrtmin(), __libc_current_sigrtmax()) };
        if (KERNEL_SIGRTMIN..=KERNEL_SIGMAX).contains(&min) && (min..=KERNEL_SIGMAX).contains(&max)
        {
            return (min, max);
        }
    }
    // glibc's numbers, for a target without the functions or an answer outside the kernel's range.
    (34, KERNEL_SIGMAX)
}

/// A signal's name without `SIG` (`TERM`, `RTMIN+3`), as `$EXIT_STATUS` gives it; the number
/// itself for one without a name.
#[must_use]
pub fn signal_name(signal: i32) -> String {
    if let Some((name, _)) = SIGNALS.iter().find(|(_, n)| *n == signal) {
        return (*name).to_string();
    }
    let (min, max) = rt_range();
    if (min..=max).contains(&signal) {
        return format!("RTMIN+{}", signal - min);
    }
    signal.to_string()
}

/// A signal by name (`SIGTERM`, `TERM`), number or real-time form, the way `systemd`'s
/// `signal_from_string` reads it: `RTMIN`, `RTMIN+n` and `RTMAX`, `RTMAX-n` (with or without
/// `SIG`) for `n` up to `SIGRTMAX - SIGRTMIN`, both counted in this C library's numbers
/// ([`rt_range`]). Names are case sensitive, and a sign without digits or an `n` out of range
/// is no signal.
#[must_use]
pub fn parse_signal(value: &str) -> Option<i32> {
    let (min, max) = rt_range();
    parse_signal_in(value, min, max)
}

fn parse_signal_in(value: &str, min: i32, max: i32) -> Option<i32> {
    if let Ok(n) = value.parse::<i32>() {
        return (1..=KERNEL_SIGMAX).contains(&n).then_some(n);
    }
    let name = value.strip_prefix("SIG").unwrap_or(value);
    if let Some(&(_, n)) = SIGNALS.iter().find(|(s, _)| *s == name) {
        return Some(n);
    }
    // `RTMIN+n` and `RTMAX-n`: `n` is digits only (no second sign, no spaces), at most the width
    // of the range.
    let offset = |digits: &str| -> Option<i32> {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok().filter(|n| *n <= max - min)
    };
    match name {
        "RTMIN" => return Some(min),
        "RTMAX" => return Some(max),
        _ => {}
    }
    if let Some(digits) = name.strip_prefix("RTMIN+") {
        return offset(digits).map(|n| min + n);
    }
    if let Some(digits) = name.strip_prefix("RTMAX-") {
        return offset(digits).map(|n| max - n);
    }
    None
}

/// Exit status names of `systemd.exec(5)`, "Process Exit Codes", without `EXIT_`/`EX_`.
const EXIT_NAMES: &[(&str, i32)] = &[
    ("SUCCESS", 0),
    ("FAILURE", 1),
    ("INVALIDARGUMENT", 2),
    ("NOTIMPLEMENTED", 3),
    ("NOPERMISSION", 4),
    ("NOTINSTALLED", 5),
    ("NOTCONFIGURED", 6),
    ("NOTRUNNING", 7),
    ("USAGE", 64),
    ("DATAERR", 65),
    ("NOINPUT", 66),
    ("NOUSER", 67),
    ("NOHOST", 68),
    ("UNAVAILABLE", 69),
    ("SOFTWARE", 70),
    ("OSERR", 71),
    ("OSFILE", 72),
    ("CANTCREAT", 73),
    ("IOERR", 74),
    ("TEMPFAIL", 75),
    ("PROTOCOL", 76),
    ("NOPERM", 77),
    ("CONFIG", 78),
];

struct Reader<'a> {
    unit: &'a LoadedUnit,
    ctx: &'a SpecContext,
    warnings: Vec<ServiceWarning>,
}

impl<'a> Reader<'a> {
    fn warn(&mut self, key: &str, value: &str, message: impl Into<String>) {
        self.warnings.push(ServiceWarning {
            key: key.to_string(),
            value: value.to_string(),
            message: message.into(),
        });
    }

    /// The value of a single-valued setting, last one wins, in `[Service]`.
    fn value(&self, key: &str) -> Option<&'a str> {
        let unit: &'a LoadedUnit = self.unit;
        unit.value("Service", key)
    }

    fn expand(&mut self, key: &str, value: &str) -> Option<String> {
        match specifier::expand(value, self.ctx) {
            Ok(v) => Some(v),
            Err(e) => {
                self.warn(key, value, e.to_string());
                None
            }
        }
    }

    fn bool(&mut self, key: &str, default: bool) -> bool {
        match self.value(key) {
            None => default,
            Some(v) => syntax::parse_bool(v).unwrap_or_else(|| {
                let v = v.to_string();
                self.warn(key, &v, "not a boolean");
                default
            }),
        }
    }

    /// `FileDescriptorStoreMax=`: a plain unsigned number.
    fn fd_store_max(&mut self) -> usize {
        let Some(value) = self.value("FileDescriptorStoreMax") else {
            return 0;
        };
        value.trim().parse().unwrap_or_else(|_| {
            self.warn("FileDescriptorStoreMax", value, "not a number, ignored");
            0
        })
    }

    fn span(&mut self, key: &str) -> Option<Option<Duration>> {
        let v = self.value(key)?.to_string();
        match time::parse(&v) {
            Ok(span) => Some(span),
            Err(e) => {
                self.warn(key, &v, e.to_string());
                None
            }
        }
    }

    fn signal(&mut self, key: &str, default: i32) -> i32 {
        match self.value(key) {
            None => default,
            Some(v) => parse_signal(v).unwrap_or_else(|| {
                let v = v.to_string();
                self.warn(key, &v, "unknown signal");
                default
            }),
        }
    }

    fn choice<T>(&mut self, key: &str, default: T, parse: impl Fn(&str) -> Option<T>) -> T {
        match self.value(key) {
            None => default,
            Some(v) => parse(v).unwrap_or_else(|| {
                let v = v.to_string();
                self.warn(key, &v, "unknown value");
                default
            }),
        }
    }

    fn commands(&mut self, key: &str) -> Vec<ExecCommand> {
        let mut out = Vec::new();
        let assignments: Vec<String> = self
            .unit
            .list("Service", key)
            .into_iter()
            .map(|a| a.value.clone())
            .collect();
        for value in assignments {
            if let Some(cmd) = self.command(key, &value) {
                out.push(cmd);
            }
        }
        out
    }

    fn command(&mut self, key: &str, value: &str) -> Option<ExecCommand> {
        let Some(words) = syntax::split_words(value) else {
            self.warn(key, value, "unterminated quote");
            return None;
        };
        let mut words = words.into_iter();
        let Some(first) = words.next() else {
            self.warn(key, value, "no command");
            return None;
        };
        let mut cmd = ExecCommand {
            path: String::new(),
            args: Vec::new(),
            ignore_failure: false,
            argv0: false,
            no_env_expansion: false,
            privileged: false,
            shell: false,
        };
        let mut path = first.as_str();
        let mut plus_or_bang = 0;
        loop {
            match path.chars().next() {
                Some('-') => cmd.ignore_failure = true,
                Some('@') => cmd.argv0 = true,
                Some(':') => cmd.no_env_expansion = true,
                Some('|') => cmd.shell = true,
                Some('+') => {
                    cmd.privileged = true;
                    plus_or_bang += 1;
                }
                Some('!') => {
                    cmd.privileged = true;
                    // `!!` is one prefix.
                    if path.starts_with("!!") {
                        path = &path[1..];
                    }
                    plus_or_bang += 1;
                }
                _ => break,
            }
            path = &path[1..];
        }
        if plus_or_bang > 1 {
            self.warn(key, value, "'+' and '!' can't be used together");
            return None;
        }
        let path = self.expand(key, path)?;
        if path.is_empty() && !cmd.shell {
            self.warn(key, value, "no command");
            return None;
        }
        if path.contains('/') && !path.starts_with('/') {
            self.warn(
                key,
                value,
                "the command must be an absolute path or a bare name",
            );
            return None;
        }
        cmd.path = path;
        for word in words {
            if word == ";" {
                self.warn(key, value, "';' separating commands is not supported");
                return None;
            }
            cmd.args.push(self.expand(key, &word)?);
        }
        if cmd.argv0 && cmd.args.is_empty() {
            self.warn(key, value, "'@' needs an argv[0] after the command");
            return None;
        }
        Some(cmd)
    }

    fn exit_statuses(&mut self, key: &str) -> ExitStatusSet {
        let mut set = ExitStatusSet::default();
        for word in self.unit.words("Service", key) {
            if let Ok(code) = word.parse::<i32>() {
                if (0..=255).contains(&code) {
                    set.codes.insert(code);
                    continue;
                }
            } else if let Some(&(_, code)) = EXIT_NAMES.iter().find(|(n, _)| *n == word) {
                set.codes.insert(code);
                continue;
            } else if let Some(sig) = parse_signal(&word) {
                set.signals.insert(sig);
                continue;
            }
            self.warn(key, &word, "not an exit status or signal");
        }
        set
    }

    fn stdio(&mut self, key: &str, default: Stdio) -> Stdio {
        match self.unit.value("Service", key).map(str::to_string) {
            None => default,
            Some(v) => match self.expand(key, &v) {
                Some(v) => Stdio::parse(&v),
                None => default,
            },
        }
    }

    fn environment(&mut self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let values: Vec<String> = self
            .unit
            .list("Service", "Environment")
            .into_iter()
            .map(|a| a.value.clone())
            .collect();
        for value in values {
            let Some(words) = syntax::split_words(&value) else {
                self.warn("Environment", &value, "unterminated quote");
                continue;
            };
            for word in words {
                let Some(word) = self.expand("Environment", &word) else {
                    continue;
                };
                match word.split_once('=') {
                    Some((k, v)) if is_env_name(k) => {
                        out.retain(|(old, _)| old != k);
                        out.push((k.to_string(), v.to_string()));
                    }
                    _ => self.warn("Environment", &word, "not a NAME=value assignment"),
                }
            }
        }
        out
    }

    fn config(&mut self) -> ServiceConfig {
        let exec_start = self.commands("ExecStart");
        let bus_name = self.value("BusName").map(str::to_string);
        let default_type = match (exec_start.is_empty(), &bus_name) {
            (true, _) => ServiceType::Oneshot,
            (false, Some(_)) => ServiceType::Dbus,
            (false, None) => ServiceType::Simple,
        };
        let service_type = self.choice("Type", default_type, ServiceType::parse);
        if service_type != ServiceType::Oneshot && exec_start.len() > 1 {
            let extra = exec_start.len().to_string();
            self.warn(
                "ExecStart",
                &extra,
                "more than one command is only allowed for Type=oneshot; using the first",
            );
        }
        if service_type == ServiceType::Dbus && bus_name.is_none() {
            self.warn("Type", "dbus", "Type=dbus needs BusName=");
        }
        let exec_start = if service_type == ServiceType::Oneshot {
            exec_start
        } else {
            exec_start.into_iter().take(1).collect()
        };

        let timeout_both = self.span("TimeoutSec");
        let default_start = if service_type == ServiceType::Oneshot {
            None
        } else {
            Some(DEFAULT_TIMEOUT)
        };
        // A timeout of 0 disables it, like `infinity`.
        let timeout_start = self
            .span("TimeoutStartSec")
            .or(timeout_both)
            .unwrap_or(default_start)
            .filter(|d| !d.is_zero());
        let timeout_stop = self
            .span("TimeoutStopSec")
            .or(timeout_both)
            .unwrap_or(Some(DEFAULT_TIMEOUT))
            .filter(|d| !d.is_zero());

        // `TimeoutAbortSec=` falls back to the stop timeout, the one given or the default.
        let timeout_abort = self
            .span("TimeoutAbortSec")
            .unwrap_or(timeout_stop)
            .filter(|d| !d.is_zero());

        let pid_file = self
            .value("PIDFile")
            .map(str::to_string)
            .and_then(|v| self.expand("PIDFile", &v))
            .map(|p| {
                // A relative PIDFile= is relative to /run (`systemd.service(5)`).
                let p = PathBuf::from(p);
                if p.is_absolute() {
                    p
                } else {
                    PathBuf::from("/run").join(p)
                }
            });

        let working_directory = self
            .value("WorkingDirectory")
            .map(str::to_string)
            .and_then(|v| {
                let (optional, rest) = match v.strip_prefix('-') {
                    Some(r) => (true, r.to_string()),
                    None => (false, v.clone()),
                };
                if rest == "~" {
                    return Some(WorkingDirectory::Home { optional });
                }
                let path = self.expand("WorkingDirectory", &rest)?;
                if !path.starts_with('/') {
                    self.warn("WorkingDirectory", &v, "not an absolute path");
                    return None;
                }
                Some(WorkingDirectory::Path {
                    path: path.into(),
                    optional,
                })
            });

        let environment_files = self
            .unit
            .list("Service", "EnvironmentFile")
            .into_iter()
            .map(|a| a.value.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|v| {
                let (optional, rest) = match v.strip_prefix('-') {
                    Some(r) => (true, r),
                    None => (false, v.as_str()),
                };
                let path = self.expand("EnvironmentFile", rest)?;
                if !path.starts_with('/') {
                    self.warn("EnvironmentFile", &v, "not an absolute path");
                    return None;
                }
                Some(EnvironmentFile {
                    path: path.into(),
                    optional,
                })
            })
            .collect();

        let watchdog = self
            .span("WatchdogSec")
            .unwrap_or(None)
            .filter(|d| !d.is_zero());
        let fd_store_max = self.fd_store_max();
        // `main` for the notify types, with a watchdog or with a descriptor store, else `none`
        // (`systemd.service(5)`).
        let default_access = if service_type.notifies() || watchdog.is_some() || fd_store_max > 0 {
            NotifyAccess::Main
        } else {
            NotifyAccess::None
        };
        let (start_limit, limit_warnings) = StartLimit::read(self.unit);
        for w in limit_warnings {
            self.warn(&w.key, &w.value, w.message);
        }
        let collect_failed = match self.unit.value("Unit", "CollectMode") {
            None | Some("" | "inactive") => false,
            Some("inactive-or-failed") => true,
            Some(v) => {
                self.warn("CollectMode", v, "unknown value");
                false
            }
        };
        let standard_input = self.stdio("StandardInput", Stdio::Null);
        let standard_output = self.stdio("StandardOutput", Stdio::Journal);
        let standard_error = self.stdio("StandardError", Stdio::Inherit);

        ServiceConfig {
            service_type,
            remain_after_exit: self.bool("RemainAfterExit", false),
            guess_main_pid: self.bool("GuessMainPID", true),
            pid_file,
            bus_name,
            exec_condition: self.commands("ExecCondition"),
            exec_start_pre: self.commands("ExecStartPre"),
            exec_start,
            exec_start_post: self.commands("ExecStartPost"),
            exec_reload: self.commands("ExecReload"),
            exec_stop: self.commands("ExecStop"),
            exec_stop_post: self.commands("ExecStopPost"),
            restart: self.choice("Restart", Restart::No, Restart::parse),
            restart_sec: self
                .span("RestartSec")
                .map_or(DEFAULT_RESTART_SEC, |s| s.unwrap_or(Duration::MAX)),
            timeout_start,
            timeout_stop,
            timeout_abort,
            runtime_max: self.span("RuntimeMaxSec").unwrap_or(None),
            watchdog,
            start_limit,
            collect_failed,
            success_exit_status: self.exit_statuses("SuccessExitStatus"),
            restart_prevent_exit_status: self.exit_statuses("RestartPreventExitStatus"),
            restart_force_exit_status: self.exit_statuses("RestartForceExitStatus"),
            notify_access: self.choice("NotifyAccess", default_access, |v| {
                Some(match v {
                    "none" => NotifyAccess::None,
                    "main" => NotifyAccess::Main,
                    "exec" => NotifyAccess::Exec,
                    "all" => NotifyAccess::All,
                    _ => return None,
                })
            }),
            fd_store_max,
            fd_store_preserve: self.choice(
                "FileDescriptorStorePreserve",
                FdStorePreserve::Restart,
                FdStorePreserve::parse,
            ),
            kill_mode: self.choice("KillMode", KillMode::ControlGroup, |v| {
                Some(match v {
                    "control-group" => KillMode::ControlGroup,
                    "mixed" => KillMode::Mixed,
                    "process" => KillMode::Process,
                    "none" => KillMode::None,
                    _ => return None,
                })
            }),
            kill_signal: self.signal("KillSignal", SIGTERM),
            restart_kill_signal: self
                .value("RestartKillSignal")
                .is_some()
                .then(|| self.signal("RestartKillSignal", SIGTERM)),
            final_kill_signal: self.signal("FinalKillSignal", SIGKILL),
            watchdog_signal: self.signal("WatchdogSignal", SIGABRT),
            reload_signal: self.signal("ReloadSignal", SIGHUP),
            send_sigkill: self.bool("SendSIGKILL", true),
            send_sighup: self.bool("SendSIGHUP", false),
            environment: self.environment(),
            environment_files,
            pass_environment: self.unit.words("Service", "PassEnvironment"),
            unset_environment: self.unit.words("Service", "UnsetEnvironment"),
            working_directory,
            standard_input,
            standard_output,
            standard_error,
            no_new_privileges: self.bool("NoNewPrivileges", false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::name::UnitName;
    use crate::paths::{Scope, SearchPath};
    use crate::Loader;

    fn read(name: &str, text: &str) -> (ServiceConfig, Vec<ServiceWarning>) {
        let t = TempDir::new();
        t.write(
            &format!(
                "units/{}",
                name.split_once('@')
                    .map_or(name.to_string(), |(p, rest)| format!(
                        "{p}@{}",
                        &rest[rest.find('.').unwrap()..]
                    ))
            ),
            text,
        );
        let loader = Loader::new(SearchPath::from_dirs([t.path().join("units")]));
        let unit = loader.load_str(name).unwrap();
        let ctx = SpecContext::for_unit(UnitName::parse(name).unwrap(), Scope::System);
        ServiceConfig::read(&unit, &ctx)
    }

    fn ok(text: &str) -> ServiceConfig {
        let (c, w) = read("a.service", text);
        assert_eq!(w, [], "{text}");
        c
    }

    fn warned(text: &str) -> Vec<String> {
        read("a.service", text)
            .1
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn cmd(path: &str, args: &[&str]) -> ExecCommand {
        ExecCommand {
            path: path.into(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            ignore_failure: false,
            argv0: false,
            no_env_expansion: false,
            privileged: false,
            shell: false,
        }
    }

    #[test]
    fn defaults() {
        let c = ok("[Service]\nExecStart=/bin/true\n");
        assert_eq!(c.service_type, ServiceType::Simple);
        assert_eq!(c.exec_start, [cmd("/bin/true", &[])]);
        assert!(!c.remain_after_exit);
        assert!(c.guess_main_pid);
        assert_eq!(c.restart, Restart::No);
        assert_eq!(c.restart_sec, Duration::from_millis(100));
        assert_eq!(c.timeout_start, Some(DEFAULT_TIMEOUT));
        assert_eq!(c.timeout_stop, Some(DEFAULT_TIMEOUT));
        assert_eq!(c.runtime_max, None);
        assert_eq!(c.watchdog, None);
        assert_eq!(c.start_limit, StartLimit::default());
        assert_eq!(c.notify_access, NotifyAccess::None);
        assert_eq!(c.kill_mode, KillMode::ControlGroup);
        assert_eq!(c.kill_signal, 15);
        assert_eq!(c.restart_kill_signal, None);
        assert_eq!(c.final_kill_signal, 9);
        assert_eq!(c.reload_signal, 1);
        assert!(c.send_sigkill);
        assert!(!c.send_sighup);
        assert_eq!(c.standard_input, Stdio::Null);
        assert_eq!(c.standard_output, Stdio::Journal);
        assert_eq!(c.standard_error, Stdio::Inherit);
        assert!(c.success_exit_status.is_empty());
        assert_eq!(c.pid_file, None);
        assert_eq!(c.working_directory, None);
        assert!(!c.no_new_privileges);
    }

    #[test]
    fn the_abort_timeout_and_the_watchdog_signal() {
        // `TimeoutAbortSec=` is `TimeoutStopSec=`'s unless set, whichever of its spellings; `0`
        // and `infinity` are none.
        let c = ok("[Service]\nExecStart=/a\n");
        assert_eq!(c.timeout_abort, Some(Duration::from_secs(90)));
        assert_eq!(c.watchdog_signal, 6);
        let c = ok("[Service]\nExecStart=/a\nTimeoutStopSec=7\n");
        assert_eq!(c.timeout_abort, Some(Duration::from_secs(7)));
        let c = ok("[Service]\nExecStart=/a\nTimeoutSec=9\n");
        assert_eq!(c.timeout_abort, Some(Duration::from_secs(9)));
        let c = ok("[Service]\nExecStart=/a\nTimeoutStopSec=7\nTimeoutAbortSec=3\nWatchdogSignal=SIGTERM\n");
        assert_eq!(c.timeout_abort, Some(Duration::from_secs(3)));
        assert_eq!(c.timeout_stop, Some(Duration::from_secs(7)));
        assert_eq!(c.watchdog_signal, 15);
        for v in ["0", "infinity"] {
            let c = ok(&format!("[Service]\nExecStart=/a\nTimeoutAbortSec={v}\n"));
            assert_eq!(c.timeout_abort, None, "{v}");
        }
        let (c, warnings) = read(
            "a.service",
            "[Service]\nExecStart=/a\nWatchdogSignal=SIGNOPE\n",
        );
        assert_eq!(c.watchdog_signal, 6);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn type_defaults_and_timeouts() {
        let c = ok("[Service]\n");
        assert_eq!(c.service_type, ServiceType::Oneshot);
        assert_eq!(c.timeout_start, None);
        let c = ok("[Service]\nBusName=org.example.A\nExecStart=/a\n");
        assert_eq!(c.service_type, ServiceType::Dbus);
        assert_eq!(c.bus_name.as_deref(), Some("org.example.A"));
        let c = ok("[Service]\nType=notify\nExecStart=/a\nTimeoutSec=5\nTimeoutStopSec=infinity\n");
        assert_eq!(c.service_type, ServiceType::Notify);
        assert!(c.service_type.notifies());
        assert_eq!(c.notify_access, NotifyAccess::Main);
        assert_eq!(c.timeout_start, Some(Duration::from_secs(5)));
        assert_eq!(c.timeout_stop, None);
        let c = ok("[Service]\nExecStart=/a\nTimeoutStartSec=0\nTimeoutStopSec=0\n");
        assert_eq!((c.timeout_start, c.timeout_stop), (None, None));
        let c = ok("[Service]\nExecStart=/a\nWatchdogSec=3s\nRuntimeMaxSec=1h\nRestartSec=2\n");
        assert_eq!(c.watchdog, Some(Duration::from_secs(3)));
        assert_eq!(c.notify_access, NotifyAccess::Main);
        assert_eq!(c.runtime_max, Some(Duration::from_secs(3600)));
        assert_eq!(c.restart_sec, Duration::from_secs(2));
        // `WatchdogSec=` of `0` and `infinity` is none.
        for v in ["0", "infinity"] {
            let c = ok(&format!("[Service]\nExecStart=/a\nWatchdogSec={v}\n"));
            assert_eq!(
                (c.watchdog, c.notify_access),
                (None, NotifyAccess::None),
                "{v}"
            );
        }
        for (v, t) in [
            ("simple", ServiceType::Simple),
            ("exec", ServiceType::Exec),
            ("forking", ServiceType::Forking),
            ("oneshot", ServiceType::Oneshot),
            ("notify-reload", ServiceType::NotifyReload),
            ("idle", ServiceType::Idle),
        ] {
            assert_eq!(
                ok(&format!("[Service]\nType={v}\nExecStart=/a\n")).service_type,
                t
            );
        }
        assert!(!ServiceType::Simple.notifies());
        assert!(ServiceType::NotifyReload.notifies());
    }

    #[test]
    fn exec_prefixes() {
        let c = ok("[Service]\nType=oneshot\nExecStart=-@/bin/sh sh -c true\nExecStart=:+env $X\nExecStart=!!/x\nExecStart=|echo hi\nExecStart=true\n");
        let e = &c.exec_start;
        assert_eq!(e.len(), 5);
        assert!(e[0].ignore_failure && e[0].argv0 && !e[0].no_env_expansion);
        assert_eq!((e[0].path.as_str(), e[0].args.len()), ("/bin/sh", 3));
        assert!(e[1].no_env_expansion && e[1].privileged && !e[1].ignore_failure);
        assert_eq!(e[1].path, "env");
        assert!(e[2].privileged && !e[2].shell);
        assert_eq!(e[2].path, "/x");
        assert!(e[3].shell);
        assert_eq!(e[3].path, "echo");
        assert_eq!(e[4], cmd("true", &[]));
    }

    #[test]
    fn bad_command_lines_are_warned_and_dropped() {
        assert_eq!(
            warned("[Service]\nType=oneshot\nExecStart=+!/x\nExecStart=bin/x\nExecStart=/a ; /b\nExecStart=@/a\nExecStart=\"/a\nExecStart=-\nExecStartPre=/a %q\n"),
            [
                "ExecStart=+!/x: '+' and '!' can't be used together",
                "ExecStart=bin/x: the command must be an absolute path or a bare name",
                "ExecStart=/a ; /b: ';' separating commands is not supported",
                "ExecStart=@/a: '@' needs an argv[0] after the command",
                "ExecStart=\"/a: unterminated quote",
                "ExecStart=-: no command",
                "ExecStartPre=%q: unknown specifier %q",
            ]
        );
        assert_eq!(
            warned("[Service]\nExecStart=/a\nExecStart=/b\n"),
            ["ExecStart=2: more than one command is only allowed for Type=oneshot; using the first"]
        );
        assert_eq!(
            read("a.service", "[Service]\nExecStart=/a\nExecStart=/b\n")
                .0
                .exec_start,
            [cmd("/a", &[])]
        );
        // An empty assignment resets the list.
        assert_eq!(
            ok("[Service]\nExecStart=/a\nExecStart=\nExecStart=/b\n").exec_start,
            [cmd("/b", &[])]
        );
        assert_eq!(
            warned("[Service]\nType=dbus\nExecStart=/a\n"),
            ["Type=dbus: Type=dbus needs BusName="]
        );
    }

    #[test]
    fn start_limits_are_part_of_the_config() {
        let c = ok("[Unit]\nStartLimitBurst=2\n[Service]\nExecStart=/a\nStartLimitInterval=1min\n");
        assert_eq!(
            c.start_limit,
            StartLimit {
                interval: Some(Duration::from_secs(60)),
                burst: 2
            }
        );
        assert_eq!(
            warned("[Service]\nExecStart=/a\nStartLimitBurst=-1\n"),
            ["StartLimitBurst=-1: not a number, ignored"]
        );
    }

    #[test]
    fn a_descriptor_store_makes_main_the_default_notify_access() {
        let access = |extra: &str| {
            ok(&format!("[Service]\nType=simple\nExecStart=/a\n{extra}")).notify_access
        };
        assert_eq!(access(""), NotifyAccess::None);
        assert_eq!(access("FileDescriptorStoreMax=0\n"), NotifyAccess::None);
        assert_eq!(access("FileDescriptorStoreMax=1\n"), NotifyAccess::Main);
        assert_eq!(
            access("FileDescriptorStoreMax=1\nNotifyAccess=none\n"),
            NotifyAccess::None
        );
    }

    #[test]
    fn the_descriptor_store_settings() {
        let c = ok("[Service]\nExecStart=/a\n");
        assert_eq!(c.fd_store_max, 0);
        assert_eq!(c.fd_store_preserve, FdStorePreserve::Restart);
        let c = ok(
            "[Service]\nExecStart=/a\nFileDescriptorStoreMax=16\nFileDescriptorStorePreserve=yes\n",
        );
        assert_eq!(c.fd_store_max, 16);
        assert_eq!(c.fd_store_preserve, FdStorePreserve::Yes);
        for (value, mode) in [
            ("no", FdStorePreserve::No),
            ("false", FdStorePreserve::No),
            ("1", FdStorePreserve::Yes),
            ("restart", FdStorePreserve::Restart),
        ] {
            let c = ok(&format!(
                "[Service]\nExecStart=/a\nFileDescriptorStorePreserve={value}\n"
            ));
            assert_eq!(c.fd_store_preserve, mode, "{value}");
        }
        assert_eq!(
            warned("[Service]\nExecStart=/a\nFileDescriptorStoreMax=-1\nFileDescriptorStorePreserve=sometimes\n"),
            [
                "FileDescriptorStoreMax=-1: not a number, ignored",
                "FileDescriptorStorePreserve=sometimes: unknown value"
            ]
        );
    }

    #[test]
    fn collect_mode() {
        assert!(!ok("[Service]\nExecStart=/a\n").collect_failed);
        assert!(!ok("[Unit]\nCollectMode=inactive\n[Service]\nExecStart=/a\n").collect_failed);
        assert!(
            ok("[Unit]\nCollectMode=inactive-or-failed\n[Service]\nExecStart=/a\n").collect_failed
        );
        assert!(
            !ok("[Unit]\nCollectMode=inactive-or-failed\nCollectMode=\n[Service]\nExecStart=/a\n")
                .collect_failed
        );
        assert_eq!(
            warned("[Unit]\nCollectMode=never\n[Service]\nExecStart=/a\n"),
            ["CollectMode=never: unknown value"]
        );
    }

    #[test]
    fn specifiers_expand_in_commands_and_paths() {
        let (c, w) = read(
            "getty@tty1.service",
            "[Service]\nExecStart=/sbin/agetty %I \"%n x\"\nPIDFile=%i.pid\nWorkingDirectory=-/srv/%i\nEnvironmentFile=-/etc/%p.env\nEnvironment=TTY=%I\nStandardOutput=file:/log/%i\n",
        );
        assert_eq!(w, []);
        assert_eq!(
            c.exec_start,
            [cmd("/sbin/agetty", &["tty1", "getty@tty1.service x"])]
        );
        assert_eq!(c.pid_file, Some(PathBuf::from("/run/tty1.pid")));
        assert_eq!(
            c.working_directory,
            Some(WorkingDirectory::Path {
                path: "/srv/tty1".into(),
                optional: true
            })
        );
        assert_eq!(
            c.environment_files,
            [EnvironmentFile {
                path: "/etc/getty.env".into(),
                optional: true
            }]
        );
        assert_eq!(c.environment, [("TTY".to_string(), "tty1".to_string())]);
        assert_eq!(c.standard_output, Stdio::File("/log/tty1".into()));
    }

    #[test]
    fn env_expansion_follows_the_man_page() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        // systemd.service(5), "Command lines": four arguments.
        let c = ok(
            "[Service]\nEnvironment=\"ONE=one\" 'TWO=two two'\nExecStart=echo $ONE $TWO ${TWO}\n",
        );
        assert_eq!(
            c.exec_start[0].argv(&c.environment),
            ["echo", "one", "two", "two", "two two"]
        );
        // Like the man page's second example, without its unknown `\ ` escape: `${}` keeps the
        // value as one argument, `$X` splits it with quotes respected, an empty one disappears.
        let c = ok("[Service]\nType=oneshot\nEnvironment=ONE='one' \"TWO='two two' too\" THREE=\nExecStart=/bin/echo ${ONE} ${TWO} ${THREE}\nExecStart=/bin/echo $ONE $TWO $THREE\n");
        assert_eq!(
            c.exec_start[0].argv(&c.environment),
            ["/bin/echo", "one", "'two two' too", ""]
        );
        assert_eq!(
            c.exec_start[1].argv(&c.environment),
            ["/bin/echo", "one", "two two", "too"]
        );
        let e = env(&[("A", "1")]);
        let c = ok("[Service]\nType=oneshot\nExecStart=/x a${A}b $$A $UNSET ${UNSET}x ${A $ ${b-c}\nExecStart=:/x ${A} $A\nExecStart=@/x zero ${A}\n");
        assert_eq!(
            c.exec_start[0].argv(&e),
            ["/x", "a1b", "$A", "x", "${A", "$", "${b-c}"]
        );
        assert_eq!(c.exec_start[1].argv(&e), ["/x", "${A}", "$A"]);
        assert_eq!(c.exec_start[2].argv(&e), ["zero", "1"]);
        // The last assignment of a name wins.
        assert_eq!(
            cmd("/x", &["$A"]).argv(&env(&[("A", "old"), ("A", "new")])),
            ["/x", "new"]
        );
    }

    #[test]
    fn environment_assignments() {
        let c = ok("[Service]\nEnvironment=A=1 B=2\nEnvironment=A=3\nPassEnvironment=HOME LANG\nUnsetEnvironment=X\n");
        assert_eq!(
            c.environment,
            [("B".into(), "2".into()), ("A".into(), "3".into())]
        );
        assert_eq!(c.pass_environment, ["HOME", "LANG"]);
        assert_eq!(c.unset_environment, ["X"]);
        assert_eq!(
            warned("[Service]\nEnvironment=NOEQUALS 1A=x\nEnvironment=\"open\n"),
            [
                "Environment=NOEQUALS: not a NAME=value assignment",
                "Environment=1A=x: not a NAME=value assignment",
                "Environment=\"open: unterminated quote",
            ]
        );
    }

    #[test]
    fn paths() {
        let c = ok("[Service]\nWorkingDirectory=~\nPIDFile=/run/a.pid\nEnvironmentFile=/etc/a\n");
        assert_eq!(
            c.working_directory,
            Some(WorkingDirectory::Home { optional: false })
        );
        assert_eq!(c.pid_file, Some(PathBuf::from("/run/a.pid")));
        assert_eq!(
            c.environment_files,
            [EnvironmentFile {
                path: "/etc/a".into(),
                optional: false
            }]
        );
        assert_eq!(
            ok("[Service]\nWorkingDirectory=-~\n").working_directory,
            Some(WorkingDirectory::Home { optional: true })
        );
        assert_eq!(
            warned("[Service]\nWorkingDirectory=rel\nEnvironmentFile=rel\n"),
            [
                "WorkingDirectory=rel: not an absolute path",
                "EnvironmentFile=rel: not an absolute path"
            ]
        );
    }

    #[test]
    fn stdio_kinds() {
        for (v, s) in [
            ("null", Stdio::Null),
            ("inherit", Stdio::Inherit),
            ("journal", Stdio::Journal),
            ("kmsg+console", Stdio::Journal),
            ("tty", Stdio::Tty),
            ("append:/a", Stdio::Append("/a".into())),
            ("truncate:/b", Stdio::Truncate("/b".into())),
            ("socket", Stdio::Other("socket".into())),
        ] {
            assert_eq!(
                ok(&format!("[Service]\nStandardError={v}\n")).standard_error,
                s
            );
        }
        assert_eq!(
            ok("[Service]\nStandardInput=tty\n").standard_input,
            Stdio::Tty
        );
    }

    #[test]
    fn bad_values_keep_defaults() {
        let (c, w) = read(
            "a.service",
            "[Service]\nType=bogus\nRestart=sometimes\nRemainAfterExit=maybe\nTimeoutStartSec=soon\nKillSignal=SIGNOPE\nKillMode=all\nNotifyAccess=some\n",
        );
        assert_eq!(c.service_type, ServiceType::Oneshot);
        assert_eq!(c.restart, Restart::No);
        assert!(!c.remain_after_exit);
        assert_eq!(c.timeout_start, None);
        assert_eq!(c.kill_signal, 15);
        assert_eq!(c.kill_mode, KillMode::ControlGroup);
        assert_eq!(c.notify_access, NotifyAccess::None);
        let w: Vec<String> = w.iter().map(ToString::to_string).collect();
        assert_eq!(
            w,
            [
                "Type=bogus: unknown value",
                "TimeoutStartSec=soon: invalid time span 'soon'",
                "RemainAfterExit=maybe: not a boolean",
                "Restart=sometimes: unknown value",
                "NotifyAccess=some: unknown value",
                "KillMode=all: unknown value",
                "KillSignal=SIGNOPE: unknown signal",
            ]
        );
    }

    #[test]
    fn kill_and_notify_settings() {
        let c = ok("[Service]\nKillMode=mixed\nKillSignal=SIGINT\nRestartKillSignal=USR1\nFinalKillSignal=QUIT\nReloadSignal=SIGRTMIN+1\nSendSIGKILL=no\nSendSIGHUP=yes\nNotifyAccess=all\nNoNewPrivileges=yes\nRemainAfterExit=yes\nGuessMainPID=no\n");
        assert_eq!(c.kill_mode, KillMode::Mixed);
        assert_eq!(c.kill_signal, 2);
        assert_eq!(c.restart_kill_signal, Some(10));
        assert_eq!(c.final_kill_signal, 3);
        assert_eq!(c.reload_signal, rt_range().0 + 1);
        assert!(!c.send_sigkill && c.send_sighup && c.no_new_privileges);
        assert!(c.remain_after_exit && !c.guess_main_pid);
        assert_eq!(c.notify_access, NotifyAccess::All);
        for (v, m) in [
            ("process", KillMode::Process),
            ("none", KillMode::None),
            ("control-group", KillMode::ControlGroup),
        ] {
            assert_eq!(ok(&format!("[Service]\nKillMode={v}\n")).kill_mode, m);
        }
        for (v, a) in [
            ("none", NotifyAccess::None),
            ("main", NotifyAccess::Main),
            ("exec", NotifyAccess::Exec),
        ] {
            assert_eq!(
                ok(&format!("[Service]\nNotifyAccess={v}\n")).notify_access,
                a
            );
        }
    }

    #[test]
    fn signals() {
        assert_eq!(signal_name(15), "TERM");
        assert_eq!(signal_name(6), "ABRT");
        assert_eq!(signal_name(99), "99");
        assert_eq!(parse_signal("SIGTERM"), Some(15));
        assert_eq!(parse_signal("TERM"), Some(15));
        assert_eq!(parse_signal("9"), Some(9));
        for bad in [
            "0",
            "65",
            "-1",
            "SIGFOO",
            "sigterm",
            "term",
            "Sigterm",
            "SIGSIGTERM",
        ] {
            assert_eq!(parse_signal(bad), None, "{bad}");
        }
    }

    #[test]
    fn real_time_signals_follow_the_c_library_range() {
        let (min, max) = rt_range();
        assert!((KERNEL_SIGRTMIN..=KERNEL_SIGMAX).contains(&min), "{min}");
        assert!(min < max && max == KERNEL_SIGMAX, "{min}..{max}");
        // Whatever the C library this is built for (34 on glibc, 35 on musl).
        for (name, n) in [
            ("SIGRTMIN", min),
            ("RTMIN", min),
            ("SIGRTMIN+0", min),
            ("RTMIN+3", min + 3),
            ("SIGRTMAX", max),
            ("RTMAX", max),
            ("RTMAX-0", max),
            ("SIGRTMAX-1", max - 1),
        ] {
            assert_eq!(parse_signal(name), Some(n), "{name}");
        }
        // The ends of the range, and one past each.
        let width = max - min;
        assert_eq!(parse_signal(&format!("SIGRTMIN+{width}")), Some(max));
        assert_eq!(parse_signal(&format!("SIGRTMAX-{width}")), Some(min));
        for bad in [
            format!("SIGRTMIN+{}", width + 1),
            format!("SIGRTMAX-{}", width + 1),
            "RTMIN+99999999999".to_string(),
            "RTMIN+".to_string(),
            "RTMAX-".to_string(),
            "RTMIN3".to_string(),
            "RTMAX1".to_string(),
            "RTMIN-1".to_string(),
            "RTMAX+1".to_string(),
            "RTMIN++1".to_string(),
            "RTMAX--1".to_string(),
            "RTMIN+ 1".to_string(),
            "RTMIN+1x".to_string(),
            "RTMINx".to_string(),
            "rtmin+1".to_string(),
            "SIGRTMIN +1".to_string(),
        ] {
            assert_eq!(parse_signal(&bad), None, "{bad}");
        }
        // Numbers: the kernel's whole range, whatever the C library keeps.
        assert_eq!(parse_signal("32"), Some(32));
        assert_eq!(parse_signal("64"), Some(64));
        assert_eq!(signal_name(min), "RTMIN+0");
        assert_eq!(signal_name(min + 3), "RTMIN+3");
        assert_eq!(signal_name(max), format!("RTMIN+{width}"));
        assert_eq!(signal_name(max + 1), (max + 1).to_string());
        assert_eq!(signal_name(min - 1), (min - 1).to_string());
    }

    #[test]
    fn real_time_kill_signals_in_a_unit() {
        let (min, max) = rt_range();
        let c = ok("[Service]\nKillSignal=SIGRTMIN+2\nRestartKillSignal=RTMAX-1\nFinalKillSignal=SIGRTMAX\nWatchdogSignal=RTMIN\n");
        assert_eq!(c.kill_signal, min + 2);
        assert_eq!(c.restart_kill_signal, Some(max - 1));
        assert_eq!(c.final_kill_signal, max);
        assert_eq!(c.watchdog_signal, min);
        // Out of range: the bad-value warning, and the default.
        let text = "[Service]\nExecStart=/a\nKillSignal=SIGRTMIN+99\nReloadSignal=SIGRTMAX-99\n";
        let c = read("a.service", text).0;
        assert_eq!((c.kill_signal, c.reload_signal), (SIGTERM, SIGHUP));
        assert_eq!(
            warned(text),
            [
                "KillSignal=SIGRTMIN+99: unknown signal",
                "ReloadSignal=SIGRTMAX-99: unknown signal"
            ]
        );
    }

    #[test]
    fn real_time_range_by_c_library() {
        // glibc: 34..=64, so 30 steps; musl: 35..=64; bionic reserves up to 35.
        for (min, max) in [(34, 64), (35, 64), (36, 64)] {
            assert_eq!(parse_signal_in("RTMIN", min, max), Some(min));
            assert_eq!(parse_signal_in("SIGRTMIN+1", min, max), Some(min + 1));
            assert_eq!(parse_signal_in("RTMAX-2", min, max), Some(max - 2));
            assert_eq!(parse_signal_in("RTMIN+99", min, max), None);
            let width = max - min;
            assert_eq!(
                parse_signal_in(&format!("RTMIN+{width}"), min, max),
                Some(max)
            );
            assert_eq!(
                parse_signal_in(&format!("RTMIN+{}", width + 1), min, max),
                None
            );
            assert_eq!(
                parse_signal_in(&format!("RTMAX-{}", width + 1), min, max),
                None
            );
        }
    }

    #[test]
    fn exit_statuses_and_clean_exits() {
        let (c, w) = read(
            "a.service",
            "[Service]\nExecStart=/a\nSuccessExitStatus=1 TEMPFAIL SIGKILL 300 BOGUS\n",
        );
        assert_eq!(c.success_exit_status.codes, BTreeSet::from([1, 75]));
        assert_eq!(c.success_exit_status.signals, BTreeSet::from([9]));
        assert!(!c.success_exit_status.is_empty());
        let codes_only = ExitStatusSet {
            codes: BTreeSet::from([1]),
            signals: BTreeSet::new(),
        };
        let signals_only = ExitStatusSet {
            codes: BTreeSet::new(),
            signals: BTreeSet::from([9]),
        };
        assert!(!codes_only.is_empty() && !signals_only.is_empty());
        let w: Vec<String> = w.iter().map(ToString::to_string).collect();
        assert_eq!(
            w,
            [
                "SuccessExitStatus=300: not an exit status or signal",
                "SuccessExitStatus=BOGUS: not an exit status or signal"
            ]
        );
        assert!(c.is_clean_exit(Some(0), None));
        assert!(c.is_clean_exit(Some(1), None));
        assert!(!c.is_clean_exit(Some(2), None));
        assert!(c.is_clean_exit(None, Some(9)));
        assert!(c.is_clean_exit(None, Some(15)));
        assert!(!c.is_clean_exit(None, Some(11)));
        assert!(!c.is_clean_exit(None, None));
        // Oneshot services don't count SIGTERM and friends as clean.
        let oneshot = ok("[Service]\nType=oneshot\n");
        assert!(!oneshot.is_clean_exit(None, Some(15)));
    }

    #[test]
    fn restart_table() {
        use ExitCause::{Code, Signal, Timeout, Watchdog};
        let causes = [
            Code { clean: true },
            Signal { clean: true },
            Code { clean: false },
            Signal { clean: false },
            Timeout,
            Watchdog,
        ];
        // systemd.service(5), "Exit causes and the effect of the Restart= settings", by column.
        for (restart, expected) in [
            (Restart::No, [false, false, false, false, false, false]),
            (Restart::Always, [true, true, true, true, true, true]),
            (Restart::OnSuccess, [true, true, false, false, false, false]),
            (Restart::OnFailure, [false, false, true, true, true, true]),
            (Restart::OnAbnormal, [false, false, false, true, true, true]),
            (Restart::OnAbort, [false, false, false, true, false, false]),
            (
                Restart::OnWatchdog,
                [false, false, false, false, false, true],
            ),
        ] {
            let got: Vec<bool> = causes.iter().map(|c| restart.applies(*c)).collect();
            assert_eq!(got, expected, "{restart:?}");
        }
        for (v, r) in [
            ("on-success", Restart::OnSuccess),
            ("on-failure", Restart::OnFailure),
            ("on-abnormal", Restart::OnAbnormal),
            ("on-watchdog", Restart::OnWatchdog),
            ("on-abort", Restart::OnAbort),
            ("always", Restart::Always),
            ("no", Restart::No),
        ] {
            assert_eq!(ok(&format!("[Service]\nRestart={v}\n")).restart, r);
        }
        let c = ok("[Service]\nExecStart=/a\nRestart=on-failure\nRestartPreventExitStatus=3 SIGUSR1\nRestartForceExitStatus=0\n");
        assert!(c.should_restart(Code { clean: false }, Some(1), None));
        assert!(!c.should_restart(Code { clean: false }, Some(3), None));
        assert!(!c.should_restart(Signal { clean: false }, None, Some(10)));
        assert!(c.should_restart(Code { clean: true }, Some(0), None));
        assert!(
            !ok("[Service]\nRestartForceExitStatus=0\nRestartPreventExitStatus=0\n")
                .should_restart(Code { clean: true }, Some(0), None)
        );
    }

    #[test]
    fn which_services_can_reload() {
        let dir = TempDir::new();
        for (name, body) in [
            (
                "exec.service",
                "[Service]\nExecStart=/a\nExecReload=/bin/kill -HUP $MAINPID\n",
            ),
            (
                "notify.service",
                "[Service]\nType=notify-reload\nExecStart=/a\n",
            ),
            ("plain.service", "[Service]\nType=notify\nExecStart=/a\n"),
            (
                "reset.service",
                "[Service]\nExecStart=/a\nExecReload=/b\nExecReload=\n",
            ),
            (
                "again.service",
                "[Service]\nExecStart=/a\nExecReload=\nExecReload=/b\n",
            ),
            ("a.target", "[Unit]\nDescription=t\n"),
        ] {
            dir.write(&format!("units/{name}"), body);
        }
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        let can = |name: &str| can_reload(&loader.load_str(name).unwrap());
        assert!(can("exec.service"));
        assert!(can("notify.service"));
        assert!(!can("plain.service"));
        assert!(!can("reset.service"));
        assert!(can("again.service"));
        assert!(!can("a.target"));
    }
}
