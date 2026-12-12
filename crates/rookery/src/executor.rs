//! The executor's core: runs the jobs [`crate::job::Transaction`]s plan, in their order, by unit
//! type, driving each service's [`crate::lifecycle::Service`]. Like the lifecycle it does no I/O:
//! the caller feeds it what happened and carries out the [`Effect`]s it returns.
//! [`crate::runner::Runner`] is the caller that spawns, tracks, signals and waits.
//!
//! What a job does depends on the unit's type. The stand-in runs services, targets and slices
//! (`docs/design/systemd-standin.md`, "Units: phase 1"); for the rest the maintainer decided on #129:
//!
//! | Type | Start job | Stop job |
//! | --- | --- | --- |
//! | `.service` | the lifecycle's start, after `Condition*=`/`Assert*=` | the lifecycle's stop |
//! | `.target`, `.slice` | active at once, after `Condition*=`/`Assert*=` (slices do nothing else) | inactive at once |
//! | `.socket`, `.mount`, `.device` | counted as active at once: the container provides mounts and devices, and sockets do no socket activation yet | inactive at once (bookkeeping only) |
//! | `.timer`, `.path`, and anything else (`.automount`, `.swap`, `.scope` from a file) | skipped: done at once, the unit stays inactive, a notice is logged once per unit | done at once |
//!
//! A skipped job finishes as done, so a `Requires=` on a timer doesn't fail what requires it. For
//! the same reason a `Requisite=` check passes on every type in the last two rows, started or not.
//!
//! The rules for jobs, from `systemd.unit(5)`, and what the man page leaves open:
//!
//! - One job per unit. A new job of the same kind joins the queued one; one of the other kind
//!   replaces a job still waiting (which ends `canceled`), and a stop replaces a running start
//!   (cancelling it, as the lifecycle does). A start that arrives while a stop runs waits for the
//!   stop to finish, and so does one that arrives while a service stops on its own (its main
//!   process gone, `ExecStopPost=` running, no job). One that arrives during an automatic restart
//!   ends with that restart.
//! - A job waits while a job it is ordered after is queued or running. The order is worked out
//!   from `After=`/`Before=` between the units of all queued jobs, by the planner's rule (starts in
//!   that order, stops in the reverse, a stop before a start), so jobs of different transactions
//!   are ordered too. Jobs of a transaction planned with `ignore-dependencies` neither wait nor are
//!   waited for. Should the queued jobs ever wait on each other in a cycle, the first of them by
//!   unit name runs anyway, with a notice.
//! - When a start (or a `Requisite=` check) fails, the queued start jobs of the units that
//!   `Requires=`, `BindsTo=` or `Requisite=` it *and* are ordered after it end with `dependency`,
//!   and so on down the chain (`systemd.unit(5)`, `Requires=`). Without the ordering they run.
//! - A failed `Condition*=` finishes a start as done with the unit left inactive; a failed
//!   `Assert*=` fails it. Conditions are checked on services, targets and slices.
//! - A unit's `$INVOCATION_ID` is new each time it starts: [`Effect::NewInvocation`] comes before
//!   the first spawn of each activation, automatic restarts included.
//!
//! - The other job types act on the unit's state when they run, not when they were queued. A unit
//!   that is inactive, failed or stopping counts as down. `restart` stops a unit that is up and
//!   starts it again as one job with one result (a service goes from stopping straight to
//!   starting, never through inactive); on a unit that is down it is a start. `try-restart` is a
//!   restart on a unit that is up and done at once on one that is down. `reload` runs the
//!   lifecycle's reload on a service that is up, is done at once on a target or another unit that
//!   runs nothing, and ends `skipped`, with a log line, on a unit no longer up. `try-reload` is a
//!   reload on a unit that is up and done otherwise; `reload-or-restart` reloads a unit that is
//!   active or reloading and is a start otherwise (joining a start under way, or starting a
//!   service waiting to restart on its own), as systemd's collapse to start or reload. A restart checks `Condition*=`/`Assert*=` before it stops: if
//!   the start is ruled out the unit is still stopped, and the job ends done (condition) or failed
//!   (assert).
//! - A job on a unit that already has one merges with it when it is still waiting (a start and a
//!   reload become `reload-or-restart`, [`crate::job::JobType::merge`]), joins it when it runs and
//!   the merge adds nothing, and otherwise waits behind it. A stop replaces any other job. A
//!   `Requisite=` check merged into a job that doesn't start the unit (a try-restart, a reload)
//!   stays with it: the job fails, failing what needs the unit, if the unit isn't up when it runs.
//! - `JobTimeoutSec=` runs from when a job is queued, `JobRunningTimeoutSec=` from when it starts
//!   running ([`crate::limits::JobTimeouts`]). When one expires the job ends `timeout` and the
//!   unit is left as it is (`systemd.unit(5)`): a service carries on with whatever it was doing,
//!   so a restart that times out while stopping leaves the unit stopped. `0` means no timeout.
//!
//! Not here yet: what happens to other units when one stops or fails on its own (`BindsTo=` and
//! `PartOf=` propagation, `OnFailure=`, `OnSuccess=`, `Upholds=`, `StopWhenUnneeded=`),
//! `JobTimeoutAction=` and `StartLimitAction=` other than `none`, and the watchdog. Start limits
//! and `RuntimeMaxSec=` are the lifecycle's ([`crate::lifecycle`]); a start a condition rules out
//! never reaches it, so it isn't counted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Instant;

use crate::condition::{self, Host, Outcome};
use crate::exec::StopFacts;
use crate::graph::{DependencyGraph, DependencyKind};
use crate::job::{JobType, Snapshot, Transaction};
use crate::lifecycle::{self, ActiveState, Role, Service, SubState, Target};
use crate::limits::JobTimeouts;
use crate::loader::LoadState;
use crate::name::{UnitName, UnitType};
use crate::notify::Notification;
use crate::options;
use crate::service::{can_reload, ExecCommand, ServiceConfig};
use crate::specifier::SpecContext;

/// How a job ended, named as `JobRemoved` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobResult {
    Done,
    Failed,
    /// Replaced by another job for the unit.
    Canceled,
    /// A unit it needs, and is ordered after, failed to start.
    Dependency,
    /// `JobTimeoutSec=` or `JobRunningTimeoutSec=` passed; the unit was left as it was.
    Timeout,
    /// It didn't apply to the unit's state when it ran: a reload of a unit that wasn't up.
    Skipped,
}

impl JobResult {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobResult::Done => "done",
            JobResult::Failed => "failed",
            JobResult::Canceled => "canceled",
            JobResult::Dependency => "dependency",
            JobResult::Timeout => "timeout",
            JobResult::Skipped => "skipped",
        }
    }
}

impl fmt::Display for JobResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A queued or running job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInfo {
    pub id: u32,
    pub unit: UnitName,
    pub ty: JobType,
}

/// What to signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KillTarget {
    Pid(u32),
    /// Every process tracked for the unit.
    Unit,
}

/// What the caller is to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Give the unit a new `$INVOCATION_ID` before spawning anything else for it.
    NewInvocation {
        unit: UnitName,
    },
    /// Run `command` for the unit and report back with [`Executor::spawned`] or
    /// [`Executor::spawn_failed`]. `main_pid` is the control process's `$MAINPID`, `stop` the
    /// facts for a stop command's environment.
    Spawn {
        unit: UnitName,
        command: ExecCommand,
        role: Role,
        main_pid: Option<u32>,
        stop: Option<StopFacts>,
    },
    Kill {
        unit: UnitName,
        target: KillTarget,
        signal: i32,
    },
    /// Call [`Executor::timer`] for the unit at this time, replacing any earlier one; `None`
    /// cancels it.
    Timer {
        unit: UnitName,
        at: Option<Instant>,
    },
    /// Call [`Executor::job_timer`] for the job at this time, replacing any earlier one for it;
    /// `None` cancels it. Separate from the unit's [`Effect::Timer`]: a job's timeout runs from
    /// when it is queued, whatever the unit is doing.
    JobTimer {
        job: u32,
        at: Option<Instant>,
    },
    /// `Type=forking`: find the daemon from `pid_file`, or, with `guess`, as the one process left,
    /// and report it with [`Executor::main_pid_found`].
    FindMainPid {
        unit: UnitName,
        pid_file: Option<PathBuf>,
        guess: bool,
    },
    JobFinished {
        job: JobInfo,
        result: JobResult,
    },
    /// A line for the journal, prefixed with the unit's name.
    Log(String),
}

/// Whether a job of this type brings its unit up, or checks that it is (so its failure fails what
/// needs the unit): a start, restart or check; not a stop or a reload.
fn brings_up(ty: JobType) -> bool {
    !matches!(ty, JobType::Stop | JobType::Reload | JobType::TryReload)
}

/// What runs a unit of each type.
#[derive(Debug)]
enum Kind {
    Service(Box<Service>),
    /// A target or slice: active or not, nothing to run.
    Target {
        active: bool,
    },
    /// A socket, mount or device: counted as active when started.
    Assumed {
        active: bool,
    },
    /// A type the stand-in doesn't run.
    Skipped {
        noticed: bool,
    },
}

impl Kind {
    fn for_type(ty: UnitType) -> Kind {
        match ty {
            UnitType::Target | UnitType::Slice => Kind::Target { active: false },
            UnitType::Socket | UnitType::Mount | UnitType::Device => {
                Kind::Assumed { active: false }
            }
            _ => Kind::Skipped { noticed: false },
        }
    }

    fn active_state(&self) -> ActiveState {
        match self {
            Kind::Service(s) => s.active_state(),
            Kind::Target { active: true } | Kind::Assumed { active: true } => ActiveState::Active,
            _ => ActiveState::Inactive,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Waiting,
    Running,
}

#[derive(Clone, Debug)]
struct Job {
    id: u32,
    ty: JobType,
    state: JobState,
    /// Planned with `ignore-dependencies`: waits for nothing.
    unordered: bool,
    /// A job waiting for this running one to finish: a start behind a stop, or a job that would
    /// do more than this one will (a reload behind a start).
    then: Option<Box<Job>>,
    /// When the job times out (`JobTimeoutSec=`, `JobRunningTimeoutSec=`).
    deadline: Option<Instant>,
    /// A restart whose start won't happen (a `Condition*=` or `Assert*=` not met): the result
    /// to end with once the stop is done.
    after_stop: Option<JobResult>,
    /// A check (`Requisite=`) merged into a job that doesn't start the unit (a try-restart, a
    /// reload): the job fails, as the check would, if the unit isn't active when it runs.
    check: bool,
}

impl Job {
    /// Merges a job of type `ty` into this one. A check stays with a job that doesn't start the
    /// unit as [`Job::check`], so that neither is lost: [`JobType::merge`] alone would keep only
    /// the check over a try-restart or try-reload.
    fn merge(&mut self, ty: JobType) {
        let check = self.check || self.ty == JobType::VerifyActive || ty == JobType::VerifyActive;
        let rest = [self.ty, ty]
            .into_iter()
            .filter(|&t| t != JobType::VerifyActive)
            .reduce(|a, b| a.merge(b).expect("neither is a stop"));
        (self.ty, self.check) = match rest {
            None => (JobType::VerifyActive, false),
            Some(t) => (t, check && !t.may_start()),
        };
    }

    /// Whether a failure of this job fails what needs the unit and waits for it.
    fn brings_up(&self) -> bool {
        self.check || brings_up(self.ty)
    }

    fn info(&self, unit: &UnitName) -> JobInfo {
        JobInfo {
            id: self.id,
            unit: unit.clone(),
            ty: self.ty,
        }
    }
}

/// The jobs and units of one manager.
#[derive(Debug)]
pub struct Executor {
    graph: DependencyGraph,
    host: Host,
    facts: SpecContext,
    units: BTreeMap<UnitName, Kind>,
    jobs: BTreeMap<UnitName, Job>,
    /// For each unit, the units it is ordered against: `true` when it comes first (`Before=`).
    ordering: BTreeMap<UnitName, BTreeSet<(UnitName, bool)>>,
    next_id: u32,
    effects: Vec<Effect>,
}

impl Executor {
    /// An executor for the units in `graph`, checking conditions against `host` and expanding
    /// specifiers with the machine facts in `facts` (its `unit` and `fragment` are replaced by each
    /// unit's own).
    #[must_use]
    pub fn new(graph: DependencyGraph, host: Host, facts: SpecContext) -> Executor {
        let mut ex = Executor {
            graph,
            host,
            facts,
            units: BTreeMap::new(),
            jobs: BTreeMap::new(),
            ordering: BTreeMap::new(),
            next_id: 1,
            effects: Vec::new(),
        };
        ex.index_ordering();
        ex
    }

    fn index_ordering(&mut self) {
        self.ordering.clear();
        for d in self.graph.dependencies() {
            let (before, after) = match d.kind {
                DependencyKind::Before => (&d.from, &d.to),
                DependencyKind::After => (&d.to, &d.from),
                _ => continue,
            };
            if before == after {
                continue;
            }
            self.ordering
                .entry(before.clone())
                .or_default()
                .insert((after.clone(), true));
            self.ordering
                .entry(after.clone())
                .or_default()
                .insert((before.clone(), false));
        }
    }

    #[must_use]
    pub fn graph(&self) -> &DependencyGraph {
        &self.graph
    }

    /// Adds units the manager loaded since ([`DependencyGraph::merge`]).
    pub fn merge(&mut self, graph: DependencyGraph) {
        self.graph.merge(graph);
        self.index_ordering();
    }

    /// What a request is planned against: the units that are up or coming up, and the queued jobs.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let active = self
            .units
            .iter()
            .filter(|(_, k)| {
                matches!(
                    k.active_state(),
                    ActiveState::Active | ActiveState::Activating | ActiveState::Reloading
                )
            })
            .map(|(u, _)| u.clone())
            .collect();
        let pending = self
            .jobs
            .iter()
            .map(|(u, j)| (u.clone(), j.then.as_ref().map_or(j.ty, |t| t.ty)))
            .collect();
        Snapshot { active, pending }
    }

    /// The unit's `ActiveState`; `inactive` for one the executor hasn't run.
    #[must_use]
    pub fn active_state(&self, unit: &UnitName) -> ActiveState {
        self.units
            .get(unit)
            .map_or(ActiveState::Inactive, Kind::active_state)
    }

    /// The unit's lifecycle, if it is a service the executor has run.
    #[must_use]
    pub fn service(&self, unit: &UnitName) -> Option<&Service> {
        match self.units.get(unit) {
            Some(Kind::Service(s)) => Some(s),
            _ => None,
        }
    }

    /// The queued and running jobs, by unit.
    #[must_use]
    pub fn jobs(&self) -> Vec<JobInfo> {
        let mut out = Vec::new();
        for (unit, job) in &self.jobs {
            out.push(job.info(unit));
            if let Some(then) = &job.then {
                out.push(then.info(unit));
            }
        }
        out
    }

    /// Queues `transaction`'s jobs and starts those with nothing to wait for. Returns the jobs, in
    /// unit order; a job joined to one already queued keeps that one's id.
    pub fn enqueue(
        &mut self,
        transaction: &Transaction,
        now: Instant,
    ) -> (Vec<JobInfo>, Vec<Effect>) {
        let unordered = transaction.ignores_ordering();
        let mut infos = Vec::new();
        for job in transaction.jobs().values() {
            infos.push(self.add_job(&job.unit, job.ty, unordered, now));
        }
        self.dispatch(now);
        (infos, self.take())
    }

    /// The unit's job timeouts; none for a unit that isn't in the graph.
    fn timeouts(&self, unit: &UnitName) -> JobTimeouts {
        self.graph
            .unit(unit)
            .map(|u| JobTimeouts::read(u).0)
            .unwrap_or_default()
    }

    /// A new waiting job, its `JobTimeoutSec=` running from now.
    fn new_job(&mut self, unit: &UnitName, ty: JobType, unordered: bool, now: Instant) -> Job {
        let id = self.next_id;
        self.next_id += 1;
        let deadline = self.timeouts(unit).queued.map(|t| now + t);
        if deadline.is_some() {
            self.effects.push(Effect::JobTimer {
                job: id,
                at: deadline,
            });
        }
        Job {
            id,
            ty,
            state: JobState::Waiting,
            unordered,
            then: None,
            deadline,
            after_stop: None,
            check: false,
        }
    }

    /// Reports that `job` ended, cancelling its timeout.
    fn report(&mut self, unit: &UnitName, job: &Job, result: JobResult) {
        if job.deadline.is_some() {
            self.effects.push(Effect::JobTimer {
                job: job.id,
                at: None,
            });
        }
        self.effects.push(Effect::JobFinished {
            job: job.info(unit),
            result,
        });
    }

    /// Marks the unit's front job running, starting its `JobRunningTimeoutSec=`, and returns its
    /// type.
    fn mark_running(&mut self, unit: &UnitName, now: Instant) -> JobType {
        let running = self.timeouts(unit).running;
        let job = self.jobs.get_mut(unit).expect("queued");
        job.state = JobState::Running;
        let ty = job.ty;
        if let Some(at) = running.map(|t| now + t) {
            if job.deadline.is_none_or(|d| at < d) {
                job.deadline = Some(at);
                let id = job.id;
                self.effects.push(Effect::JobTimer {
                    job: id,
                    at: Some(at),
                });
            }
        }
        ty
    }

    /// Adds a job for `unit`, merged with what is queued for it: one job per unit runs at a time,
    /// with at most one more waiting behind it.
    fn add_job(&mut self, unit: &UnitName, ty: JobType, unordered: bool, now: Instant) -> JobInfo {
        let Some(front) = self.jobs.get(unit) else {
            let job = self.new_job(unit, ty, unordered, now);
            let info = job.info(unit);
            self.jobs.insert(unit.clone(), job);
            return info;
        };
        let (front_ty, front_state) = (front.ty, front.state);
        if ty.is_stop() {
            // A stop drops what waits behind the running job, joins a stop, and replaces anything
            // else: a waiting job, or a running one, which the lifecycle cancels as it stops.
            let front = self.jobs.get_mut(unit).expect("queued");
            if let Some(then) = front.then.take() {
                self.report(unit, &then, JobResult::Canceled);
            }
            if front_ty.is_stop() {
                let front = self.jobs.get_mut(unit).expect("queued");
                front.unordered &= unordered;
                return front.info(unit);
            }
            let old = self.jobs.remove(unit).expect("queued");
            self.report(unit, &old, JobResult::Canceled);
            let job = self.new_job(unit, ty, unordered, now);
            let info = job.info(unit);
            self.jobs.insert(unit.clone(), job);
            if front_state == JobState::Running {
                self.mark_running(unit, now);
                self.run_stop(unit, now);
            }
            return info;
        }
        if front_ty.is_stop() {
            match front_state {
                // A waiting stop is replaced.
                JobState::Waiting => {
                    let old = self.jobs.remove(unit).expect("queued");
                    self.report(unit, &old, JobResult::Canceled);
                    let job = self.new_job(unit, ty, unordered, now);
                    let info = job.info(unit);
                    self.jobs.insert(unit.clone(), job);
                    info
                }
                // A running one is waited for.
                JobState::Running => self.queue_behind(unit, ty, unordered, now),
            }
        } else {
            let merged = front_ty.merge(ty).expect("neither is a stop");
            let front = self.jobs.get_mut(unit).expect("queued");
            if front_state == JobState::Waiting {
                front.merge(ty);
                front.unordered &= unordered;
                return front.info(unit);
            }
            if merged == front_ty {
                // The running job does all this one would.
                front.unordered &= unordered;
                return front.info(unit);
            }
            self.queue_behind(unit, ty, unordered, now)
        }
    }

    /// Queues a job that isn't a stop behind the unit's running job, merged with one already there.
    fn queue_behind(
        &mut self,
        unit: &UnitName,
        ty: JobType,
        unordered: bool,
        now: Instant,
    ) -> JobInfo {
        let front = self.jobs.get_mut(unit).expect("queued");
        if let Some(then) = front.then.as_mut() {
            then.merge(ty);
            then.unordered &= unordered;
            return then.info(unit);
        }
        let then = self.new_job(unit, ty, unordered, now);
        let info = then.info(unit);
        self.jobs.get_mut(unit).expect("queued").then = Some(Box::new(then));
        info
    }

    /// Whether the job on `first` must finish before the one on `then` runs: the two units are
    /// ordered, and both have ordered jobs.
    fn before(&self, first: &UnitName, then: &UnitName) -> bool {
        let (Some(a), Some(b)) = (self.jobs.get(first), self.jobs.get(then)) else {
            return false;
        };
        if a.unordered || b.unordered || first == then {
            return false;
        }
        let Some(&(_, first_is_before)) = self
            .ordering
            .get(first)
            .and_then(|o| o.iter().find(|(u, _)| u == then))
        else {
            return false;
        };
        // Starts follow the ordering, stops reverse it, a stop goes before a start: reverse it
        // when the later unit's job is a stop. Restarts and reloads are ordered like starts.
        let (before, after) = if first_is_before {
            (first, then)
        } else {
            (then, first)
        };
        let later_stops = self.jobs[after].ty == JobType::Stop;
        if later_stops {
            after == first && before == then
        } else {
            before == first && after == then
        }
    }

    /// Whether the job on `unit` waits for another.
    fn blocked(&self, unit: &UnitName) -> bool {
        self.ordering
            .get(unit)
            .into_iter()
            .flatten()
            .any(|(other, _)| self.before(other, unit))
    }

    /// Starts every waiting job with nothing left to wait for, until none is.
    fn dispatch(&mut self, now: Instant) {
        loop {
            let waiting: Vec<UnitName> = self
                .jobs
                .iter()
                .filter(|(_, j)| j.state == JobState::Waiting)
                .map(|(u, _)| u.clone())
                .collect();
            if waiting.is_empty() {
                return;
            }
            let ready = waiting.iter().find(|u| !self.blocked(u)).cloned();
            let unit = match ready {
                Some(unit) => unit,
                // Nothing runs that could unblock them: an ordering cycle across transactions.
                None if !self.jobs.values().any(|j| j.state == JobState::Running) => {
                    let unit = waiting[0].clone();
                    self.log(format!(
                        "{unit}: queued jobs are ordered in a cycle; running this one first"
                    ));
                    unit
                }
                None => return,
            };
            self.run(&unit, now);
        }
    }

    fn run(&mut self, unit: &UnitName, now: Instant) {
        let ty = self.mark_running(unit, now);
        self.ensure_unit(unit);
        let state = self.active_state(unit);
        let up = matches!(state, ActiveState::Active | ActiveState::Reloading);
        // What the "try" and "or" jobs do is decided now, from the unit's state when they run:
        // one that is down or going down isn't restarted or reloaded.
        let down = matches!(
            state,
            ActiveState::Inactive | ActiveState::Failed | ActiveState::Deactivating
        );
        // Types the stand-in doesn't run never fail a check: sockets, mounts and devices count as
        // active, and a skipped unit doesn't fail what needs it.
        let checked = up
            || matches!(
                self.units.get(unit),
                Some(Kind::Assumed { .. } | Kind::Skipped { .. })
            );
        if self.jobs[unit].check && !checked {
            self.log(format!(
                "{unit}: {ty} job failed: it is {}, not active",
                state.as_str()
            ));
            self.finish(unit, JobResult::Failed, now);
            return;
        }
        // Passed: what the job does from here fails nothing that needs the unit unless its type
        // would (a failed reload leaves the unit up).
        self.jobs.get_mut(unit).expect("running").check = false;
        match ty {
            JobType::VerifyActive => {
                self.finish(
                    unit,
                    if checked {
                        JobResult::Done
                    } else {
                        JobResult::Failed
                    },
                    now,
                );
            }
            JobType::Stop => self.run_stop(unit, now),
            JobType::Start => self.run_start(unit, now),
            JobType::Restart => self.run_restart(unit, now),
            JobType::TryRestart if down => self.finish(unit, JobResult::Done, now),
            JobType::TryRestart => self.run_restart(unit, now),
            // As systemd's collapse: a reload of a unit that is active or reloading, otherwise a
            // start, which joins one under way (activating, or waiting to restart on its own).
            JobType::ReloadOrRestart if !up => self.run_start(unit, now),
            JobType::ReloadOrRestart => {
                if self.graph.unit(unit).is_some_and(can_reload) {
                    self.run_reload(unit, now);
                } else {
                    self.run_restart(unit, now);
                }
            }
            JobType::Reload | JobType::TryReload if up => self.run_reload(unit, now),
            JobType::TryReload => self.finish(unit, JobResult::Done, now),
            JobType::Reload => {
                self.log(format!(
                    "{unit}: not reloaded: it is {}, not active",
                    state.as_str()
                ));
                self.finish(unit, JobResult::Skipped, now);
            }
        }
    }

    /// Checks `Condition*=` and `Assert*=` before a start, on the types that have them: the
    /// result to end the start with if they aren't met, `None` to go ahead.
    fn start_blocked(&mut self, unit: &UnitName) -> Option<JobResult> {
        let checks = matches!(
            self.units.get(unit),
            Some(Kind::Service(_) | Kind::Target { .. })
        );
        if !checks {
            return None;
        }
        let (c, result, what) = match self.check_conditions(unit) {
            Outcome::Pass => return None,
            Outcome::ConditionFailed(c) => (c, JobResult::Done, "skipped"),
            Outcome::AssertFailed(c) => (c, JobResult::Failed, "failed"),
        };
        self.log(format!(
            "{unit}: {what}, {}={}{} not met",
            c.key,
            if c.negate { "!" } else { "" },
            c.value
        ));
        Some(result)
    }

    /// The once-per-unit notice for a type the stand-in doesn't run.
    fn notice_skipped(&mut self, unit: &UnitName) {
        if let Some(Kind::Skipped { noticed }) = self.units.get_mut(unit) {
            if !*noticed {
                *noticed = true;
                self.log(format!(
                    "{unit}: not started: {} units are not supported by droidc yet",
                    unit.ty()
                ));
            }
        }
    }

    fn run_start(&mut self, unit: &UnitName, now: Instant) {
        if let Some(result) = self.start_blocked(unit) {
            self.finish(unit, result, now);
            return;
        }
        match self.units.get_mut(unit).expect("ensured") {
            Kind::Service(_) => {
                self.with_service(unit, now, |s| s.start(now));
                return;
            }
            Kind::Target { active } | Kind::Assumed { active } => *active = true,
            Kind::Skipped { .. } => self.notice_skipped(unit),
        }
        self.finish(unit, JobResult::Done, now);
    }

    /// A restart: the start's checks are made first, but a restart whose start won't happen still
    /// stops the unit and then ends as that start would have (done for a condition, failed for an
    /// assert), as a stop followed by a start would.
    fn run_restart(&mut self, unit: &UnitName, now: Instant) {
        let blocked = self.start_blocked(unit);
        match self.units.get_mut(unit).expect("ensured") {
            Kind::Service(_) => {
                match blocked {
                    Some(result) => {
                        self.jobs.get_mut(unit).expect("running").after_stop = Some(result);
                        self.with_service(unit, now, |s| s.stop(now));
                    }
                    None => self.with_service(unit, now, |s| s.restart(now)),
                }
                return;
            }
            Kind::Target { active } | Kind::Assumed { active } => *active = blocked.is_none(),
            Kind::Skipped { .. } => self.notice_skipped(unit),
        }
        self.finish(unit, blocked.unwrap_or(JobResult::Done), now);
    }

    fn run_reload(&mut self, unit: &UnitName, now: Instant) {
        if let Some(Kind::Service(_)) = self.units.get(unit) {
            self.with_service(unit, now, |s| s.reload(now));
        } else {
            // Only services reload; the planner gives nothing else a reload job.
            self.finish(unit, JobResult::Done, now);
        }
    }

    fn run_stop(&mut self, unit: &UnitName, now: Instant) {
        match self.units.get_mut(unit).expect("ensured") {
            Kind::Service(_) => {
                self.with_service(unit, now, |s| s.stop(now));
                return;
            }
            Kind::Target { active } | Kind::Assumed { active } => *active = false,
            Kind::Skipped { .. } => {}
        }
        self.finish(unit, JobResult::Done, now);
    }

    fn check_conditions(&mut self, unit: &UnitName) -> Outcome {
        let Some(loaded) = self.graph.unit(unit) else {
            return Outcome::Pass;
        };
        let mut notices = Vec::new();
        let outcome = condition::evaluate(loaded, &self.host, &mut notices);
        for n in notices {
            self.log(n.to_string());
        }
        outcome
    }

    /// Creates the unit's runtime state on its first job, logging the settings it won't honour.
    fn ensure_unit(&mut self, unit: &UnitName) {
        if self.units.contains_key(unit) {
            return;
        }
        let loaded = self
            .graph
            .unit(unit)
            .filter(|u| u.state == LoadState::Loaded)
            .cloned();
        let kind = match (&loaded, unit.ty()) {
            (Some(loaded), UnitType::Service) => {
                let mut ctx = self.facts.clone();
                ctx.unit = unit.clone();
                ctx.fragment.clone_from(&loaded.fragment);
                let (config, warnings) = ServiceConfig::read(loaded, &ctx);
                for w in warnings {
                    self.log(format!("{unit}: {w}"));
                }
                Kind::Service(Box::new(Service::new(config)))
            }
            // A service that didn't load can only be stopped, which has nothing to do.
            (None, UnitType::Service) => Kind::Target { active: false },
            (_, ty) => Kind::for_type(ty),
        };
        if let Some(loaded) = &loaded {
            for w in JobTimeouts::read(loaded).1 {
                self.log(format!("{unit}: {w}"));
            }
            for n in options::notices(loaded) {
                self.log(n.to_string());
            }
        }
        self.units.insert(unit.clone(), kind);
    }

    fn log(&mut self, line: String) {
        self.effects.push(Effect::Log(line));
    }

    fn take(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// Ends the unit's front job with `result`, fails what needed it, and starts what waited.
    fn finish(&mut self, unit: &UnitName, result: JobResult, now: Instant) {
        let Some(mut job) = self.jobs.remove(unit) else {
            return;
        };
        self.report(unit, &job, result);
        if let Some(then) = job.then.take() {
            self.jobs.insert(unit.clone(), *then);
        }
        if job.brings_up()
            && matches!(
                result,
                JobResult::Failed | JobResult::Dependency | JobResult::Timeout
            )
        {
            self.fail_dependents(unit, now);
        }
        self.dispatch(now);
    }

    /// `JobTimeoutSec=` or `JobRunningTimeoutSec=` of the job may have passed: if it has, the job
    /// ends with `timeout` and the unit is left as it is (a service's lifecycle carries on without
    /// the job). What needs the unit and waits for the job fails, as for a failed start.
    pub fn job_timer(&mut self, job: u32, now: Instant) -> Vec<Effect> {
        let found = self.jobs.iter().find_map(|(unit, front)| {
            if front.id == job {
                Some((unit.clone(), false, front.deadline))
            } else {
                front
                    .then
                    .as_ref()
                    .filter(|t| t.id == job)
                    .map(|t| (unit.clone(), true, t.deadline))
            }
        });
        let Some((unit, behind, deadline)) = found else {
            return self.take();
        };
        if deadline.is_none_or(|d| now < d) {
            return self.take();
        }
        if behind {
            let then = self
                .jobs
                .get_mut(&unit)
                .and_then(|front| front.then.take())
                .expect("found");
            self.log(format!("{unit}: {} job timed out", then.ty));
            self.report(&unit, &then, JobResult::Timeout);
            if then.brings_up() {
                self.fail_dependents(&unit, now);
            }
            self.dispatch(now);
        } else {
            let ty = self.jobs[&unit].ty;
            self.log(format!("{unit}: {ty} job timed out"));
            if let Some(Kind::Service(s)) = self.units.get_mut(&unit) {
                s.abandon_job();
            }
            self.finish(&unit, JobResult::Timeout, now);
        }
        self.take()
    }

    /// The waiting jobs that would bring up units that need `failed`, and are ordered after it.
    fn fail_dependents(&mut self, failed: &UnitName, now: Instant) {
        let dependents: Vec<UnitName> = self
            .ordering
            .get(failed)
            .into_iter()
            .flatten()
            .filter(|(_, failed_is_before)| *failed_is_before)
            .map(|(then, _)| then.clone())
            .filter(|then| {
                self.jobs
                    .get(then)
                    .is_some_and(|j| j.state == JobState::Waiting && j.brings_up())
                    && [
                        DependencyKind::Requires,
                        DependencyKind::BindsTo,
                        DependencyKind::Requisite,
                    ]
                    .into_iter()
                    .any(|kind| self.graph.has(then, kind, failed))
            })
            .collect();
        for unit in dependents {
            // An earlier one may have ended it already.
            if self
                .jobs
                .get(&unit)
                .is_some_and(|j| j.state == JobState::Waiting)
            {
                self.log(format!("{unit}: dependency failed: {failed}"));
                self.finish(&unit, JobResult::Dependency, now);
            }
        }
    }

    /// Calls the unit's lifecycle, if it is a service, and carries out what it returns.
    fn with_service(
        &mut self,
        unit: &UnitName,
        now: Instant,
        call: impl FnOnce(&mut Service) -> Vec<lifecycle::Action>,
    ) {
        let Some(Kind::Service(s)) = self.units.get_mut(unit) else {
            return;
        };
        // A new activation, however it came about: from dead, a restart, or a start that waited
        // for the service to stop on its own (from a stopping state straight to starting).
        let before = s.activations();
        let hits = s.start_limit_hits();
        let actions = call(s);
        if s.activations() != before {
            self.effects
                .push(Effect::NewInvocation { unit: unit.clone() });
        }
        if s.start_limit_hits() != hits {
            let limit = s.config().start_limit;
            let interval = limit
                .interval
                .map_or_else(|| "infinity".to_string(), |i| format!("{i:?}"));
            self.log(format!(
                "{unit}: start request repeated too quickly (StartLimitBurst={} within {interval}), refusing to start",
                limit.burst
            ));
        }
        self.handle(unit, actions, now);
    }

    /// Carries out a lifecycle's actions for `unit`.
    fn handle(&mut self, unit: &UnitName, actions: Vec<lifecycle::Action>, now: Instant) {
        let Some(Kind::Service(s)) = self.units.get(unit) else {
            return;
        };
        let main_pid = s.main_pid();
        let control_pid = s.control_pid();
        let stopping = matches!(s.state(), SubState::Stop | SubState::StopPost);
        let stop = stopping.then(|| StopFacts {
            result: s.result(),
            main_exit: s.main_exit(),
        });
        let pid_file = s.config().pid_file.clone();
        let guess = s.config().guess_main_pid;
        let mut finished = Vec::new();
        for action in actions {
            let effect = match action {
                lifecycle::Action::Spawn { command, role, .. } => Effect::Spawn {
                    unit: unit.clone(),
                    command,
                    role,
                    main_pid: if role == Role::Control {
                        main_pid
                    } else {
                        None
                    },
                    stop,
                },
                lifecycle::Action::Kill { target, signal } => {
                    let target = match target {
                        Target::Main => main_pid.map(KillTarget::Pid),
                        Target::Control => control_pid.map(KillTarget::Pid),
                        Target::All => Some(KillTarget::Unit),
                        Target::Process(pid) => Some(KillTarget::Pid(pid)),
                    };
                    let Some(target) = target else { continue };
                    Effect::Kill {
                        unit: unit.clone(),
                        target,
                        signal,
                    }
                }
                lifecycle::Action::Timer(at) => Effect::Timer {
                    unit: unit.clone(),
                    at,
                },
                lifecycle::Action::FindMainPid => Effect::FindMainPid {
                    unit: unit.clone(),
                    pid_file: pid_file.clone(),
                    guess,
                },
                // A start a stop replaced was already ended when the stop was queued.
                lifecycle::Action::JobFinished(lifecycle::JobResult::Canceled) => continue,
                lifecycle::Action::JobFinished(r) => {
                    finished.push(if r == lifecycle::JobResult::Failed {
                        JobResult::Failed
                    } else {
                        JobResult::Done
                    });
                    continue;
                }
            };
            self.effects.push(effect);
        }
        for result in finished {
            let Some(job) = self.jobs.get_mut(unit) else {
                continue;
            };
            if job.state == JobState::Running {
                // A restart whose start was ruled out ends as that start would have.
                let result = job.after_stop.take().unwrap_or(result);
                self.finish(unit, result, now);
            }
        }
    }

    /// A command started for `unit`, as `pid`.
    pub fn spawned(&mut self, unit: &UnitName, role: Role, pid: u32, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.spawned(now, role, pid));
        self.take()
    }

    /// A command for `unit` couldn't be started.
    pub fn spawn_failed(&mut self, unit: &UnitName, role: Role, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.spawn_failed(now, role));
        self.take()
    }

    /// One of `unit`'s processes ended.
    pub fn exited(
        &mut self,
        unit: &UnitName,
        pid: u32,
        code: Option<i32>,
        signal: Option<i32>,
        now: Instant,
    ) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.exited(now, pid, code, signal));
        self.take()
    }

    /// None of `unit`'s processes are left.
    pub fn processes_gone(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.processes_gone(now));
        self.take()
    }

    /// A notification from `sender`, one of `unit`'s processes; `in_service` tells for any pid
    /// whether it is one of them.
    pub fn notify(
        &mut self,
        unit: &UnitName,
        sender: u32,
        notification: &Notification,
        in_service: &dyn Fn(u32) -> bool,
        now: Instant,
    ) -> Vec<Effect> {
        self.with_service(unit, now, |s| {
            s.notify(now, sender, notification, in_service)
        });
        self.take()
    }

    /// The unit's timer from the last [`Effect::Timer`] fired.
    pub fn timer(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.timer(now));
        self.take()
    }

    /// `Type=forking`: the daemon found for `unit`, if any.
    pub fn main_pid_found(
        &mut self,
        unit: &UnitName,
        pid: Option<u32>,
        now: Instant,
    ) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.main_pid_found(now, pid));
        self.take()
    }

    /// `Type=dbus`: `unit` took its `BusName=`. Nothing in this crate watches the bus, so the
    /// manager that does must call this, or such services time out starting.
    pub fn bus_name_acquired(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.bus_name_acquired(now));
        self.take()
    }

    /// `systemctl reset-failed`: a failed service becomes inactive, and the starts counted against
    /// its `StartLimitBurst=` are forgotten. Other units keep no failed state here.
    pub fn reset_failed(&mut self, unit: &UnitName) {
        if let Some(Kind::Service(s)) = self.units.get_mut(unit) {
            s.reset_failed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobMode;
    use crate::loader::testdir::TempDir;
    use crate::loader::Loader;
    use crate::paths::{Scope, SearchPath};

    fn n(value: &str) -> UnitName {
        UnitName::parse(value).unwrap()
    }

    /// Units without default dependencies unless they ask, and an executor over all of them.
    struct T {
        _dir: TempDir,
        ex: Executor,
        now: Instant,
    }

    fn units(files: &[(&str, &str)]) -> T {
        let dir = TempDir::new();
        for (name, body) in files {
            let body = if body.contains("DefaultDependencies") {
                (*body).to_string()
            } else {
                format!("[Unit]\nDefaultDependencies=no\n{body}")
            };
            dir.write(&format!("units/{name}"), &body);
        }
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        let mut names = files.iter().map(|(name, _)| n(name));
        let mut graph = DependencyGraph::load(&loader, &names.next().unwrap(), Scope::System);
        for name in names {
            graph.merge(DependencyGraph::load(&loader, &name, Scope::System));
        }
        let facts = SpecContext::for_unit(n("a.service"), Scope::System);
        T {
            _dir: dir,
            ex: Executor::new(graph, Host::default(), facts),
            now: Instant::now(),
        }
    }

    /// Effects as short strings; job ids left out.
    fn show(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .map(|e| match e {
                Effect::NewInvocation { unit } => format!("{unit} new invocation"),
                Effect::Spawn {
                    unit,
                    command,
                    role,
                    main_pid,
                    stop,
                } => format!(
                    "{unit} spawn {role:?} {}{}{}",
                    command.path,
                    main_pid
                        .map(|p| format!(" MAINPID={p}"))
                        .unwrap_or_default(),
                    stop.map(|s| format!(" {}", s.result.as_str()))
                        .unwrap_or_default()
                ),
                Effect::Kill {
                    unit,
                    target,
                    signal,
                } => format!("{unit} kill {target:?} {signal}"),
                Effect::Timer { unit, at } => {
                    format!("{unit} timer {}", if at.is_some() { "on" } else { "off" })
                }
                Effect::FindMainPid { unit, .. } => format!("{unit} find main pid"),
                Effect::JobFinished { job, result } => format!("{} {} {result}", job.unit, job.ty),
                Effect::Log(line) => format!("log {line}"),
                Effect::JobTimer { job, at } => {
                    format!(
                        "job {job} timer {}",
                        if at.is_some() { "on" } else { "off" }
                    )
                }
            })
            .collect()
    }

    impl T {
        fn request(&mut self, unit: &str, ty: JobType) -> Vec<String> {
            self.request_mode(unit, ty, JobMode::Replace)
        }

        fn request_mode(&mut self, unit: &str, ty: JobType, mode: JobMode) -> Vec<String> {
            let tx = Transaction::plan(self.ex.graph(), &self.ex.snapshot(), &n(unit), ty, mode)
                .unwrap();
            let (_, effects) = self.ex.enqueue(&tx, self.now);
            show(&effects)
        }

        fn state(&self, unit: &str) -> &'static str {
            self.ex.active_state(&n(unit)).as_str()
        }

        fn spawned(&mut self, unit: &str, role: Role, pid: u32) -> Vec<String> {
            show(&self.ex.spawned(&n(unit), role, pid, self.now))
        }

        fn exit(&mut self, unit: &str, pid: u32, code: i32) -> Vec<String> {
            let mut e = self.ex.exited(&n(unit), pid, Some(code), None, self.now);
            e.extend(self.ex.processes_gone(&n(unit), self.now));
            show(&e)
        }
    }

    #[test]
    fn each_type_does_what_was_decided() {
        let mut t = units(&[
            (
                "a.target",
                "Requires=x.socket m.mount d.device t.timer p.path s.slice am.automount sw.swap\n",
            ),
            ("x.socket", "[Socket]\nListenStream=/run/x\n"),
            ("m.mount", "[Mount]\nWhat=/dev/sda\nWhere=/m\n"),
            ("d.device", ""),
            ("t.timer", "[Timer]\nOnBootSec=1\n"),
            ("p.path", "[Path]\nPathExists=/p\n"),
            ("s.slice", ""),
            ("am.automount", "[Automount]\nWhere=/am\n"),
            ("sw.swap", "[Swap]\nWhat=/swapfile\n"),
        ]);
        let effects = t.request("a.target", JobType::Start);
        let mut done: Vec<&String> = effects.iter().filter(|e| !e.starts_with("log ")).collect();
        done.sort();
        // Everything is done, so the target that requires the skipped units is too.
        assert_eq!(
            done,
            [
                "a.target start done",
                "am.automount start done",
                "d.device start done",
                "m.mount start done",
                "p.path start done",
                "s.slice start done",
                "sw.swap start done",
                "t.timer start done",
                "x.socket start done",
            ]
        );
        let notices: Vec<&String> = effects
            .iter()
            .filter(|e| e.contains("not started"))
            .collect();
        assert_eq!(
            notices,
            [
                "log am.automount: not started: automount units are not supported by droidc yet",
                "log p.path: not started: path units are not supported by droidc yet",
                "log sw.swap: not started: swap units are not supported by droidc yet",
                "log t.timer: not started: timer units are not supported by droidc yet",
            ]
        );
        for (unit, state) in [
            ("a.target", "active"),
            ("x.socket", "active"),
            ("m.mount", "active"),
            ("d.device", "active"),
            ("s.slice", "active"),
            ("t.timer", "inactive"),
            ("p.path", "inactive"),
            ("am.automount", "inactive"),
            ("sw.swap", "inactive"),
        ] {
            assert_eq!(t.state(unit), state, "{unit}");
        }
        // Skipped units stay inactive, so they are planned again, but the notice is logged once.
        let effects = t.request("t.timer", JobType::Start);
        assert_eq!(effects, ["t.timer start done"]);
        // Stops are bookkeeping.
        // Stopping a requirement stops what requires it.
        assert_eq!(
            t.request("x.socket", JobType::Stop),
            ["a.target stop done", "x.socket stop done"]
        );
        assert_eq!(t.state("x.socket"), "inactive");
        assert_eq!(t.request("t.timer", JobType::Stop), ["t.timer stop done"]);
        assert!(t.ex.jobs().is_empty());
    }

    #[test]
    fn a_service_runs_through_its_lifecycle() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/main\nExecStop=/bin/stop\n",
        )]);
        assert_eq!(
            t.request("a.service", JobType::Start),
            [
                "a.service new invocation",
                "a.service timer on",
                "a.service spawn Control /bin/pre"
            ]
        );
        assert_eq!(t.state("a.service"), "activating");
        assert_eq!(t.ex.jobs().len(), 1);
        assert_eq!(t.spawned("a.service", Role::Control, 10), [] as [String; 0]);
        assert_eq!(
            show(&t.ex.exited(&n("a.service"), 10, Some(0), None, t.now)),
            ["a.service spawn Main /bin/main"]
        );
        assert_eq!(
            t.spawned("a.service", Role::Main, 11),
            ["a.service timer off", "a.service start done"]
        );
        assert_eq!(t.state("a.service"), "active");
        assert!(t.ex.jobs().is_empty());
        assert_eq!(t.ex.service(&n("a.service")).unwrap().main_pid(), Some(11));
        // ExecStop= gets $MAINPID and the result so far.
        assert_eq!(
            t.request("a.service", JobType::Stop),
            [
                "a.service timer on",
                "a.service spawn Control /bin/stop MAINPID=11 success"
            ]
        );
        t.spawned("a.service", Role::Control, 12);
        assert_eq!(
            show(&t.ex.exited(&n("a.service"), 12, Some(0), None, t.now)),
            ["a.service kill Unit 15", "a.service kill Unit 18"]
        );
        assert_eq!(
            show(&t.ex.exited(&n("a.service"), 11, None, Some(15), t.now)),
            [] as [String; 0]
        );
        assert_eq!(
            show(&t.ex.processes_gone(&n("a.service"), t.now)),
            ["a.service timer off", "a.service stop done"]
        );
        assert_eq!(t.state("a.service"), "inactive");
        // Events for units that aren't services, or have no lifecycle yet, are ignored.
        assert!(t.ex.timer(&n("b.service"), t.now).is_empty());
        assert!(t
            .ex
            .main_pid_found(&n("a.service"), Some(5), t.now)
            .is_empty());
        assert!(t.ex.bus_name_acquired(&n("a.service"), t.now).is_empty());
    }

    #[test]
    fn jobs_wait_for_what_they_are_ordered_after() {
        let mut t = units(&[
            ("a.target", "Wants=one.service two.service\nAfter=two.service\n"),
            ("one.service", "[Service]\nType=oneshot\nExecStart=/bin/one\n"),
            (
                "two.service",
                "[Unit]\nDefaultDependencies=no\nAfter=one.service\n[Service]\nExecStart=/bin/two\n",
            ),
        ]);
        assert_eq!(
            t.request("a.target", JobType::Start),
            [
                "one.service new invocation",
                "one.service spawn Main /bin/one"
            ]
        );
        t.spawned("one.service", Role::Main, 10);
        // one.service, oneshot without RemainAfterExit, is done and goes down again; two.service
        // starts once its job is done.
        assert_eq!(
            t.exit("one.service", 10, 0),
            [
                "one.service kill Unit 15",
                "one.service kill Unit 18",
                "one.service timer on",
                "one.service start done",
                "two.service new invocation",
                "two.service timer on",
                "two.service spawn Main /bin/two",
                "one.service timer off",
            ]
        );
        assert_eq!(
            t.spawned("two.service", Role::Main, 11),
            [
                "two.service timer off",
                "two.service start done",
                "a.target start done"
            ]
        );
    }

    #[test]
    fn a_failed_start_fails_what_requires_it_and_is_ordered_after_it() {
        let mut t = units(&[
            (
                "a.target",
                "Wants=bad.service after.service unordered.service wants.service chain.service\n",
            ),
            ("bad.service", "[Service]\nType=oneshot\nExecStart=/bin/bad\n"),
            ("after.service", "Requires=bad.service\nAfter=bad.service\n[Service]\nType=oneshot\nExecStart=/bin/after\n"),
            ("chain.service", "Requires=after.service\nAfter=after.service\n[Service]\nType=oneshot\nExecStart=/bin/chain\n"),
            ("unordered.service", "Requires=bad.service\n[Service]\nType=oneshot\nExecStart=/bin/unordered\n"),
            ("wants.service", "Wants=bad.service\nAfter=bad.service\n[Service]\nType=oneshot\nExecStart=/bin/wants\n"),
        ]);
        let effects = t.request("a.target", JobType::Start);
        let spawns: Vec<&String> = effects.iter().filter(|e| e.contains("spawn")).collect();
        assert_eq!(
            spawns,
            [
                "bad.service spawn Main /bin/bad",
                "unordered.service spawn Main /bin/unordered"
            ]
        );
        t.spawned("bad.service", Role::Main, 10);
        let effects = t.exit("bad.service", 10, 1);
        assert_eq!(
            effects,
            [
                "bad.service kill Unit 15",
                "bad.service kill Unit 18",
                "bad.service timer on",
                "bad.service timer off",
                "bad.service start failed",
                "log after.service: dependency failed: bad.service",
                "after.service start dependency",
                "log chain.service: dependency failed: after.service",
                "chain.service start dependency",
                "wants.service new invocation",
                "wants.service spawn Main /bin/wants",
            ]
        );
        assert_eq!(t.state("bad.service"), "failed");
        assert_eq!(t.state("after.service"), "inactive");
    }

    #[test]
    fn conditions_skip_and_asserts_fail() {
        let mut t = units(&[
            (
                "c.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/c\n",
            ),
            (
                "a.service",
                "AssertPathExists=!/\n[Service]\nExecStart=/bin/a\n",
            ),
            ("c.target", "ConditionPathExists=/nonexistent\n"),
        ]);
        assert_eq!(
            t.request("c.service", JobType::Start),
            [
                "log c.service: skipped, ConditionPathExists=/nonexistent not met",
                "c.service start done"
            ]
        );
        assert_eq!(t.state("c.service"), "inactive");
        assert_eq!(
            t.request("a.service", JobType::Start),
            [
                "log a.service: failed, AssertPathExists=!/ not met",
                "a.service start failed"
            ]
        );
        assert_eq!(t.request("c.target", JobType::Start).len(), 2);
        assert_eq!(t.state("c.target"), "inactive");
    }

    #[test]
    fn requisite_checks_pass_on_types_the_stand_in_does_not_run() {
        let mut t = units(&[
            (
                "a.target",
                "Requisite=m.mount x.socket t.timer\nAfter=m.mount x.socket t.timer\n",
            ),
            ("m.mount", "[Mount]\nWhat=/dev/sda\nWhere=/m\n"),
            ("x.socket", "[Socket]\nListenStream=/run/x\n"),
            ("t.timer", "[Timer]\nOnBootSec=1\n"),
        ]);
        let effects = t.request("a.target", JobType::Start);
        let mut done: Vec<&String> = effects.iter().filter(|e| !e.starts_with("log ")).collect();
        done.sort();
        assert_eq!(
            done,
            [
                "a.target start done",
                "m.mount verify-active done",
                "t.timer verify-active done",
                "x.socket verify-active done",
            ]
        );
        // Checked, not started.
        assert_eq!(t.state("m.mount"), "inactive");
    }

    #[test]
    fn requisite_checks_and_snapshots() {
        let mut t = units(&[
            ("a.target", "Requisite=b.target\nAfter=b.target\n"),
            ("b.target", ""),
            ("s.service", "[Service]\nExecStart=/bin/s\n"),
        ]);
        assert_eq!(
            t.request("a.target", JobType::Start),
            [
                "b.target verify-active failed",
                "log a.target: dependency failed: b.target",
                "a.target start dependency"
            ]
        );
        t.request("b.target", JobType::Start);
        assert_eq!(
            t.request("a.target", JobType::Start),
            ["a.target start done"]
        );
        t.request("s.service", JobType::Start);
        let s = t.ex.snapshot();
        assert_eq!(
            s.active,
            [n("a.target"), n("b.target"), n("s.service")].into()
        );
        assert_eq!(s.pending, [(n("s.service"), JobType::Start)].into());
    }

    #[test]
    fn jobs_replace_and_wait_for_each_other() {
        let mut t = units(&[
            ("a.service", "[Service]\nExecStart=/bin/a\n"),
            (
                "b.service",
                "After=a.service\n[Service]\nExecStart=/bin/b\nExecStartPre=/bin/pre\n",
            ),
            ("both.target", "Wants=a.service b.service\n"),
        ]);
        t.request("both.target", JobType::Start);
        // b waits for a; a stop of b replaces its waiting start.
        assert_eq!(
            t.request("b.service", JobType::Stop),
            ["b.service start canceled", "b.service stop done"]
        );
        t.spawned("a.service", Role::Main, 10);
        assert!(t.ex.jobs().is_empty());
        // A stop replaces a running start: the start ends canceled, the stop signals.
        let effects = t.request("b.service", JobType::Start);
        assert_eq!(effects.last().unwrap(), "b.service spawn Control /bin/pre");
        t.spawned("b.service", Role::Control, 20);
        assert_eq!(
            t.request("b.service", JobType::Stop),
            [
                "b.service start canceled",
                "b.service kill Unit 15",
                "b.service kill Unit 18"
            ]
        );
        // A start while that stop runs waits for it, then runs.
        assert_eq!(t.request("b.service", JobType::Start), [] as [String; 0]);
        let jobs: Vec<String> =
            t.ex.jobs()
                .iter()
                .map(|j| format!("{} {}", j.unit, j.ty))
                .collect();
        assert_eq!(jobs, ["b.service stop", "b.service start"]);
        assert_eq!(t.ex.snapshot().pending[&n("b.service")], JobType::Start);
        // A second start joins it.
        let tx = Transaction::plan(
            t.ex.graph(),
            &t.ex.snapshot(),
            &n("b.service"),
            JobType::Start,
            JobMode::Replace,
        )
        .unwrap();
        let (infos, effects) = t.ex.enqueue(&tx, t.now);
        assert!(effects.is_empty());
        assert_eq!(infos[0].id, t.ex.jobs()[1].id);
        let effects = show(&t.ex.exited(&n("b.service"), 20, None, Some(15), t.now));
        assert_eq!(effects, [] as [String; 0]);
        // A stop now would replace the queued start and join the running stop; not done here, see
        // `a_stop_drops_a_start_queued_behind_a_stop`.
        assert_eq!(
            show(&t.ex.processes_gone(&n("b.service"), t.now)),
            [
                "b.service timer off",
                "b.service stop done",
                "b.service new invocation",
                "b.service timer on",
                "b.service spawn Control /bin/pre"
            ]
        );
    }

    #[test]
    fn a_stop_drops_a_start_queued_behind_a_stop() {
        let mut t = units(&[("a.service", "[Service]\nExecStart=/bin/a\n")]);
        t.request("a.service", JobType::Start);
        t.spawned("a.service", Role::Main, 10);
        t.request("a.service", JobType::Stop);
        t.request("a.service", JobType::Start);
        assert_eq!(t.ex.jobs().len(), 2);
        assert_eq!(
            t.request("a.service", JobType::Stop),
            ["a.service start canceled"]
        );
        let jobs: Vec<String> =
            t.ex.jobs()
                .iter()
                .map(|j| format!("{} {}", j.unit, j.ty))
                .collect();
        assert_eq!(jobs, ["a.service stop"]);
    }

    #[test]
    fn ignoring_dependencies_runs_at_once() {
        let mut t = units(&[
            ("a.service", "[Service]\nExecStart=/bin/a\n"),
            ("b.target", "After=a.service\n"),
            ("c.target", "After=a.service\n"),
        ]);
        t.request("a.service", JobType::Start);
        // Jobs of different transactions are ordered too: b waits for a's start.
        assert_eq!(t.request("b.target", JobType::Start), [] as [String; 0]);
        assert_eq!(
            t.request_mode("c.target", JobType::Start, JobMode::IgnoreDependencies),
            ["c.target start done"]
        );
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            [
                "a.service timer off",
                "a.service start done",
                "b.target start done"
            ]
        );
    }

    #[test]
    fn a_start_waits_for_a_stop_the_service_began_on_its_own() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecStopPost=/bin/clean\n",
        )]);
        t.request("a.service", JobType::Start);
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            ["a.service timer off", "a.service start done"]
        );
        // The main process fails; ExecStopPost= runs, and no job is queued.
        t.exit("a.service", 10, 1);
        assert_eq!(t.state("a.service"), "deactivating");
        assert!(t.ex.jobs().is_empty());
        // A start now waits for the stop, then runs under a new invocation.
        assert_eq!(t.request("a.service", JobType::Start), [] as [String; 0]);
        t.spawned("a.service", Role::Control, 11);
        assert_eq!(
            t.exit("a.service", 11, 0),
            [
                "a.service kill Unit 15",
                "a.service kill Unit 18",
                "a.service new invocation",
                "a.service spawn Main /bin/a"
            ]
        );
        assert_eq!(
            t.spawned("a.service", Role::Main, 12),
            ["a.service timer off", "a.service start done"]
        );
        assert_eq!(t.state("a.service"), "active");
        assert!(t.ex.jobs().is_empty());
    }

    #[test]
    fn a_start_joins_an_automatic_restart_under_way() {
        let mut t = units(&[(
            "r.service",
            "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/r\nRestart=always\n",
        )]);
        t.request("r.service", JobType::Start);
        t.spawned("r.service", Role::Control, 9);
        t.exit("r.service", 9, 0);
        t.spawned("r.service", Role::Main, 10);
        t.exit("r.service", 10, 0);
        let later = t.now + std::time::Duration::from_secs(1);
        t.ex.timer(&n("r.service"), later);
        assert_eq!(t.state("r.service"), "activating");
        assert!(t.ex.jobs().is_empty());
        assert_eq!(t.request("r.service", JobType::Start), [] as [String; 0]);
        t.spawned("r.service", Role::Control, 11);
        t.exit("r.service", 11, 0);
        assert_eq!(
            t.spawned("r.service", Role::Main, 12),
            ["r.service timer off", "r.service start done"]
        );
        assert!(t.ex.jobs().is_empty());
    }

    #[test]
    fn restarts_get_a_new_invocation_and_forking_asks_for_its_daemon() {
        let mut t = units(&[
            ("r.service", "[Service]\nExecStart=/bin/r\nRestart=always\n"),
            (
                "f.service",
                "[Service]\nType=forking\nPIDFile=/run/f.pid\nExecStart=/bin/f\n",
            ),
        ]);
        t.request("r.service", JobType::Start);
        t.spawned("r.service", Role::Main, 10);
        assert_eq!(
            t.exit("r.service", 10, 0),
            [
                "r.service kill Unit 15",
                "r.service kill Unit 18",
                "r.service timer on",
                "r.service timer on"
            ]
        );
        let later = t.now + std::time::Duration::from_secs(1);
        assert_eq!(
            show(&t.ex.timer(&n("r.service"), later)),
            [
                "r.service new invocation",
                "r.service timer on",
                "r.service spawn Main /bin/r"
            ]
        );
        t.request("f.service", JobType::Start);
        t.spawned("f.service", Role::Control, 20);
        let effects = t.ex.exited(&n("f.service"), 20, Some(0), None, t.now);
        assert_eq!(
            effects,
            [Effect::FindMainPid {
                unit: n("f.service"),
                pid_file: Some("/run/f.pid".into()),
                guess: true
            }]
        );
        assert_eq!(
            show(&t.ex.main_pid_found(&n("f.service"), Some(21), t.now)),
            ["f.service timer off", "f.service start done"]
        );
        // Kill targets resolve to the pids the lifecycle knows.
        assert_eq!(
            show(&t.ex.spawn_failed(&n("x.service"), Role::Main, t.now)),
            [] as [String; 0]
        );
    }

    #[test]
    fn notices_and_bad_settings_are_logged_once_at_first_use() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nProtectSystem=strict\nTimeoutStartSec=bogus\n",
        )]);
        let effects = t.request("a.service", JobType::Start);
        let logs: Vec<&String> = effects.iter().filter(|e| e.starts_with("log ")).collect();
        assert_eq!(logs.len(), 2, "{effects:?}");
        assert!(logs[0].contains("TimeoutStartSec=bogus"));
        assert!(logs[1].contains("ignoring ProtectSystem=strict"));
        t.spawned("a.service", Role::Main, 10);
        let effects = t.request("a.service", JobType::Stop);
        assert!(!effects.iter().any(|e| e.starts_with("log ")));
        assert_eq!(JobResult::Canceled.to_string(), "canceled");
    }

    impl T {
        fn job_id(&self, unit: &str) -> u32 {
            self.ex
                .jobs()
                .iter()
                .find(|j| j.unit == n(unit))
                .expect("a job")
                .id
        }

        /// Starts `unit`, a simple service, with `pid` as its main process.
        fn up(&mut self, unit: &str, pid: u32) {
            self.request(unit, JobType::Start);
            self.spawned(unit, Role::Main, pid);
            assert_eq!(self.state(unit), "active");
        }
    }

    #[test]
    fn a_start_ruled_out_by_a_condition_is_not_counted_against_the_start_limit() {
        let dir = TempDir::new();
        let flag = dir.path().join("flag");
        let mut t = units(&[(
            "a.service",
            &format!(
                "ConditionPathExists={}\nStartLimitBurst=1\n[Service]\nExecStart=/bin/a\n",
                flag.display()
            ),
        )]);
        for _ in 0..3 {
            let effects = t.request("a.service", JobType::Start);
            assert_eq!(effects.last().unwrap(), "a.service start done");
            assert_eq!(t.state("a.service"), "inactive");
        }
        dir.write("flag", "");
        t.up("a.service", 10);
        t.request("a.service", JobType::Stop);
        t.exit("a.service", 10, 0);
        // The second start that runs is over the limit.
        let effects = t.request("a.service", JobType::Start);
        assert_eq!(
            effects,
            [
                "log a.service: start request repeated too quickly (StartLimitBurst=1 within 10s), refusing to start",
                "a.service start failed"
            ]
        );
        assert_eq!(t.state("a.service"), "failed");
        let s = t.ex.service(&n("a.service")).unwrap();
        assert_eq!(s.result().as_str(), "start-limit-hit");
        t.ex.reset_failed(&n("a.service"));
        assert_eq!(t.state("a.service"), "inactive");
        t.up("a.service", 11);
    }

    #[test]
    fn a_restart_is_one_job_with_one_result() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nRestartKillSignal=SIGINT\n",
        )]);
        t.up("a.service", 10);
        assert_eq!(
            t.request("a.service", JobType::Restart),
            [
                "a.service kill Unit 2",
                "a.service kill Unit 18",
                "a.service timer on"
            ]
        );
        assert_eq!(t.ex.jobs().len(), 1);
        assert_eq!(t.ex.jobs()[0].ty, JobType::Restart);
        assert_eq!(t.state("a.service"), "deactivating");
        assert_eq!(
            show(&t.ex.exited(&n("a.service"), 10, None, Some(2), t.now)),
            [] as [String; 0]
        );
        // Straight from stopping to starting, under a new invocation.
        assert_eq!(
            show(&t.ex.processes_gone(&n("a.service"), t.now)),
            ["a.service new invocation", "a.service spawn Main /bin/a"]
        );
        assert_eq!(t.state("a.service"), "activating");
        assert_eq!(
            t.spawned("a.service", Role::Main, 11),
            ["a.service timer off", "a.service restart done"]
        );
        assert!(t.ex.jobs().is_empty());
        // A restart of a unit that is down starts it.
        let mut t = units(&[("a.service", "[Service]\nExecStart=/bin/a\n")]);
        assert_eq!(
            t.request("a.service", JobType::Restart),
            [
                "a.service new invocation",
                "a.service timer on",
                "a.service spawn Main /bin/a"
            ]
        );
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            ["a.service timer off", "a.service restart done"]
        );
    }

    #[test]
    fn try_restart_and_try_reload_do_nothing_to_a_unit_that_is_down() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecReload=/bin/r\nExecStopPost=/bin/clean\n",
        )]);
        assert_eq!(
            t.request("a.service", JobType::TryRestart),
            ["a.service try-restart done"]
        );
        assert_eq!(t.state("a.service"), "inactive");
        // Nor to one going down on its own.
        t.up("a.service", 10);
        t.exit("a.service", 10, 1);
        assert_eq!(t.state("a.service"), "deactivating");
        assert_eq!(
            t.request("a.service", JobType::TryRestart),
            ["a.service try-restart done"]
        );
    }

    #[test]
    fn a_restart_whose_start_is_ruled_out_still_stops() {
        let dir = TempDir::new();
        let flag = dir.write("flag", "");
        let mut t = units(&[
            (
                "c.service",
                &format!(
                    "ConditionPathExists={}\n[Service]\nExecStart=/bin/c\n",
                    flag.display()
                ),
            ),
            (
                "a.service",
                &format!(
                    "AssertPathExists={}\n[Service]\nExecStart=/bin/a\n",
                    flag.display()
                ),
            ),
            (
                "t.target",
                &format!("ConditionPathExists={}\n", flag.display()),
            ),
        ]);
        t.up("c.service", 10);
        t.up("a.service", 20);
        t.request("t.target", JobType::Start);
        assert_eq!(t.state("t.target"), "active");
        std::fs::remove_file(&flag).unwrap();
        let effects = t.request("c.service", JobType::Restart);
        assert!(
            effects[0].contains("skipped, ConditionPathExists="),
            "{effects:?}"
        );
        assert!(effects.contains(&"c.service kill Unit 15".to_string()));
        t.exit("c.service", 10, 0);
        assert_eq!(t.state("c.service"), "inactive");
        assert!(t.ex.jobs().iter().all(|j| j.unit != n("c.service")));
        // An assert fails the restart, once the stop is done.
        t.request("a.service", JobType::Restart);
        let effects = t.exit("a.service", 20, 0);
        assert_eq!(effects.last().unwrap(), "a.service restart failed");
        assert_eq!(t.state("a.service"), "inactive");
        // A target is stopped and not started again.
        let effects = t.request("t.target", JobType::Restart);
        assert_eq!(effects.last().unwrap(), "t.target restart done");
        assert_eq!(t.state("t.target"), "inactive");
    }

    #[test]
    fn units_that_run_nothing_restart_at_once() {
        let mut t = units(&[
            ("a.target", ""),
            ("x.socket", "[Socket]\nListenStream=/run/x\n"),
            ("t.timer", "[Timer]\nOnBootSec=1\n"),
        ]);
        assert_eq!(
            t.request("a.target", JobType::Restart),
            ["a.target restart done"]
        );
        assert_eq!(t.state("a.target"), "active");
        assert_eq!(
            t.request("x.socket", JobType::Restart),
            [
                "log x.socket: ignoring ListenStream=/run/x (not implemented yet)",
                "x.socket restart done"
            ]
        );
        assert_eq!(t.state("x.socket"), "active");
        let effects = t.request("t.timer", JobType::Restart);
        assert_eq!(
            effects,
            [
                "log t.timer: ignoring OnBootSec=1 (not implemented yet)",
                "log t.timer: not started: timer units are not supported by droidc yet",
                "t.timer restart done"
            ]
        );
        assert_eq!(t.state("t.timer"), "inactive");
        assert_eq!(
            t.request("a.target", JobType::TryRestart),
            ["a.target try-restart done"]
        );
    }

    #[test]
    fn reload_jobs() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecReload=/bin/reload $MAINPID\n",
        )]);
        t.up("a.service", 10);
        assert_eq!(
            t.request("a.service", JobType::Reload),
            [
                "a.service timer on",
                "a.service spawn Control /bin/reload MAINPID=10"
            ]
        );
        assert_eq!(t.state("a.service"), "reloading");
        // A reloading unit is up: in the snapshot, and for a Requisite= check.
        assert!(t.ex.snapshot().active.contains(&n("a.service")));
        t.spawned("a.service", Role::Control, 11);
        assert_eq!(
            t.exit("a.service", 11, 0),
            ["a.service timer off", "a.service reload done"]
        );
        assert_eq!(t.state("a.service"), "active");
        t.request("a.service", JobType::Reload);
        t.spawned("a.service", Role::Control, 12);
        assert_eq!(
            t.exit("a.service", 12, 3),
            ["a.service timer off", "a.service reload failed"]
        );
        assert_eq!(t.state("a.service"), "active");
        // Down: reload-or-restart starts it; up, it reloads.
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecReload=/bin/reload\n",
        )]);
        let effects = t.request("a.service", JobType::ReloadOrRestart);
        assert_eq!(effects.last().unwrap(), "a.service spawn Main /bin/a");
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            ["a.service timer off", "a.service reload-or-restart done"]
        );
        let effects = t.request("a.service", JobType::ReloadOrRestart);
        assert_eq!(
            effects.last().unwrap(),
            "a.service spawn Control /bin/reload MAINPID=10"
        );
    }

    #[test]
    fn a_reload_of_a_unit_no_longer_up_is_skipped() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/a\nExecReload=/bin/reload\n",
        )]);
        t.request("a.service", JobType::Start);
        t.spawned("a.service", Role::Control, 10);
        // A reload while the start runs waits for it ...
        assert_eq!(t.request("a.service", JobType::Reload), [] as [String; 0]);
        let jobs: Vec<String> =
            t.ex.jobs()
                .iter()
                .map(|j| format!("{} {}", j.unit, j.ty))
                .collect();
        assert_eq!(jobs, ["a.service start", "a.service reload"]);
        // ... and the start fails, so there is nothing to reload.
        let effects = t.exit("a.service", 10, 1);
        assert_eq!(
            effects[effects.len() - 3..],
            [
                "a.service start failed",
                "log a.service: not reloaded: it is failed, not active",
                "a.service reload skipped"
            ]
        );
        assert_eq!(JobResult::Skipped.to_string(), "skipped");
    }

    #[test]
    fn jobs_on_one_unit_merge_or_wait_their_turn() {
        let mut t = units(&[
            (
                "a.service",
                "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/a\nExecReload=/bin/reload\n",
            ),
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            ("w.target", "After=b.service\nWants=b.service a.service\n"),
        ]);
        // Waiting jobs merge: a start and a restart of a waiting unit become one restart.
        t.request("b.service", JobType::Start);
        t.request("w.target", JobType::Start);
        let id = t.job_id("w.target");
        t.request("w.target", JobType::Restart);
        assert_eq!(t.job_id("w.target"), id);
        assert!(t.ex.jobs().iter().any(|j| j.ty == JobType::Restart));
        // A restart of a running start can't join it: it waits behind.
        t.spawned("a.service", Role::Control, 10);
        assert_eq!(t.request("a.service", JobType::Restart), [] as [String; 0]);
        // And a reload merges with the waiting restart, which covers it.
        t.request("a.service", JobType::Reload);
        let jobs: Vec<String> =
            t.ex.jobs()
                .iter()
                .filter(|j| j.unit == n("a.service"))
                .map(|j| j.ty.to_string())
                .collect();
        assert_eq!(jobs, ["start", "restart"]);
        // A start joins the running start.
        let (infos, _) = t.ex.enqueue(
            &Transaction::plan(
                t.ex.graph(),
                &t.ex.snapshot(),
                &n("a.service"),
                JobType::Start,
                JobMode::Replace,
            )
            .unwrap(),
            t.now,
        );
        assert_eq!(infos[0].ty, JobType::Start);
        // A stop drops the waiting job and replaces the running one.
        assert_eq!(
            t.request("a.service", JobType::Stop),
            [
                "a.service restart canceled",
                "a.service start canceled",
                "a.service kill Unit 15",
                "a.service kill Unit 18"
            ]
        );
    }

    #[test]
    fn a_check_merged_into_a_waiting_try_restart_still_fails_on_a_unit_that_is_down() {
        let mut t = units(&[
            (
                "c.service",
                "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/c\n",
            ),
            (
                "b.service",
                "After=c.service\n[Service]\nExecStart=/bin/b\n",
            ),
            ("a.target", "Requisite=b.service\nAfter=b.service\n"),
        ]);
        t.request("c.service", JobType::Start);
        t.spawned("c.service", Role::Control, 10);
        // b's try-restart waits for c's start; a's check of b merges into it.
        assert_eq!(
            t.request("b.service", JobType::TryRestart),
            [] as [String; 0]
        );
        let id = t.job_id("b.service");
        assert_eq!(t.request("a.target", JobType::Start), [] as [String; 0]);
        assert_eq!(t.job_id("b.service"), id);
        // b is down when it runs: the try-restart does nothing, and the check fails a.
        t.exit("c.service", 10, 0);
        let effects = t.spawned("c.service", Role::Main, 11);
        assert_eq!(
            effects[effects.len() - 4..],
            [
                "log b.service: try-restart job failed: it is inactive, not active",
                "b.service try-restart failed",
                "log a.target: dependency failed: b.service",
                "a.target start dependency"
            ]
        );
        assert_eq!(t.state("a.target"), "inactive");
        assert_eq!(t.state("b.service"), "inactive");
    }

    #[test]
    fn a_check_merged_into_a_try_restart_of_a_unit_that_is_up_restarts_it() {
        let mut t = units(&[
            (
                "c.service",
                "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/c\n",
            ),
            (
                "b.service",
                "After=c.service\n[Service]\nExecStart=/bin/b\n",
            ),
            ("a.target", "Requisite=b.service\nAfter=b.service\n"),
        ]);
        t.up("b.service", 20);
        t.request("c.service", JobType::Start);
        t.spawned("c.service", Role::Control, 10);
        t.request("b.service", JobType::TryRestart);
        t.request("a.target", JobType::Start);
        // Up, b is restarted, and a starts once it is.
        t.exit("c.service", 10, 0);
        let effects = t.spawned("c.service", Role::Main, 11);
        assert!(effects.contains(&"b.service kill Unit 15".to_string()));
        t.ex.exited(&n("b.service"), 20, None, Some(15), t.now);
        t.ex.processes_gone(&n("b.service"), t.now);
        assert_eq!(
            t.spawned("b.service", Role::Main, 21),
            [
                "b.service timer off",
                "b.service try-restart done",
                "a.target start done"
            ]
        );
    }

    #[test]
    fn a_failed_reload_with_a_passed_check_fails_nothing() {
        let mut t = units(&[
            (
                "c.service",
                "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/c\n",
            ),
            (
                "b.service",
                "After=c.service\n[Service]\nExecStart=/bin/b\nExecReload=/bin/reload\n",
            ),
            ("a.target", "Requisite=b.service\nAfter=b.service\n"),
        ]);
        t.up("b.service", 20);
        t.request("c.service", JobType::Start);
        t.spawned("c.service", Role::Control, 10);
        t.request("b.service", JobType::Reload);
        t.request("a.target", JobType::Start);
        // The planner leaves out a check of a unit that is up; one planned while b was down
        // would have merged into the reload like this.
        t.ex.jobs.get_mut(&n("b.service")).unwrap().check = true;
        t.exit("c.service", 10, 0);
        t.spawned("c.service", Role::Main, 11);
        t.spawned("b.service", Role::Control, 21);
        // b is up, so the check passed; its reload fails, and b runs on, so a starts.
        assert_eq!(
            t.exit("b.service", 21, 1),
            [
                "b.service timer off",
                "b.service reload failed",
                "a.target start done"
            ]
        );
    }

    #[test]
    fn reload_or_restart_of_a_service_on_its_way_up_is_a_start() {
        let file = "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/r\nExecReload=/bin/reload\n\
                    Restart=always\n";
        let mut t = units(&[("r.service", file)]);
        t.request("r.service", JobType::Start);
        t.spawned("r.service", Role::Control, 9);
        t.exit("r.service", 9, 0);
        t.spawned("r.service", Role::Main, 10);
        t.exit("r.service", 10, 0);
        // Waiting to restart on its own: the job starts it now.
        assert_eq!(t.state("r.service"), "activating");
        let effects = t.request("r.service", JobType::ReloadOrRestart);
        assert_eq!(effects.last().unwrap(), "r.service spawn Control /bin/pre");
        t.spawned("r.service", Role::Control, 11);
        t.exit("r.service", 11, 0);
        assert_eq!(
            t.spawned("r.service", Role::Main, 12),
            ["r.service timer off", "r.service reload-or-restart done"]
        );
        assert_eq!(t.state("r.service"), "active");
        // In the middle of starting (here an automatic restart): the job joins that start.
        t.exit("r.service", 12, 0);
        let later = t.now + std::time::Duration::from_secs(1);
        t.ex.timer(&n("r.service"), later);
        assert_eq!(t.state("r.service"), "activating");
        assert_eq!(
            t.request("r.service", JobType::ReloadOrRestart),
            [] as [String; 0]
        );
        t.spawned("r.service", Role::Control, 13);
        t.exit("r.service", 13, 0);
        assert_eq!(
            t.spawned("r.service", Role::Main, 14),
            ["r.service timer off", "r.service reload-or-restart done"]
        );
    }

    #[test]
    fn a_job_timeout_cancels_the_job_and_leaves_the_unit_alone() {
        let mut t = units(&[
            (
                "slow.service",
                "JobTimeoutSec=5\n[Service]\nType=notify\nExecStart=/bin/slow\n",
            ),
            ("dep.target", "Requires=slow.service\nAfter=slow.service\n"),
            ("wants.target", "Wants=slow.service\nAfter=slow.service\n"),
        ]);
        let effects = t.request("dep.target", JobType::Start);
        assert!(effects
            .iter()
            .any(|e| e.ends_with("timer on") && e.starts_with("job ")));
        t.request("wants.target", JobType::Start);
        t.spawned("slow.service", Role::Main, 10);
        let id = t.job_id("slow.service");
        // Early: nothing.
        let early = t.now + std::time::Duration::from_secs(4);
        assert!(t.ex.job_timer(id, early).is_empty());
        let late = t.now + std::time::Duration::from_secs(5);
        assert_eq!(
            show(&t.ex.job_timer(id, late)),
            [
                "log slow.service: start job timed out",
                &format!("job {id} timer off"),
                "slow.service start timeout",
                "log dep.target: dependency failed: slow.service",
                "dep.target start dependency",
                "wants.target start done",
            ]
        );
        // The service carries on starting, and its readiness ends no job.
        assert_eq!(t.state("slow.service"), "activating");
        let tracked = |p: u32| p == 10;
        let effects = t.ex.notify(
            &n("slow.service"),
            10,
            &Notification::parse(b"READY=1"),
            &tracked,
            late,
        );
        assert_eq!(show(&effects), ["slow.service timer off"]);
        assert_eq!(t.state("slow.service"), "active");
        assert_eq!(JobResult::Timeout.to_string(), "timeout");
        // A timer for a job that is gone does nothing.
        assert!(t.ex.job_timer(id, late).is_empty());
    }

    #[test]
    fn a_running_timeout_starts_when_the_job_runs() {
        let mut t = units(&[
            ("first.service", "[Service]\nExecStart=/bin/first\n"),
            (
                "second.service",
                "JobRunningTimeoutSec=2\nJobTimeoutSec=10\nAfter=first.service\n[Service]\nExecStart=/bin/second\nExecStartPre=/bin/pre\n",
            ),
            ("both.target", "Wants=first.service second.service\n"),
        ]);
        t.request("both.target", JobType::Start);
        let second = t.job_id("second.service");
        let at = |secs| t.now + std::time::Duration::from_secs(secs);
        let queued = Effect::JobTimer {
            job: second,
            at: Some(at(10)),
        };
        assert!(t.ex.jobs().iter().any(|j| j.unit == n("second.service")));
        // When it runs (1s later), the running timeout ends it sooner.
        let later = at(1);
        let effects = t.ex.spawned(&n("first.service"), Role::Main, 10, later);
        assert!(effects.contains(&Effect::JobTimer {
            job: second,
            at: Some(at(3))
        }));
        assert_ne!(
            effects
                .iter()
                .find(|e| matches!(e, Effect::JobTimer { .. })),
            Some(&queued)
        );
        assert!(show(&t.ex.job_timer(second, at(3)))
            .contains(&"second.service start timeout".to_string()));
        // The waiting job behind a running one has its own timeout too.
        let mut t = units(&[(
            "a.service",
            "JobTimeoutSec=5\n[Service]\nExecStart=/bin/a\nExecStop=/bin/stop\n",
        )]);
        t.up("a.service", 10);
        t.request("a.service", JobType::Stop);
        t.request("a.service", JobType::Start);
        let start = t.ex.jobs()[1].id;
        let effects = show(
            &t.ex
                .job_timer(start, t.now + std::time::Duration::from_secs(5)),
        );
        assert!(
            effects.contains(&"a.service start timeout".to_string()),
            "{effects:?}"
        );
        assert_eq!(t.ex.jobs().len(), 1);
        assert_eq!(t.ex.jobs()[0].ty, JobType::Stop);
    }
}
