//! One service's life, as a state machine: which command runs when, when the service counts as
//! started, how it is stopped, and whether it comes back (`systemd.service(5)`, `systemd.kill(5)`).
//!
//! It does no I/O. The manager feeds it what happened (a process started or exited, a notification
//! arrived, a timer fired) and carries out the [`Action`]s it returns: spawn this command, signal
//! these processes, arm this timer, report this job's result. Which processes belong to the service
//! is the manager's to track (`docs/design/systemd-standin.md`, "Process tracking without cgroups");
//! it reports that none are left with [`Service::processes_gone`].
//!
//! The states and results are named as `systemctl` shows them (`SubState`, `ActiveState`,
//! `Result`). [`Service::reload`] runs `ExecReload=` (and for `Type=notify-reload` sends
//! `ReloadSignal=` and waits for `READY=1`) under `TimeoutStartSec=`; a reload that fails or runs
//! late fails the job and the service runs on. [`Service::restart`] is a restart job's stop half:
//! it stops with `RestartKillSignal=` and leaves the service inactive or failed, and the manager
//! makes its start half a [`Service::start`] once the restart is free to start (systemd orders a
//! restart like a stop until its stop is done). A start job that waits for the service to stop on
//! its own passes through inactive or failed without stopping in it, which
//! [`Service::take_passed_down`] reports. Every start, automatic
//! restarts included, counts against `StartLimitBurst=`; past it the service fails with
//! `start-limit-hit`. A start or restart job zeroes `NRestarts`; an automatic restart counts one. [`Service::reset_failed`] forgets the count, and so does
//! [`Service::collect`], which the executor calls where systemd would unload the unit (an
//! inactive service nothing keeps loaded starts afresh each time). `RuntimeMaxSec=` stops a
//! service that has run too long, with `timeout`.
//!
//! The watchdog (`WatchdogSec=`, `sd_notify(3)`) runs from `start-post` (so `Type=notify`'s from
//! `READY=1`) until the service stops, reloads included: `WATCHDOG=1` starts the interval over, and
//! `WATCHDOG_USEC=` replaces it from then on (`0` turns it off, and it needs no `WatchdogSec=`)
//! until the service starts again. A missed deadline, or `WATCHDOG=trigger`, ends the service with
//! result `watchdog`: it goes straight to `stop-watchdog` (no `ExecStop=`), where `WatchdogSignal=`
//! (default `SIGABRT`) is sent and `TimeoutAbortSec=` runs, then on as any stop. `Restart=` treats
//! it as systemd's table does. Both deadlines share the one [`Action::Timer`]: the earlier of the two.
//!
//! Not here yet: `ExitType=cgroup`, `RuntimeRandomizedExtraSec=`, and acting on `STOPPING=1`,
//! which is accepted and otherwise ignored.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::limits::StartCounter;
use crate::notify::{self, Notification};
use crate::service::{
    ExecCommand, ExitCause, FdStorePreserve, KillMode, NotifyAccess, ServiceConfig, ServiceType,
};

const SIGCONT: i32 = 18;
const SIGHUP: i32 = 1;

/// `ActiveState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveState {
    Inactive,
    Activating,
    Active,
    Reloading,
    Deactivating,
    Failed,
}

impl ActiveState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ActiveState::Inactive => "inactive",
            ActiveState::Activating => "activating",
            ActiveState::Active => "active",
            ActiveState::Reloading => "reloading",
            ActiveState::Deactivating => "deactivating",
            ActiveState::Failed => "failed",
        }
    }
}

/// A service's `SubState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubState {
    Dead,
    Condition,
    StartPre,
    Start,
    StartPost,
    Running,
    /// Its processes are gone, and `RemainAfterExit=yes` keeps it active.
    Exited,
    /// `ExecReload=` commands running.
    Reload,
    /// `Type=notify-reload`: `ReloadSignal=` sent, waiting for `RELOADING=1`.
    ReloadSignal,
    /// Waiting for `READY=1` after `RELOADING=1`.
    ReloadNotify,
    Stop,
    /// Killed for the watchdog: `WatchdogSignal=` sent, `TimeoutAbortSec=` running.
    StopWatchdog,
    StopSigterm,
    StopSigkill,
    StopPost,
    FinalSigterm,
    FinalSigkill,
    Failed,
    AutoRestart,
}

impl SubState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SubState::Dead => "dead",
            SubState::Condition => "condition",
            SubState::StartPre => "start-pre",
            SubState::Start => "start",
            SubState::StartPost => "start-post",
            SubState::Running => "running",
            SubState::Exited => "exited",
            SubState::Reload => "reload",
            SubState::ReloadSignal => "reload-signal",
            SubState::ReloadNotify => "reload-notify",
            SubState::Stop => "stop",
            SubState::StopWatchdog => "stop-watchdog",
            SubState::StopSigterm => "stop-sigterm",
            SubState::StopSigkill => "stop-sigkill",
            SubState::StopPost => "stop-post",
            SubState::FinalSigterm => "final-sigterm",
            SubState::FinalSigkill => "final-sigkill",
            SubState::Failed => "failed",
            SubState::AutoRestart => "auto-restart",
        }
    }

    #[must_use]
    pub fn active_state(self) -> ActiveState {
        match self {
            SubState::Dead => ActiveState::Inactive,
            SubState::Condition
            | SubState::StartPre
            | SubState::Start
            | SubState::StartPost
            | SubState::AutoRestart => ActiveState::Activating,
            SubState::Running | SubState::Exited => ActiveState::Active,
            SubState::Reload | SubState::ReloadSignal | SubState::ReloadNotify => {
                ActiveState::Reloading
            }
            SubState::Stop
            | SubState::StopWatchdog
            | SubState::StopSigterm
            | SubState::StopSigkill
            | SubState::StopPost
            | SubState::FinalSigterm
            | SubState::FinalSigkill => ActiveState::Deactivating,
            SubState::Failed => ActiveState::Failed,
        }
    }
}

/// A service's `Result`: why it last stopped, or `success`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceResult {
    Success,
    /// A process exited with a failing status.
    ExitCode,
    /// A process was killed by a signal that isn't a clean exit.
    Signal,
    Timeout,
    /// The main process exited before it said it was ready.
    Protocol,
    /// A command couldn't be started.
    Resources,
    /// It was started more often than `StartLimitBurst=` allows.
    StartLimitHit,
    /// It missed its watchdog deadline, or asked for `WATCHDOG=trigger`.
    Watchdog,
}

impl ServiceResult {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceResult::Success => "success",
            ServiceResult::ExitCode => "exit-code",
            ServiceResult::Signal => "signal",
            ServiceResult::Timeout => "timeout",
            ServiceResult::Protocol => "protocol",
            ServiceResult::Resources => "resources",
            ServiceResult::StartLimitHit => "start-limit-hit",
            ServiceResult::Watchdog => "watchdog",
        }
    }
}

/// Which process a spawned command becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The service's main process (`$MAINPID`).
    Main,
    /// A process running one of the other `Exec*=` commands.
    Control,
}

/// Which processes to signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Main,
    Control,
    /// Every process the manager tracks for the service, main and control included.
    All,
    /// One process the service no longer waits for (an `ExecReload=` given up on).
    Process(u32),
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobResult {
    Done,
    Failed,
    /// Another job for the unit took its place.
    Canceled,
}

/// What the manager is to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Run `command` and report back with [`Service::spawned`] or [`Service::spawn_failed`].
    /// With `after_exec`, report success only once `execve` has succeeded.
    Spawn {
        command: ExecCommand,
        role: Role,
        after_exec: bool,
    },
    Kill {
        target: Target,
        signal: i32,
    },
    /// Call [`Service::timer`] at this time, replacing any earlier one; `None` cancels it.
    Timer(Option<Instant>),
    /// `Type=forking`: find the daemon (`PIDFile=`, or a guess) and report it with
    /// [`Service::main_pid_found`].
    FindMainPid,
    /// The current start or stop job ended.
    JobFinished(JobResult),
    FdStore(FdStoreOp),
}

/// What to do with the service's descriptor store ([`crate::fdstore::FdStore`]), which the runner
/// keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FdStoreOp {
    /// `FDSTORE=1`: store the descriptors that came with the message, under `name`
    /// (`FDNAME=`, or `stored`); `poll` is false for `FDPOLL=0`.
    Store { name: String, poll: bool },
    /// `FDSTOREREMOVE=1` with `FDNAME=`: drop the descriptors stored under `name`.
    Remove { name: String },
    /// The service went down and `FileDescriptorStorePreserve=` doesn't keep them.
    Release,
}

/// What a `Type=notify-reload` service said while its `ExecReload=` commands ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadNotified {
    /// Nothing yet: it gets `ReloadSignal=` once they are done.
    None,
    /// `RELOADING=1`: no signal, wait for `READY=1`.
    Reloading,
    /// `RELOADING=1` then `READY=1`: it has reloaded already (systemd's `NOTIFY_RELOAD_READY`).
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    /// A start job, or a restart's start half.
    Start,
    /// A stop job, or a restart's stop half.
    Stop,
    Reload,
}

/// One service, from its settings.
#[derive(Debug)]
pub struct Service {
    config: ServiceConfig,
    state: SubState,
    result: ServiceResult,
    job: Option<Job>,
    main_pid: Option<u32>,
    control_pid: Option<u32>,
    /// Commands still to run in the current state.
    commands: VecDeque<ExecCommand>,
    /// The command running now.
    current: Option<ExecCommand>,
    /// Whether the manager last said none of the service's processes are left.
    empty: bool,
    deadline: Option<Instant>,
    /// The deadline the timeout setting gave, before `EXTEND_TIMEOUT_USEC=`.
    configured_deadline: Option<Instant>,
    /// When the watchdog last started over (entering `start-post`, or `WATCHDOG=1`).
    watchdog_since: Option<Instant>,
    /// When the watchdog runs out, if it runs ([`Service::watchdog_state`] says where it does).
    watchdog_at: Option<Instant>,
    /// `WATCHDOG_USEC=`: replaces `WatchdogSec=` until the next start; zero turns the watchdog off.
    watchdog_override: Option<Duration>,
    /// The time of the last [`Action::Timer`] given, which the manager keeps until it fires.
    timer_sent: Option<Instant>,
    /// The main process's last exit: code, or signal.
    main_exit: Option<(Option<i32>, Option<i32>)>,
    /// `Type=forking` with `PIDFile=`: the start waits for the file to name the main process.
    awaiting_pid_file: bool,
    /// A stop was asked for, so the service doesn't restart on its own.
    stop_requested: bool,
    /// The start got as far as running (`ExecStop=` runs only then).
    started: bool,
    /// A start job arrived while the service was stopping on its own: it starts once stopped.
    start_queued: bool,
    /// The stop under way is a restart's, which signals with `RestartKillSignal=` and keeps what
    /// `FileDescriptorStorePreserve=restart` keeps.
    restarting: bool,
    /// What arrived while `ExecReload=` ran: `RELOADING=1` means `Type=notify-reload` sends no
    /// signal, and a `READY=1` after it means the reload is done once the commands are.
    reload_notified: ReloadNotified,
    /// Whether the service was `exited` (`RemainAfterExit=yes`, nothing running) before a reload.
    reload_from_exited: bool,
    /// How often a start began, automatic restarts included.
    activations: u32,
    /// The starts counted against `StartLimitBurst=`.
    start_counter: StartCounter,
    /// How often a start was refused by `StartLimitBurst=`.
    start_limit_hits: u32,
    /// When the service last went from starting to running, for `RuntimeMaxSec=`.
    running_since: Option<Instant>,
    status: Option<String>,
    restarts: u32,
    /// The service went down on its way from stopping straight to starting (a restart, or a start
    /// that waited for it to stop): `inactive` or `failed`, until [`Service::take_passed_down`].
    passed_down: Option<ActiveState>,
    actions: Vec<Action>,
}

impl Service {
    #[must_use]
    pub fn new(config: ServiceConfig) -> Service {
        Service {
            config,
            state: SubState::Dead,
            result: ServiceResult::Success,
            job: None,
            main_pid: None,
            control_pid: None,
            commands: VecDeque::new(),
            current: None,
            empty: true,
            deadline: None,
            configured_deadline: None,
            watchdog_since: None,
            watchdog_at: None,
            watchdog_override: None,
            timer_sent: None,
            main_exit: None,
            awaiting_pid_file: false,
            stop_requested: false,
            started: false,
            start_queued: false,
            restarting: false,
            reload_notified: ReloadNotified::None,
            reload_from_exited: false,
            activations: 0,
            start_counter: StartCounter::default(),
            start_limit_hits: 0,
            running_since: None,
            status: None,
            restarts: 0,
            passed_down: None,
            actions: Vec::new(),
        }
    }

    #[must_use]
    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }

    #[must_use]
    pub fn state(&self) -> SubState {
        self.state
    }

    #[must_use]
    pub fn active_state(&self) -> ActiveState {
        self.state.active_state()
    }

    #[must_use]
    pub fn result(&self) -> ServiceResult {
        self.result
    }

    #[must_use]
    pub fn main_pid(&self) -> Option<u32> {
        self.main_pid
    }

    #[must_use]
    pub fn control_pid(&self) -> Option<u32> {
        self.control_pid
    }

    /// The main process's last exit, as `(code, signal)`, for `$EXIT_CODE` and `$EXIT_STATUS`.
    #[must_use]
    pub fn main_exit(&self) -> Option<(Option<i32>, Option<i32>)> {
        self.main_exit
    }

    /// The last `STATUS=` the service sent.
    #[must_use]
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// How often the service restarted on its own (`NRestarts`).
    #[must_use]
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// Whether the service passed through `inactive` or `failed` since the last call, and which:
    /// a start job that waited for the service to stop on its own takes it from stopping straight
    /// to starting, but it goes down in between as in systemd, which other units react to
    /// (`OnSuccess=`, `OnFailure=`).
    pub fn take_passed_down(&mut self) -> Option<ActiveState> {
        self.passed_down.take()
    }

    /// How often a start began, by a start job or an automatic restart: a new activation, which
    /// gets a new `$INVOCATION_ID`, each time it changes.
    #[must_use]
    pub fn activations(&self) -> u32 {
        self.activations
    }

    /// Starts the service, as a start job. A service already up finishes the job at once. One in
    /// the middle of starting carries on, and the job ends with that start (an automatic restart
    /// runs with no job). One stopping on its own, with no job, finishes stopping and then starts,
    /// as systemd's start job waits for the stop. The manager runs one job per unit at a time, so
    /// a start while a stop job runs is not expected and does nothing.
    pub fn start(&mut self, now: Instant) -> Vec<Action> {
        match self.state {
            SubState::Dead | SubState::Failed => {
                self.job = Some(Job::Start);
                self.begin(now, true);
            }
            SubState::AutoRestart => {
                self.job = Some(Job::Start);
                self.begin(now, false);
            }
            SubState::Running
            | SubState::Exited
            | SubState::Reload
            | SubState::ReloadSignal
            | SubState::ReloadNotify => {
                self.actions.push(Action::JobFinished(JobResult::Done));
            }
            SubState::Condition | SubState::StartPre | SubState::Start | SubState::StartPost => {
                if self.job.is_none() {
                    self.job = Some(Job::Start);
                }
            }
            SubState::Stop
            | SubState::StopWatchdog
            | SubState::StopSigterm
            | SubState::StopSigkill
            | SubState::StopPost
            | SubState::FinalSigterm
            | SubState::FinalSigkill => {
                if self.job.is_none() {
                    self.job = Some(Job::Start);
                    self.start_queued = true;
                }
            }
        }
        self.take()
    }

    /// Stops the service, as a stop job, cancelling a start job in progress (or one waiting for
    /// the service to stop on its own).
    pub fn stop(&mut self, now: Instant) -> Vec<Action> {
        self.stop_as(now, false)
    }

    /// A stop job, or a restart's stop half (`restarting`).
    fn stop_as(&mut self, now: Instant, restarting: bool) -> Vec<Action> {
        if matches!(self.job, Some(Job::Start | Job::Reload)) {
            self.actions.push(Action::JobFinished(JobResult::Canceled));
        }
        self.job = Some(Job::Stop);
        self.start_queued = false;
        // A restart's stop half that left the service down kept the store for its start half,
        // which this stop replaces.
        self.let_go_of_restart();
        self.restarting = restarting;
        self.stop_requested = true;
        match self.state {
            SubState::Dead | SubState::Failed => self.finish_job(JobResult::Done),
            SubState::AutoRestart => {
                self.set_deadline(None);
                self.state = SubState::Dead;
                self.release_fd_store(false);
                self.finish_job(JobResult::Done);
            }
            SubState::Condition | SubState::StartPre | SubState::Start | SubState::StartPost => {
                self.enter_signal(now, SubState::StopSigterm);
            }
            SubState::Running | SubState::Exited => self.enter_stop(now),
            SubState::Reload | SubState::ReloadSignal | SubState::ReloadNotify => {
                self.drop_reload_command();
                self.enter_stop(now);
            }
            // Already stopping: this job ends when that does.
            _ => {}
        }
        self.take()
    }

    /// A restart job's stop half: stops the service as [`Service::stop`] does, but signalling
    /// with `RestartKillSignal=` and keeping the descriptor store as a restart does
    /// (`FileDescriptorStorePreserve=restart`). The job result comes once the service is down,
    /// `inactive` or `failed` as the stop leaves it (a failed stop doesn't fail the restart), and
    /// the service stays there: the start half is a [`Service::start`] the manager makes once the
    /// restart's ordering lets it start, so other units can stop and start in between, as systemd
    /// turns a restart job into a start job once its stop is done. A service that is down has
    /// nothing to stop, the job result coming at once; one waiting to restart on its own is
    /// stopped there, so that it doesn't restart on its own before the start half (the store kept
    /// for that restart stays kept); one already stopping on its own gives it once stopped.
    /// Doesn't count as the service stopping on its own (no `Restart=`). If the start half then
    /// doesn't start it (ruled out, replaced, timed out), the manager calls
    /// [`Service::drop_restart`].
    pub fn restart(&mut self, now: Instant) -> Vec<Action> {
        match self.state {
            SubState::AutoRestart => {
                self.set_deadline(None);
                self.state = SubState::Dead;
                self.restarting = true;
                self.actions.push(Action::JobFinished(JobResult::Done));
                self.take()
            }
            _ => self.stop_as(now, true),
        }
    }

    /// A restart's start half won't start the service, left down by the stop half: the
    /// descriptor store kept for that start is released, unless `FileDescriptorStorePreserve=yes`
    /// keeps it. Does nothing to a service that isn't waiting for a restart's start half.
    pub fn drop_restart(&mut self) -> Vec<Action> {
        self.let_go_of_restart();
        self.take()
    }

    fn let_go_of_restart(&mut self) {
        if matches!(self.state, SubState::Dead | SubState::Failed)
            && std::mem::take(&mut self.restarting)
        {
            self.release_fd_store(false);
        }
    }

    /// Reloads the service, as a reload job, if it is up (running, or exited with
    /// `RemainAfterExit=yes`): runs `ExecReload=`, then for `Type=notify-reload` sends
    /// `ReloadSignal=` to the main process and waits for `RELOADING=1` and `READY=1`. The start
    /// timeout applies (`systemd.service(5)`, `TimeoutStartSec=`). A failing or late reload fails
    /// the job and leaves the service running; a reload of a service that isn't up fails at once.
    pub fn reload(&mut self, now: Instant) -> Vec<Action> {
        match self.state {
            SubState::Running | SubState::Exited => {}
            // A reload the service began itself (`RELOADING=1`): the job ends with it.
            SubState::Reload | SubState::ReloadSignal | SubState::ReloadNotify
                if self.job.is_none() =>
            {
                self.job = Some(Job::Reload);
                return self.take();
            }
            _ => {
                self.actions.push(Action::JobFinished(JobResult::Failed));
                return self.take();
            }
        }
        self.job = Some(Job::Reload);
        self.reload_from_exited = self.state == SubState::Exited;
        self.reload_notified = ReloadNotified::None;
        self.state = SubState::Reload;
        self.arm(now, self.config.timeout_start);
        let commands = self.config.exec_reload.clone();
        self.run_commands(now, commands);
        self.take()
    }

    /// Lets go of the current job without changing what the service is doing, for a job that timed
    /// out (`JobTimeoutSec=`): no [`Action::JobFinished`] follows for it, and a start that waited
    /// for the service to stop no longer happens.
    /// How often a start was refused because it came too soon after the last `StartLimitBurst=`
    /// starts: the manager logs each.
    #[must_use]
    pub fn start_limit_hits(&self) -> u32 {
        self.start_limit_hits
    }

    /// `systemctl reset-failed`: forgets the starts counted against `StartLimitBurst=`, the
    /// automatic restarts (`NRestarts`) and the service's result, and a failed service becomes
    /// inactive.
    pub fn reset_failed(&mut self) {
        self.start_counter.reset();
        self.restarts = 0;
        self.result = ServiceResult::Success;
        if self.state == SubState::Failed {
            self.state = SubState::Dead;
        }
    }

    /// Whether systemd could unload the service (`unit_may_gc()`): it is `inactive`, or `failed`
    /// with `CollectMode=inactive-or-failed`, with no job and no process left (an automatic restart
    /// waiting to happen keeps it). Whether another unit still references it is the executor's to
    /// check.
    #[must_use]
    pub fn collectable(&self) -> bool {
        let down = match self.state {
            SubState::Dead => true,
            SubState::Failed => self.config.collect_failed,
            _ => false,
        };
        down && self.job.is_none()
            && self.main_pid.is_none()
            && self.control_pid.is_none()
            && self.empty
    }

    /// The manager unloaded the service ([`Service::collectable`], and nothing keeps it): the
    /// next start finds it as freshly loaded, with no starts counted against `StartLimitBurst=`,
    /// no automatic restarts (`NRestarts`) and result `success`, `inactive` even if it had failed.
    /// That is what [`Service::reset_failed`] forgets too. A failed service turning inactive here
    /// returns no action and the executor notes no state change: only units nothing kept
    /// references are collected, so there is no unit left to react to it.
    pub fn collect(&mut self) {
        self.reset_failed();
    }

    pub fn abandon_job(&mut self) {
        self.job = None;
        self.start_queued = false;
        // A restart's stop half carries on as a plain stop: no start half follows to keep the
        // descriptor store for.
        if !matches!(self.state, SubState::Dead | SubState::Failed) {
            self.restarting = false;
        }
    }

    /// A command started, as `pid`.
    pub fn spawned(&mut self, now: Instant, role: Role, pid: u32) -> Vec<Action> {
        self.empty = false;
        match role {
            Role::Main => {
                self.main_pid = Some(pid);
                let started_now = matches!(
                    self.config.service_type,
                    ServiceType::Simple | ServiceType::Exec | ServiceType::Idle
                );
                if self.state == SubState::Start && started_now {
                    self.enter_start_post(now);
                }
            }
            Role::Control => self.control_pid = Some(pid),
        }
        self.take()
    }

    /// A command couldn't be started.
    pub fn spawn_failed(&mut self, now: Instant, role: Role) -> Vec<Action> {
        match role {
            Role::Main => self.main_pid = None,
            Role::Control => self.control_pid = None,
        }
        self.fail(ServiceResult::Resources);
        self.command_failed(now);
        self.take()
    }

    /// A process the manager started for this service exited (`code`) or was killed (`signal`).
    pub fn exited(
        &mut self,
        now: Instant,
        pid: u32,
        code: Option<i32>,
        signal: Option<i32>,
    ) -> Vec<Action> {
        if Some(pid) == self.control_pid {
            self.control_pid = None;
            self.control_exited(now, code, signal);
        } else if Some(pid) == self.main_pid {
            self.main_pid = None;
            self.main_exit = Some((code, signal));
            self.main_exited(now, code, signal);
        }
        self.check_signal_state(now);
        self.take()
    }

    /// None of the service's processes are left.
    pub fn processes_gone(&mut self, now: Instant) -> Vec<Action> {
        self.empty = true;
        // A daemon whose main process isn't known is up as long as any of its processes are.
        if self.state == SubState::Running && self.main_pid.is_none() {
            self.enter_stop(now);
        }
        self.check_signal_state(now);
        self.take()
    }

    /// `Type=forking`: the daemon the start command left behind, if one was found. `left` is
    /// whether the service has processes left.
    ///
    /// With `PIDFile=` and no pid yet (the file isn't there, or names no process of the service),
    /// the start waits for it, as systemd does, until `TimeoutStartSec=`: [`Service::awaiting_pid_file`]
    /// says so, and the manager asks again. Only if nothing of the service is left does the start
    /// fail, with result `protocol`.
    pub fn main_pid_found(&mut self, now: Instant, pid: Option<u32>, left: bool) -> Vec<Action> {
        let forking = self.config.service_type == ServiceType::Forking;
        let waiting = self.awaiting_pid_file && self.state == SubState::StartPost;
        if forking {
            // What the manager sees now, rather than a `processes_gone` that came before it saw
            // the daemon.
            self.empty = !left;
        }
        if forking && waiting {
            if let Some(pid) = pid {
                self.awaiting_pid_file = false;
                self.main_pid = Some(pid);
                self.enter_running(now);
            }
        } else if forking && self.state == SubState::Start {
            self.awaiting_pid_file = false;
            match pid {
                Some(_) => {
                    self.main_pid = pid;
                    self.enter_start_post(now);
                }
                // Without `ExecStartPost=` nothing else will write the file: wait here, in `start`.
                None if self.config.pid_file.is_some()
                    && self.config.exec_start_post.is_empty() =>
                {
                    self.await_pid_file(now);
                }
                None => self.enter_start_post(now),
            }
        }
        self.take()
    }

    /// Whether the start is waiting for `PIDFile=` to name the main process: the manager looks
    /// again, and reports with [`Service::main_pid_found`].
    #[must_use]
    pub fn awaiting_pid_file(&self) -> bool {
        self.awaiting_pid_file && matches!(self.state, SubState::Start | SubState::StartPost)
    }

    /// The main pid is unknown, with a `PIDFile=` to name it: wait, unless there is nothing left
    /// of the service to name.
    fn await_pid_file(&mut self, now: Instant) {
        if self.empty {
            self.awaiting_pid_file = false;
            self.fail(ServiceResult::Protocol);
            self.enter_signal(now, SubState::StopSigterm);
        } else {
            self.awaiting_pid_file = true;
        }
    }

    /// `Type=dbus`: the service took its `BusName=`.
    pub fn bus_name_acquired(&mut self, now: Instant) -> Vec<Action> {
        if self.state == SubState::Start && self.config.service_type == ServiceType::Dbus {
            self.enter_start_post(now);
        }
        self.take()
    }

    /// Whether `NotifyAccess=` lets `sender` notify for this service. `in_service` is whether the
    /// manager counts the sender as one of the service's processes.
    #[must_use]
    pub fn accepts_notification_from(&self, sender: u32, in_service: bool) -> bool {
        let main = Some(sender) == self.main_pid;
        let control = Some(sender) == self.control_pid;
        match self.config.notify_access {
            NotifyAccess::None => false,
            NotifyAccess::Main => main,
            NotifyAccess::Exec => main || control,
            NotifyAccess::All => main || control || in_service,
        }
    }

    /// A notification from `sender`, ignored unless [`Service::accepts_notification_from`].
    /// `in_service` tells, for any pid, whether it is one of the service's processes: a new
    /// `MAINPID=` must be.
    pub fn notify(
        &mut self,
        now: Instant,
        sender: u32,
        notification: &Notification,
        in_service: &dyn Fn(u32) -> bool,
    ) -> Vec<Action> {
        if !self.accepts_notification_from(sender, in_service(sender)) {
            return Vec::new();
        }
        if let Some(status) = &notification.status {
            self.status = Some(status.clone());
        }
        self.notify_fd_store(notification);
        if let Some(pid) = notification.main_pid {
            let up = matches!(
                self.state,
                SubState::Start | SubState::StartPost | SubState::Running
            );
            if up && in_service(pid) {
                self.main_pid = Some(pid);
            }
        }
        // Past the configured timeout, the service must keep extending within the interval it
        // last gave: the deadline is the later of the configured one and the latest extension.
        if let Some(extend) = notification.extend_timeout {
            if let (Some(configured), Some(_)) = (self.configured_deadline, self.deadline) {
                if self.state != SubState::AutoRestart {
                    self.set_deadline(Some(configured.max(now + extend)));
                }
            }
        }
        if notification.reloading && self.config.service_type.notifies() {
            match self.state {
                // The service reloads on its own: no job, the start timeout applies.
                SubState::Running => {
                    self.reload_from_exited = false;
                    self.state = SubState::ReloadNotify;
                    self.arm(now, self.config.timeout_start);
                }
                // Before `ExecReload=` finished: no signal is needed.
                SubState::Reload => self.reload_notified = ReloadNotified::Reloading,
                SubState::ReloadSignal => self.state = SubState::ReloadNotify,
                _ => {}
            }
        }
        if notification.ready && self.config.service_type.notifies() {
            match self.state {
                SubState::Start => self.enter_start_post(now),
                SubState::ReloadNotify => self.reload_done(JobResult::Done),
                // Reloaded before `ExecReload=` finished: done as soon as it is.
                SubState::Reload if self.reload_notified == ReloadNotified::Reloading => {
                    self.reload_notified = ReloadNotified::Ready;
                }
                _ => {}
            }
        }
        self.notify_watchdog(now, notification);
        self.take()
    }

    /// `WATCHDOG=1`, `WATCHDOG=trigger` and `WATCHDOG_USEC=`, while the watchdog may run
    /// ([`Service::watchdog_state`]). A new `WATCHDOG_USEC=` is a ping too; a zero one, or one that
    /// is `infinity` in systemd's microseconds, turns the watchdog off.
    fn notify_watchdog(&mut self, now: Instant, notification: &Notification) {
        if !self.watchdog_state() {
            return;
        }
        if let Some(usec) = notification.watchdog_usec {
            let infinity = Duration::from_micros(u64::MAX);
            self.watchdog_override = Some(if usec >= infinity {
                Duration::ZERO
            } else {
                usec
            });
            self.reset_watchdog(now);
        }
        match notification.watchdog {
            Some(notify::Watchdog::Ping) => self.reset_watchdog(now),
            Some(notify::Watchdog::Trigger) => self.watchdog_expired(now),
            None => {}
        }
    }

    /// The watchdog interval in force: `WATCHDOG_USEC=`'s, else `WatchdogSec=`'s. `None` if there
    /// is none, which also is how `0` and `infinity` read.
    #[must_use]
    pub fn watchdog(&self) -> Option<Duration> {
        self.watchdog_override
            .or(self.config.watchdog)
            .filter(|d| !d.is_zero())
    }

    /// Whether the watchdog may be armed: from `ExecStartPost=` (and `READY=1`, for the types that
    /// wait for it) until the service is stopping, which a reload doesn't interrupt. A ping while
    /// the service is still starting arms it too.
    fn watchdog_state(&self) -> bool {
        matches!(
            self.state,
            SubState::Start
                | SubState::StartPost
                | SubState::Running
                | SubState::Reload
                | SubState::ReloadSignal
                | SubState::ReloadNotify
        )
    }

    /// The watchdog interval starts over from `now`.
    fn reset_watchdog(&mut self, now: Instant) {
        self.watchdog_since = Some(now);
        self.watchdog_at = match self.watchdog() {
            Some(interval) => now.checked_add(interval),
            None => None,
        };
        self.sync_timer();
    }

    /// The watchdog ran out, or the service asked (`WATCHDOG=trigger`): it is killed with
    /// `WatchdogSignal=`, without `ExecStop=`, and fails with result `watchdog`.
    fn watchdog_expired(&mut self, now: Instant) {
        self.watchdog_at = None;
        self.fail(ServiceResult::Watchdog);
        // What was still to run in this state is given up with the processes.
        self.commands.clear();
        if self.job == Some(Job::Reload) {
            // systemd cancels this job as the watchdog fires, which isn't a result the executor
            // ends a job with (it would drop it): it fails here.
            self.finish_job(JobResult::Failed);
        }
        self.reload_notified = ReloadNotified::None;
        self.enter_signal(now, SubState::StopWatchdog);
    }

    /// `FDSTORE=1` and `FDSTOREREMOVE=1` (`sd_notify(3)`), from a sender that may notify. An
    /// invalid `FDNAME=` is ignored for a store (it is called `stored`) and makes a removal
    /// do nothing, as in systemd. With `FileDescriptorStoreMax=0` nothing is stored.
    fn notify_fd_store(&mut self, notification: &Notification) {
        let name = notification
            .fdname
            .as_deref()
            .filter(|n| notify::fd_name_is_valid(n));
        if notification.fdstore && self.config.fd_store_max > 0 {
            self.actions.push(Action::FdStore(FdStoreOp::Store {
                name: name.unwrap_or(notify::DEFAULT_FD_NAME).to_string(),
                poll: !notification.fdpoll_off,
            }));
        }
        if notification.fdstore_remove {
            if let Some(name) = name {
                self.actions.push(Action::FdStore(FdStoreOp::Remove {
                    name: name.to_string(),
                }));
            }
        }
    }

    /// The service is down for good, or on its way through a restart: releases the descriptor
    /// store (if the service has one) unless `FileDescriptorStorePreserve=` keeps it. `restarting`: a restart job or
    /// `Restart=` goes on to start it again.
    fn release_fd_store(&mut self, restarting: bool) {
        let release = match self.config.fd_store_preserve {
            FdStorePreserve::No => true,
            FdStorePreserve::Yes => false,
            FdStorePreserve::Restart => !restarting,
        };
        let already = matches!(
            self.actions.last(),
            Some(Action::FdStore(FdStoreOp::Release))
        );
        if release && !already && self.config.fd_store_max > 0 {
            self.actions.push(Action::FdStore(FdStoreOp::Release));
        }
    }

    /// The timer from the last [`Action::Timer`] fired: the watchdog ran out, or the state's
    /// deadline passed. Early calls are ignored.
    pub fn timer(&mut self, now: Instant) -> Vec<Action> {
        let watchdog_due = self.watchdog_state() && self.watchdog_at.is_some_and(|w| now >= w);
        let deadline_due = self.deadline.is_some_and(|d| now >= d);
        if !watchdog_due && !deadline_due {
            return Vec::new();
        }
        // The manager forgot the timer when it fired; the other deadline, if any, is sent again.
        self.timer_sent = None;
        if watchdog_due {
            self.watchdog_expired(now);
        }
        // The watchdog's own stop has its own, later deadline.
        if self.deadline.is_some_and(|d| now >= d) {
            self.deadline_passed(now);
        }
        self.take()
    }

    fn deadline_passed(&mut self, now: Instant) {
        self.deadline = None;
        self.configured_deadline = None;
        match self.state {
            // A late reload fails, and the service runs on (`TimeoutStartSec=`).
            SubState::Reload | SubState::ReloadSignal | SubState::ReloadNotify => {
                self.drop_reload_command();
                self.reload_done(JobResult::Failed);
            }
            // A start, or a stop command, that took too long.
            SubState::Condition
            | SubState::StartPre
            | SubState::Start
            | SubState::StartPost
            | SubState::Stop => {
                self.fail(ServiceResult::Timeout);
                self.enter_signal(now, SubState::StopSigterm);
            }
            SubState::StopSigterm | SubState::StopWatchdog => {
                self.fail(ServiceResult::Timeout);
                if self.config.send_sigkill {
                    self.enter_signal(now, SubState::StopSigkill);
                } else {
                    self.enter_stop_post(now);
                }
            }
            SubState::StopSigkill => self.enter_stop_post(now),
            SubState::StopPost => {
                self.fail(ServiceResult::Timeout);
                self.enter_signal(now, SubState::FinalSigterm);
            }
            SubState::FinalSigterm if self.config.send_sigkill => {
                self.fail(ServiceResult::Timeout);
                self.enter_signal(now, SubState::FinalSigkill);
            }
            SubState::FinalSigterm | SubState::FinalSigkill => {
                self.fail(ServiceResult::Timeout);
                self.enter_dead(now);
            }
            // `RuntimeMaxSec=` passed: the service stops as after a timeout (`ExecStop=` first).
            SubState::Running => {
                self.fail(ServiceResult::Timeout);
                self.enter_stop(now);
            }
            SubState::AutoRestart => {
                self.restarts += 1;
                self.begin(now, false);
            }
            _ => {}
        }
    }

    fn take(&mut self) -> Vec<Action> {
        // The watchdog doesn't outlive the states it runs in.
        if !self.watchdog_state() {
            self.watchdog_at = None;
        }
        self.sync_timer();
        std::mem::take(&mut self.actions)
    }

    /// Records the first failure; later ones don't replace it.
    fn fail(&mut self, result: ServiceResult) {
        if self.result == ServiceResult::Success {
            self.result = result;
        }
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        if deadline.is_none() {
            self.configured_deadline = None;
        }
        self.deadline = deadline;
        self.sync_timer();
    }

    /// Tells the manager the next time to call [`Service::timer`] if it changed: the earlier of the
    /// state's deadline and the watchdog's.
    fn sync_timer(&mut self) {
        let watchdog = self.watchdog_at.filter(|_| self.watchdog_state());
        let next = match (self.deadline, watchdog) {
            (Some(d), Some(w)) => Some(d.min(w)),
            (d, w) => d.or(w),
        };
        if self.timer_sent != next {
            self.timer_sent = next;
            self.actions.push(Action::Timer(next));
        }
    }

    fn arm(&mut self, now: Instant, timeout: Option<Duration>) {
        self.configured_deadline = timeout.map(|t| now + t);
        self.set_deadline(self.configured_deadline);
    }

    fn finish_job(&mut self, result: JobResult) {
        if self.job.take().is_some() {
            self.actions.push(Action::JobFinished(result));
        }
    }

    /// Starts an activation, from a start job, a restart or an automatic restart, unless
    /// `StartLimitBurst=` starts have begun within `StartLimitIntervalSec=`: then the service fails
    /// with `start-limit-hit`, and doesn't restart on its own. (The executor has checked
    /// `Condition*=` by now, so a start they rule out isn't counted, as in systemd.) A start a job
    /// asked for (`manual`) zeroes `NRestarts`, once past the limit, as systemd's does: of a
    /// service that stays loaded, a manual start or restart, not a start of one already up.
    fn begin(&mut self, now: Instant, manual: bool) {
        if !self.start_counter.allow(self.config.start_limit, now) {
            self.start_limit_hits += 1;
            self.result = ServiceResult::StartLimitHit;
            self.state = SubState::Failed;
            self.restarting = false;
            self.set_deadline(None);
            self.release_fd_store(false);
            self.finish_job(JobResult::Failed);
            return;
        }
        if manual {
            self.restarts = 0;
        }
        self.activations += 1;
        self.running_since = None;
        self.watchdog_since = None;
        self.watchdog_at = None;
        self.watchdog_override = None;
        self.result = ServiceResult::Success;
        self.main_exit = None;
        self.awaiting_pid_file = false;
        self.stop_requested = false;
        self.restarting = false;
        self.started = false;
        self.state = SubState::Condition;
        self.arm(now, self.config.timeout_start);
        let commands = self.config.exec_condition.clone();
        self.run_commands(now, commands);
    }

    /// Runs `commands` one after another as control processes; [`Service::commands_done`] follows.
    fn run_commands(&mut self, now: Instant, commands: Vec<ExecCommand>) {
        self.commands = commands.into();
        self.run_next(now);
    }

    fn run_next(&mut self, now: Instant) {
        if let Some(command) = self.commands.pop_front() {
            if matches!(self.state, SubState::Stop | SubState::StopPost) {
                // Each stop command gets the full stop timeout.
                self.arm(now, self.config.timeout_stop);
            }
            self.current = Some(command.clone());
            self.actions.push(Action::Spawn {
                command,
                role: Role::Control,
                after_exec: true,
            });
        } else {
            self.current = None;
            self.commands_done(now);
        }
    }

    fn commands_done(&mut self, now: Instant) {
        match self.state {
            SubState::Condition => {
                self.state = SubState::StartPre;
                let commands = self.config.exec_start_pre.clone();
                self.run_commands(now, commands);
            }
            SubState::StartPre => self.enter_start(now),
            SubState::StartPost => self.enter_running(now),
            SubState::Reload => self.after_reload_commands(),
            SubState::Stop => self.enter_signal(now, SubState::StopSigterm),
            SubState::StopPost => self.enter_signal(now, SubState::FinalSigterm),
            _ => {}
        }
    }

    fn control_exited(&mut self, now: Instant, code: Option<i32>, signal: Option<i32>) {
        let ignore = self.current.as_ref().is_some_and(|c| c.ignore_failure);
        let ok = signal.is_none()
            && code.is_some_and(|c| c == 0 || self.config.success_exit_status.codes.contains(&c));
        if self.state == SubState::Start && self.config.service_type == ServiceType::Forking {
            if ok || ignore {
                self.actions.push(Action::FindMainPid);
            } else {
                self.fail(exit_result(signal));
                self.enter_signal(now, SubState::StopSigterm);
            }
            return;
        }
        if ok || ignore {
            self.run_next(now);
            return;
        }
        match self.state {
            // 1 to 254 skips the start without failing it (`ExecCondition=`).
            SubState::Condition
                if signal.is_none() && code.is_some_and(|c| (1..=254).contains(&c)) =>
            {
                self.commands.clear();
                self.enter_stop_post(now);
            }
            // A failing start command fails the start; a failing stop command ends the stop
            // commands, and stopping goes on.
            SubState::Condition | SubState::StartPre | SubState::StartPost | SubState::Stop => {
                self.fail(exit_result(signal));
                self.commands.clear();
                self.enter_signal(now, SubState::StopSigterm);
            }
            SubState::StopPost => {
                self.fail(exit_result(signal));
                self.run_next(now);
            }
            // A failing `ExecReload=` fails the reload; the service runs on.
            SubState::Reload => {
                self.commands.clear();
                self.reload_done(JobResult::Failed);
            }
            _ => {}
        }
    }

    /// `ExecReload=` is done: `Type=notify-reload` signals the main process unless it already said
    /// `RELOADING=1` (and waits for `READY=1` unless that came too), anything else has reloaded.
    fn after_reload_commands(&mut self) {
        if self.config.service_type != ServiceType::NotifyReload
            || self.reload_notified == ReloadNotified::Ready
        {
            self.reload_done(JobResult::Done);
        } else if self.reload_notified == ReloadNotified::Reloading {
            self.state = SubState::ReloadNotify;
        } else if self.main_pid.is_some() {
            self.state = SubState::ReloadSignal;
            self.actions.push(Action::Kill {
                target: Target::Main,
                signal: self.config.reload_signal,
            });
        } else {
            // Nothing to signal (exited, with `RemainAfterExit=yes`).
            self.reload_done(JobResult::Done);
        }
    }

    /// The reload ended: back to running (or exited), and its job, if any, ends with `result`.
    fn reload_done(&mut self, result: JobResult) {
        self.state = if self.reload_from_exited {
            SubState::Exited
        } else {
            SubState::Running
        };
        self.arm_runtime_max();
        if self.job == Some(Job::Reload) {
            self.finish_job(result);
        }
    }

    /// Stops waiting for an `ExecReload=` command still running: it gets `KillSignal=` and is no
    /// longer the control process (its exit is then ignored; stopping the service, by `KillMode=`,
    /// catches it if it lingers).
    fn drop_reload_command(&mut self) {
        self.commands.clear();
        if let Some(pid) = self.control_pid.take() {
            self.actions.push(Action::Kill {
                target: Target::Process(pid),
                signal: self.config.kill_signal,
            });
        }
    }

    /// What follows a command that couldn't be started.
    fn command_failed(&mut self, now: Instant) {
        self.commands.clear();
        match self.state {
            SubState::Condition
            | SubState::StartPre
            | SubState::Start
            | SubState::StartPost
            | SubState::Stop => self.enter_signal(now, SubState::StopSigterm),
            SubState::StopPost => self.enter_signal(now, SubState::FinalSigterm),
            _ => {}
        }
    }

    fn main_exited(&mut self, now: Instant, code: Option<i32>, signal: Option<i32>) {
        let clean = self.config.is_clean_exit(code, signal);
        match self.state {
            SubState::Start if self.config.service_type == ServiceType::Oneshot => {
                let ignore = self.current.as_ref().is_some_and(|c| c.ignore_failure);
                if clean || ignore {
                    self.run_next_main(now);
                } else {
                    self.fail(exit_result(signal));
                    self.enter_signal(now, SubState::StopSigterm);
                }
            }
            // Gone before it said it was ready.
            SubState::Start => {
                self.fail(if clean {
                    ServiceResult::Protocol
                } else {
                    exit_result(signal)
                });
                self.enter_signal(now, SubState::StopSigterm);
            }
            // Gone in the middle of a reload, which fails; then as below.
            SubState::Reload | SubState::ReloadSignal | SubState::ReloadNotify => {
                self.drop_reload_command();
                self.reload_done(JobResult::Failed);
                self.main_exited(now, code, signal);
            }
            SubState::Running => {
                if clean && self.config.remain_after_exit {
                    self.state = SubState::Exited;
                } else {
                    if !clean {
                        self.fail(exit_result(signal));
                    }
                    self.enter_stop(now);
                }
            }
            // During start-post the service carries on to running, which looks again; while
            // stopping, the exit is what the stop waits for.
            _ => {}
        }
    }

    fn enter_start(&mut self, now: Instant) {
        self.state = SubState::Start;
        let mut commands: VecDeque<ExecCommand> = self.config.exec_start.clone().into();
        let Some(first) = commands.pop_front() else {
            // No `ExecStart=`: `RemainAfterExit=yes` with `ExecStop=` only.
            self.enter_start_post(now);
            return;
        };
        self.current = Some(first.clone());
        let role = if self.config.service_type == ServiceType::Forking {
            Role::Control
        } else {
            Role::Main
        };
        let after_exec = !matches!(
            self.config.service_type,
            ServiceType::Simple | ServiceType::Idle | ServiceType::Dbus
        );
        self.commands = commands;
        self.actions.push(Action::Spawn {
            command: first,
            role,
            after_exec,
        });
    }

    /// `Type=oneshot`: the next `ExecStart=` command, each the main process in turn.
    fn run_next_main(&mut self, now: Instant) {
        match self.commands.pop_front() {
            Some(command) => {
                self.current = Some(command.clone());
                self.actions.push(Action::Spawn {
                    command,
                    role: Role::Main,
                    after_exec: true,
                });
            }
            None => self.enter_start_post(now),
        }
    }

    fn enter_start_post(&mut self, now: Instant) {
        self.state = SubState::StartPost;
        self.reset_watchdog(now);
        let commands = self.config.exec_start_post.clone();
        self.run_commands(now, commands);
    }

    fn enter_running(&mut self, now: Instant) {
        if self.config.service_type == ServiceType::Forking
            && self.config.pid_file.is_some()
            && self.main_pid.is_none()
            && self.main_exit.is_none()
        {
            self.await_pid_file(now);
            return;
        }
        self.started = true;
        self.set_deadline(None);
        self.finish_job(JobResult::Done);
        let alive = self.main_pid.is_some()
            || (self.config.service_type == ServiceType::Forking && !self.empty);
        // A main process that died while `ExecStartPost=` ran. (A oneshot's commands were judged
        // as they ended.)
        let died = self.config.service_type != ServiceType::Oneshot
            && self
                .main_exit
                .is_some_and(|(code, signal)| !self.config.is_clean_exit(code, signal));
        if died {
            let (_, signal) = self.main_exit.unwrap_or_default();
            self.fail(exit_result(signal));
            self.enter_stop(now);
        } else if alive {
            self.state = SubState::Running;
            self.running_since = Some(now);
            self.arm_runtime_max();
        } else if self.config.remain_after_exit {
            self.state = SubState::Exited;
        } else {
            self.enter_stop(now);
        }
    }

    /// `RuntimeMaxSec=`, while running: from when the service started running, so a reload
    /// doesn't put it off. `Type=oneshot` has none (`systemd.service(5)`). `EXTEND_TIMEOUT_USEC=`
    /// extends it like the other timeouts.
    fn arm_runtime_max(&mut self) {
        let deadline = match (self.config.runtime_max, self.running_since) {
            (Some(max), Some(since))
                if self.state == SubState::Running
                    && self.config.service_type != ServiceType::Oneshot =>
            {
                since.checked_add(max)
            }
            _ => None,
        };
        self.configured_deadline = deadline;
        self.set_deadline(deadline);
    }

    fn enter_stop(&mut self, now: Instant) {
        if !self.started {
            self.enter_signal(now, SubState::StopSigterm);
            return;
        }
        self.state = SubState::Stop;
        let commands = self.config.exec_stop.clone();
        self.run_commands(now, commands);
    }

    /// Signals what's left of the service, by `KillMode=`, and waits for it to go.
    fn enter_signal(&mut self, now: Instant, state: SubState) {
        self.state = state;
        // `KillMode=none` signals and waits for nothing.
        if self.signal_state_done() || self.config.kill_mode == KillMode::None {
            self.leave_signal_state(now);
            return;
        }
        let final_kill = matches!(state, SubState::StopSigkill | SubState::FinalSigkill);
        let signal = if final_kill {
            self.config.final_kill_signal
        } else if state == SubState::StopWatchdog {
            self.config.watchdog_signal
        } else if self.restarting {
            self.config
                .restart_kill_signal
                .unwrap_or(self.config.kill_signal)
        } else {
            self.config.kill_signal
        };
        // `control-group` signals everything; `process`, and `mixed` until the final signal, only
        // the main process, and a control process still running.
        let everything = self.config.kill_mode == KillMode::ControlGroup
            || (self.config.kill_mode == KillMode::Mixed && final_kill);
        let mut targets = Vec::new();
        if everything {
            targets.push(Target::All);
        } else {
            if self.main_pid.is_some() {
                targets.push(Target::Main);
            }
            if self.control_pid.is_some() {
                targets.push(Target::Control);
            }
        }
        for target in targets {
            self.actions.push(Action::Kill { target, signal });
            if !final_kill {
                self.actions.push(Action::Kill {
                    target,
                    signal: SIGCONT,
                });
                if self.config.send_sighup {
                    self.actions.push(Action::Kill {
                        target,
                        signal: SIGHUP,
                    });
                }
            }
        }
        let timeout = if state == SubState::StopWatchdog {
            self.config.timeout_abort
        } else {
            self.config.timeout_stop
        };
        self.arm(now, timeout);
    }

    /// Whether nothing the current signal state waits for is left.
    fn signal_state_done(&self) -> bool {
        let rest = match self.config.kill_mode {
            KillMode::ControlGroup | KillMode::Mixed => !self.empty,
            KillMode::Process | KillMode::None => false,
        };
        self.main_pid.is_none() && self.control_pid.is_none() && !rest
    }

    fn check_signal_state(&mut self, now: Instant) {
        let signalling = matches!(
            self.state,
            SubState::StopWatchdog
                | SubState::StopSigterm
                | SubState::StopSigkill
                | SubState::FinalSigterm
                | SubState::FinalSigkill
        );
        if !signalling {
            return;
        }
        if self.signal_state_done() {
            self.leave_signal_state(now);
        } else if self.config.kill_mode == KillMode::Mixed
            && self.main_pid.is_none()
            && self.config.send_sigkill
            && matches!(
                self.state,
                SubState::StopWatchdog | SubState::StopSigterm | SubState::FinalSigterm
            )
        {
            // `KillMode=mixed`: once the main process is gone, the rest get the final signal.
            let next = if self.state != SubState::FinalSigterm {
                SubState::StopSigkill
            } else {
                SubState::FinalSigkill
            };
            self.enter_signal(now, next);
        }
    }

    fn leave_signal_state(&mut self, now: Instant) {
        match self.state {
            SubState::StopWatchdog | SubState::StopSigterm | SubState::StopSigkill => {
                self.enter_stop_post(now);
            }
            _ => self.enter_dead(now),
        }
    }

    fn enter_stop_post(&mut self, now: Instant) {
        self.state = SubState::StopPost;
        let commands = self.config.exec_stop_post.clone();
        self.run_commands(now, commands);
    }

    fn enter_dead(&mut self, now: Instant) {
        self.main_pid = None;
        self.control_pid = None;
        // A start job waited for this stop: it starts now, rather than the service restarting
        // on its own or staying down.
        if std::mem::take(&mut self.start_queued) {
            self.release_fd_store(true);
            self.passed_down = Some(if self.result == ServiceResult::Success {
                ActiveState::Inactive
            } else {
                ActiveState::Failed
            });
            self.begin(now, true);
            return;
        }
        let failed = self.result != ServiceResult::Success;
        let restart = self.should_restart();
        // A restart job's stop keeps what a restart keeps for its start half, which comes from
        // the manager (`restarting` stays set until it starts, or [`Service::drop_restart`]).
        self.release_fd_store(restart || self.restarting);
        self.set_deadline(restart.then(|| now + self.config.restart_sec));
        self.state = if restart {
            SubState::AutoRestart
        } else if failed {
            SubState::Failed
        } else {
            SubState::Dead
        };
        let job = if failed && self.job == Some(Job::Start) {
            JobResult::Failed
        } else {
            JobResult::Done
        };
        self.finish_job(job);
    }

    fn should_restart(&self) -> bool {
        if self.stop_requested {
            return false;
        }
        let (code, signal) = self.main_exit.unwrap_or((None, None));
        let cause = match self.result {
            ServiceResult::Success => match self.main_exit {
                // A start that never ran anything (an `ExecCondition=` skip) doesn't restart.
                None => return false,
                Some((_, Some(_))) => ExitCause::Signal { clean: true },
                Some(_) => ExitCause::Code { clean: true },
            },
            ServiceResult::Signal => ExitCause::Signal { clean: false },
            ServiceResult::Timeout => ExitCause::Timeout,
            ServiceResult::Watchdog => ExitCause::Watchdog,
            ServiceResult::ExitCode | ServiceResult::Protocol | ServiceResult::Resources => {
                ExitCause::Code { clean: false }
            }
            ServiceResult::StartLimitHit => return false,
        };
        self.config.should_restart(cause, code, signal)
    }
}

/// A failing exit's result: killed by a signal, or a failing code.
fn exit_result(signal: Option<i32>) -> ServiceResult {
    if signal.is_some() {
        ServiceResult::Signal
    } else {
        ServiceResult::ExitCode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::name::UnitName;
    use crate::paths::{Scope, SearchPath};
    use crate::specifier::SpecContext;
    use crate::Loader;

    /// A service from `[Service]` settings, with a fixed clock.
    struct T {
        service: Service,
        t0: Instant,
        now: Instant,
    }

    fn service(settings: &str) -> T {
        let dir = TempDir::new();
        dir.write("units/a.service", &format!("[Service]\n{settings}"));
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        let unit = loader.load_str("a.service").unwrap();
        let ctx = SpecContext::for_unit(UnitName::parse("a.service").unwrap(), Scope::System);
        let (config, warnings) = ServiceConfig::read(&unit, &ctx);
        assert_eq!(warnings, [], "{settings}");
        let t0 = Instant::now();
        T {
            service: Service::new(config),
            t0,
            now: t0,
        }
    }

    impl T {
        fn at(&mut self, secs: f64) -> Instant {
            self.now = self.t0 + Duration::from_secs_f64(secs);
            self.now
        }

        fn state(&self) -> &'static str {
            self.service.state().as_str()
        }

        fn show(&self, actions: Vec<Action>) -> Vec<String> {
            actions
                .into_iter()
                .map(|a| match a {
                    Action::Spawn {
                        command,
                        role,
                        after_exec,
                    } => format!(
                        "spawn {} {}{}",
                        if role == Role::Main {
                            "main"
                        } else {
                            "control"
                        },
                        command.path,
                        if after_exec { "" } else { " (fork)" }
                    ),
                    Action::Kill { target, signal } => format!("kill {target:?} {signal}"),
                    Action::Timer(Some(t)) => {
                        format!("timer {}", (t - self.t0).as_secs_f64())
                    }
                    Action::Timer(None) => "timer off".into(),
                    Action::FindMainPid => "find main pid".into(),
                    Action::JobFinished(r) => format!("job {r:?}"),
                    Action::FdStore(FdStoreOp::Store { name, poll }) => {
                        format!("fd store {name}{}", if poll { "" } else { " (no poll)" })
                    }
                    Action::FdStore(FdStoreOp::Remove { name }) => format!("fd remove {name}"),
                    Action::FdStore(FdStoreOp::Release) => "fd release".into(),
                })
                .collect()
        }

        fn start(&mut self) -> Vec<String> {
            let a = self.service.start(self.now);
            self.show(a)
        }

        fn stop(&mut self) -> Vec<String> {
            let a = self.service.stop(self.now);
            self.show(a)
        }

        fn spawned(&mut self, role: Role, pid: u32) -> Vec<String> {
            let a = self.service.spawned(self.now, role, pid);
            self.show(a)
        }

        fn exit(&mut self, pid: u32, code: i32) -> Vec<String> {
            let a = self.service.exited(self.now, pid, Some(code), None);
            self.show(a)
        }

        fn killed(&mut self, pid: u32, signal: i32) -> Vec<String> {
            let a = self.service.exited(self.now, pid, None, Some(signal));
            self.show(a)
        }

        fn gone(&mut self) -> Vec<String> {
            let a = self.service.processes_gone(self.now);
            self.show(a)
        }

        fn timer(&mut self, secs: f64) -> Vec<String> {
            let now = self.at(secs);
            let a = self.service.timer(now);
            self.show(a)
        }

        fn notify(&mut self, sender: u32, message: &str) -> Vec<String> {
            let n = Notification::parse(message.as_bytes());
            let a = self
                .service
                .notify(self.now, sender, &n, &|pid| (100..200).contains(&pid));
            self.show(a)
        }
    }

    #[test]
    fn a_simple_service_is_up_once_forked() {
        let mut t =
            service("ExecStartPre=/bin/pre\nExecStart=/bin/main\nExecStartPost=/bin/post\n");
        assert_eq!(t.state(), "dead");
        assert_eq!(t.start(), ["timer 90", "spawn control /bin/pre"]);
        assert_eq!(t.state(), "start-pre");
        assert_eq!(t.service.active_state(), ActiveState::Activating);
        assert_eq!(t.spawned(Role::Control, 10), [] as [String; 0]);
        assert_eq!(t.service.control_pid(), Some(10));
        assert_eq!(t.exit(10, 0), ["spawn main /bin/main (fork)"]);
        assert_eq!(t.state(), "start");
        assert_eq!(t.spawned(Role::Main, 11), ["spawn control /bin/post"]);
        assert_eq!(t.state(), "start-post");
        t.spawned(Role::Control, 12);
        assert_eq!(t.exit(12, 0), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.active_state(), ActiveState::Active);
        assert_eq!(t.service.main_pid(), Some(11));
        // Starting it again has nothing to do.
        assert_eq!(t.start(), ["job Done"]);
    }

    #[test]
    fn exec_and_notify_services_wait_for_more() {
        let mut t = service("Type=exec\nExecStart=/bin/main\n");
        assert_eq!(t.start(), ["timer 90", "spawn main /bin/main"]);
        assert_eq!(t.spawned(Role::Main, 100), ["timer off", "job Done"]);

        let mut t = service("Type=notify\nExecStart=/bin/main\nTimeoutStartSec=10\n");
        assert_eq!(t.start(), ["timer 10", "spawn main /bin/main"]);
        assert_eq!(t.spawned(Role::Main, 100), [] as [String; 0]);
        assert_eq!(t.state(), "start");
        // NotifyAccess=main is implied: another process isn't heard.
        assert_eq!(t.notify(150, "READY=1"), [] as [String; 0]);
        t.at(5.0);
        assert_eq!(
            t.notify(100, "STATUS=loading\nEXTEND_TIMEOUT_USEC=20000000"),
            ["timer 25"]
        );
        assert_eq!(t.service.status(), Some("loading"));
        // The extension is from now: a shorter one later pulls the deadline back in, but never
        // before the configured timeout.
        assert_eq!(t.notify(100, "EXTEND_TIMEOUT_USEC=1000000"), ["timer 10"]);
        t.at(12.0);
        assert_eq!(t.notify(100, "EXTEND_TIMEOUT_USEC=3000000"), ["timer 15"]);
        assert_eq!(
            t.notify(100, "EXTEND_TIMEOUT_USEC=3000000"),
            [] as [String; 0]
        );
        assert_eq!(
            t.notify(100, "MAINPID=999\nREADY=1"),
            ["timer off", "job Done"]
        );
        // MAINPID= must name one of the service's processes.
        assert_eq!(t.service.main_pid(), Some(100));
        assert_eq!(t.state(), "running");
        t.notify(100, "MAINPID=150");
        assert_eq!(t.service.main_pid(), Some(150));
        // READY=1 again changes nothing, and with no timeout running an extension has none to extend.
        assert_eq!(
            t.notify(150, "READY=1\nEXTEND_TIMEOUT_USEC=5000000"),
            [] as [String; 0]
        );
    }

    #[test]
    fn a_notify_service_that_exits_before_it_is_ready_fails() {
        let mut t = service("Type=notify\nExecStart=/bin/main\nExecStopPost=/bin/clean\n");
        t.start();
        t.spawned(Role::Main, 100);
        // What it left behind is signalled; the start deadline (90s) carries over as the stop's.
        assert_eq!(t.exit(100, 0), ["kill All 15", "kill All 18"]);
        assert_eq!(t.state(), "stop-sigterm");
        assert_eq!(t.gone(), ["spawn control /bin/clean"]);
        assert_eq!(t.state(), "stop-post");
        assert_eq!(t.service.result(), ServiceResult::Protocol);
        t.spawned(Role::Control, 101);
        t.exit(101, 0);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result().as_str(), "protocol");
        assert_eq!(t.service.main_exit(), Some((Some(0), None)));
    }

    #[test]
    fn notify_access() {
        let accepts = |access: &str, sender: u32, in_service: bool| {
            let mut t = service(&format!(
                "Type=notify\nExecStart=/bin/main\nNotifyAccess={access}\n"
            ));
            t.start();
            t.spawned(Role::Main, 100);
            t.service.control_pid = Some(101);
            t.service.accepts_notification_from(sender, in_service)
        };
        assert!(!accepts("none", 100, true));
        assert!(accepts("main", 100, true));
        assert!(!accepts("main", 101, true));
        assert!(accepts("exec", 101, true));
        assert!(!accepts("exec", 102, true));
        assert!(accepts("all", 102, true));
        assert!(accepts("all", 100, false));
        assert!(accepts("all", 101, false));
        assert!(!accepts("all", 102, false));
    }

    #[test]
    fn oneshot_runs_its_commands_in_turn() {
        let mut t = service(
            "Type=oneshot\nExecStart=/bin/one\nExecStart=-/bin/two\nExecStart=/bin/three\nRemainAfterExit=yes\n",
        );
        // Oneshot has no start timeout by default.
        assert_eq!(t.start(), ["spawn main /bin/one"]);
        t.spawned(Role::Main, 100);
        assert_eq!(t.exit(100, 0), ["spawn main /bin/two"]);
        t.spawned(Role::Main, 101);
        // `-`: its failure is ignored.
        assert_eq!(t.exit(101, 1), ["spawn main /bin/three"]);
        t.spawned(Role::Main, 102);
        assert_eq!(t.exit(102, 0), ["job Done"]);
        assert_eq!(t.state(), "exited");
        assert_eq!(t.service.active_state(), ActiveState::Active);

        // Without RemainAfterExit=, it goes down once done, and the start still succeeded.
        let mut t = service("Type=oneshot\nExecStart=/bin/one\nExecStop=/bin/stop\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(
            t.exit(100, 0),
            ["job Done", "timer 90", "spawn control /bin/stop"]
        );
        assert_eq!(t.state(), "stop");
        t.spawned(Role::Control, 101);
        t.exit(101, 0);
        assert_eq!(t.gone(), ["timer off"]);
        assert_eq!(t.state(), "dead");

        // A failing command fails it.
        let mut t = service("Type=oneshot\nExecStart=/bin/one\nExecStart=/bin/two\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.exit(100, 3), ["kill All 15", "kill All 18", "timer 90"]);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.service.result(), ServiceResult::ExitCode);
    }

    #[test]
    fn a_service_without_exec_start_just_remains() {
        let mut t = service("RemainAfterExit=yes\nExecStop=/bin/stop\n");
        assert_eq!(t.start(), ["job Done"]);
        assert_eq!(t.state(), "exited");
        assert_eq!(t.stop(), ["timer 90", "spawn control /bin/stop"]);
    }

    #[test]
    fn forking_and_dbus_services() {
        let mut t = service("Type=forking\nExecStart=/bin/daemon\n");
        assert_eq!(t.start(), ["timer 90", "spawn control /bin/daemon"]);
        t.spawned(Role::Control, 100);
        assert_eq!(t.exit(100, 0), ["find main pid"]);
        let a = t.service.main_pid_found(t.now, Some(101), true);
        assert_eq!(t.show(a), ["timer off", "job Done"]);
        assert_eq!(t.service.main_pid(), Some(101));
        assert_eq!(t.state(), "running");

        // Without a main pid, it is up while any of its processes are.
        let mut t = service("Type=forking\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, true);
        assert_eq!(t.state(), "running");
        assert_eq!(t.gone(), [] as [String; 0]);
        assert_eq!(t.state(), "dead");

        // A start command that fails fails the start.
        let mut t = service("Type=forking\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 1);
        assert_eq!(t.state(), "stop-sigterm");

        let mut t = service(
            "Type=dbus\nBusName=org.example.A\nExecStart=/bin/main\nExecStartPost=/bin/post\n",
        );
        assert_eq!(t.start(), ["timer 90", "spawn main /bin/main (fork)"]);
        assert_eq!(t.spawned(Role::Main, 100), [] as [String; 0]);
        // Not a forking service: a found pid means nothing.
        let a = t.service.main_pid_found(t.now, Some(5), true);
        assert_eq!(a, []);
        let a = t.service.bus_name_acquired(t.now);
        assert_eq!(t.show(a), ["spawn control /bin/post"]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["timer off", "job Done"]);
        // Out of turn, these do nothing.
        let a = t.service.bus_name_acquired(t.now);
        assert_eq!(a, []);
        let a = t.service.main_pid_found(t.now, Some(5), true);
        assert_eq!(a, []);
        assert_eq!(t.service.main_pid(), Some(100));

        // A forking service that is up ignores a late pid and bus name.
        let mut t = service("Type=forking\nExecStart=/bin/daemon\nExecStartPost=/bin/post\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        // The bus name is no forking service's business.
        let a = t.service.bus_name_acquired(t.now);
        assert_eq!(a, []);
        t.service.main_pid_found(t.now, Some(101), true);
        t.spawned(Role::Control, 102);
        t.exit(102, 0);
        assert_eq!(t.state(), "running");
        let a = t.service.main_pid_found(t.now, Some(7), true);
        assert_eq!(a, []);
        assert_eq!(t.service.main_pid(), Some(101));
    }

    #[test]
    fn a_pid_file_that_names_nothing_is_waited_for_until_the_start_times_out() {
        let mut t = service("Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\n");
        assert_eq!(t.start(), ["timer 90", "spawn control /bin/daemon"]);
        t.spawned(Role::Control, 100);
        assert_eq!(t.exit(100, 0), ["find main pid"]);
        // Not there yet: the start waits, in `start`, with the timeout running.
        assert!(!t.service.awaiting_pid_file());
        let a = t.service.main_pid_found(t.now, None, true);
        assert_eq!(a, []);
        assert!(t.service.awaiting_pid_file());
        assert_eq!(t.state(), "start");
        assert_eq!(t.service.active_state(), ActiveState::Activating);
        // Still not, and the daemon going away on its own isn't the manager's concern here.
        assert_eq!(t.service.main_pid_found(t.now, None, true), []);
        assert_eq!(t.gone(), [] as [String; 0]);
        assert_eq!(t.state(), "start");
        // There it is.
        let a = t.service.main_pid_found(t.now, Some(101), true);
        assert_eq!(t.show(a), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.main_pid(), Some(101));
        assert!(!t.service.awaiting_pid_file());

        // Never: the start times out.
        let mut t = service("Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, true);
        assert!(t.service.awaiting_pid_file());
        t.timer(90.0);
        assert_eq!(t.service.result(), ServiceResult::Timeout);
        assert_eq!(t.state(), "stop-sigterm");
        assert!(!t.service.awaiting_pid_file());

        // A stop asked for meanwhile ends the wait.
        let mut t = service("Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, true);
        t.stop();
        assert!(!t.service.awaiting_pid_file());
        assert_eq!(t.service.main_pid_found(t.now, Some(101), true), []);
        assert_eq!(t.service.main_pid(), None);
    }

    #[test]
    fn a_start_that_leaves_nothing_for_its_pid_file_to_name_fails_with_protocol() {
        let mut t = service("Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, false);
        assert_eq!(t.service.result(), ServiceResult::Protocol);
        assert_eq!(t.state(), "failed");
        assert!(!t.service.awaiting_pid_file());

        // The same with nothing named and `left` as the manager sees it: a `processes_gone` that
        // came earlier, before it saw the daemon, doesn't count.
        let mut t = service("Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.gone();
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, true);
        assert_eq!(t.service.result(), ServiceResult::Success);
        assert!(t.service.awaiting_pid_file());

        // Without a `PIDFile=` a daemon that is gone is not a protocol failure: the service is
        // up as long as there is anything of it, and then it is done.
        let mut t = service("Type=forking\nExecStart=/bin/daemon\n");
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        let a = t.service.main_pid_found(t.now, None, false);
        assert_eq!(t.show(a), ["timer off", "job Done"]);
        assert_eq!(t.service.result(), ServiceResult::Success);
        assert_eq!(t.state(), "dead");
    }

    #[test]
    fn a_pid_file_that_exec_start_post_writes_is_waited_for_in_start_post() {
        let mut t = service(
            "Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\nExecStartPost=/bin/post\n",
        );
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        // Not there yet, but `ExecStartPost=` may write it: it runs.
        let a = t.service.main_pid_found(t.now, None, true);
        assert_eq!(t.show(a), ["spawn control /bin/post"]);
        assert_eq!(t.state(), "start-post");
        assert!(!t.service.awaiting_pid_file());
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), [] as [String; 0]);
        assert_eq!(t.state(), "start-post");
        assert!(t.service.awaiting_pid_file());
        assert_eq!(t.service.active_state(), ActiveState::Activating);
        let a = t.service.main_pid_found(t.now, Some(102), true);
        assert_eq!(t.show(a), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.main_pid(), Some(102));
        assert!(!t.service.awaiting_pid_file());

        // Found at once, `ExecStartPost=` runs as it always did.
        let mut t = service(
            "Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\nExecStartPost=/bin/post\n",
        );
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, Some(102), true);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");

        // A late pid while `ExecStartPost=` still runs, and nothing waits for it: ignored.
        let mut t = service(
            "Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\nExecStartPost=/bin/post\n",
        );
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, None, true);
        t.spawned(Role::Control, 101);
        assert!(!t.service.awaiting_pid_file());
        assert_eq!(t.service.main_pid_found(t.now, Some(102), true), []);
        assert_eq!(t.service.main_pid(), None);
        assert_eq!(t.state(), "start-post");
        assert_eq!(t.exit(101, 0), [] as [String; 0]);
        assert!(t.service.awaiting_pid_file());

        // A daemon that was found and died while `ExecStartPost=` ran isn't waited for again.
        let mut t = service(
            "Type=forking\nPIDFile=/run/a.pid\nExecStart=/bin/daemon\nExecStartPost=/bin/post\n",
        );
        t.start();
        t.spawned(Role::Control, 100);
        t.exit(100, 0);
        t.service.main_pid_found(t.now, Some(102), true);
        t.spawned(Role::Control, 101);
        t.killed(102, 9);
        t.exit(101, 0);
        assert_eq!(t.service.result(), ServiceResult::Signal);
        assert!(!t.service.awaiting_pid_file());
    }

    #[test]
    fn a_failing_start_skips_exec_stop_and_runs_exec_stop_post() {
        let mut t = service(
            "ExecStartPre=/bin/pre\nExecStart=/bin/main\nExecStop=/bin/stop\nExecStopPost=/bin/post\n",
        );
        t.start();
        t.spawned(Role::Control, 10);
        assert_eq!(t.exit(10, 1), ["kill All 15", "kill All 18"]);
        assert_eq!(t.gone(), ["spawn control /bin/post"]);
        assert_eq!(t.state(), "stop-post");
        t.spawned(Role::Control, 11);
        t.exit(11, 0);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.active_state().as_str(), "failed");
    }

    #[test]
    fn exec_condition_can_skip_a_start() {
        let mut t = service("ExecCondition=/bin/check\nExecStart=/bin/main\nExecStopPost=/bin/post\nRestart=always\n");
        assert_eq!(t.start(), ["timer 90", "spawn control /bin/check"]);
        assert_eq!(t.state(), "condition");
        t.spawned(Role::Control, 10);
        assert_eq!(t.exit(10, 1), ["spawn control /bin/post"]);
        t.spawned(Role::Control, 11);
        t.exit(11, 0);
        // A skip isn't a failure, and doesn't restart.
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");

        let mut t = service("ExecCondition=/bin/check\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Control, 10);
        t.exit(10, 255);
        t.gone();
        assert_eq!(t.state(), "failed");

        let mut t = service("ExecCondition=/bin/check\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Control, 10);
        assert_eq!(t.exit(10, 0), ["spawn main /bin/main (fork)"]);
    }

    #[test]
    fn stopping_runs_exec_stop_then_signals_what_is_left() {
        let mut t = service(
            "ExecStart=/bin/main\nExecStop=/bin/stop\nExecStopPost=/bin/post\nSendSIGHUP=yes\nTimeoutStopSec=5\n",
        );
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.stop(), ["timer 5", "spawn control /bin/stop"]);
        assert_eq!(t.service.active_state(), ActiveState::Deactivating);
        t.spawned(Role::Control, 101);
        // The stop command's failure doesn't stop the stop.
        assert_eq!(t.exit(101, 1), ["kill All 15", "kill All 18", "kill All 1"]);
        assert_eq!(t.state(), "stop-sigterm");
        assert_eq!(t.killed(100, 15), [] as [String; 0]);
        assert_eq!(t.gone(), ["spawn control /bin/post"]);
        t.spawned(Role::Control, 102);
        t.exit(102, 0);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        // A stop job's own result: the service failed, as ExecStop= did.
        assert_eq!(t.state(), "failed");
        assert_eq!(t.stop(), ["job Done"]);
    }

    #[test]
    fn what_does_not_stop_in_time_is_killed() {
        let mut t = service("ExecStart=/bin/main\nTimeoutStopSec=5\nFinalKillSignal=SIGQUIT\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.stop(), ["kill All 15", "kill All 18", "timer 5"]);
        // Early timer calls are ignored.
        assert_eq!(t.timer(4.0), [] as [String; 0]);
        assert_eq!(t.timer(5.0), ["kill All 3", "timer 10"]);
        assert_eq!(t.state(), "stop-sigkill");
        // Still there: stop-post runs, and the final round of signals.
        assert_eq!(t.timer(10.0), ["kill All 15", "kill All 18", "timer 15"]);
        assert_eq!(t.state(), "final-sigterm");
        assert_eq!(t.timer(15.0), ["kill All 3", "timer 20"]);
        assert_eq!(t.state(), "final-sigkill");
        // Given up on.
        assert_eq!(t.timer(20.0), ["job Done"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::Timeout);

        let mut t = service("ExecStart=/bin/main\nTimeoutStopSec=5\nSendSIGKILL=no\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        assert_eq!(t.timer(5.0), ["kill All 15", "kill All 18", "timer 10"]);
        assert_eq!(t.timer(10.0), ["job Done"]);
    }

    #[test]
    fn kill_modes() {
        let stop = |mode: &str| {
            let mut t = service(&format!("ExecStart=/bin/main\nKillMode={mode}\n"));
            t.start();
            t.spawned(Role::Main, 100);
            t.stop()
        };
        assert_eq!(
            stop("process"),
            ["kill Main 15", "kill Main 18", "timer 90"]
        );
        assert_eq!(stop("none"), ["job Done"]);
        assert_eq!(stop("mixed"), ["kill Main 15", "kill Main 18", "timer 90"]);

        // Mixed: once the main process is gone, the rest get the final signal at once.
        let mut t = service("ExecStart=/bin/main\nKillMode=mixed\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        assert_eq!(t.exit(100, 0), ["kill All 9"]);
        assert_eq!(t.state(), "stop-sigkill");
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");

        // Process: the main process is all it waits for.
        let mut t = service("ExecStart=/bin/main\nKillMode=process\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        assert_eq!(t.exit(100, 0), ["timer off", "job Done"]);
    }

    #[test]
    fn restart_follows_restart_and_restart_sec() {
        let mut t = service("ExecStart=/bin/main\nRestart=on-failure\nRestartSec=2\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.at(1.0);
        assert_eq!(t.exit(100, 1), ["kill All 15", "kill All 18", "timer 91"]);
        assert_eq!(t.gone(), ["timer 3"]);
        assert_eq!(t.state(), "auto-restart");
        assert_eq!(t.service.active_state(), ActiveState::Activating);
        assert_eq!(t.service.result(), ServiceResult::ExitCode);
        assert_eq!(t.timer(3.0), ["timer 93", "spawn main /bin/main (fork)"]);
        assert_eq!(t.service.restarts(), 1);
        assert_eq!(t.service.result(), ServiceResult::Success);
        t.spawned(Role::Main, 101);
        assert_eq!(t.state(), "running");

        // A clean exit doesn't restart on-failure.
        t.exit(101, 0);
        t.gone();
        assert_eq!(t.state(), "dead");

        // Killed by a signal.
        let mut t = service("ExecStart=/bin/main\nRestart=on-abnormal\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.killed(100, 9);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        assert_eq!(t.service.result().as_str(), "signal");
        assert_eq!(t.service.main_exit(), Some((None, Some(9))));
        // A stop while waiting to restart ends it.
        assert_eq!(t.stop(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");

        // A requested stop never restarts.
        let mut t = service("ExecStart=/bin/main\nRestart=always\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        t.killed(100, 15);
        t.gone();
        assert_eq!(t.state(), "dead");
        // A start from auto-restart or failed starts over.
        let mut t = service("ExecStart=/bin/main\nRestart=always\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 0);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        assert_eq!(t.start(), ["timer 90", "spawn main /bin/main (fork)"]);
        assert_eq!(t.service.restarts(), 0);
    }

    #[test]
    fn a_start_while_it_stops_on_its_own_waits_for_the_stop() {
        let mut t = service("ExecStart=/bin/main\nExecStopPost=/bin/clean\n");
        t.start();
        t.spawned(Role::Main, 100);
        // The main process fails: the service stops on its own, with no job.
        t.exit(100, 1);
        assert_eq!(t.gone(), ["spawn control /bin/clean"]);
        assert_eq!(t.state(), "stop-post");
        // A start now waits for the stop to end, then starts over.
        assert_eq!(t.start(), [] as [String; 0]);
        t.spawned(Role::Control, 101);
        t.at(1.0);
        assert_eq!(t.exit(101, 0), ["kill All 15", "kill All 18", "timer 91"]);
        assert_eq!(t.state(), "final-sigterm");
        // The start's timeout runs from now, as the final signal's did.
        assert_eq!(t.gone(), ["spawn main /bin/main (fork)"]);
        assert_eq!(t.state(), "start");
        assert_eq!(t.service.result(), ServiceResult::Success);
        assert_eq!(t.spawned(Role::Main, 102), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");

        // A stop in the meantime takes the start's place: it doesn't start again.
        let mut t = service("ExecStart=/bin/main\nExecStopPost=/bin/clean\nRestart=always\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 1);
        t.gone();
        t.start();
        assert_eq!(t.stop(), ["job Canceled"]);
        t.spawned(Role::Control, 101);
        t.exit(101, 0);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "failed");

        // One that would restart on its own starts now instead, and isn't counted as a restart.
        let mut t = service("ExecStart=/bin/main\nExecStopPost=/bin/clean\nRestart=always\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 0);
        t.gone();
        t.start();
        t.spawned(Role::Control, 101);
        t.exit(101, 0);
        t.gone();
        assert_eq!(t.state(), "start");
        assert_eq!(t.spawned(Role::Main, 102), ["timer off", "job Done"]);
        assert_eq!(t.service.restarts(), 0);
    }

    #[test]
    fn a_start_during_an_automatic_restart_joins_it() {
        let mut t = service("ExecStartPre=/bin/pre\nExecStart=/bin/main\nRestart=always\n");
        t.start();
        t.spawned(Role::Control, 99);
        t.exit(99, 0);
        t.spawned(Role::Main, 100);
        t.exit(100, 0);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        t.timer(0.1);
        assert_eq!(t.state(), "start-pre");
        // The restart runs with no job; a start job joins it and ends when it is up.
        assert_eq!(t.start(), [] as [String; 0]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["spawn main /bin/main (fork)"]);
        assert_eq!(t.spawned(Role::Main, 102), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");

        // Or ends failed, if the restart fails.
        let mut t = service("ExecStartPre=/bin/pre\nExecStart=/bin/main\nRestart=always\n");
        t.start();
        t.spawned(Role::Control, 99);
        t.exit(99, 0);
        t.spawned(Role::Main, 100);
        t.exit(100, 0);
        t.gone();
        t.timer(0.1);
        t.start();
        t.spawned(Role::Control, 101);
        t.exit(101, 1);
        assert_eq!(t.gone(), ["timer 0.2", "job Failed"]);
        assert_eq!(t.state(), "auto-restart");
    }

    #[test]
    fn remain_after_exit_keeps_a_cleanly_exited_service_up() {
        let mut t = service("ExecStart=/bin/main\nRemainAfterExit=yes\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.exit(100, 0), [] as [String; 0]);
        assert_eq!(t.state(), "exited");
        // But not one that failed.
        let mut t = service("ExecStart=/bin/main\nRemainAfterExit=yes\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 2);
        t.gone();
        assert_eq!(t.state(), "failed");
    }

    #[test]
    fn a_start_that_takes_too_long_fails() {
        let mut t =
            service("Type=notify\nExecStart=/bin/main\nTimeoutStartSec=3\nRestart=on-failure\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.timer(3.0), ["kill All 15", "kill All 18", "timer 93"]);
        t.killed(100, 15);
        assert_eq!(t.gone(), ["timer 3.1", "job Failed"]);
        assert_eq!(t.service.result(), ServiceResult::Timeout);
    }

    #[test]
    fn stopping_a_start_cancels_it() {
        let mut t = service(
            "ExecStartPre=/bin/pre\nExecStart=/bin/main\nExecStop=/bin/stop\nKillMode=process\n",
        );
        t.start();
        t.spawned(Role::Control, 10);
        assert_eq!(
            t.stop(),
            ["job Canceled", "kill Control 15", "kill Control 18"]
        );
        t.killed(10, 15);
        assert_eq!(t.state(), "dead");
    }

    #[test]
    fn commands_that_cannot_start_fail_the_service() {
        let mut t = service("ExecStart=/bin/missing\n");
        t.start();
        let a = t.service.spawn_failed(t.now, Role::Main);
        assert_eq!(t.show(a), ["timer off", "job Failed"]);
        assert_eq!(t.service.result(), ServiceResult::Resources);
        assert_eq!(t.service.result().as_str(), "resources");

        // In stop-post, the rest of the service still goes down.
        let mut t =
            service("ExecStart=/bin/main\nExecStopPost=/bin/missing\nExecStopPost=/bin/never\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        t.killed(100, 15);
        t.gone();
        let a = t.service.spawn_failed(t.now, Role::Control);
        assert_eq!(t.show(a), ["timer off", "job Done"]);
    }

    #[test]
    fn a_main_process_that_dies_during_start_post_fails_the_start() {
        let mut t = service("ExecStart=/bin/main\nExecStartPost=/bin/post\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.spawned(Role::Control, 101);
        t.exit(100, 4);
        assert_eq!(t.state(), "start-post");
        assert_eq!(
            t.exit(101, 0),
            [
                "timer off",
                "job Done",
                "kill All 15",
                "kill All 18",
                "timer 90"
            ]
        );
        assert_eq!(t.service.result(), ServiceResult::ExitCode);
    }

    #[test]
    fn exit_status_settings_apply() {
        let mut t = service("ExecStart=/bin/main\nSuccessExitStatus=3\nRestart=on-failure\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 3);
        t.gone();
        assert_eq!(t.state(), "dead");
        // A pid the service doesn't know is ignored.
        assert_eq!(t.exit(555, 1), [] as [String; 0]);
    }

    #[test]
    fn names() {
        for (state, name, active) in [
            (SubState::Dead, "dead", "inactive"),
            (SubState::Condition, "condition", "activating"),
            (SubState::StartPre, "start-pre", "activating"),
            (SubState::Start, "start", "activating"),
            (SubState::StartPost, "start-post", "activating"),
            (SubState::Running, "running", "active"),
            (SubState::Exited, "exited", "active"),
            (SubState::Stop, "stop", "deactivating"),
            (SubState::StopWatchdog, "stop-watchdog", "deactivating"),
            (SubState::StopSigterm, "stop-sigterm", "deactivating"),
            (SubState::StopSigkill, "stop-sigkill", "deactivating"),
            (SubState::StopPost, "stop-post", "deactivating"),
            (SubState::FinalSigterm, "final-sigterm", "deactivating"),
            (SubState::FinalSigkill, "final-sigkill", "deactivating"),
            (SubState::Failed, "failed", "failed"),
            (SubState::AutoRestart, "auto-restart", "activating"),
        ] {
            assert_eq!(state.as_str(), name);
            assert_eq!(state.active_state().as_str(), active, "{name}");
        }
        for (result, name) in [
            (ServiceResult::Success, "success"),
            (ServiceResult::ExitCode, "exit-code"),
            (ServiceResult::Signal, "signal"),
            (ServiceResult::Timeout, "timeout"),
            (ServiceResult::Protocol, "protocol"),
            (ServiceResult::Resources, "resources"),
        ] {
            assert_eq!(result.as_str(), name);
        }
        assert_eq!(ActiveState::Inactive.as_str(), "inactive");
    }

    #[test]
    fn stop_post_commands_run_on_through_failures_and_timeouts() {
        let mut t = service(
            "ExecStart=/bin/main\nExecStopPost=/bin/one\nExecStopPost=/bin/two\nTimeoutStopSec=5\n",
        );
        t.start();
        t.spawned(Role::Main, 100);
        t.stop();
        t.killed(100, 15);
        assert_eq!(t.gone(), ["spawn control /bin/one"]);
        t.spawned(Role::Control, 101);
        // A failing stop-post command doesn't stop the next one.
        assert_eq!(t.exit(101, 1), ["spawn control /bin/two"]);
        assert_eq!(t.service.result(), ServiceResult::ExitCode);
        t.spawned(Role::Control, 102);
        // One that takes too long is signalled with the rest.
        assert_eq!(t.timer(5.0), ["kill All 15", "kill All 18", "timer 10"]);
        assert_eq!(t.state(), "final-sigterm");
        t.killed(102, 15);
        t.gone();
        assert_eq!(t.state(), "failed");
    }

    #[test]
    fn a_control_process_killed_by_a_signal_has_failed() {
        let mut t = service("ExecStartPre=/bin/pre\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Control, 10);
        assert_eq!(t.killed(10, 9), ["kill All 15", "kill All 18"]);
        assert_eq!(t.service.result(), ServiceResult::Signal);
    }

    impl T {
        fn restart(&mut self) -> Vec<String> {
            let a = self.service.restart(self.now);
            self.show(a)
        }

        fn reload(&mut self) -> Vec<String> {
            let a = self.service.reload(self.now);
            self.show(a)
        }

        /// Starts the service and brings it to running, with `pid` as its main process.
        fn up(&mut self, pid: u32) {
            self.start();
            self.spawned(Role::Main, pid);
            if self.state() == "start" {
                self.notify(pid, "READY=1");
            }
            assert_eq!(self.state(), "running");
        }
    }

    #[test]
    fn a_reload_runs_exec_reload_and_the_service_runs_on() {
        let mut t = service("ExecStart=/bin/main\nExecReload=/bin/kill -HUP $MAINPID\nExecReload=/bin/check\nTimeoutStartSec=10\n");
        t.up(100);
        assert_eq!(t.reload(), ["timer 10", "spawn control /bin/kill"]);
        assert_eq!(t.state(), "reload");
        assert_eq!(t.service.active_state(), ActiveState::Reloading);
        assert_eq!(t.service.active_state().as_str(), "reloading");
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["spawn control /bin/check"]);
        t.spawned(Role::Control, 102);
        assert_eq!(t.exit(102, 0), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.main_pid(), Some(100));
        // A start while it is up has nothing to do.
        assert_eq!(t.start(), ["job Done"]);
    }

    #[test]
    fn a_failing_or_late_reload_fails_and_the_service_runs_on() {
        let mut t = service(
            "ExecStart=/bin/main\nExecReload=/bin/bad\nExecReload=/bin/never\nTimeoutStartSec=10\n",
        );
        t.up(100);
        t.reload();
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 1), ["timer off", "job Failed"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.result(), ServiceResult::Success);
        // Too slow: the command is signalled and given up on, and its later exit is ignored.
        t.at(20.0);
        assert_eq!(t.reload(), ["timer 30", "spawn control /bin/bad"]);
        t.spawned(Role::Control, 102);
        assert_eq!(t.timer(30.0), ["kill Process(102) 15", "job Failed"]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.control_pid(), None);
        assert_eq!(t.killed(102, 15), [] as [String; 0]);
        assert_eq!(t.state(), "running");
        // The main process gone in the middle of a reload fails the reload, then the service.
        t.reload();
        t.spawned(Role::Control, 103);
        assert_eq!(
            t.killed(100, 9),
            [
                "kill Process(103) 15",
                "timer off",
                "job Failed",
                "kill All 15",
                "kill All 18",
                "timer 120"
            ]
        );
        assert_eq!(t.state(), "stop-sigterm");
        assert_eq!(t.service.result(), ServiceResult::Signal);
    }

    #[test]
    fn a_reload_of_a_service_that_is_not_up_fails_at_once() {
        let mut t = service("ExecStart=/bin/main\nExecReload=/bin/reload\n");
        assert_eq!(t.reload(), ["job Failed"]);
        assert_eq!(t.state(), "dead");
        t.start();
        assert_eq!(t.reload(), ["job Failed"]);
        assert_eq!(t.state(), "start");
    }

    #[test]
    fn notify_reload_signals_and_waits_for_reloading_then_ready() {
        let mut t = service(
            "Type=notify-reload\nExecStart=/bin/main\nReloadSignal=SIGUSR1\nTimeoutStartSec=10\n",
        );
        t.up(100);
        // No ExecReload=: the signal goes at once.
        assert_eq!(t.reload(), ["timer 10", "kill Main 10"]);
        assert_eq!(t.state(), "reload-signal");
        // READY=1 before RELOADING=1 isn't the end of the reload.
        assert_eq!(t.notify(100, "READY=1"), [] as [String; 0]);
        assert_eq!(
            t.notify(100, "RELOADING=1\nMONOTONIC_USEC=1"),
            [] as [String; 0]
        );
        assert_eq!(t.state(), "reload-notify");
        assert_eq!(t.notify(100, "READY=1"), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        // Never answering fails the reload.
        t.reload();
        assert_eq!(t.timer(10.0), ["job Failed"]);
        assert_eq!(t.state(), "running");
        // The service may reload on its own: no job, and it ends at READY=1.
        assert_eq!(t.notify(100, "RELOADING=1"), ["timer 20"]);
        assert_eq!(t.state(), "reload-notify");
        // A reload job then joins it.
        assert_eq!(t.reload(), [] as [String; 0]);
        assert_eq!(t.notify(100, "READY=1"), ["timer off", "job Done"]);
    }

    #[test]
    fn notify_reload_with_exec_reload_signals_after_it_unless_told_already() {
        let mut t = service("Type=notify-reload\nExecStart=/bin/main\nExecReload=/bin/prep\n");
        t.up(100);
        assert_eq!(t.reload(), ["timer 90", "spawn control /bin/prep"]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["kill Main 1"]);
        assert_eq!(t.state(), "reload-signal");
        t.notify(100, "RELOADING=1");
        t.notify(100, "READY=1");
        // RELOADING=1 while ExecReload= runs: no signal, straight to waiting for READY=1.
        t.reload();
        t.spawned(Role::Control, 102);
        assert_eq!(t.notify(100, "RELOADING=1"), [] as [String; 0]);
        assert_eq!(t.exit(102, 0), [] as [String; 0]);
        assert_eq!(t.state(), "reload-notify");
        assert_eq!(t.notify(100, "READY=1"), ["timer off", "job Done"]);
        // RELOADING=1 and READY=1 both before ExecReload= exits: done when it does, in separate
        // messages or in one.
        for messages in [&["RELOADING=1", "READY=1"][..], &["RELOADING=1\nREADY=1"]] {
            t.reload();
            t.spawned(Role::Control, 103);
            for m in messages {
                assert_eq!(t.notify(100, m), [] as [String; 0]);
            }
            assert_eq!(t.state(), "reload");
            assert_eq!(t.exit(103, 0), ["timer off", "job Done"]);
            assert_eq!(t.state(), "running");
        }
        // READY=1 alone during ExecReload= doesn't count: the signal still goes.
        t.reload();
        t.spawned(Role::Control, 104);
        t.notify(100, "READY=1");
        assert_eq!(t.exit(104, 0), ["kill Main 1"]);
        assert_eq!(t.state(), "reload-signal");
        // A plain notify service may announce a reload of its own too; another type may not.
        let mut t = service("Type=notify\nExecStart=/bin/main\n");
        t.up(100);
        assert_eq!(t.notify(100, "RELOADING=1"), ["timer 90"]);
        assert_eq!(t.state(), "reload-notify");
        let mut t = service("ExecStart=/bin/main\nNotifyAccess=all\n");
        t.up(100);
        assert_eq!(t.notify(100, "RELOADING=1"), [] as [String; 0]);
        assert_eq!(t.state(), "running");
    }

    #[test]
    fn a_reload_of_an_exited_service_returns_to_exited() {
        let mut t = service(
            "Type=oneshot\nRemainAfterExit=yes\nExecStart=/bin/setup\nExecReload=/bin/again\n",
        );
        t.start();
        t.spawned(Role::Main, 100);
        t.exit(100, 0);
        t.gone();
        assert_eq!(t.state(), "exited");
        assert_eq!(t.reload(), ["spawn control /bin/again"]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["job Done"]);
        assert_eq!(t.state(), "exited");
    }

    #[test]
    fn a_stop_during_a_reload_cancels_it_and_stops() {
        let mut t = service("ExecStart=/bin/main\nExecReload=/bin/reload\nExecStop=/bin/stop\n");
        t.up(100);
        t.reload();
        t.spawned(Role::Control, 101);
        assert_eq!(
            t.stop(),
            [
                "job Canceled",
                "kill Process(101) 15",
                "spawn control /bin/stop"
            ]
        );
        assert_eq!(t.state(), "stop");
    }

    #[test]
    fn a_restart_stops_with_restart_kill_signal_and_waits_for_its_start() {
        let mut t = service(
            "ExecStart=/bin/main\nExecStop=/bin/stop\nRestartKillSignal=SIGINT\nRestart=always\n",
        );
        t.up(100);
        assert_eq!(t.service.activations(), 1);
        assert_eq!(t.restart(), ["timer 90", "spawn control /bin/stop"]);
        t.spawned(Role::Control, 101);
        // The stop timeout runs on from ExecStop=, with the same deadline.
        assert_eq!(t.exit(101, 0), ["kill All 2", "kill All 18"]);
        assert_eq!(t.state(), "stop-sigterm");
        t.killed(100, 2);
        // The stop half is done with the service dead, and stays there: Restart= didn't count it
        // (no automatic restart, nothing in NRestarts), and nothing passed through on the way.
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.restarts(), 0);
        assert_eq!(t.service.take_passed_down(), None);
        t.at(5.0);
        assert_eq!(t.timer(5.0), [] as [String; 0]);
        assert_eq!(t.state(), "dead");
        // The start half is a start, once the manager makes it.
        assert_eq!(t.start(), ["timer 95", "spawn main /bin/main (fork)"]);
        assert_eq!(t.service.activations(), 2);
        assert_eq!(t.spawned(Role::Main, 102), ["timer off", "job Done"]);
        assert_eq!(t.state(), "running");
        // A plain stop afterwards uses KillSignal= again.
        assert_eq!(t.stop(), ["timer 95", "spawn control /bin/stop"]);
        t.spawned(Role::Control, 103);
        assert_eq!(t.exit(103, 0), ["kill All 15", "kill All 18"]);
    }

    #[test]
    fn a_restart_of_a_service_that_is_down_or_stopping_stops_what_there_is() {
        // Down: nothing to stop.
        let mut t = service("ExecStart=/bin/main\nExecStopPost=/bin/clean\nRestart=always\n");
        assert_eq!(t.restart(), ["job Done"]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.activations(), 0);
        t.start();
        t.spawned(Role::Main, 100);
        // Stopping on its own: the stop half ends when that stop does, and it doesn't restart.
        t.exit(100, 1);
        t.gone();
        assert_eq!(t.state(), "stop-post");
        assert_eq!(t.restart(), [] as [String; 0]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["kill All 15", "kill All 18"]);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "failed");
        // Waiting to restart on its own: stopped there, so it doesn't restart on its own before
        // the start half, which starts it as a start job does (zeroing NRestarts).
        let mut t = service("ExecStart=/bin/main\nRestart=always\n");
        t.up(100);
        t.exit(100, 1);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        assert_eq!(t.service.restarts(), 0);
        assert_eq!(t.restart(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.timer(1.0), [] as [String; 0]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.start(), ["timer 91", "spawn main /bin/main (fork)"]);
        assert_eq!(t.service.restarts(), 0);
        // One that is still starting is stopped.
        let mut t = service("ExecStartPre=/bin/pre\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Control, 100);
        // The start job it had ends canceled (a manager runs one job at a time, so this is only
        // for a start it gave the service directly).
        assert_eq!(t.restart(), ["job Canceled", "kill All 15", "kill All 18"]);
        t.killed(100, 15);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.activations(), 1);
    }

    #[test]
    fn a_failed_restart_fails_the_job() {
        let mut t = service("ExecStart=/bin/main\nExecStartPre=/bin/pre\n");
        t.start();
        t.spawned(Role::Control, 99);
        t.exit(99, 0);
        t.spawned(Role::Main, 100);
        t.restart();
        t.killed(100, 15);
        t.gone();
        t.start();
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 1), ["kill All 15", "kill All 18"]);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.state(), "failed");
    }

    #[test]
    fn an_abandoned_job_leaves_the_service_to_carry_on() {
        let mut t = service("Type=notify\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.service.abandon_job();
        // The start carries on; nothing reports a job any more.
        assert_eq!(t.notify(100, "READY=1"), ["timer off"]);
        assert_eq!(t.state(), "running");
        // An abandoned restart still stops the service.
        t.restart();
        t.service.abandon_job();
        t.killed(100, 15);
        assert_eq!(t.gone(), ["timer off"]);
        assert_eq!(t.state(), "dead");
    }

    #[test]
    fn automatic_restarts_count_against_the_start_limit() {
        let settings =
            "ExecStart=/bin/main\nRestart=always\nStartLimitBurst=3\nStartLimitInterval=10\n";
        let mut t = service(settings);
        t.start();
        let mut pid = 100;
        for restart in 1..=2 {
            t.spawned(Role::Main, pid);
            t.exit(pid, 1);
            t.gone();
            assert_eq!(t.state(), "auto-restart");
            t.timer(f64::from(restart) / 10.0);
            assert_eq!(t.state(), "start");
            pid += 1;
        }
        t.spawned(Role::Main, pid);
        t.exit(pid, 1);
        t.gone();
        // The fourth start within 10s: failed, and no more restarts.
        assert_eq!(t.timer(0.3), [] as [String; 0]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::StartLimitHit);
        assert_eq!(t.service.result().as_str(), "start-limit-hit");
        assert_eq!(t.service.activations(), 3);
        assert_eq!(t.service.start_limit_hits(), 1);
        // A start job fails too, without starting anything.
        t.at(1.0);
        assert_eq!(t.start(), ["job Failed"]);
        assert_eq!(t.service.activations(), 3);
        // reset-failed forgets the count, and the automatic restarts (NRestarts).
        assert_eq!(t.service.restarts(), 3);
        t.service.reset_failed();
        assert_eq!(t.service.restarts(), 0);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.result(), ServiceResult::Success);
        assert_eq!(t.start(), ["timer 91", "spawn main /bin/main (fork)"]);

        // Without a reset, the next start after the interval may go ahead.
        let mut t = service(settings);
        for _ in 0..3 {
            t.start();
            t.spawned(Role::Main, 100);
            t.stop();
            t.killed(100, 15);
            t.gone();
        }
        assert_eq!(t.start(), ["job Failed"]);
        t.at(10.0);
        assert_eq!(t.start(), ["job Failed"]);
        t.at(10.5);
        assert_eq!(t.start(), ["timer 100.5", "spawn main /bin/main (fork)"]);
    }

    #[test]
    fn a_restart_counts_against_the_start_limit() {
        let mut t = service("ExecStart=/bin/main\nStartLimitBurst=1\n");
        t.up(100);
        assert_eq!(t.restart(), ["kill All 15", "kill All 18", "timer 90"]);
        t.killed(100, 15);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.start(), ["job Failed"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::StartLimitHit);
        // The default allows 5 starts in 10s.
        let mut t = service("ExecStart=/bin/main\n");
        for _ in 0..5 {
            t.start();
            t.spawned(Role::Main, 100);
            t.stop();
            t.killed(100, 15);
            t.gone();
        }
        assert_eq!(t.start(), ["job Failed"]);
        // And 0 turns the limit off.
        let mut t = service("ExecStart=/bin/main\nStartLimitInterval=0\n");
        for _ in 0..20 {
            t.start();
            t.spawned(Role::Main, 100);
            t.stop();
            t.killed(100, 15);
            t.gone();
        }
        assert_eq!(t.state(), "dead");
    }

    /// Fails `pid` and lets it restart on its own, as `pid + 1`: `NRestarts` counts one.
    fn restart_on_its_own(t: &mut T, pid: u32, secs: f64) {
        t.exit(pid, 1);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        t.timer(secs);
        t.spawned(Role::Main, pid + 1);
        assert_eq!(t.state(), "running");
    }

    /// systemd zeroes `NRestarts` when a start or restart job starts the service, not on an
    /// automatic restart or a start of a service already running (`tests/differential/
    /// nrestarts.case`, #45; a start the start limit refuses leaves it too, see
    /// `automatic_restarts_count_against_the_start_limit`).
    #[test]
    fn start_and_restart_jobs_zero_nrestarts() {
        let mut t = service("ExecStart=/bin/main\nRestart=on-failure\nStartLimitInterval=0\n");
        t.up(100);
        restart_on_its_own(&mut t, 100, 1.0);
        restart_on_its_own(&mut t, 101, 2.0);
        assert_eq!(t.service.restarts(), 2);
        // Already running: nothing starts, the count stays.
        assert_eq!(t.start(), ["job Done"]);
        assert_eq!(t.service.restarts(), 2);
        // A restart's stop keeps it, its start zeroes it.
        t.restart();
        t.killed(102, 15);
        t.gone();
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.restarts(), 2);
        t.start();
        assert_eq!(t.service.restarts(), 0);
        t.spawned(Role::Main, 103);
        restart_on_its_own(&mut t, 103, 3.0);
        assert_eq!(t.service.restarts(), 1);
        // A stop keeps it, the next start zeroes it.
        t.stop();
        t.killed(104, 15);
        t.gone();
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.restarts(), 1);
        t.start();
        assert_eq!(t.service.restarts(), 0);
        t.spawned(Role::Main, 105);
        restart_on_its_own(&mut t, 105, 4.0);
        // A start that waits for the service to stop on its own zeroes it once it starts, after
        // passing through inactive.
        t.exit(106, 0);
        assert_eq!(t.state(), "stop-sigterm");
        t.start();
        assert_eq!(t.service.restarts(), 1);
        assert_eq!(t.service.take_passed_down(), None);
        t.gone();
        assert_eq!(t.state(), "start");
        assert_eq!(t.service.restarts(), 0);
        assert_eq!(t.service.take_passed_down(), Some(ActiveState::Inactive));
        assert_eq!(t.service.take_passed_down(), None);
    }

    /// A restart's stop half ends inactive, or failed if the stop fails, with the job done either
    /// way; its start half starts afresh.
    #[test]
    fn a_restart_stops_to_inactive_or_failed() {
        let mut t = service("ExecStart=/bin/main\nExecStop=/bin/stop\n");
        t.up(100);
        t.restart();
        t.spawned(Role::Control, 101);
        t.exit(101, 0);
        t.killed(100, 15);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.take_passed_down(), None);
        t.start();
        t.spawned(Role::Main, 102);
        t.restart();
        t.spawned(Role::Control, 103);
        t.exit(103, 1);
        t.killed(102, 15);
        assert_eq!(t.gone(), ["timer off", "job Done"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::ExitCode);
        t.start();
        assert_eq!(t.state(), "start");
        assert_eq!(t.service.result(), ServiceResult::Success);
        // A plain stop goes down for real: nothing passed.
        t.spawned(Role::Main, 104);
        t.stop();
        t.spawned(Role::Control, 105);
        t.exit(105, 0);
        t.killed(104, 15);
        t.gone();
        assert_eq!(t.state(), "dead");
        assert_eq!(t.service.take_passed_down(), None);
    }

    #[test]
    fn runtime_max_stops_a_service_that_runs_too_long() {
        let mut t = service("ExecStart=/bin/main\nExecStop=/bin/stop\nExecReload=/bin/reload\nRuntimeMaxSec=30\nTimeoutStartSec=10\nNotifyAccess=main\nRestart=on-failure\n");
        t.start();
        // From when it runs.
        t.at(2.0);
        assert_eq!(
            t.spawned(Role::Main, 100),
            ["timer off", "job Done", "timer 32"]
        );
        // A reload has its own timeout, and doesn't put the limit off.
        t.at(5.0);
        assert_eq!(t.reload(), ["timer 15", "spawn control /bin/reload"]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0), ["timer 32", "job Done"]);
        // EXTEND_TIMEOUT_USEC= extends it from now.
        t.at(20.0);
        assert_eq!(t.notify(100, "EXTEND_TIMEOUT_USEC=40000000"), ["timer 60"]);
        assert_eq!(t.timer(32.0), [] as [String; 0]);
        let stopping = t.timer(60.0);
        assert!(
            stopping.contains(&"spawn control /bin/stop".to_string()),
            "{stopping:?}"
        );
        assert_eq!(t.state(), "stop");
        assert_eq!(t.service.result(), ServiceResult::Timeout);
        // A timeout is a failure: `Restart=on-failure` restarts it.
        t.spawned(Role::Control, 102);
        t.exit(102, 0);
        t.killed(100, 15);
        t.gone();
        assert_eq!(t.state(), "auto-restart");

        // Type=oneshot has none.
        let mut t =
            service("Type=oneshot\nRemainAfterExit=yes\nExecStart=/bin/setup\nRuntimeMaxSec=1\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.exit(100, 0), ["job Done"]);
        assert_eq!(t.state(), "exited");
        assert_eq!(t.timer(5.0), [] as [String; 0]);
        // Without it, a running service has no timer.
        let mut t = service("ExecStart=/bin/main\n");
        t.start();
        assert_eq!(t.spawned(Role::Main, 100), ["timer off", "job Done"]);
    }

    #[test]
    fn fd_store_messages_become_store_actions_for_senders_that_may_notify() {
        let mut t = service("Type=notify\nExecStart=/bin/main\nFileDescriptorStoreMax=4\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.notify(100, "FDSTORE=1"), ["fd store stored"]);
        assert_eq!(t.notify(100, "FDSTORE=1\nFDNAME=db"), ["fd store db"]);
        assert_eq!(
            t.notify(100, "FDSTORE=1\nFDNAME=db\nFDPOLL=0"),
            ["fd store db (no poll)"]
        );
        // An invalid name is ignored: the descriptor is called `stored`.
        assert_eq!(t.notify(100, "FDSTORE=1\nFDNAME=a:b"), ["fd store stored"]);
        assert_eq!(
            t.notify(100, "FDSTOREREMOVE=1\nFDNAME=db"),
            ["fd remove db"]
        );
        // Removal needs a valid name; a store flag needs the value 1.
        assert_eq!(t.notify(100, "FDSTOREREMOVE=1"), [] as [String; 0]);
        assert_eq!(
            t.notify(100, "FDSTOREREMOVE=1\nFDNAME=a:b"),
            [] as [String; 0]
        );
        assert_eq!(t.notify(100, "FDSTORE=0"), [] as [String; 0]);
        assert_eq!(
            t.notify(100, "FDSTORE=1\nFDSTOREREMOVE=1\nFDNAME=x"),
            ["fd store x", "fd remove x"]
        );
        // NotifyAccess=main: another process of the service isn't heard.
        assert_eq!(t.notify(150, "FDSTORE=1"), [] as [String; 0]);

        // No limit, nothing to store.
        let mut t = service("Type=notify\nExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(t.notify(100, "FDSTORE=1"), [] as [String; 0]);
    }

    /// Whether going down some way released the store, for `FileDescriptorStorePreserve=`
    /// `preserve`: on a stop, a restart, a crash that `Restart=on-failure` restarts, and a stop
    /// while that restart waits.
    fn releases(preserve: &str) -> [bool; 4] {
        let settings = |extra: &str| {
            format!(
                "ExecStart=/bin/main\nFileDescriptorStoreMax=2\nFileDescriptorStorePreserve={preserve}\n{extra}"
            )
        };
        let released = |actions: Vec<String>| actions.iter().any(|a| a == "fd release");
        let mut seen = Vec::new();
        for how in 0..4 {
            let mut t = service(&settings(if how >= 2 {
                "Restart=on-failure\n"
            } else {
                ""
            }));
            t.start();
            t.spawned(Role::Main, 100);
            let mut actions = Vec::new();
            match how {
                0 => {
                    actions.extend(t.stop());
                    actions.extend(t.exit(100, 0));
                    actions.extend(t.gone());
                    assert_eq!(t.state(), "dead");
                }
                1 => {
                    let a = t.service.restart(t.now);
                    actions.extend(t.show(a));
                    actions.extend(t.exit(100, 0));
                    actions.extend(t.gone());
                    assert_eq!(t.state(), "dead");
                    actions.extend(t.start());
                    assert_eq!(t.state(), "start");
                }
                _ => {
                    actions.extend(t.exit(100, 1));
                    actions.extend(t.gone());
                    assert_eq!(t.state(), "auto-restart");
                    if how == 3 {
                        actions.extend(t.stop());
                        assert_eq!(t.state(), "dead");
                    }
                }
            }
            seen.push(released(actions));
        }
        [seen[0], seen[1], seen[2], seen[3]]
    }

    #[test]
    fn a_restart_keeps_the_store_for_its_start_half_and_lets_go_of_it_without_one() {
        let released = |actions: &[String]| actions.iter().any(|a| a == "fd release");
        let down = |extra: &str| {
            let mut t = service(&format!(
                "ExecStart=/bin/main\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n{extra}"
            ));
            t.up(100);
            let mut actions = Vec::new();
            if extra.is_empty() {
                let a = t.service.restart(t.now);
                actions.extend(t.show(a));
                actions.extend(t.exit(100, 0));
                actions.extend(t.gone());
            } else {
                // Waiting to restart on its own when the restart comes.
                actions.extend(t.exit(100, 1));
                actions.extend(t.gone());
                assert_eq!(t.state(), "auto-restart");
                let a = t.service.restart(t.now);
                actions.extend(t.show(a));
            }
            assert_eq!(t.state(), "dead");
            assert!(!released(&actions), "{actions:?}");
            t
        };
        for extra in ["", "Restart=on-failure\n"] {
            // The start half starts it: kept.
            let mut t = down(extra);
            assert!(!released(&t.start()));
            // The start half never comes (ruled out, failed by a dependency, timed out): let go.
            let mut t = down(extra);
            let a = t.service.drop_restart();
            assert_eq!(t.show(a), ["fd release"]);
            let a = t.service.drop_restart();
            assert_eq!(t.show(a), [] as [String; 0]);
            // A stop job takes its place: let go.
            let mut t = down(extra);
            assert!(released(&t.stop()));
            // Abandoned while stopping (the job timed out): it stops as a plain stop does.
            let mut t = service(
                "ExecStart=/bin/main\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n",
            );
            t.up(100);
            let a = t.service.restart(t.now);
            t.show(a);
            t.service.abandon_job();
            let mut actions = t.exit(100, 0);
            actions.extend(t.gone());
            assert!(released(&actions), "{actions:?}");
        }
        // A stop during the stop half: released once, when it is down.
        let mut t = service(
            "ExecStart=/bin/main\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n",
        );
        t.up(100);
        let a = t.service.restart(t.now);
        t.show(a);
        let mut actions = t.stop();
        assert!(!released(&actions), "{actions:?}");
        actions.extend(t.exit(100, 0));
        actions.extend(t.gone());
        let count = actions.iter().filter(|a| *a == "fd release").count();
        assert_eq!(count, 1, "{actions:?}");
        // Not restarting: nothing to let go of.
        let mut t = service(
            "ExecStart=/bin/main\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n",
        );
        let a = t.service.drop_restart();
        assert_eq!(t.show(a), [] as [String; 0]);
    }

    #[test]
    fn the_store_is_released_as_the_preserve_mode_says() {
        // Stop, restart job, automatic restart, stop during an automatic restart's wait.
        assert_eq!(releases("no"), [true, true, true, true]);
        assert_eq!(releases("restart"), [true, false, false, true]);
        assert_eq!(releases("yes"), [false, false, false, false]);
    }

    #[test]
    fn a_failure_releases_the_store_unless_preserve_is_yes_and_so_does_a_refused_start() {
        let run = |preserve: &str| {
            let mut t = service(&format!(
                "ExecStart=/bin/main\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve={preserve}\n"
            ));
            t.start();
            t.spawned(Role::Main, 100);
            let mut actions = t.exit(100, 1);
            actions.extend(t.gone());
            assert_eq!(t.state(), "failed");
            actions.iter().any(|a| a == "fd release")
        };
        assert!(run("restart"));
        assert!(run("no"));
        assert!(!run("yes"));

        // A restart refused by the start limit is a failure too, whatever the mode.
        let settings = |preserve: &str| {
            format!("ExecStart=/bin/main\nRestart=always\nStartLimitBurst=1\nStartLimitInterval=10\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve={preserve}\n")
        };
        for (preserve, released) in [("restart", true), ("yes", false)] {
            let mut t = service(&settings(preserve));
            t.start();
            t.spawned(Role::Main, 100);
            t.exit(100, 1);
            t.gone();
            assert_eq!(t.state(), "auto-restart");
            assert_eq!(
                t.timer(0.2).iter().any(|a| a == "fd release"),
                released,
                "{preserve}"
            );
            assert_eq!(t.state(), "failed");
        }
    }

    #[test]
    fn a_service_without_a_store_never_asks_to_release_one() {
        let mut t = service("ExecStart=/bin/main\n");
        t.start();
        t.spawned(Role::Main, 100);
        let mut actions = t.stop();
        actions.extend(t.exit(100, 0));
        actions.extend(t.gone());
        assert!(!actions.iter().any(|a| a.starts_with("fd ")), "{actions:?}");
    }

    // ---- The watchdog.

    /// A running `Type=simple` service with `settings` (and a main process 100) at time 0.
    fn watched(settings: &str) -> T {
        let mut t = service(&format!("ExecStart=/bin/main\n{settings}"));
        t.start();
        t.spawned(Role::Main, 100);
        t
    }

    #[test]
    fn the_watchdog_starts_with_the_service_and_a_ping_starts_it_over() {
        let mut t = service("ExecStart=/bin/main\nWatchdogSec=2\n");
        assert_eq!(t.service.watchdog(), Some(Duration::from_secs(2)));
        assert_eq!(t.start(), ["timer 90", "spawn main /bin/main (fork)"]);
        // It runs from the start-post state, so the start timeout is no longer the next one.
        assert_eq!(t.spawned(Role::Main, 100), ["timer 2", "job Done"]);
        assert_eq!(t.state(), "running");
        // From the service's own pid, which `WatchdogSec=` makes `NotifyAccess=main`.
        t.at(1.5);
        assert_eq!(t.notify(150, "WATCHDOG=1"), [] as [String; 0]);
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 3.5"]);
        t.at(2.0);
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 4"]);
        // The first deadline passing early changes nothing, nor does any timer before the next.
        assert_eq!(t.timer(2.5), [] as [String; 0]);
        assert_eq!(t.state(), "running");
        assert_eq!(t.service.result(), ServiceResult::Success);
    }

    #[test]
    fn a_missed_watchdog_kills_the_service_with_the_watchdog_signal_and_fails_it() {
        let mut t = watched("WatchdogSec=2\nTimeoutAbortSec=5\nTimeoutStopSec=30\nExecStop=/bin/stop\nExecStopPost=/bin/post\n");
        // No `ExecStop=`: the signal goes out at once, and `TimeoutAbortSec=` runs.
        assert_eq!(t.timer(2.0), ["kill All 6", "kill All 18", "timer 7"]);
        assert_eq!(t.state(), "stop-watchdog");
        assert_eq!(t.service.active_state(), ActiveState::Deactivating);
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
        assert_eq!(t.service.result().as_str(), "watchdog");
        // Once it is gone `ExecStopPost=` runs, and the result stays.
        assert_eq!(t.killed(100, 6), [] as [String; 0]);
        assert_eq!(t.gone(), ["timer 32", "spawn control /bin/post"]);
        assert_eq!(t.state(), "stop-post");
        t.spawned(Role::Control, 101);
        // Whatever the stop-post command left is signalled before the service is down.
        assert_eq!(t.exit(101, 0), ["kill All 15", "kill All 18"]);
        assert_eq!(t.state(), "final-sigterm");
        assert_eq!(t.gone(), ["timer off"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn a_service_that_ignores_the_watchdog_signal_is_killed_when_the_abort_timeout_ends() {
        let mut t = watched("WatchdogSec=1\nTimeoutAbortSec=3\nWatchdogSignal=SIGTERM\n");
        assert_eq!(t.timer(1.0), ["kill All 15", "kill All 18", "timer 4"]);
        assert_eq!(t.timer(3.9), [] as [String; 0]);
        assert_eq!(t.timer(4.0), ["kill All 9", "timer 94"]);
        assert_eq!(t.state(), "stop-sigkill");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
        // Without `SendSIGKILL=` it goes on to stop-post instead.
        let mut t = watched("WatchdogSec=1\nTimeoutAbortSec=3\nSendSIGKILL=no\n");
        t.timer(1.0);
        assert_eq!(t.timer(4.0), ["kill All 15", "kill All 18", "timer 94"]);
        assert_eq!(t.state(), "final-sigterm");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn the_watchdog_signal_and_the_abort_timeout_default_as_systemd_does() {
        let mut t = watched("WatchdogSec=1\nTimeoutStopSec=7\n");
        assert_eq!(t.timer(1.0), ["kill All 6", "kill All 18", "timer 8"]);
        let mut t = watched("WatchdogSec=1\nTimeoutStopSec=7\nTimeoutAbortSec=infinity\n");
        // No timeout to wait for: the one the watchdog had is gone, and none comes.
        assert_eq!(t.timer(1.0), ["kill All 6", "kill All 18"]);
        assert_eq!(t.timer(1000.0), [] as [String; 0]);
        assert_eq!(t.state(), "stop-watchdog");
    }

    #[test]
    fn a_watchdog_stop_signals_what_kill_mode_says() {
        let mut t = watched("WatchdogSec=1\nKillMode=process\nSendSIGHUP=yes\n");
        t.spawned(Role::Control, 101);
        assert_eq!(
            t.timer(1.0),
            [
                "kill Main 6",
                "kill Main 18",
                "kill Main 1",
                "kill Control 6",
                "kill Control 18",
                "kill Control 1",
                "timer 91"
            ]
        );
        // `mixed`: the main process first, then the rest when it is gone.
        let mut t = watched("WatchdogSec=1\nKillMode=mixed\n");
        assert_eq!(t.timer(1.0), ["kill Main 6", "kill Main 18", "timer 91"]);
        t.spawned(Role::Control, 101);
        assert_eq!(t.killed(100, 6), ["kill All 9"]);
        assert_eq!(t.state(), "stop-sigkill");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn a_watchdog_stop_goes_on_to_stop_post_whichever_way_the_processes_end() {
        let mut t = watched("WatchdogSec=1\n");
        t.timer(1.0);
        t.killed(100, 6);
        t.gone();
        assert_eq!(t.state(), "failed");
        // `KillMode=none` signals nothing and doesn't wait.
        let mut t = watched("WatchdogSec=1\nKillMode=none\n");
        assert_eq!(t.timer(1.0), [] as [String; 0]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn restart_treats_a_watchdog_failure_as_the_table_says() {
        for (restart, restarts) in [
            ("no", false),
            ("on-success", false),
            ("on-abort", false),
            ("on-failure", true),
            ("on-abnormal", true),
            ("on-watchdog", true),
            ("always", true),
        ] {
            let mut t = watched(&format!("WatchdogSec=1\nRestart={restart}\nRestartSec=2\n"));
            t.timer(1.0);
            t.killed(100, 6);
            t.gone();
            assert_eq!(
                t.state(),
                if restarts { "auto-restart" } else { "failed" },
                "{restart}"
            );
            assert_eq!(t.service.result(), ServiceResult::Watchdog, "{restart}");
        }
        // And the next run is a new one: the result and the watchdog start afresh.
        let mut t = watched("WatchdogSec=1\nRestart=on-watchdog\nRestartSec=2\n");
        t.timer(1.0);
        t.killed(100, 6);
        t.gone();
        t.timer(3.0);
        assert_eq!(t.service.restarts(), 1);
        assert_eq!(t.service.result(), ServiceResult::Success);
        t.spawned(Role::Main, 110);
        assert_eq!(t.state(), "running");
        assert_eq!(t.timer(4.0)[..1], ["kill All 6"]);
    }

    #[test]
    fn a_restart_prevent_status_still_holds_back_a_restart_after_the_watchdog() {
        let mut t = watched("WatchdogSec=1\nRestart=always\nRestartPreventExitStatus=SIGABRT\n");
        t.timer(1.0);
        t.killed(100, 6);
        t.gone();
        assert_eq!(t.state(), "failed");
    }

    #[test]
    fn the_watchdog_trigger_needs_no_watchdog_and_skips_exec_stop() {
        let mut t = watched("NotifyAccess=main\nExecStop=/bin/stop\nExecStopPost=/bin/post\n");
        assert_eq!(t.service.watchdog(), None);
        assert_eq!(t.service.config().notify_access, NotifyAccess::Main);
        // Only from who may notify.
        assert_eq!(t.notify(150, "WATCHDOG=trigger"), [] as [String; 0]);
        assert_eq!(
            t.notify(100, "WATCHDOG=trigger"),
            ["kill All 6", "kill All 18", "timer 90"]
        );
        assert_eq!(t.state(), "stop-watchdog");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
        // In the stop that follows, nothing more is heard of the watchdog.
        assert_eq!(t.notify(100, "WATCHDOG=trigger"), [] as [String; 0]);
        assert_eq!(
            t.notify(100, "WATCHDOG=1\nWATCHDOG_USEC=1000"),
            [] as [String; 0]
        );
        assert_eq!(t.service.watchdog(), None);
    }

    #[test]
    fn a_trigger_that_comes_with_ready_or_a_ping_still_triggers() {
        let mut t = service("Type=notify\nExecStart=/bin/main\nWatchdogSec=5\n");
        t.start();
        t.spawned(Role::Main, 100);
        assert_eq!(
            t.notify(100, "READY=1\nWATCHDOG=trigger"),
            [
                "timer 5",
                "job Done",
                "kill All 6",
                "kill All 18",
                "timer 90"
            ]
        );
        assert_eq!(t.state(), "stop-watchdog");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn a_new_watchdog_usec_replaces_the_interval_from_now_and_zero_turns_it_off() {
        let mut t = watched("WatchdogSec=2\n");
        t.at(1.0);
        assert_eq!(t.notify(100, "WATCHDOG_USEC=5000000"), ["timer 6"]);
        assert_eq!(t.service.watchdog(), Some(Duration::from_secs(5)));
        // The same again changes nothing; a shorter one pulls the deadline in.
        assert_eq!(t.notify(100, "WATCHDOG_USEC=5000000"), [] as [String; 0]);
        t.at(2.0);
        assert_eq!(t.notify(100, "WATCHDOG_USEC=1500000"), ["timer 3.5"]);
        // `0` and systemd's `infinity` disable it, `WATCHDOG=1` has nothing to start over, and
        // the deadline is no longer there.
        t.at(3.0);
        assert_eq!(t.notify(100, "WATCHDOG_USEC=0"), ["timer off"]);
        assert_eq!(t.service.watchdog(), None);
        assert_eq!(t.notify(100, "WATCHDOG=1"), [] as [String; 0]);
        assert_eq!(t.timer(100.0), [] as [String; 0]);
        assert_eq!(t.notify(100, "WATCHDOG_USEC=2000000"), ["timer 102"]);
        assert_eq!(
            t.notify(100, "WATCHDOG_USEC=18446744073709551615"),
            ["timer off"]
        );
        // Not a number of microseconds: ignored.
        assert_eq!(t.notify(100, "WATCHDOG_USEC=infinity"), [] as [String; 0]);
        assert_eq!(t.service.watchdog(), None);
    }

    #[test]
    fn watchdog_usec_arms_a_service_with_no_watchdog_and_lasts_until_the_next_start() {
        let mut t = watched("NotifyAccess=main\nRestart=always\nRestartSec=1\n");
        t.at(1.0);
        assert_eq!(t.notify(100, "WATCHDOG_USEC=1500000"), ["timer 2.5"]);
        assert_eq!(t.timer(2.5)[..1], ["kill All 6"]);
        t.killed(100, 6);
        t.gone();
        assert_eq!(t.state(), "auto-restart");
        // The service starts over with none.
        t.timer(3.6);
        assert_eq!(t.service.watchdog(), None);
        t.spawned(Role::Main, 101);
        assert_eq!(t.state(), "running");
        assert_eq!(t.timer(100.0), [] as [String; 0]);
    }

    #[test]
    fn a_notify_service_has_no_watchdog_until_it_is_ready_unless_it_pings() {
        let mut t =
            service("Type=notify\nExecStart=/bin/main\nWatchdogSec=2\nTimeoutStartSec=30\n");
        assert_eq!(t.start(), ["timer 30", "spawn main /bin/main"]);
        t.spawned(Role::Main, 100);
        assert_eq!(t.timer(2.5), [] as [String; 0]);
        assert_eq!(t.state(), "start");
        t.at(5.0);
        assert_eq!(t.notify(100, "READY=1"), ["timer 7", "job Done"]);
        assert_eq!(t.state(), "running");

        // A ping while starting arms it, as it does in systemd; READY=1 starts it over.
        let mut t =
            service("Type=notify\nExecStart=/bin/main\nWatchdogSec=2\nTimeoutStartSec=30\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.at(1.0);
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 3"]);
        t.at(2.0);
        assert_eq!(t.notify(100, "READY=1"), ["timer 4", "job Done"]);
        // And a ping that is late fails the start, whose job fails with the service.
        let mut t =
            service("Type=notify\nExecStart=/bin/main\nWatchdogSec=2\nTimeoutStartSec=30\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.at(1.0);
        t.notify(100, "WATCHDOG=1");
        assert_eq!(t.timer(3.0)[..2], ["kill All 6", "kill All 18"]);
        t.killed(100, 6);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn the_watchdog_runs_during_exec_start_post_and_fails_the_start() {
        let mut t = service("ExecStart=/bin/main\nExecStartPost=/bin/post\nExecStartPost=/bin/never\nWatchdogSec=2\n");
        t.start();
        assert_eq!(
            t.spawned(Role::Main, 100),
            ["timer 2", "spawn control /bin/post"]
        );
        t.spawned(Role::Control, 101);
        assert_eq!(t.state(), "start-post");
        // The commands left aren't run, even if the one running ends well.
        assert_eq!(t.timer(2.0)[..2], ["kill All 6", "kill All 18"]);
        assert_eq!(t.exit(101, 0), [] as [String; 0]);
        t.killed(100, 6);
        assert_eq!(t.gone(), ["timer off", "job Failed"]);
        assert_eq!(t.state(), "failed");
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
    }

    #[test]
    fn the_watchdog_is_off_while_stopping_and_does_not_come_back_with_a_restart_job() {
        let mut t = watched("WatchdogSec=2\nExecStop=/bin/stop\nExecStopPost=/bin/post\n");
        // Stopping, the watchdog's deadline goes and the stop's own comes.
        assert_eq!(t.stop(), ["timer 90", "spawn control /bin/stop"]);
        assert_eq!(t.timer(10.0), [] as [String; 0]);
        assert_eq!(t.state(), "stop");
        t.spawned(Role::Control, 101);
        assert_eq!(t.exit(101, 0)[0], "kill All 15");
        t.killed(100, 15);
        t.gone();
        assert_eq!(t.state(), "stop-post");
        assert_eq!(t.service.result(), ServiceResult::Success);
        // A pinged `WATCHDOG=1` in a state with no watchdog does nothing either.
        assert_eq!(t.notify(100, "WATCHDOG=1"), [] as [String; 0]);
    }

    #[test]
    fn the_watchdog_is_off_in_an_exited_service() {
        let mut t = watched("WatchdogSec=2\nRemainAfterExit=yes\n");
        assert_eq!(t.exit(100, 0), ["timer off"]);
        assert_eq!(t.state(), "exited");
        assert_eq!(t.timer(10.0), [] as [String; 0]);
        assert_eq!(t.service.result(), ServiceResult::Success);
    }

    #[test]
    fn the_watchdog_and_the_runtime_limit_share_the_timer() {
        let mut t = watched("WatchdogSec=2\nRuntimeMaxSec=10\n");
        // The earlier of the two is the timer.
        t.at(1.0);
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 3"]);
        t.at(8.5);
        // 10.5 is past the runtime limit, which is the timer from here on...
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 10"]);
        t.at(9.0);
        assert_eq!(t.notify(100, "WATCHDOG=1"), [] as [String; 0]);
        // ...and the one that fires: this is the runtime limit, a timeout, and no watchdog.
        assert_eq!(t.timer(10.0)[..2], ["kill All 15", "kill All 18"]);
        assert_eq!(t.service.result(), ServiceResult::Timeout);
        assert_eq!(t.state(), "stop-sigterm");
    }

    #[test]
    fn a_reload_does_not_start_the_watchdog_over_and_a_late_one_leaves_it_running() {
        let mut t = watched("WatchdogSec=10\nExecReload=/bin/reload\nTimeoutStartSec=3\n");
        t.at(1.0);
        assert_eq!(t.reload(), ["timer 4", "spawn control /bin/reload"]);
        assert_eq!(t.state(), "reload");
        t.spawned(Role::Control, 101);
        // The reload is late: it fails, and the watchdog's deadline is the timer again.
        let late = t.timer(4.0);
        assert_eq!(late, ["kill Process(101) 15", "timer 10", "job Failed"]);
        assert_eq!(t.state(), "running");
        // The watchdog went on from the start of the service, not from the reload.
        assert_eq!(t.timer(10.0)[..2], ["kill All 6", "kill All 18"]);
    }

    #[test]
    fn a_watchdog_that_runs_out_during_a_reload_ends_the_reload_and_the_service() {
        let mut t = watched("WatchdogSec=2\nExecReload=/bin/reload\n");
        t.at(1.0);
        t.reload();
        t.spawned(Role::Control, 101);
        // The reload job ends as the watchdog fires, failed.
        assert_eq!(
            t.timer(2.0),
            ["job Failed", "kill All 6", "kill All 18", "timer 92"]
        );
        assert_eq!(t.state(), "stop-watchdog");
        assert_eq!(t.service.active_state(), ActiveState::Deactivating);
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
        // The reload command's exit is of no more interest, and the stop has no job to end.
        assert_eq!(t.exit(101, 0), [] as [String; 0]);
        assert_eq!(t.killed(100, 6), [] as [String; 0]);
        assert_eq!(t.gone(), ["timer off"]);
        assert_eq!(t.state(), "failed");
    }

    #[test]
    fn a_ping_during_a_reload_that_the_service_began_itself_starts_the_watchdog_over() {
        let mut t = service("Type=notify\nExecStart=/bin/main\nWatchdogSec=2\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.notify(100, "READY=1");
        t.at(1.0);
        t.notify(100, "RELOADING=1");
        assert_eq!(t.state(), "reload-notify");
        assert_eq!(t.service.active_state(), ActiveState::Reloading);
        // The reload's own deadline is the start timeout's, 90s: the watchdog's is the timer.
        assert_eq!(t.notify(100, "WATCHDOG=1"), ["timer 3"]);
        assert_eq!(t.timer(2.5), [] as [String; 0]);
        assert_eq!(t.timer(3.0)[..2], ["kill All 6", "kill All 18"]);
    }

    #[test]
    fn deadlines_that_come_together_are_handled_one_at_a_time() {
        // The watchdog first: it is a stop of its own, whose timeout starts from now.
        let mut t = watched("WatchdogSec=2\nRuntimeMaxSec=2\n");
        assert_eq!(t.timer(2.0), ["kill All 6", "kill All 18", "timer 92"]);
        assert_eq!(t.service.result(), ServiceResult::Watchdog);
        assert_eq!(t.state(), "stop-watchdog");
        // A deadline that goes before the watchdog's leaves the watchdog's timer in place.
        let mut t = watched("WatchdogSec=10\nRuntimeMaxSec=2\n");
        let a = t.timer(2.0);
        assert_eq!(a[..2], ["kill All 15", "kill All 18"]);
        assert_eq!(t.service.result(), ServiceResult::Timeout);
        // And one that fires with the watchdog still to come, in a state the watchdog runs in,
        // sends the watchdog's again.
        let mut t =
            service("Type=notify\nExecStart=/bin/main\nWatchdogSec=10\nTimeoutStartSec=3\n");
        t.start();
        t.spawned(Role::Main, 100);
        t.notify(100, "WATCHDOG=1");
        assert_eq!(t.timer(3.0)[..2], ["kill All 15", "kill All 18"]);
        assert_eq!(t.service.result(), ServiceResult::Timeout);
    }
}
