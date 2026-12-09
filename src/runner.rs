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
//! runner doesn't make it on its own. It never waits for children it didn't start.
//!
//! Not here yet: `Type=dbus` readiness (nothing in this crate watches the bus; the manager that does
//! calls [`Runner::bus_name_acquired`]), file descriptors sent with `FDSTORE=1` (closed), and
//! `systemd1` on D-Bus.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::condition::Host;
use crate::exec::{self, ExecContext};
use crate::executor::{Effect, Executor, JobInfo, JobResult, KillTarget};
use crate::graph::DependencyGraph;
use crate::job::{JobMode, JobType, Transaction, TransactionError};
use crate::name::UnitName;
use crate::notify::NotifySocket;
use crate::paths::Scope;
use crate::specifier::SpecContext;
use crate::track::Tracker;

/// How long [`Runner::step`] waits at most while processes are tracked, so those without a pidfd
/// are noticed.
pub const TICK: Duration = Duration::from_millis(100);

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
    timers: BTreeMap<UnitName, Instant>,
    /// Job timeouts, by job id.
    job_timers: BTreeMap<u32, Instant>,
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
            timers: BTreeMap::new(),
            job_timers: BTreeMap::new(),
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

    #[must_use]
    pub fn tracker(&self) -> &Tracker {
        &self.tracker
    }

    /// The unit's current `$INVOCATION_ID`.
    #[must_use]
    pub fn invocation_id(&self, unit: &UnitName) -> Option<&str> {
        self.invocations.get(unit).map(String::as_str)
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
        let now = Instant::now();
        let mut wait = max_wait;
        if let Some(next) = self.timers.values().chain(self.job_timers.values()).min() {
            wait = wait.min(next.saturating_duration_since(now));
        }
        if !self.tracker.is_idle() {
            wait = wait.min(TICK);
        }
        self.wait(wait);
        self.handle_processes();
        self.handle_notifications();
        self.handle_timers();
    }

    fn wait(&self, timeout: Duration) {
        let mut fds: Vec<PollFd<'_>> = self
            .tracker
            .wake_fds()
            .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
            .collect();
        if let Some(socket) = &self.notify {
            fds.push(PollFd::new(socket, PollFlags::IN));
        }
        let timeout = Timespec::try_from(timeout).ok();
        // Interrupted or failed: the caller polls again anyway.
        let _ = poll(&mut fds, timeout.as_ref());
    }

    fn handle_processes(&mut self) {
        for event in self.tracker.poll() {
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
            let effects = self.executor.notify(
                &unit,
                pid,
                &received.notification,
                &in_service,
                Instant::now(),
            );
            self.apply(effects);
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
                    let Some(service) = self.executor.service(&unit) else {
                        continue;
                    };
                    let invocation_id = self.invocations.get(&unit).cloned().unwrap_or_default();
                    let ctx = ExecContext {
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
                            exec::spawn(&plan)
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
                    let pid = self.find_main_pid(&unit, pid_file, guess);
                    self.executor.main_pid_found(&unit, pid, now)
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

    /// `Type=forking`: the pid in `PIDFile=`, if it is one of the unit's processes (tracked for it,
    /// or carrying its `$INVOCATION_ID`), or with `GuessMainPID=`, the unit's one process.
    fn find_main_pid(
        &mut self,
        unit: &UnitName,
        pid_file: Option<PathBuf>,
        guess: bool,
    ) -> Option<u32> {
        if let Some(path) = pid_file {
            let pid = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok())
                .filter(|p| *p > 0);
            match pid {
                // Only a process of the unit's own, never just any live pid, which would then be
                // signalled and reaped as the unit's.
                Some(pid) => {
                    if self.tracker.adopt(unit, pid) {
                        return Some(pid);
                    }
                    self.log.push(format!(
                        "{unit}: PID {pid} in {} is not running or not one of the unit's processes",
                        path.display()
                    ));
                }
                None => self
                    .log
                    .push(format!("{unit}: no PID in {}", path.display())),
            }
            return None;
        }
        if !guess {
            return None;
        }
        match self.tracker.pids(unit).as_slice() {
            [pid] => Some(*pid),
            _ => None,
        }
    }
}
