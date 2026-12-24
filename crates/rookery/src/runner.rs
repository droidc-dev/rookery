//! The job runner: an [`Executor`] connected to real processes. It plans requests with
//! [`Transaction::plan`], spawns commands with [`crate::exec`], tracks and signals processes with a
//! [`Tracker`], hears `sd_notify` messages on a [`NotifySocket`], and keeps the services' timers and the jobs' timeouts.
//!
//! [`Runner::step`] waits until something happens (a child exits, a notification arrives, a timer
//! is due) or a short tick passes, and feeds it to the executor. Processes that aren't the
//! manager's children, and kernels or proot without pidfds, are noticed on the tick.
//!
//! The process running a [`Runner`] should be a child subreaper ([`crate::track::become_subreaper`])
//! so the daemons its services leave behind come back to it; that setting is process-wide, so the
//! runner doesn't make it on its own. By default it never waits for children it didn't start. A
//! manager that owns its whole process (nothing else in it waits for children) turns on
//! [`Runner::reap_orphans`], so the orphans no unit claims don't stay zombies.
//!
//! Not here yet: `Type=dbus` readiness (nothing in this crate watches the bus; the manager that does
//! calls [`Runner::bus_name_acquired`]) and `systemd1` on D-Bus.
//!
//! Descriptors sent with `FDSTORE=1` are kept per unit in an [`FdStore`], as far as
//! `FileDescriptorStoreMax=` allows, and passed on to the unit's `ExecStart=` as `$LISTEN_FDS`
//! from fd 3; the lifecycle decides what is stored and when the store is released
//! ([`FdStoreOp`]).

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read as _};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::OFlags;

use crate::condition::Host;
use crate::exec::{self, ExecContext};
use crate::executor::{Effect, Executor, JobInfo, JobResult, KillTarget};
use crate::fdstore::FdStore;
use crate::graph::DependencyGraph;
use crate::job::{JobMode, JobType, Transaction, TransactionError};
use crate::lifecycle::{FdStoreOp, Role, SubState};
use crate::name::UnitName;
use crate::notify::NotifySocket;
use crate::paths::Scope;
use crate::specifier::SpecContext;
use crate::track::Tracker;
use crate::tz::Zone;

/// How far the wall clock may run from the monotonic one before the executor is told the time
/// again, and how long between tellings whatever they did.
const CLOCK_DRIFT: Duration = Duration::from_secs(2);
const CLOCK_CHECK: Duration = Duration::from_secs(15 * 60);

/// How long [`Runner::step`] waits at most while processes are tracked, so those without a pidfd
/// are noticed.
pub const TICK: Duration = Duration::from_millis(100);

/// Where a unit's look for its `PIDFile=` stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PidWait {
    /// The first look found nothing of the unit left, in this step.
    Settling,
    /// ... in an earlier one: look again, and decide.
    Settled,
    /// The unit's start is waiting for the file (or on `ExecStartPost=`).
    Looking,
}

/// What the runner needs to know about the manager.
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub scope: Scope,
    /// `DefaultEnvironment=` and `systemctl set-environment`.
    pub manager_environment: Vec<(String, String)>,
    /// The manager's own environment, for `PassEnvironment=`.
    pub process_environment: Vec<(String, String)>,
    pub home: Option<PathBuf>,
    pub shell: Option<String>,
    /// Where to bind the notify socket services get as `$NOTIFY_SOCKET`; `None` for none.
    pub notify_socket: Option<PathBuf>,
    /// What `Condition*=` checks against.
    pub host: Host,
    /// Machine facts for specifiers.
    pub facts: SpecContext,
}

/// Runs a manager's jobs and services.
#[derive(Debug)]
pub struct Runner {
    executor: Executor,
    tracker: Tracker,
    notify: Option<NotifySocket>,
    scope: Scope,
    manager_environment: Vec<(String, String)>,
    process_environment: Vec<(String, String)>,
    home: Option<PathBuf>,
    shell: Option<String>,
    invocations: BTreeMap<UnitName, String>,
    /// The descriptors stored for each unit.
    fd_stores: BTreeMap<UnitName, FdStore>,
    /// The descriptors of the notification being handled, for an [`FdStoreOp::Store`].
    incoming: Vec<OwnedFd>,
    timers: BTreeMap<UnitName, Instant>,
    /// When the executor was last told the time: both clocks then.
    clock: Option<(Instant, SystemTime)>,
    /// Job timeouts, by job id.
    job_timers: BTreeMap<u32, Instant>,
    /// Units whose start may wait for a `PIDFile=` to name the daemon, looked at again on each step
    /// while they are starting.
    ///
    /// A start whose command left nothing behind at first look is not failed on that look: the
    /// kernel may not have shown the daemon as the unit's yet (it was forked an instant ago), so
    /// the entry holds off until the step after.
    pid_waits: BTreeMap<UnitName, PidWait>,
    finished: Vec<(JobInfo, JobResult)>,
    log: Vec<String>,
}

impl Runner {
    /// A runner for the units in `graph`.
    ///
    /// # Errors
    ///
    /// Binding the notify socket failing.
    pub fn new(graph: DependencyGraph, config: RunnerConfig) -> io::Result<Runner> {
        let notify = match &config.notify_socket {
            Some(path) => {
                let socket = NotifySocket::bind(path)?;
                socket.set_nonblocking(true)?;
                Some(socket)
            }
            None => None,
        };
        Ok(Runner {
            executor: Executor::new(graph, config.host, config.facts),
            tracker: Tracker::new(),
            notify,
            scope: config.scope,
            manager_environment: config.manager_environment,
            process_environment: config.process_environment,
            home: config.home,
            shell: config.shell,
            invocations: BTreeMap::new(),
            fd_stores: BTreeMap::new(),
            incoming: Vec::new(),
            timers: BTreeMap::new(),
            clock: None,
            job_timers: BTreeMap::new(),
            pid_waits: BTreeMap::new(),
            finished: Vec::new(),
            log: Vec::new(),
        })
    }

    #[must_use]
    pub fn executor(&self) -> &Executor {
        &self.executor
    }

    /// Adds units the manager loaded since, so requests can name them.
    pub fn merge(&mut self, graph: DependencyGraph) {
        self.executor.merge(graph);
    }

    /// Reaps the children no unit tracks, by pid with the status discarded and a line in
    /// [`Runner::take_log`], and leaves the tracked ones to the tracker so their statuses reach the
    /// units. Off by default; see [`Tracker::set_reap_orphans`] for what the process must be.
    pub fn reap_orphans(&mut self, enabled: bool) {
        self.tracker.set_reap_orphans(enabled);
    }

    #[must_use]
    pub fn tracker(&self) -> &Tracker {
        &self.tracker
    }

    /// The unit's current `$INVOCATION_ID`.
    #[must_use]
    pub fn invocation_id(&self, unit: &UnitName) -> Option<&str> {
        self.invocations.get(unit).map(String::as_str)
    }

    /// The names of the descriptors stored for `unit`, in the order they are passed on.
    #[must_use]
    pub fn fd_store_names(&self, unit: &UnitName) -> Vec<String> {
        self.fd_stores
            .get(unit)
            .map_or_else(Vec::new, FdStore::names)
    }

    /// Releases the descriptors stored for `unit` (`systemctl clean --what=fdstore`).
    pub fn release_fd_store(&mut self, unit: &UnitName) {
        self.fd_stores.remove(unit);
    }

    /// Plans a `ty` job on `unit` in `mode` and queues it, starting what can start.
    ///
    /// # Errors
    ///
    /// The [`TransactionError`] if the request can't be planned; nothing is queued then.
    pub fn request(
        &mut self,
        unit: &UnitName,
        ty: JobType,
        mode: JobMode,
    ) -> Result<Vec<JobInfo>, TransactionError> {
        let snapshot = self.executor.snapshot();
        let transaction = Transaction::plan(self.executor.graph(), &snapshot, unit, ty, mode)?;
        for warning in transaction.warnings() {
            self.log.push(warning.clone());
        }
        let (jobs, effects) = self.executor.enqueue(&transaction, Instant::now());
        self.apply(effects);
        Ok(jobs)
    }

    /// No job is queued or running.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.executor.jobs().is_empty()
    }

    /// Jobs that ended since the last call, with their results.
    pub fn take_finished(&mut self) -> Vec<(JobInfo, JobResult)> {
        std::mem::take(&mut self.finished)
    }

    /// Lines logged since the last call: notices, warnings and what failed.
    pub fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }

    /// `systemctl reset-failed` for `unit` ([`Executor::reset_failed`]).
    pub fn reset_failed(&mut self, unit: &UnitName) {
        self.executor.reset_failed(unit);
    }

    /// `Type=dbus`: `unit` took its `BusName=`.
    pub fn bus_name_acquired(&mut self, unit: &UnitName) {
        let effects = self.executor.bus_name_acquired(unit, Instant::now());
        self.apply(effects);
    }

    /// Waits up to `max_wait` for a child to exit, a notification or a due timer (less while
    /// processes are tracked, see [`TICK`]), then handles whatever happened.
    pub fn step(&mut self, max_wait: Duration) {
        self.step_with(max_wait, None);
    }

    /// [`Runner::step`], which also stops waiting when `wake` can be read: how a manager with
    /// other work (a bus, a control socket) gets a turn without waiting out `max_wait`. The
    /// descriptor is the caller's to drain.
    pub fn step_with(&mut self, max_wait: Duration, wake: Option<BorrowedFd<'_>>) {
        let now = Instant::now();
        let mut wait = max_wait;
        if let Some(next) = self.timers.values().chain(self.job_timers.values()).min() {
            wait = wait.min(next.saturating_duration_since(now));
        }
        if !self.tracker.is_idle() || !self.pid_waits.is_empty() {
            wait = wait.min(TICK);
        }
        self.wait(wait, wake);
        // First: what a spawn below passes on must not hold a descriptor that hung up already.
        self.handle_fd_hangups();
        self.handle_processes();
        self.retry_pid_files();
        self.handle_notifications();
        self.sync_clock();
        self.handle_timers();
    }

    /// Tells the executor what time it is, for `OnCalendar=` timers: at first, whenever the wall
    /// clock and the monotonic one have drifted apart (the clock was set, or the machine was
    /// suspended, which stops only the monotonic one), and every [`CLOCK_CHECK`] besides, for a
    /// change of zone or of daylight saving.
    fn sync_clock(&mut self) {
        let (now, wall) = (Instant::now(), SystemTime::now());
        if let Some((at, then)) = self.clock {
            let ran = now.saturating_duration_since(at);
            let passed = wall.duration_since(then).unwrap_or(Duration::MAX);
            let drift = passed.abs_diff(ran);
            if drift < CLOCK_DRIFT && ran < CLOCK_CHECK {
                return;
            }
        }
        self.clock = Some((now, wall));
        let unix = match wall.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            Err(_) => return,
        };
        let offset = i64::from(Zone::system().offset_at(unix));
        let effects = self.executor.set_wall_clock(now, unix, offset);
        self.apply(effects);
    }

    fn wait(&self, timeout: Duration, wake: Option<BorrowedFd<'_>>) {
        let mut fds: Vec<PollFd<'_>> = self
            .tracker
            .wake_fds()
            .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
            .collect();
        if let Some(wake) = wake {
            fds.push(PollFd::from_borrowed_fd(wake, PollFlags::IN));
        }
        if let Some(socket) = &self.notify {
            fds.push(PollFd::new(socket, PollFlags::IN));
        }
        // A stored descriptor whose peer hangs up wakes the wait; no events asked for.
        for store in self.fd_stores.values() {
            fds.extend(
                store
                    .pollable()
                    .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::empty())),
            );
        }
        let timeout = Timespec::try_from(timeout).ok();
        // Interrupted or failed: the caller polls again anyway.
        let _ = poll(&mut fds, timeout.as_ref());
    }

    fn handle_processes(&mut self) {
        let events = self.tracker.poll();
        self.log.extend(self.tracker.take_log());
        for event in events {
            let now = Instant::now();
            let effects = match event {
                crate::track::Event::Exited {
                    unit,
                    pid,
                    code,
                    signal,
                } => self.executor.exited(&unit, pid, code, signal, now),
                crate::track::Event::Gone(unit) => self.executor.processes_gone(&unit, now),
            };
            self.apply(effects);
        }
    }

    /// Looks again for the `PIDFile=`s that starts are waiting for (systemd watches them with
    /// inotify; here they are read on the tick), and forgets the units that are done starting.
    fn retry_pid_files(&mut self) {
        let now = Instant::now();
        for (unit, wait) in self.pid_waits.clone() {
            let state = self
                .executor
                .service(&unit)
                .map(|s| (s.state(), s.config().pid_file.clone()));
            let Some((state @ (SubState::Start | SubState::StartPost), Some(path))) = state else {
                self.pid_waits.remove(&unit);
                continue;
            };
            match wait {
                PidWait::Settling => {
                    self.pid_waits.insert(unit, PidWait::Settled);
                }
                PidWait::Settled => {
                    self.pid_waits.insert(unit.clone(), PidWait::Looking);
                    if state != SubState::Start {
                        continue;
                    }
                    let pid = self.read_pid_file(&unit, &path, true);
                    let left = !self.tracker.pids(&unit).is_empty();
                    let effects = self.executor.main_pid_found(&unit, pid, left, now);
                    self.apply(effects);
                }
                PidWait::Looking => {
                    if !self.executor.awaiting_pid_file(&unit) {
                        continue;
                    }
                    let Some(pid) = self.read_pid_file(&unit, &path, false) else {
                        continue;
                    };
                    let effects = self.executor.main_pid_found(&unit, Some(pid), true, now);
                    self.apply(effects);
                }
            }
        }
    }

    /// Drops stored descriptors whose peer hung up.
    fn handle_fd_hangups(&mut self) {
        let mut lines = Vec::new();
        for (unit, store) in &mut self.fd_stores {
            for name in store.drop_hung_up() {
                lines.push(format!("{unit}: stored descriptor {name} hung up, dropped"));
            }
        }
        self.fd_stores.retain(|_, store| !store.is_empty());
        self.log.extend(lines);
    }

    fn handle_notifications(&mut self) {
        loop {
            let Some(socket) = &self.notify else { return };
            let received = match socket.recv() {
                Ok(r) => r,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    self.log.push(format!("notify socket: {e}"));
                    return;
                }
            };
            let Some(pid) = received.pid else { continue };
            let Some(unit) = self.tracker.claim(pid) else {
                self.log.push(format!(
                    "notification from pid {pid}, which belongs to no unit, ignored"
                ));
                continue;
            };
            let tracker = &self.tracker;
            let in_service = |p: u32| tracker.unit_of(p) == Some(&unit);
            self.incoming = received.fds;
            let effects = self.executor.notify(
                &unit,
                pid,
                &received.notification,
                &in_service,
                Instant::now(),
            );
            self.apply(effects);
            // What nobody stored is closed, which is all `BARRIER=1` waits for.
            self.incoming.clear();
        }
    }

    fn handle_timers(&mut self) {
        let now = Instant::now();
        let due: Vec<UnitName> = self
            .timers
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(u, _)| u.clone())
            .collect();
        for unit in due {
            self.timers.remove(&unit);
            let effects = self.executor.timer(&unit, now);
            self.apply(effects);
        }
        let due: Vec<u32> = self
            .job_timers
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(job, _)| *job)
            .collect();
        for job in due {
            self.job_timers.remove(&job);
            let effects = self.executor.job_timer(job, now);
            self.apply(effects);
        }
    }

    /// Carries out effects, and those the executor returns for them in turn.
    fn apply(&mut self, effects: Vec<Effect>) {
        let mut queue: VecDeque<Effect> = effects.into();
        while let Some(effect) = queue.pop_front() {
            let now = Instant::now();
            let more = match effect {
                Effect::NewInvocation { unit } => {
                    // A look at the last start's pid file doesn't belong to this one.
                    self.pid_waits.remove(&unit);
                    match exec::new_invocation_id() {
                        Ok(id) => {
                            self.tracker.remember_invocation(&unit, &id);
                            self.invocations.insert(unit, id);
                        }
                        Err(e) => self.log.push(format!("{unit}: no invocation id: {e}")),
                    }
                    continue;
                }
                Effect::Spawn {
                    unit,
                    command,
                    role,
                    main_pid,
                    stop,
                } => {
                    if role == Role::Main {
                        // Not a descriptor that hung up since the last step.
                        self.handle_fd_hangups();
                    }
                    let Some(service) = self.executor.service(&unit) else {
                        continue;
                    };
                    let invocation_id = self.invocations.get(&unit).cloned().unwrap_or_default();
                    // Only `ExecStart=` gets the stored descriptors, as in systemd.
                    let listen_fds = if role == Role::Main {
                        self.fd_store_names(&unit)
                    } else {
                        Vec::new()
                    };
                    // `ExecStart=` is the one command with a watchdog to tell of: the only
                    // command that runs in the `start` state.
                    let watchdog_usec = if service.state() == SubState::Start {
                        service.watchdog()
                    } else {
                        None
                    };
                    let ctx = ExecContext {
                        listen_fds,
                        watchdog_usec,
                        scope: self.scope,
                        manager_environment: self.manager_environment.clone(),
                        process_environment: self.process_environment.clone(),
                        manager_pid: std::process::id(),
                        invocation_id: invocation_id.clone(),
                        notify_socket: self.notify.as_ref().map(|s| s.path().to_path_buf()),
                        main_pid,
                        stop,
                        home: self.home.clone(),
                        shell: self.shell.clone(),
                    };
                    let spawned = exec::plan(service.config(), &command, &ctx)
                        .map_err(|e| e.to_string())
                        .and_then(|plan| {
                            for notice in &plan.notices {
                                self.log.push(format!("{unit}: {notice}"));
                            }
                            let fds: Vec<_> = self
                                .fd_stores
                                .get(&unit)
                                .filter(|_| !ctx.listen_fds.is_empty())
                                .map(|store| store.fds().collect())
                                .unwrap_or_default();
                            exec::spawn_with_fds(&plan, &fds)
                                .map_err(|e| format!("{}: {e}", plan.program.display()))
                        });
                    match spawned {
                        Ok(pid) => {
                            let id = (!invocation_id.is_empty()).then_some(invocation_id.as_str());
                            self.tracker.track(&unit, pid, id);
                            self.executor.spawned(&unit, role, pid, now)
                        }
                        Err(e) => {
                            self.log
                                .push(format!("{unit}: can't run {}: {e}", command.path));
                            self.executor.spawn_failed(&unit, role, now)
                        }
                    }
                }
                Effect::FdStore { unit, op } => {
                    self.fd_store(unit, op);
                    continue;
                }
                Effect::Kill {
                    unit,
                    target,
                    signal,
                } => {
                    match target {
                        KillTarget::Pid(pid) => {
                            let _ = self.tracker.signal_pid(pid, signal);
                        }
                        KillTarget::Unit => {
                            self.tracker.signal(&unit, signal);
                        }
                    }
                    continue;
                }
                Effect::Timer { unit, at } => {
                    match at {
                        Some(at) => self.timers.insert(unit, at),
                        None => self.timers.remove(&unit),
                    };
                    continue;
                }
                Effect::FindMainPid {
                    unit,
                    pid_file,
                    guess,
                } => {
                    let has_file = pid_file.is_some();
                    let pid = self.find_main_pid(&unit, pid_file, guess);
                    let left = !self.tracker.pids(&unit).is_empty();
                    if has_file && pid.is_none() && !left {
                        self.pid_waits.insert(unit, PidWait::Settling);
                        continue;
                    }
                    self.pid_waits.insert(unit.clone(), PidWait::Looking);
                    self.executor.main_pid_found(&unit, pid, left, now)
                }
                Effect::JobTimer { job, at } => {
                    match at {
                        Some(at) => self.job_timers.insert(job, at),
                        None => self.job_timers.remove(&job),
                    };
                    continue;
                }
                Effect::JobFinished { job, result } => {
                    self.finished.push((job, result));
                    continue;
                }
                Effect::Log(line) => {
                    self.log.push(line);
                    continue;
                }
            };
            queue.extend(more);
        }
    }

    fn fd_store(&mut self, unit: UnitName, op: FdStoreOp) {
        match op {
            FdStoreOp::Store { name, poll } => {
                let fds = std::mem::take(&mut self.incoming);
                let max = self
                    .executor
                    .service(&unit)
                    .map_or(0, |s| s.config().fd_store_max);
                let refused = self
                    .fd_stores
                    .entry(unit.clone())
                    .or_default()
                    .add(fds, &name, poll, max);
                if refused > 0 {
                    self.log.push(format!(
                        "{unit}: not storing {refused} descriptor(s) named {name}: \
                         FileDescriptorStoreMax={max} reached, or already stored"
                    ));
                }
                if self.fd_stores.get(&unit).is_some_and(FdStore::is_empty) {
                    self.fd_stores.remove(&unit);
                }
            }
            FdStoreOp::Remove { name } => {
                if let Some(store) = self.fd_stores.get_mut(&unit) {
                    store.remove(&name);
                    if store.is_empty() {
                        self.fd_stores.remove(&unit);
                    }
                }
            }
            FdStoreOp::Release => {
                self.fd_stores.remove(&unit);
            }
        }
    }

    /// `Type=forking`: the pid in `PIDFile=`, if it is one of the unit's processes (tracked for it,
    /// or carrying its `$INVOCATION_ID`), or with `GuessMainPID=`, the unit's one process.
    fn find_main_pid(
        &mut self,
        unit: &UnitName,
        pid_file: Option<PathBuf>,
        guess: bool,
    ) -> Option<u32> {
        if let Some(path) = pid_file {
            return self.read_pid_file(unit, &path, true);
        }
        if !guess {
            return None;
        }
        match self.tracker.pids(unit).as_slice() {
            [pid] => Some(*pid),
            _ => None,
        }
    }

    /// The pid `path` names, if it is one of `unit`'s processes. Only a process of the unit's own,
    /// never just any live pid, which would then be signalled and reaped as the unit's (systemd
    /// takes any pid from a file owned by root; there is no cgroup here to tell them apart).
    /// `log` says why not, once per wait.
    fn read_pid_file(&mut self, unit: &UnitName, path: &Path, log: bool) -> Option<u32> {
        let refusal = match read_pid(path) {
            Err(PidFileError::Missing) => format!(
                "Can't open PID file '{}' (yet?) after start",
                path.display()
            ),
            Err(PidFileError::Invalid(why)) => format!(
                "Failed to create reference to PID from file '{}': {why}",
                path.display()
            ),
            Ok(pid) if self.tracker.adopt(unit, pid) => return Some(pid),
            Ok(pid) => format!(
                "PID {pid} in '{}' is not running or not one of the unit's processes, refusing",
                path.display()
            ),
        };
        if log {
            self.log.push(format!("{unit}: {refusal}"));
        }
        None
    }
}

/// Why a `PIDFile=` names no pid.
#[derive(Debug, PartialEq, Eq)]
enum PidFileError {
    /// There is no such file (yet).
    Missing,
    Invalid(&'static str),
}

/// How much of a pid file is read: a pid is ten digits.
const PID_FILE_MAX: u64 = 64;

/// The pid in the first line of the file at `path`, as systemd reads it: decimal digits (a leading
/// `+` is let through) and the line's end, nothing else around them. The file is not followed if it
/// is a symlink (systemd follows those it judges safe; here the unit may own the directory, and
/// the open must not reach another file, a device's say), is opened without blocking (a FIFO is no
/// pid file), has to be a regular file, and is read only so far.
fn read_pid(path: &Path) -> Result<u32, PidFileError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            OFlags::NOFOLLOW
                .union(OFlags::NONBLOCK)
                .union(OFlags::CLOEXEC)
                .bits() as i32,
        )
        .open(path)
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => PidFileError::Missing,
            _ => PidFileError::Invalid("can't be opened"),
        })?;
    if !file
        .metadata()
        .map_err(|_| PidFileError::Invalid("can't be examined"))?
        .is_file()
    {
        return Err(PidFileError::Invalid("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(PID_FILE_MAX)
        .read_to_end(&mut bytes)
        .map_err(|_| PidFileError::Invalid("can't be read"))?;
    parse_pid(&bytes)
}

fn parse_pid(bytes: &[u8]) -> Result<u32, PidFileError> {
    let line = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let digits = line.strip_prefix(b"+").unwrap_or(line);
    let text = std::str::from_utf8(digits)
        .ok()
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .ok_or(PidFileError::Invalid("not a pid"))?;
    match text.parse::<u32>() {
        Ok(pid) if pid > 0 && i32::try_from(pid).is_ok() => Ok(pid),
        _ => Err(PidFileError::Invalid("not a pid")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid() -> Result<u32, PidFileError> {
        Err(PidFileError::Invalid("not a pid"))
    }

    #[test]
    fn a_pid_is_the_digits_of_the_first_line() {
        assert_eq!(parse_pid(b"123"), Ok(123));
        assert_eq!(parse_pid(b"123\n"), Ok(123));
        assert_eq!(parse_pid(b"123\r\n"), Ok(123));
        assert_eq!(parse_pid(b"123\nthe rest\n"), Ok(123));
        assert_eq!(parse_pid(b"+123\n"), Ok(123));
        assert_eq!(parse_pid(b"1\n"), Ok(1));
        assert_eq!(parse_pid(b"2147483647\n"), Ok(2_147_483_647));
        for bad in [
            &b""[..],
            b"\n",
            b"\r\n",
            b"+\n",
            b"0\n",
            b"-1\n",
            b"++1\n",
            b" 123\n",
            b"123 \n",
            b"\t123\n",
            b"12a\n",
            b"1 2\n",
            b"x\n123\n",
            b"\n123\n",
            b"2147483648\n",
            b"4294967296\n",
            b"99999999999999999999\n",
            b"\xff1\n",
        ] {
            assert_eq!(parse_pid(bad), invalid(), "{bad:?}");
        }
    }

    #[test]
    fn a_pid_file_is_read_without_blocking_and_only_so_far() {
        let dir = std::env::temp_dir().join(format!("rookery-pidfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.pid");

        assert_eq!(read_pid(&file), Err(PidFileError::Missing));
        std::fs::write(&file, "4242\n").unwrap();
        assert_eq!(read_pid(&file), Ok(4242));
        // A symlink to a pid file is not followed, not even to a good one.
        let link = dir.join("link.pid");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(
            read_pid(&link),
            Err(PidFileError::Invalid("can't be opened"))
        );
        // Only the start of a long file is read: no pid has so many digits.
        std::fs::write(&file, "1".repeat(100_000)).unwrap();
        assert_eq!(read_pid(&file), invalid());
        std::fs::write(&file, format!("7\n{}", "x".repeat(100_000))).unwrap();
        assert_eq!(read_pid(&file), Ok(7));
        // The line may end at the limit, not beyond it.
        std::fs::write(&file, format!("{}\n", "1".repeat(PID_FILE_MAX as usize))).unwrap();
        assert_eq!(read_pid(&file), invalid());
        // Not a regular file: a directory, and a FIFO nobody writes to, which would block a
        // plain open.
        assert_eq!(
            read_pid(&dir),
            Err(PidFileError::Invalid("not a regular file"))
        );
        let fifo = dir.join("fifo.pid");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert_eq!(
            read_pid(&fifo),
            Err(PidFileError::Invalid("not a regular file"))
        );
        // A file that can't be opened is no pid file either.
        let hidden = dir.join("hidden.pid");
        std::fs::write(&hidden, "1").unwrap();
        std::fs::set_permissions(&hidden, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let readable = std::fs::File::open(&hidden).is_ok(); // running as root
        if !readable {
            assert_eq!(
                read_pid(&hidden),
                Err(PidFileError::Invalid("can't be opened"))
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
