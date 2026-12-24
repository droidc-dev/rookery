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
//! | `.timer` | active at once, after `Condition*=`/`Assert*=`; while active it starts its unit each time it elapses (see "Timers" below) | inactive at once, its next elapse cancelled |
//! | `.path`, and anything else (`.automount`, `.swap`, `.scope` from a file) | skipped: done at once, the unit stays inactive, a notice is logged once per unit | done at once |
//!
//! Timers (#12). A timer's next elapse is the earliest of its monotonic settings and, once
//! [`Executor::set_wall_clock`] has said what time it is, its `OnCalendar=` events; the caller is
//! asked for it with [`Effect::Timer`], as for a service's timer. When it comes, a start of the
//! timer's unit is queued as `OnFailure=` units are (mode `replace`, on a unit already up it does
//! nothing) and the next elapse is worked out. `OnBootSec=` and `OnStartupSec=` both count from
//! [`Executor::set_boot`]. A monotonic time already past when the timer starts elapses at once.
//! A timer with nothing left to wait for stays active unless `RemainAfterElapse=no`.
//! `Persistent=`, `WakeSystem=`, `AccuracySec=` and `RandomizedDelaySec=` are not acted on.
//!
//! A skipped job finishes as done, so a `Requires=` on a path unit doesn't fail what requires it. For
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
//!   that order, stops in the reverse, a stop before a start, and a restart as a stop until its
//!   stop half is done, then as a start), so jobs of different transactions are ordered too.
//!   Jobs of a transaction planned with `ignore-dependencies` neither wait nor are waited for.
//!   Should the queued jobs ever wait on each other in a cycle, the first of them by unit name
//!   runs anyway, with a notice.
//! - When a start (or a `Requisite=` check) fails, the queued start jobs of the units that
//!   `Requires=`, `BindsTo=` or `Requisite=` it *and* are ordered after it end with `dependency`,
//!   and so on down the chain (`systemd.unit(5)`, `Requires=`). Without the ordering they run.
//! - A failed `Condition*=` finishes a start as done with the unit left inactive; a failed
//!   `Assert*=` fails it. Conditions are checked on services, targets and slices.
//! - After them, a start of a unit that isn't up ends with `dependency`, before it runs anything,
//!   when a unit it is bound to (`BindsTo=`) and ordered after isn't active or reloading: one a
//!   condition skipped, say (systemd's `unit_verify_deps()`; `Requires=` has no such check). A
//!   restart checks it too, and like a condition that rules the start out, still stops the unit.
//! - A unit's `$INVOCATION_ID` is new each time it starts: [`Effect::NewInvocation`] comes before
//!   the first spawn of each activation, automatic restarts included.
//!
//! - The other job types act on the unit's state when they run, not when they were queued. A unit
//!   that is inactive, failed or stopping counts as down. `restart` stops a unit that is up and
//!   starts it again as one job with one result, in two halves, as systemd turns a restart job
//!   into a start job once its stop is done: the stop half runs, and is ordered, as a stop; then
//!   the job waits again, and runs, as a start, so a unit that requires the restarted one and is
//!   ordered after it is stopped before it and started after it. In between the unit is
//!   `inactive` (or `failed`, if the stop fails), which other units react to as below. The start
//!   half checks `Condition*=`, `Assert*=` and `BindsTo=` as a start does: if they rule it out the
//!   unit stays stopped and the job ends as that start would. A service waiting to restart on its
//!   own is stopped there by the stop half, so the `RestartSec=` timer doesn't start it out of
//!   order. The descriptor store `FileDescriptorStorePreserve=restart` keeps for the start half is
//!   released if the job ends without it starting the service. On a unit that is inactive or
//!   failed a restart is a start, and is reported as a `start` job, as systemd's. `try-restart`
//!   is a restart on a unit that is up, reported as a `restart` job, and done at once on one that
//!   is down. `reload` runs the lifecycle's reload on a service that is up, is done at once on a
//!   target or another unit that runs nothing, and ends `skipped`, with a log line, on a unit no
//!   longer up. `try-reload` is a reload on a unit that is up, reported as a `reload` job, and done
//!   otherwise; `reload-or-restart` reloads a unit that is active or reloading and is a start
//!   otherwise (joining a start under way, or starting a service waiting to restart on its own),
//!   as systemd's collapse to start or reload, reported as that.
//! - A job on a unit that already has one merges with it when it is still waiting (a start and a
//!   reload become `reload-or-restart`, [`crate::job::JobType::merge`]), joins it when it runs and
//!   the merge adds nothing, becomes a restart that runs again from its stop half when it runs and
//!   the merge makes it one (a restart of a unit whose start or reload is under way, as systemd
//!   re-runs a running job merged into a restart), and otherwise waits behind it. A stop replaces
//!   any other job. A
//!   `Requisite=` check merged into a job that doesn't start the unit (a try-restart, a reload)
//!   stays with it: the job fails, failing what needs the unit, if the unit isn't up when it runs.
//! - `JobTimeoutSec=` runs from when a job is queued, `JobRunningTimeoutSec=` from when it starts
//!   running ([`crate::limits::JobTimeouts`]). When one expires the job ends `timeout` and the
//!   unit is left as it is (`systemd.unit(5)`): a service carries on with whatever it was doing,
//!   so a restart that times out while stopping leaves the unit stopped. `0` means no timeout.
//!
//! What other units do when one changes state, on its own or through a job, follows
//! `systemd.unit(5)`. The jobs are planned like requests, but as dependencies of the unit that
//! changed ([`Transaction::plan_by_dependency`]), so `RefuseManualStart=`/`RefuseManualStop=` don't
//! refuse them:
//!
//! - `BindsTo=`: when a unit goes down (`inactive` or `failed`) with no start queued, the units
//!   bound to it that are up or coming up are stopped. A unit that comes up to `active` with no
//!   job while one it is bound to is down with no job is stopped too, ordered or not, as after a
//!   start skipped by a condition; its own state change or the end of its own job triggers that,
//!   not the end of a job that leaves the bound unit down (measured in
//!   `tests/differential/bindsto-inactive.case`; `systemd.unit(5)` only describes the ordered
//!   case). Types the stand-in doesn't run are exempt, as for `Requisite=`. `PartOf=`,
//!   `Requires=` and stop propagation act only on stop and restart jobs, which [`crate::job`]
//!   plans: a unit that stops on its own takes nothing with it along them.
//! - `OnFailure=` and `OnSuccess=`: a unit entering `failed` from any state (`inactive` too, when
//!   the start limit refuses a start), or `inactive` from any state but `failed`, starts the units
//!   listed, in the mode `OnFailureJobMode=`/`OnSuccessJobMode=` names
//!   (`replace` by default, and for the modes the planner doesn't have). An automatic restart
//!   counts as passing through `failed` or `inactive`, by its result, unless `RestartMode=direct`
//!   (`systemd.service(5)`); for `BindsTo=` too. A stop job ending in `inactive` starts the
//!   `OnSuccess=` units as well: the man page names the state, not how it was reached. So does a
//!   restart job, whose stop half passes through `inactive` or `failed` (a start job that waited
//!   for a service to stop on its own too), but what is bound to the unit isn't stopped: the job
//!   is bringing it back (a restart reaches what is bound to the unit as a `try-restart`), unless
//!   by the time the change is reacted to the job is gone and the unit is still down (its start
//!   half ruled out, or refused by the start limit).
//! - `Upholds=`: when a unit becomes active, the units it upholds that are down with no job are
//!   started, and when an upheld unit goes down with no job while a unit upholding it is active,
//!   it is started again, in `fail` mode so it never cancels jobs queued for others; not while the
//!   holder has a stop queued. Only changes
//!   trigger it, so a start skipped by a condition or refused by the start limit isn't retried
//!   until something changes again.
//! - `StopWhenUnneeded=yes`: when a unit changes state or its job ends, it and the units it pulls
//!   in or checks are stopped (in `fail` mode) if they ask for it, are up with no job, and no unit
//!   that is up or coming up, or has a job queued that isn't a stop, names them in `Wants=`,
//!   `Requires=`, `Requisite=`, `BindsTo=` or `Upholds=`. One started directly, with nothing that
//!   needs it, is stopped as soon as its start is done.
//!
//! A reaction is queued at most once per unit and job type for each event handed in, so units that
//! keep changing each other can't loop.
//!
//! Not here yet: the `$MONITOR_*` variables `OnFailure=`/`OnSuccess=` units get,
//! `JobTimeoutAction=` and `StartLimitAction=` other than `none`, and the watchdog. Start limits
//! and `RuntimeMaxSec=` are the lifecycle's ([`crate::lifecycle`]); a start a condition rules out
//! never reaches it, so it isn't counted. Where systemd would unload a unit (garbage collection:
//! inactive, nothing that is kept references it), the executor makes the service forget its count,
//! `NRestarts` and result instead (`Executor::collect`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::condition::{self, Host, Outcome};
use crate::exec::StopFacts;
use crate::graph::{DependencyGraph, DependencyKind};
use crate::job::{JobMode, JobType, Snapshot, Transaction};
use crate::lifecycle::{self, ActiveState, FdStoreOp, Role, Service, SubState, Target};
use crate::limits::JobTimeouts;
use crate::loader::LoadState;
use crate::name::{UnitName, UnitType};
use crate::notify::Notification;
use crate::options;
use crate::service::{can_reload, ExecCommand, ServiceConfig};
use crate::specifier::SpecContext;
use crate::timer::{Bases, TimerConfig};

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
    /// An `Assert*=` of the unit wasn't met.
    Assert,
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
            JobResult::Assert => "assert",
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
    /// and report it with [`Executor::main_pid_found`]. If the unit then still
    /// [`Executor::awaiting_pid_file`], look again for `pid_file` until it doesn't.
    FindMainPid {
        unit: UnitName,
        pid_file: Option<PathBuf>,
        guess: bool,
    },
    JobFinished {
        job: JobInfo,
        result: JobResult,
    },
    /// Do `op` to the unit's descriptor store. For [`FdStoreOp::Store`] the descriptors are the
    /// ones that came with the notification being handled ([`Executor::notify`]).
    FdStore {
        unit: UnitName,
        op: FdStoreOp,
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
    /// A timer: while active, starts [`TimerUnit::unit`] each time it elapses.
    Timer(Box<TimerUnit>),
    /// A type the stand-in doesn't run.
    Skipped {
        noticed: bool,
    },
}

/// A timer unit's state.
#[derive(Debug)]
struct TimerUnit {
    config: TimerConfig,
    /// The unit it starts.
    unit: Option<UnitName>,
    active: bool,
    /// When this activation began, when it last elapsed, and when the unit it starts last came
    /// up and went down since.
    activated: Option<Instant>,
    last: Option<Instant>,
    unit_active: Option<Instant>,
    unit_inactive: Option<Instant>,
    /// When it elapses next, as last given in an [`Effect::Timer`].
    due: Option<Instant>,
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
            Kind::Timer(t) if t.active => ActiveState::Active,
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
    /// A restart whose stop half is done: it now waits, is ordered and runs as a start, as systemd
    /// turns the job into a start job.
    start_half: bool,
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

    /// Whether a failure of this job fails what needs the unit and waits for it: not a restart
    /// still to stop the unit, which systemd's doesn't fail until it has become a start.
    fn brings_up(&self) -> bool {
        self.check || (brings_up(self.ty) && !self.ordered_as_stop())
    }

    /// Whether the job is ordered as a stop: a stop, or a restart until its stop half is done.
    fn ordered_as_stop(&self) -> bool {
        self.ty.ordered_as_stop() && !self.start_half
    }

    /// The type the job acts as now: a start, once a restart's stop half is done.
    fn acting_as(&self) -> JobType {
        if self.start_half {
            JobType::Start
        } else {
            self.ty
        }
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
    /// For each unit, the units it names in any dependency setting: what it keeps loaded
    /// ([`Executor::collect`]).
    references: BTreeMap<UnitName, BTreeSet<UnitName>>,
    /// For each unit named in `OnFailure=` or `OnSuccess=`, the units that name it.
    handler_of: BTreeMap<UnitName, BTreeSet<UnitName>>,
    next_id: u32,
    effects: Vec<Effect>,
    /// State changes not yet reacted to (see [`Executor::settle`]).
    changes: VecDeque<Change>,
    /// Units whose state or job changed, so what they pulled in may no longer be needed.
    touched: BTreeSet<UnitName>,
    /// What `OnBootSec=` and `OnStartupSec=` count from: when the executor was made, unless
    /// [`Executor::set_boot`] said otherwise.
    boot: Option<Instant>,
    /// The wall clock: at this instant it was this many seconds since 1970 UTC, with local time
    /// this many seconds ahead of UTC ([`Executor::set_wall_clock`]).
    wall: Option<(Instant, i64, i64)>,
}

/// A unit's `ActiveState` changed in a way other units react to.
#[derive(Clone, Debug)]
struct Change {
    unit: UnitName,
    /// It went down, ending `inactive` or `failed` (an automatic restart under
    /// `RestartMode=normal` passes through one of them).
    went_down: Option<ActiveState>,
    /// It entered `activating` or `active` from another state.
    came_up: bool,
    /// It entered `failed` from any other state, `inactive` included (a start refused by the
    /// start limit), or passed through it on an automatic restart: what `OnFailure=` reacts to.
    entered_failed: bool,
    /// It went down under a job that brings it back: a restart's stop half (or a start job that
    /// waited for it to stop), which may have ended by the time this is reacted to. `BindsTo=`
    /// doesn't react unless the unit is still down then with no such job left (its start was
    /// ruled out or refused), as the job that brings it back is still there in systemd when it
    /// would. (`Upholds=` finds it up again, or a job queued for it.)
    returning: bool,
}

/// The dependencies that keep a `StopWhenUnneeded=yes` unit running while the declaring unit is up
/// or has a job queued that isn't a stop: every one that pulls a unit in or checks it.
const NEEDS: [DependencyKind; 5] = [
    DependencyKind::Wants,
    DependencyKind::Requires,
    DependencyKind::Requisite,
    DependencyKind::BindsTo,
    DependencyKind::Upholds,
];

fn is_down(state: ActiveState) -> bool {
    matches!(state, ActiveState::Inactive | ActiveState::Failed)
}

/// A type the stand-in runs, whose state `BindsTo=` looks at. The others are exempt, as from a
/// `Requisite=` check: a timer is never started, and a socket, mount or device only counts as
/// active once something started it.
fn runs(unit: &UnitName) -> bool {
    matches!(
        unit.ty(),
        UnitType::Service | UnitType::Target | UnitType::Slice | UnitType::Timer
    )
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
            references: BTreeMap::new(),
            handler_of: BTreeMap::new(),
            next_id: 1,
            effects: Vec::new(),
            changes: VecDeque::new(),
            touched: BTreeSet::new(),
            boot: None,
            wall: None,
        };
        ex.index_ordering();
        ex
    }

    fn index_ordering(&mut self) {
        self.ordering.clear();
        self.references.clear();
        self.handler_of.clear();
        for d in self.graph.dependencies() {
            self.references
                .entry(d.from.clone())
                .or_default()
                .insert(d.to.clone());
            if matches!(
                d.kind,
                DependencyKind::OnFailure | DependencyKind::OnSuccess
            ) {
                self.handler_of
                    .entry(d.to.clone())
                    .or_default()
                    .insert(d.from.clone());
            }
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
        let in_state = |states: &[ActiveState]| {
            self.units
                .iter()
                .filter(|(_, k)| states.contains(&k.active_state()))
                .map(|(u, _)| u.clone())
                .collect()
        };
        let active = in_state(&[
            ActiveState::Active,
            ActiveState::Activating,
            ActiveState::Reloading,
        ]);
        let activating = in_state(&[ActiveState::Activating]);
        let pending = self
            .jobs
            .iter()
            .map(|(u, j)| (u.clone(), j.then.as_ref().map_or(j.ty, |t| t.ty)))
            .collect();
        Snapshot {
            active,
            activating,
            pending,
        }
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
        let infos = self.queue(transaction, now);
        (infos, self.settled(now))
    }

    /// Queues `transaction`'s jobs and runs what can run.
    fn queue(&mut self, transaction: &Transaction, now: Instant) -> Vec<JobInfo> {
        let unordered = transaction.ignores_ordering();
        let mut infos = Vec::new();
        for job in transaction.jobs().values() {
            infos.push(self.add_job(&job.unit, job.ty, unordered, now));
        }
        self.dispatch(now);
        infos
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
            start_half: false,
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
        self.touched.insert(unit.clone());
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
            let front = self.jobs.get_mut(unit).expect("queued");
            let acting = front.acting_as();
            let merged = acting.merge(ty).expect("neither is a stop");
            if front_state == JobState::Waiting {
                front.merge(ty);
                front.unordered &= unordered;
                return front.info(unit);
            }
            if merged == JobType::Restart && acting != JobType::Restart {
                // A restart of a unit whose start or reload runs: the job becomes the restart and
                // runs again, from its stop half, which stops what is under way (systemd's
                // job_install() re-runs a running job merged into one it can't do yet).
                front.ty = JobType::Restart;
                front.start_half = false;
                front.check = false;
                front.state = JobState::Waiting;
                front.unordered &= unordered;
                return front.info(unit);
            }
            if merged == acting {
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
        // when the later unit's job is a stop, or a restart that hasn't stopped the unit yet
        // (systemd's job_compare()). Reloads, and restarts on their start half, are ordered like
        // starts.
        let (before, after) = if first_is_before {
            (first, then)
        } else {
            (then, first)
        };
        let later_stops = self.jobs[after].ordered_as_stop();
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
        if self.jobs[unit].start_half {
            self.run_start(unit, now);
            return;
        }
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
        // The type systemd reports the job under: a restart of a unit that is inactive or failed
        // has no stop half and is a start (systemd's stop half finds nothing to do and the job
        // turns into its start half), a try-restart of one that isn't down is a restart, a
        // try-reload of one that is up a reload, and a reload-or-restart a reload of one that is
        // up and a start otherwise (`job_type_collapse()`; one that can't reload is planned as a
        // restart). A restart of a unit already stopping stays a restart: its stop half joins
        // that stop.
        let restart = ty;
        let ty = match ty {
            JobType::Restart if is_down(state) => JobType::Start,
            JobType::TryRestart if !down => JobType::Restart,
            JobType::TryReload if up => JobType::Reload,
            JobType::ReloadOrRestart if !up => JobType::Start,
            JobType::ReloadOrRestart if self.graph.unit(unit).is_some_and(can_reload) => {
                JobType::Reload
            }
            JobType::ReloadOrRestart => JobType::Restart,
            ty => ty,
        };
        // Passed: what the job does from here fails nothing that needs the unit unless its type
        // would (a failed reload leaves the unit up).
        let job = self.jobs.get_mut(unit).expect("running");
        job.check = false;
        job.ty = ty;
        if restart == JobType::Restart && ty == JobType::Start {
            // The stop half had nothing to do: the job waits again, as the start it now is.
            job.state = JobState::Waiting;
            self.dispatch(now);
            return;
        }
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
            JobType::TryRestart | JobType::TryReload => self.finish(unit, JobResult::Done, now),
            JobType::ReloadOrRestart => unreachable!("collapsed above"),
            JobType::Reload if up => self.run_reload(unit, now),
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
            Some(Kind::Service(_) | Kind::Target { .. } | Kind::Timer(_))
        );
        if !checks {
            return None;
        }
        let (c, result, what) = match self.check_conditions(unit) {
            Outcome::Pass => return None,
            Outcome::ConditionFailed(c) => (c, JobResult::Done, "skipped"),
            Outcome::AssertFailed(c) => (c, JobResult::Assert, "failed"),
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
        // A start of a unit already up does nothing more (systemd's `unit_start()` returns
        // before it checks what the unit is bound to).
        let refused = if self.is_up(unit) {
            None
        } else {
            self.bound_inactive(unit)
        };
        if let Some(result) = refused {
            self.finish(unit, result, now);
            return;
        }
        match self.units.get(unit).expect("ensured") {
            Kind::Service(_) => {
                self.with_service(unit, now, |s| s.start(now));
                return;
            }
            Kind::Target { .. } | Kind::Assumed { .. } => self.set_active(unit, true, false),
            Kind::Timer(_) => self.set_timer_active(unit, true, false, now),
            Kind::Skipped { .. } => self.notice_skipped(unit),
        }
        self.finish(unit, JobResult::Done, now);
    }

    /// A restart's stop half: stops the unit as a restart does, and then has the job wait again
    /// as its start half ([`Executor::stop_half_done`]). A start a condition, an assert or
    /// `BindsTo=` rules out then leaves the unit stopped, as a stop followed by a start would.
    fn run_restart(&mut self, unit: &UnitName, now: Instant) {
        match self.units.get(unit).expect("ensured") {
            Kind::Service(_) => {
                // The job result the lifecycle gives at the end of the stop is the stop half's.
                self.with_service(unit, now, |s| s.restart(now));
                return;
            }
            Kind::Target { .. } | Kind::Assumed { .. } => self.set_active(unit, false, true),
            Kind::Timer(_) => self.set_timer_active(unit, false, true, now),
            Kind::Skipped { .. } => {}
        }
        self.stop_half_done(unit, now);
    }

    /// The running restart's stop half is done: the job waits again, as a start, for what it is
    /// ordered after, keeping its id.
    fn stop_half_done(&mut self, unit: &UnitName, now: Instant) {
        let job = self.jobs.get_mut(unit).expect("running");
        job.start_half = true;
        job.state = JobState::Waiting;
        self.dispatch(now);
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
        match self.units.get(unit).expect("ensured") {
            Kind::Service(_) => {
                self.with_service(unit, now, |s| s.stop(now));
                return;
            }
            Kind::Target { .. } | Kind::Assumed { .. } => self.set_active(unit, false, false),
            Kind::Timer(_) => self.set_timer_active(unit, false, false, now),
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
            (Some(loaded), UnitType::Timer) => {
                let (config, warnings) = TimerConfig::read(loaded);
                for w in warnings {
                    self.log(format!("{unit}: {w}"));
                }
                let target = crate::timer::triggered(loaded);
                let triggered = UnitName::parse(&target).ok();
                if triggered.is_none() {
                    self.log(format!("{unit}: Unit={target} is not a unit name"));
                }
                Kind::Timer(Box::new(TimerUnit {
                    config,
                    unit: triggered,
                    active: false,
                    activated: None,
                    last: None,
                    unit_active: None,
                    unit_inactive: None,
                    due: None,
                }))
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

    /// Reacts to what changed, then hands over the effects.
    fn settled(&mut self, now: Instant) -> Vec<Effect> {
        self.settle(now);
        self.take()
    }

    /// Sets a target's, slice's, socket's, mount's or device's state, noting the change;
    /// `returning` for a restart's stop half (see [`Change::returning`]).
    fn set_active(&mut self, unit: &UnitName, active: bool, returning: bool) {
        let (Some(Kind::Target { active: a }) | Some(Kind::Assumed { active: a })) =
            self.units.get_mut(unit)
        else {
            return;
        };
        let was = std::mem::replace(a, active);
        if was != active {
            self.changes.push_back(Change {
                unit: unit.clone(),
                went_down: (!active).then_some(ActiveState::Inactive),
                came_up: active,
                entered_failed: false,
                returning,
            });
        }
    }

    /// Starts or stops a timer: a start begins a new activation and works out its first elapse.
    fn set_timer_active(&mut self, unit: &UnitName, active: bool, returning: bool, now: Instant) {
        let Some(Kind::Timer(t)) = self.units.get_mut(unit) else {
            return;
        };
        let was = std::mem::replace(&mut t.active, active);
        if active && !was {
            t.activated = Some(now);
            t.last = None;
        }
        if was != active {
            self.changes.push_back(Change {
                unit: unit.clone(),
                went_down: (!active).then_some(ActiveState::Inactive),
                came_up: active,
                entered_failed: false,
                returning,
            });
        }
        self.arm_timer(unit, now);
    }

    /// Works out when an active timer elapses next and asks for [`Executor::timer`] then; a timer
    /// that is not active, or has nothing left to wait for, has its request cancelled.
    fn arm_timer(&mut self, unit: &UnitName, now: Instant) {
        let boot = *self.boot.get_or_insert(now);
        let wall = self.wall;
        let Some(Kind::Timer(t)) = self.units.get_mut(unit) else {
            return;
        };
        let mut due = None;
        let mut notice = None;
        if t.active {
            let since = |at: Option<Instant>| at.map(|at| at.saturating_duration_since(boot));
            let bases = Bases {
                active: since(t.activated),
                startup: Some(Duration::ZERO),
                unit_active: since(t.unit_active),
                unit_inactive: since(t.unit_inactive),
            };
            let monotonic = t
                .config
                .next_monotonic(&bases, since(t.last))
                .and_then(|d| boot.checked_add(d));
            let calendar = match wall {
                Some((at, unix, offset)) => {
                    let secs = i64::try_from(now.saturating_duration_since(at).as_secs())
                        .unwrap_or(i64::MAX);
                    t.config
                        .next_calendar(unix.saturating_add(secs), offset)
                        .and_then(|next| u64::try_from(next - unix).ok())
                        .and_then(|d| at.checked_add(Duration::from_secs(d)))
                }
                None => {
                    if !t.config.calendar.is_empty() && t.due.is_none() && t.last.is_none() {
                        notice = Some(format!(
                            "{unit}: OnCalendar= waits for the wall clock, which was not given"
                        ));
                    }
                    None
                }
            };
            due = [monotonic, calendar].into_iter().flatten().min();
            if due.is_none() && t.last.is_some() && !t.config.remain_after_elapse {
                // Nothing more to wait for: `RemainAfterElapse=no` lets the timer go.
                t.active = false;
                self.changes.push_back(Change {
                    unit: unit.clone(),
                    went_down: Some(ActiveState::Inactive),
                    came_up: false,
                    entered_failed: false,
                    returning: false,
                });
            }
        }
        let Some(Kind::Timer(t)) = self.units.get_mut(unit) else {
            return;
        };
        if t.due != due {
            t.due = due;
            self.effects.push(Effect::Timer {
                unit: unit.clone(),
                at: due,
            });
        }
        if let Some(n) = notice {
            self.log(n);
        }
    }

    /// An active timer whose time has come: starts its unit and waits for the next time.
    fn timer_elapsed(&mut self, unit: &UnitName, now: Instant) {
        let Some(Kind::Timer(t)) = self.units.get_mut(unit) else {
            return;
        };
        if !t.active || t.due.is_none_or(|due| due > now) {
            // Fired early, or for a time since replaced: ask again for the right one.
            t.due = None;
            self.arm_timer(unit, now);
            return;
        }
        t.last = Some(now);
        t.due = None;
        let target = t.unit.clone();
        if let Some(target) = target {
            let why = format!("{target}: starting: {unit} elapsed");
            let mut queued = BTreeSet::new();
            self.react_with(
                &target,
                JobType::Start,
                JobMode::Replace,
                why,
                &mut queued,
                now,
            );
        }
        self.arm_timer(unit, now);
    }

    /// The timers that start `changed` note when it came up or went down, for
    /// `OnUnitActiveSec=` and `OnUnitInactiveSec=`.
    fn note_for_timers(&mut self, change: &Change, now: Instant) {
        let timers: Vec<UnitName> = self
            .units
            .iter()
            .filter(|(_, k)| matches!(k, Kind::Timer(t) if t.unit.as_ref() == Some(&change.unit)))
            .map(|(name, _)| name.clone())
            .collect();
        for timer in timers {
            if let Some(Kind::Timer(t)) = self.units.get_mut(&timer) {
                if change.came_up {
                    t.unit_active = Some(now);
                }
                if change.went_down.is_some() {
                    t.unit_inactive = Some(now);
                }
            }
            self.arm_timer(&timer, now);
        }
    }

    /// Queues what other units do when one changes state on its own or through a job: the jobs
    /// `BindsTo=`, `OnFailure=`, `OnSuccess=`, `Upholds=` and `StopWhenUnneeded=` call for. Each
    /// is planned with [`Transaction::plan_by_dependency`] against the units' state now, and its
    /// jobs may change more units, which are reacted to in turn. A job is queued at most once per
    /// unit and type each time this runs, so units that keep changing each other (a target bound
    /// to a unit that is down and upheld by another) can't loop.
    fn settle(&mut self, now: Instant) {
        let mut queued = BTreeSet::new();
        loop {
            if let Some(change) = self.changes.pop_front() {
                self.note_for_timers(&change, now);
                self.react(&change, &mut queued, now);
            } else if let Some(unit) = self.touched.pop_first() {
                self.stop_unneeded(&unit, &mut queued, now);
                self.stop_bound(&unit, &mut queued, now);
            } else {
                break;
            }
        }
        self.collect();
    }

    /// Garbage collection: systemd unloads a unit that may go (`unit_may_gc()`: inactive, or
    /// failed with `CollectMode=inactive-or-failed`, with no job, no process left and no job
    /// queued for its `OnFailure=`/`OnSuccess=` units) unless a unit it keeps loaded references
    /// it, which every dependency setting does from the unit declaring it (`Wants=`, `After=`,
    /// `OnFailure=`, a `.wants/` link, a default dependency ...). The next start loads it afresh,
    /// so its starts counted against `StartLimitBurst=`, `NRestarts` and result are gone. rookery
    /// keeps every unit, so it forgets those instead ([`Service::collect`]).
    fn collect(&mut self) {
        // Most passes have nothing to collect: every service is up, coming up or kept by its state.
        let any = self
            .units
            .values()
            .any(|k| matches!(k, Kind::Service(s) if s.collectable()));
        if !any {
            return;
        }
        // Kept on their own: units with a job, units that may not go, and units with a job queued
        // for one of their `OnFailure=`/`OnSuccess=` units.
        let mut kept: Vec<&UnitName> = self.jobs.keys().collect();
        for unit in self.jobs.keys() {
            kept.extend(self.handler_of.get(unit).into_iter().flatten());
        }
        for (unit, kind) in &self.units {
            let may_go = match kind {
                Kind::Service(s) => s.collectable(),
                other => other.active_state() == ActiveState::Inactive,
            };
            if !may_go {
                kept.push(unit);
            }
        }
        // And whatever a kept unit references.
        let mut seen: BTreeSet<&UnitName> = BTreeSet::new();
        while let Some(unit) = kept.pop() {
            if seen.insert(unit) {
                kept.extend(self.references.get(unit).into_iter().flatten());
            }
        }
        let collected: Vec<UnitName> = self
            .units
            .iter()
            .filter(|(u, k)| !seen.contains(u) && matches!(k, Kind::Service(s) if s.collectable()))
            .map(|(u, _)| u.clone())
            .collect();
        for unit in collected {
            if let Some(Kind::Service(s)) = self.units.get_mut(&unit) {
                // No `Change`: the service is already down, and a failed one turning inactive here
                // is what a fresh load shows. Only units nothing kept references are collected, so
                // no unit is left to react to it (and systemd notifies none either).
                s.collect();
            }
        }
    }

    fn react(&mut self, change: &Change, queued: &mut BTreeSet<(UnitName, JobType)>, now: Instant) {
        let unit = &change.unit;
        // `OnFailure=`: "activated when this unit enters the "failed" state"; `OnSuccess=`:
        // "... the "inactive" state".
        if change.entered_failed {
            let failed = ActiveState::Failed;
            self.start_handlers(unit, failed, DependencyKind::OnFailure, queued, now);
        } else if change.went_down == Some(ActiveState::Inactive) {
            let inactive = ActiveState::Inactive;
            self.start_handlers(unit, inactive, DependencyKind::OnSuccess, queued, now);
        }
        if let Some(state) = change.went_down {
            // `BindsTo=` also stops the binding unit "when a listed unit stops unexpectedly
            // (which includes when it fails)". One stopped by a job was stopped with it already;
            // one with a start queued (a restart) is coming back, or came back.
            let back = change.returning && !is_down(self.active_state(unit));
            if !back && !self.coming_up(unit) {
                let binders: Vec<UnitName> = self
                    .graph
                    .on(unit, DependencyKind::BindsTo)
                    .map(|d| d.from.clone())
                    .collect();
                for binder in binders {
                    if self.up_or_coming(&binder) && !self.stopping(&binder) {
                        let why = format!(
                            "{binder}: stopping: {unit}, which it is bound to (BindsTo=), is {}",
                            state.as_str()
                        );
                        self.react_with(&binder, JobType::Stop, JobMode::Replace, why, queued, now);
                    }
                }
            }
            // `Upholds=`: "as long as this unit is up, all units listed in Upholds= are started
            // whenever found to be inactive or failed, and no job is queued for them". A holder
            // with a stop queued is on its way down, as in a shutdown stopping both.
            if self.startable(unit) {
                let holder = self
                    .graph
                    .on(unit, DependencyKind::Upholds)
                    .map(|d| d.from.clone())
                    .find(|h| self.is_up(h) && !self.stopping(h));
                if let Some(holder) = holder {
                    let why = format!("{unit}: starting: {holder} upholds it (Upholds=)");
                    self.react_with(unit, JobType::Start, JobMode::Fail, why, queued, now);
                }
            }
        }
        if change.came_up && self.is_up(unit) && !self.stopping(unit) {
            let upheld: Vec<UnitName> = self
                .graph
                .of(unit, DependencyKind::Upholds)
                .map(|d| d.to.clone())
                .filter(|u| self.startable(u))
                .collect();
            for u in upheld {
                let why = format!("{u}: starting: {unit} upholds it (Upholds=)");
                self.react_with(&u, JobType::Start, JobMode::Fail, why, queued, now);
            }
        }
        self.touched.insert(unit.clone());
    }

    /// Starts the units `unit` lists in `OnFailure=` or `OnSuccess=` (`kind`), in the job mode its
    /// `OnFailureJobMode=` or `OnSuccessJobMode=` asks for: `replace` by default, and for a mode
    /// the planner doesn't have (logged at load, [`crate::options`]).
    fn start_handlers(
        &mut self,
        unit: &UnitName,
        state: ActiveState,
        kind: DependencyKind,
        queued: &mut BTreeSet<(UnitName, JobType)>,
        now: Instant,
    ) {
        let handlers: Vec<UnitName> = self.graph.of(unit, kind).map(|d| d.to.clone()).collect();
        if handlers.is_empty() {
            return;
        }
        let key = format!("{}JobMode", kind.key());
        let mode = self
            .graph
            .unit(unit)
            .and_then(|u| u.value("Unit", &key))
            .and_then(|v| JobMode::parse(v).ok())
            .unwrap_or(JobMode::Replace);
        if mode == JobMode::Isolate && handlers.len() > 1 {
            // "If this is set to "isolate", only a single unit may be listed".
            self.log(format!(
                "{unit}: {key}=isolate allows one unit in {}=, not {}; starting none",
                kind.key(),
                handlers.len()
            ));
            return;
        }
        for handler in handlers {
            let why = format!(
                "{handler}: starting: {unit} is {} ({}=)",
                state.as_str(),
                kind.key()
            );
            self.react_with(&handler, JobType::Start, mode, why, queued, now);
        }
    }

    /// `StopWhenUnneeded=`: "this unit will be stopped when it is no longer used ... if no other
    /// active unit requires it". `unit` changed: it, and what it pulls in or checks, are stopped if
    /// they ask for it, are up with no job, and no unit that is up or has a job queued that isn't a
    /// stop names them in [`NEEDS`].
    fn stop_unneeded(
        &mut self,
        unit: &UnitName,
        queued: &mut BTreeSet<(UnitName, JobType)>,
        now: Instant,
    ) {
        let mut candidates = BTreeSet::from([unit.clone()]);
        for kind in NEEDS {
            candidates.extend(self.graph.of(unit, kind).map(|d| d.to.clone()));
        }
        for u in candidates {
            let asks = self
                .graph
                .unit(&u)
                .and_then(|l| l.bool("Unit", "StopWhenUnneeded"))
                == Some(true);
            if !asks || !self.is_up(&u) || self.jobs.contains_key(&u) {
                continue;
            }
            let needed = NEEDS.iter().any(|&kind| {
                self.graph.on(&u, kind).any(|d| {
                    d.from != u
                        && (self.up_or_coming(&d.from)
                            || self.jobs.get(&d.from).is_some_and(|j| !j.ty.is_stop()))
                })
            });
            if !needed {
                let why = format!("{u}: stopping: no longer needed (StopWhenUnneeded=yes)");
                self.react_with(&u, JobType::Stop, JobMode::Fail, why, queued, now);
            }
        }
    }

    /// `BindsTo=`, ordered or not: `unit`, which changed state or whose job ended, is stopped if it
    /// is `active` (not just `activating`) with no job while a unit it is bound to is down with no
    /// job, as after a start skipped by a condition (systemd's stop-when-bound queue, which a unit
    /// joins on those two events and which runs once the jobs that can run have). The end of the
    /// bound unit's job doesn't check it: a unit that came up while the bound unit's start still
    /// waited stays up when that start is skipped (`tests/differential/bindsto-inactive.case`).
    fn stop_bound(
        &mut self,
        unit: &UnitName,
        queued: &mut BTreeSet<(UnitName, JobType)>,
        now: Instant,
    ) {
        if let Some(bound) = self.bound_down(unit) {
            let why = format!(
                "{unit}: stopping: {bound}, which it is bound to (BindsTo=), is {}",
                self.active_state(&bound).as_str()
            );
            self.react_with(unit, JobType::Stop, JobMode::Replace, why, queued, now);
        }
    }

    /// Plans and queues a `ty` job on `unit` that the manager asks for itself, once per `settle`.
    fn react_with(
        &mut self,
        unit: &UnitName,
        ty: JobType,
        mode: JobMode,
        why: String,
        queued: &mut BTreeSet<(UnitName, JobType)>,
        now: Instant,
    ) {
        if !queued.insert((unit.clone(), ty)) {
            return;
        }
        match Transaction::plan_by_dependency(&self.graph, &self.snapshot(), unit, ty, mode) {
            Ok(transaction) => {
                self.log(why);
                for warning in transaction.warnings() {
                    self.log(format!("{unit}: {warning}"));
                }
                self.queue(&transaction, now);
            }
            Err(e) => self.log(format!("{why}; not queued: {e}")),
        }
    }

    /// `active` or `reloading`.
    fn is_up(&self, unit: &UnitName) -> bool {
        matches!(
            self.active_state(unit),
            ActiveState::Active | ActiveState::Reloading
        )
    }

    /// `activating`, `active` or `reloading`.
    fn up_or_coming(&self, unit: &UnitName) -> bool {
        self.is_up(unit) || self.active_state(unit) == ActiveState::Activating
    }

    /// A stop is queued or running for `unit`.
    fn stopping(&self, unit: &UnitName) -> bool {
        self.jobs.get(unit).is_some_and(|j| j.ty.is_stop())
    }

    /// Down, with no job queued: what `Upholds=` starts.
    fn startable(&self, unit: &UnitName) -> bool {
        is_down(self.active_state(unit)) && !self.jobs.contains_key(unit)
    }

    /// A job queued for `unit` may start it (a start, restart or reload-or-restart), now or once
    /// the job it waits behind is done.
    fn coming_up(&self, unit: &UnitName) -> bool {
        self.jobs
            .get(unit)
            .is_some_and(|j| j.ty.may_start() || j.then.as_ref().is_some_and(|t| t.ty.may_start()))
    }

    /// A unit `unit` is bound to (`BindsTo=`) that is down with no job, if `unit` is `active` with
    /// no job: what stops it (systemd's `unit_is_bound_by_inactive()`).
    fn bound_down(&self, unit: &UnitName) -> Option<UnitName> {
        if self.active_state(unit) != ActiveState::Active || self.jobs.contains_key(unit) {
            return None;
        }
        self.graph
            .of(unit, DependencyKind::BindsTo)
            .map(|d| d.to.clone())
            .find(|b| is_down(self.active_state(b)) && !self.jobs.contains_key(b) && runs(b))
    }

    /// `BindsTo=` with `After=`: "the unit bound to strictly has to be in active state for this
    /// unit to also be in active state". systemd checks it as a start (or a restart's start half)
    /// runs, after `Condition*=`/`Assert*=` (`unit_verify_deps()`): with a unit `unit` is bound to
    /// and ordered after that isn't active or reloading, the start ends `dependency` without
    /// running anything (`tests/differential/bindsto-condition.case`, `bindsto-restart.case`). A
    /// unit of a type the stand-in doesn't run isn't checked: its start is skipped anyway.
    fn bound_inactive(&mut self, unit: &UnitName) -> Option<JobResult> {
        if matches!(self.units.get(unit), Some(Kind::Skipped { .. })) {
            return None;
        }
        let bound = self
            .graph
            .of(unit, DependencyKind::BindsTo)
            .map(|d| d.to.clone())
            .find(|b| self.ordered_after(unit, b) && !self.is_up(b) && runs(b))?;
        self.log(format!(
            "{unit}: dependency failed: bound to {bound} (BindsTo=, After=), which is {}",
            self.active_state(&bound).as_str()
        ));
        Some(JobResult::Dependency)
    }

    /// `unit` is ordered after `other` (`After=` on one side or `Before=` on the other).
    fn ordered_after(&self, unit: &UnitName, other: &UnitName) -> bool {
        self.ordering
            .get(unit)
            .is_some_and(|o| o.contains(&(other.clone(), false)))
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
        // A restart that ends with the service still down (its start half ruled out, failed by a
        // dependency, timed out) lets go of what the stop half kept for that start.
        if let Some(Kind::Service(s)) = self.units.get_mut(unit) {
            let actions = s.drop_restart();
            self.handle(unit, actions, now);
        }
        if job.brings_up()
            && matches!(
                result,
                JobResult::Failed | JobResult::Dependency | JobResult::Timeout | JobResult::Assert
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
            return self.settled(now);
        };
        if deadline.is_none_or(|d| now < d) {
            return self.settled(now);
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
        self.settled(now)
    }

    /// The jobs that would bring up units that need `failed` (`Requires=`, `BindsTo=`,
    /// `Requisite=`) end `dependency`, whether or not they are ordered after it
    /// (`job_fail_dependencies()`). A job still waiting never runs; one that is already running
    /// (nothing ordered it after `failed`) ends the same way, but the unit carries on without the
    /// job, as it does after a timeout: it may well come up (`tests/differential/requires-failed.case`).
    fn fail_dependents(&mut self, failed: &UnitName, now: Instant) {
        let dependents: Vec<(UnitName, u32)> = self
            .jobs
            .iter()
            .filter(|(then, job)| {
                job.brings_up()
                    && [
                        DependencyKind::Requires,
                        DependencyKind::BindsTo,
                        DependencyKind::Requisite,
                    ]
                    .into_iter()
                    .any(|kind| self.graph.has(then, kind, failed))
            })
            .map(|(then, job)| (then.clone(), job.id))
            .collect();
        for (unit, id) in dependents {
            // An earlier one may have ended it already.
            let Some(job) = self.jobs.get(&unit).filter(|j| j.id == id) else {
                continue;
            };
            if job.state == JobState::Running {
                if let Some(Kind::Service(s)) = self.units.get_mut(&unit) {
                    s.abandon_job();
                }
            }
            self.log(format!("{unit}: dependency failed: {failed}"));
            self.finish(&unit, JobResult::Dependency, now);
        }
    }

    /// Calls the unit's lifecycle, if it is a service, and carries out what it returns.
    fn with_service(
        &mut self,
        unit: &UnitName,
        now: Instant,
        call: impl FnOnce(&mut Service) -> Vec<lifecycle::Action>,
    ) {
        // `RestartMode=direct` restarts "skipping failed/inactive state" (`systemd.service(5)`).
        let direct = self
            .graph
            .unit(unit)
            .and_then(|u| u.value("Service", "RestartMode"))
            == Some("direct");
        let Some(Kind::Service(s)) = self.units.get_mut(unit) else {
            return;
        };
        // A new activation, however it came about: from dead, a restart, or a start that waited
        // for the service to stop on its own (from a stopping state straight to starting).
        let before = s.activations();
        let hits = s.start_limit_hits();
        let (was, was_sub) = (s.active_state(), s.state());
        let actions = call(s);
        let (state, sub) = (s.active_state(), s.state());
        // A start that waited for the service to stop went down on the way from stopping to
        // starting: other units react to that as to any stop, and to what follows as a change
        // from there. `BindsTo=` spares what is bound to it when the start went ahead (its job
        // may be done already, for a service with nothing to run on start), not when the start
        // limit refused it and the unit is down; so for a restart's stop half.
        let passed = s.take_passed_down();
        if let Some(down) = passed {
            self.changes.push_back(Change {
                unit: unit.clone(),
                went_down: Some(down),
                came_up: false,
                entered_failed: down == ActiveState::Failed,
                returning: true,
            });
        }
        // A restart's stop half going down: its start half follows.
        let restarting = self.jobs.get(unit).is_some_and(|j| {
            j.state == JobState::Running && j.ty == JobType::Restart && !j.start_half
        });
        let was = passed.unwrap_or(was);
        let Some(Kind::Service(s)) = self.units.get(unit) else {
            return;
        };
        let auto_restart = sub == SubState::AutoRestart && was_sub != SubState::AutoRestart;
        let went_down = if auto_restart && !direct {
            // `RestartMode=normal`: "the service restarts by going through a failed/inactive
            // state", which the lifecycle doesn't stop in; other units react as if it had.
            Some(if s.result() == lifecycle::ServiceResult::Success {
                ActiveState::Inactive
            } else {
                ActiveState::Failed
            })
        } else {
            (is_down(state) && !is_down(was)).then_some(state)
        };
        // `OnFailure=` units start when the unit "enters the "failed" state", from whatever state,
        // so also from `inactive` when a start is refused by the start limit. That isn't going
        // down: nothing bound to it or upholding it reacts.
        let entered_failed = if auto_restart {
            went_down == Some(ActiveState::Failed)
        } else {
            state == ActiveState::Failed && was != ActiveState::Failed
        };
        let came_up = !auto_restart
            && state != was
            && matches!(state, ActiveState::Activating | ActiveState::Active);
        if went_down.is_some() || came_up || entered_failed {
            self.changes.push_back(Change {
                unit: unit.clone(),
                went_down,
                came_up,
                entered_failed,
                returning: restarting && went_down.is_some(),
            });
        }
        let Some(Kind::Service(s)) = self.units.get_mut(unit) else {
            return;
        };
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
                lifecycle::Action::FdStore(op) => Effect::FdStore {
                    unit: unit.clone(),
                    op,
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
                if job.ty == JobType::Restart && !job.start_half {
                    self.stop_half_done(unit, now);
                } else {
                    self.finish(unit, result, now);
                }
            }
        }
    }

    /// A command started for `unit`, as `pid`.
    pub fn spawned(&mut self, unit: &UnitName, role: Role, pid: u32, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.spawned(now, role, pid));
        self.settled(now)
    }

    /// A command for `unit` couldn't be started.
    pub fn spawn_failed(&mut self, unit: &UnitName, role: Role, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.spawn_failed(now, role));
        self.settled(now)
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
        self.settled(now)
    }

    /// None of `unit`'s processes are left.
    pub fn processes_gone(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.processes_gone(now));
        self.settled(now)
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
        self.settled(now)
    }

    /// The unit's timer from the last [`Effect::Timer`] fired.
    pub fn timer(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        if matches!(self.units.get(unit), Some(Kind::Timer(_))) {
            self.timer_elapsed(unit, now);
        } else {
            self.with_service(unit, now, |s| s.timer(now));
        }
        self.settled(now)
    }

    /// Says when the machine started, for `OnBootSec=` and `OnStartupSec=`. Without it they
    /// count from the first time a timer is started.
    pub fn set_boot(&mut self, boot: Instant) {
        self.boot = Some(boot);
    }

    /// Says what time it is: `unix` seconds since 1970 UTC at `now`, with local time
    /// `utc_offset` seconds ahead of UTC. `OnCalendar=` timers wait until this is first called,
    /// and every active timer's next elapse is worked out again each time: call it when the
    /// clock is set, the zone or its daylight saving changes, and after the machine was
    /// suspended, when the wall clock has moved on and `now` has not.
    pub fn set_wall_clock(&mut self, now: Instant, unix: i64, utc_offset: i64) -> Vec<Effect> {
        self.wall = Some((now, unix, utc_offset));
        let timers: Vec<UnitName> = self
            .units
            .iter()
            .filter(|(_, k)| matches!(k, Kind::Timer(t) if t.active))
            .map(|(name, _)| name.clone())
            .collect();
        for timer in timers {
            self.arm_timer(&timer, now);
        }
        self.settled(now)
    }

    /// The earliest time an active timer elapses, and whether one elapsing then asked to wake a
    /// suspended system (`WakeSystem=`).
    #[must_use]
    pub fn next_timer(&self) -> Option<(Instant, bool)> {
        self.units
            .values()
            .filter_map(|k| match k {
                Kind::Timer(t) if t.active => t.due.map(|due| (due, t.config.wake_system)),
                _ => None,
            })
            .min_by_key(|&(due, wake)| (due, !wake))
    }

    /// `Type=forking`: the daemon found for `unit`, if any; `left` is whether the unit has any
    /// processes. With a `PIDFile=` that names none, the start goes on waiting for it (see
    /// [`Executor::awaiting_pid_file`]) unless nothing is left, which fails it.
    pub fn main_pid_found(
        &mut self,
        unit: &UnitName,
        pid: Option<u32>,
        left: bool,
        now: Instant,
    ) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.main_pid_found(now, pid, left));
        self.settled(now)
    }

    /// `Type=forking`: the start of `unit` is waiting for its `PIDFile=` to name the daemon, and
    /// the manager is to look again (a pid file is read by the manager, not here).
    #[must_use]
    pub fn awaiting_pid_file(&self, unit: &UnitName) -> bool {
        self.service(unit).is_some_and(Service::awaiting_pid_file)
    }

    /// `Type=dbus`: `unit` took its `BusName=`. Nothing in this crate watches the bus, so the
    /// manager that does must call this, or such services time out starting.
    pub fn bus_name_acquired(&mut self, unit: &UnitName, now: Instant) -> Vec<Effect> {
        self.with_service(unit, now, |s| s.bus_name_acquired(now));
        self.settled(now)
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

    /// systemd unloads an inactive unit that nothing it keeps references, and the next start loads
    /// it afresh: the starts counted against `StartLimitBurst=` are gone, and so are `NRestarts`
    /// and a failure under `CollectMode=inactive-or-failed`. A unit an active one references (here
    /// by `After=`) keeps them, and so does a failed one by default.
    #[test]
    fn a_unit_nothing_keeps_loaded_forgets_its_start_limit_and_restarts() {
        let limit = "StartLimitBurst=1\nStartLimitIntervalSec=1h\n";
        let mut t = units(&[
            (
                "loose.service",
                &format!("{limit}[Service]\nExecStart=/bin/a\n"),
            ),
            (
                "held.service",
                &format!("{limit}[Service]\nExecStart=/bin/a\n"),
            ),
            (
                "collected.service",
                &format!("{limit}CollectMode=inactive-or-failed\n[Service]\nExecStart=/bin/a\n"),
            ),
            (
                "failing.service",
                &format!("{limit}[Service]\nExecStart=/bin/a\n"),
            ),
            (
                "restarted.service",
                "[Service]\nExecStart=/bin/a\nRestart=on-failure\n",
            ),
            ("holder.target", "After=held.service restarted.service\n"),
            ("idle.target", "After=loose.service\n"),
        ]);
        t.request("holder.target", JobType::Start);
        let mut pid = 10;
        let mut run = |t: &mut T, unit: &str, code: i32| {
            pid += 1;
            t.up(unit, pid);
            t.exit(unit, pid, code);
        };
        // Started three times past a burst of 1, ending cleanly each time.
        for _ in 0..3 {
            run(&mut t, "loose.service", 0);
            assert_eq!(t.state("loose.service"), "inactive");
        }
        run(&mut t, "held.service", 0);
        let effects = t.request("held.service", JobType::Start);
        assert_eq!(effects.last().unwrap(), "held.service start failed");
        assert_eq!(t.state("held.service"), "failed");
        // Failed, but collected anyway.
        for _ in 0..3 {
            run(&mut t, "collected.service", 1);
            assert_eq!(t.state("collected.service"), "inactive");
            let s = t.ex.service(&n("collected.service")).unwrap();
            assert_eq!(s.result().as_str(), "success");
        }
        // Failed, and kept so.
        run(&mut t, "failing.service", 1);
        assert_eq!(t.state("failing.service"), "failed");
        let effects = t.request("failing.service", JobType::Start);
        assert_eq!(effects.last().unwrap(), "failing.service start failed");
        let s = t.ex.service(&n("failing.service")).unwrap();
        assert_eq!(s.result().as_str(), "start-limit-hit");
        // NRestarts outlasts a stop only while something keeps the unit.
        run(&mut t, "restarted.service", 1);
        t.ex.timer(
            &n("restarted.service"),
            t.now + std::time::Duration::from_secs(1),
        );
        t.spawned("restarted.service", Role::Main, 99);
        t.request("restarted.service", JobType::Stop);
        t.exit("restarted.service", 99, 0);
        assert_eq!(t.state("restarted.service"), "inactive");
        let s = t.ex.service(&n("restarted.service")).unwrap();
        assert_eq!(s.restarts(), 1);
        t.request("holder.target", JobType::Stop);
        let s = t.ex.service(&n("restarted.service")).unwrap();
        assert_eq!(s.restarts(), 0);
    }

    /// Collection runs after every event, so it must not cost units x edges: on a graph of a few
    /// thousand units, starting and stopping some of them stays fast (a generous bound: the
    /// first, quadratic pass took over 10s here in a debug build).
    #[test]
    fn collection_stays_cheap_on_a_large_graph() {
        const N: usize = 2000;
        let names: Vec<String> = (0..N).map(|i| format!("s{i}.service")).collect();
        let bodies: Vec<String> = (0..N)
            .map(|i| {
                let next = (i + 1) % N;
                format!("After=s{next}.service\nOnFailure=s{next}.service\n[Service]\nExecStart=/bin/a\n")
            })
            .collect();
        // One load reaches them all, following `OnFailure=`.
        let dir = TempDir::new();
        for (name, body) in names.iter().zip(&bodies) {
            dir.write(
                &format!("units/{name}"),
                &format!("[Unit]\nDefaultDependencies=no\n{body}"),
            );
        }
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        let graph = DependencyGraph::load(&loader, &n("s0.service"), Scope::System);
        assert_eq!(graph.units().len(), N);
        let facts = SpecContext::for_unit(n("s0.service"), Scope::System);
        let mut t = T {
            _dir: dir,
            ex: Executor::new(graph, Host::default(), facts),
            now: Instant::now(),
        };
        let started = Instant::now();
        for (i, unit) in names.iter().take(100).enumerate() {
            let pid = 10 + u32::try_from(i).unwrap();
            t.up(unit, pid);
            t.exit(unit, pid, 0);
            assert_eq!(t.state(unit), "inactive");
        }
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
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
                Effect::FdStore { unit, op } => format!("{unit} fd store {op:?}"),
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
                "t.timer timer on",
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
            ]
        );
        for (unit, state) in [
            ("a.target", "active"),
            ("x.socket", "active"),
            ("m.mount", "active"),
            ("d.device", "active"),
            ("s.slice", "active"),
            ("t.timer", "active"),
            ("p.path", "inactive"),
            ("am.automount", "inactive"),
            ("sw.swap", "inactive"),
        ] {
            assert_eq!(t.state(unit), state, "{unit}");
        }
        // Skipped units stay inactive, so they are planned again, but the notice is logged once.
        let effects = t.request("p.path", JobType::Start);
        assert_eq!(effects, ["p.path start done"]);
        // Stops are bookkeeping.
        // Stopping a requirement stops what requires it.
        assert_eq!(
            t.request("x.socket", JobType::Stop),
            ["a.target stop done", "x.socket stop done"]
        );
        assert_eq!(t.state("x.socket"), "inactive");
        // Stopping a timer cancels its next elapse.
        assert_eq!(
            t.request("t.timer", JobType::Stop),
            ["t.timer timer off", "t.timer stop done"]
        );
        assert_eq!(t.state("t.timer"), "inactive");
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
            .main_pid_found(&n("a.service"), Some(5), true, t.now)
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
                // Not ordered after it, and already running: the job ends too (#39).
                "log unordered.service: dependency failed: bad.service",
                "unordered.service start dependency",
            ]
        );
        assert_eq!(t.state("bad.service"), "failed");
        assert_eq!(t.state("after.service"), "inactive");
    }

    #[test]
    fn a_running_start_job_ends_dependency_when_a_requirement_fails_and_the_unit_carries_on() {
        let mut t = units(&[
            ("a.target", "Wants=bad.service needs.service\n"),
            ("bad.service", "[Service]\nType=oneshot\nExecStart=/bin/bad\n"),
            (
                "needs.service",
                "Requires=bad.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/needs\n",
            ),
        ]);
        t.request("a.target", JobType::Start);
        t.spawned("bad.service", Role::Main, 10);
        t.spawned("needs.service", Role::Main, 11);
        assert_eq!(t.state("needs.service"), "activating");
        let effects = t.exit("bad.service", 10, 1);
        assert!(
            effects.ends_with(&[
                "log needs.service: dependency failed: bad.service".to_string(),
                "needs.service start dependency".to_string(),
            ]),
            "{effects:?}"
        );
        // The unit's start goes on without the job, and the unit comes up.
        assert_eq!(t.state("needs.service"), "activating");
        let effects = t.exit("needs.service", 11, 0);
        assert!(!effects.iter().any(|e| e.contains("needs.service start")));
        assert_eq!(t.state("needs.service"), "active");
        assert_eq!(t.state("bad.service"), "failed");
    }

    #[test]
    fn a_waiting_start_job_not_ordered_after_a_failed_requirement_ends_dependency() {
        let mut t = units(&[
            (
                "a.target",
                "Wants=bad.service slow.service needs.service\n",
            ),
            ("bad.service", "[Service]\nType=oneshot\nExecStart=/bin/bad\n"),
            ("slow.service", "[Service]\nType=oneshot\nExecStart=/bin/slow\n"),
            (
                "needs.service",
                "Requires=bad.service\nAfter=slow.service\n[Service]\nType=oneshot\nExecStart=/bin/needs\n",
            ),
        ]);
        let effects = t.request("a.target", JobType::Start);
        assert!(!effects.iter().any(|e| e.contains("needs.service")));
        t.spawned("bad.service", Role::Main, 10);
        let effects = t.exit("bad.service", 10, 1);
        // It waited behind slow.service, not behind bad.service, and now never starts.
        assert!(
            effects.ends_with(&[
                "log needs.service: dependency failed: bad.service".to_string(),
                "needs.service start dependency".to_string(),
            ]),
            "{effects:?}"
        );
        assert_eq!(t.state("needs.service"), "inactive");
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
                "a.service start assert"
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
                "Requisite=m.mount x.socket t.path\nAfter=m.mount x.socket t.path\n",
            ),
            ("m.mount", "[Mount]\nWhat=/dev/sda\nWhere=/m\n"),
            ("x.socket", "[Socket]\nListenStream=/run/x\n"),
            ("t.path", "[Path]\nPathExists=/p\n"),
        ]);
        let effects = t.request("a.target", JobType::Start);
        let mut done: Vec<&String> = effects.iter().filter(|e| !e.starts_with("log ")).collect();
        done.sort();
        assert_eq!(
            done,
            [
                "a.target start done",
                "m.mount verify-active done",
                "t.path verify-active done",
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
        // The pid file names nothing yet: the unit's start goes on, and the manager looks again.
        assert!(!t.ex.awaiting_pid_file(&n("f.service")));
        assert_eq!(
            show(&t.ex.main_pid_found(&n("f.service"), None, true, t.now)),
            [] as [String; 0]
        );
        assert!(t.ex.awaiting_pid_file(&n("f.service")));
        assert!(!t.ex.awaiting_pid_file(&n("r.service")));
        assert!(!t.ex.awaiting_pid_file(&n("nonexistent.service")));
        assert_eq!(
            show(&t.ex.main_pid_found(&n("f.service"), Some(21), true, t.now)),
            ["f.service timer off", "f.service start done"]
        );
        assert!(!t.ex.awaiting_pid_file(&n("f.service")));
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
        let mut t = units(&[
            (
                "a.service",
                &format!(
                    "ConditionPathExists={}\nStartLimitBurst=1\n[Service]\nExecStart=/bin/a\n",
                    flag.display()
                ),
            ),
            // Keeps a.service loaded, so its count isn't forgotten while it is inactive.
            ("holder.target", "After=a.service\n"),
        ]);
        t.request("holder.target", JobType::Start);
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
        // Stopped, then, with nothing to wait for, started under a new invocation, by the same
        // job.
        let id = t.job_id("a.service");
        assert_eq!(
            show(&t.ex.processes_gone(&n("a.service"), t.now)),
            [
                "a.service timer off",
                "a.service new invocation",
                "a.service timer on",
                "a.service spawn Main /bin/a"
            ]
        );
        assert_eq!(t.state("a.service"), "activating");
        assert_eq!(t.job_id("a.service"), id);
        assert_eq!(
            t.spawned("a.service", Role::Main, 11),
            ["a.service timer off", "a.service restart done"]
        );
        assert!(t.ex.jobs().is_empty());
        // A restart of a unit that is down starts it, and is a start job, as systemd reports it.
        let mut t = units(&[("a.service", "[Service]\nExecStart=/bin/a\n")]);
        assert_eq!(
            t.request("a.service", JobType::Restart),
            [
                "a.service new invocation",
                "a.service timer on",
                "a.service spawn Main /bin/a"
            ]
        );
        assert_eq!(t.ex.jobs()[0].ty, JobType::Start);
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            ["a.service timer off", "a.service start done"]
        );
        // Failed too.
        t.exit("a.service", 10, 1);
        assert_eq!(t.state("a.service"), "failed");
        t.request("a.service", JobType::Restart);
        assert_eq!(
            t.spawned("a.service", Role::Main, 11),
            ["a.service timer off", "a.service start done"]
        );
    }

    /// Restarting a unit that another requires and is ordered after stops that one, then this
    /// one, then starts this one, then that one (#2): each restart is ordered as a stop until its
    /// stop half is done, and then waits again, as a start, under the same job.
    #[test]
    fn a_restart_is_ordered_as_a_stop_until_it_has_stopped() {
        let mut t = units(&[
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            (
                "r.service",
                "Requires=b.service\nAfter=b.service\n[Service]\nExecStart=/bin/r\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "r.service", 11);
        // r's stop half goes first; b's waits for it.
        assert_eq!(
            t.request("b.service", JobType::Restart),
            [
                "r.service kill Unit 15",
                "r.service kill Unit 18",
                "r.service timer on"
            ]
        );
        let (b, r) = (t.job_id("b.service"), t.job_id("r.service"));
        // r is down and its restart waits again, as a start ordered after b: b's stop half runs.
        assert_eq!(
            t.exit("r.service", 11, 0),
            [
                "r.service timer off",
                "b.service kill Unit 15",
                "b.service kill Unit 18",
                "b.service timer on"
            ]
        );
        assert_eq!(t.state("r.service"), "inactive");
        // b's start half follows at once; r's still waits.
        assert_eq!(
            t.exit("b.service", 10, 0),
            [
                "b.service timer off",
                "b.service new invocation",
                "b.service timer on",
                "b.service spawn Main /bin/b"
            ]
        );
        assert_eq!(
            t.spawned("b.service", Role::Main, 12),
            [
                "b.service timer off",
                "b.service restart done",
                "r.service new invocation",
                "r.service timer on",
                "r.service spawn Main /bin/r"
            ]
        );
        assert_eq!(t.job_id("r.service"), r);
        assert_ne!(b, r);
        assert_eq!(
            t.spawned("r.service", Role::Main, 13),
            ["r.service timer off", "r.service restart done"]
        );
    }

    /// A restart's start half fails what requires the unit and waits for it to start: r's
    /// restart, its own start half waiting, ends `dependency` and leaves r down
    /// (`tests/differential/restart-order-failed.case`). Its stop half, still to come when
    /// systemd's job is a restart, isn't failed that way.
    #[test]
    fn a_restart_whose_start_half_fails_fails_what_requires_the_unit() {
        let mut t = units(&[
            (
                "b.service",
                "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/b\n",
            ),
            (
                "r.service",
                "Requires=b.service\nAfter=b.service\n[Service]\nExecStart=/bin/r\nFileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n",
            ),
        ]);
        t.request("r.service", JobType::Start);
        t.spawned("b.service", Role::Control, 9);
        t.exit("b.service", 9, 0);
        t.spawned("b.service", Role::Main, 10);
        t.spawned("r.service", Role::Main, 11);
        assert_eq!(t.state("r.service"), "active");
        t.request("b.service", JobType::Restart);
        assert!(!t.ex.jobs[&n("r.service")].brings_up());
        t.exit("r.service", 11, 0);
        assert!(t.ex.jobs[&n("r.service")].brings_up());
        t.exit("b.service", 10, 0);
        t.spawned("b.service", Role::Control, 12);
        let e = t.exit("b.service", 12, 1);
        assert!(e.contains(&"b.service restart failed".to_string()), "{e:?}");
        assert!(
            e.contains(&"r.service restart dependency".to_string()),
            "{e:?}"
        );
        assert!(!e.iter().any(|e| e.contains("spawn")), "{e:?}");
        // The store r's stop half kept for its start is let go of.
        assert!(
            e.contains(&"r.service fd store Release".to_string()),
            "{e:?}"
        );
        assert_eq!(t.state("r.service"), "inactive");
        assert_eq!(t.state("b.service"), "failed");
    }

    /// A restart of a unit whose restart is on its start half runs again from its stop half, as
    /// systemd re-runs the start job the restart turned into, merged into a restart; one on its
    /// stop half joins it.
    #[test]
    fn a_restart_during_a_restarts_start_half_runs_it_again() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/a\n",
        )]);
        t.request("a.service", JobType::Start);
        t.spawned("a.service", Role::Control, 9);
        t.exit("a.service", 9, 0);
        t.spawned("a.service", Role::Main, 10);
        t.request("a.service", JobType::Restart);
        let id = t.job_id("a.service");
        // On its stop half: joined.
        assert_eq!(t.request("a.service", JobType::Restart), [] as [String; 0]);
        assert_eq!(t.ex.jobs().len(), 1);
        let e = t.exit("a.service", 10, 0);
        assert_eq!(e.last().unwrap(), "a.service spawn Control /bin/pre");
        // On its start half: run again, stopping that start.
        t.spawned("a.service", Role::Control, 11);
        assert_eq!(
            t.request("a.service", JobType::Restart),
            ["a.service kill Unit 15", "a.service kill Unit 18"]
        );
        assert_eq!(t.job_id("a.service"), id);
        assert_eq!(t.ex.jobs().len(), 1);
        let e = t.exit("a.service", 11, 1);
        assert_eq!(e.last().unwrap(), "a.service spawn Control /bin/pre");
        t.spawned("a.service", Role::Control, 12);
        t.exit("a.service", 12, 0);
        let e = t.spawned("a.service", Role::Main, 13);
        assert_eq!(e.last().unwrap(), "a.service restart done");
    }

    /// Ordered the other way (r.service before b.service, which it requires), b stops first, then
    /// r; r starts first, then b (`tests/differential/restart-order-before.case`).
    #[test]
    fn a_restart_ordered_before_what_it_restarts_stops_last_and_starts_first() {
        let mut t = units(&[
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            (
                "r.service",
                "Requires=b.service\nBefore=b.service\n[Service]\nExecStart=/bin/r\n",
            ),
        ]);
        run_simple(&mut t, "r.service", 11);
        assert_eq!(t.state("b.service"), "activating");
        t.spawned("b.service", Role::Main, 10);
        let e = t.request("b.service", JobType::Restart);
        assert!(e.contains(&"b.service kill Unit 15".to_string()), "{e:?}");
        assert!(!e.iter().any(|e| e.starts_with("r.service")), "{e:?}");
        let e = t.exit("b.service", 10, 0);
        assert!(e.contains(&"r.service kill Unit 15".to_string()), "{e:?}");
        assert!(!e.iter().any(|e| e.contains("spawn")), "{e:?}");
        let e = t.exit("r.service", 11, 0);
        assert_eq!(e.last().unwrap(), "r.service spawn Main /bin/r");
        let e = t.spawned("r.service", Role::Main, 12);
        assert!(e.contains(&"r.service restart done".to_string()), "{e:?}");
        assert_eq!(e.last().unwrap(), "b.service spawn Main /bin/b");
        let e = t.spawned("b.service", Role::Main, 13);
        assert_eq!(e.last().unwrap(), "b.service restart done");
    }

    /// A unit bound to one whose restart passes through inactive isn't stopped while the restart
    /// brings it back, but is when the restart's start half is refused and leaves it down with no
    /// job (`tests/differential/restart-refused.case`).
    #[test]
    fn binds_to_reacts_to_a_restart_whose_start_is_refused() {
        let mut t = units(&[
            (
                "b.service",
                "StartLimitBurst=2\n[Service]\nExecStart=/bin/b\n",
            ),
            ("a.target", "BindsTo=b.service\n"),
        ]);
        run_simple(&mut t, "b.service", 10);
        t.request("a.target", JobType::Start);
        assert_eq!(t.state("a.target"), "active");
        // The first restart brings it back: the target stays.
        t.request("b.service", JobType::Restart);
        let e = t.exit("b.service", 10, 0);
        assert_eq!(logs(&e), [] as [&str; 0]);
        t.spawned("b.service", Role::Main, 11);
        assert_eq!(t.state("a.target"), "active");
        // The second is over the start limit: b is left failed, and the target is stopped.
        t.request("b.service", JobType::Restart);
        let e = t.exit("b.service", 11, 0);
        assert!(e.contains(&"b.service restart failed".to_string()), "{e:?}");
        assert!(
            logs(&e).contains(
                &"a.target: stopping: b.service, which it is bound to (BindsTo=), is inactive"
            ),
            "{e:?}"
        );
        assert_eq!(t.state("b.service"), "failed");
        assert_eq!(t.state("a.target"), "inactive");
    }

    /// A target's restart goes down and comes back, under one job: nothing bound to it is stopped.
    #[test]
    fn a_target_restart_spares_what_is_bound_to_it() {
        let mut t = units(&[
            ("t.target", ""),
            ("a.target", "BindsTo=t.target\nAfter=t.target\n"),
            ("w.target", "BindsTo=t.target\n"),
        ]);
        t.request("a.target", JobType::Start);
        t.request("w.target", JobType::Start);
        let e = t.request("t.target", JobType::Restart);
        assert_eq!(logs(&e), [] as [&str; 0]);
        assert!(e.contains(&"t.target restart done".to_string()), "{e:?}");
        assert!(e.contains(&"a.target restart done".to_string()), "{e:?}");
        for u in ["t.target", "a.target", "w.target"] {
            assert_eq!(t.state(u), "active", "{u}");
        }
    }

    /// A try-reload of a unit that is up is reported as the reload it is, as systemd collapses it.
    #[test]
    fn a_try_reload_of_a_unit_that_is_up_is_a_reload() {
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecReload=/bin/reload\n",
        )]);
        run_simple(&mut t, "a.service", 10);
        t.request("a.service", JobType::TryReload);
        t.spawned("a.service", Role::Control, 11);
        assert_eq!(
            t.exit("a.service", 11, 0),
            ["a.service timer off", "a.service reload done"]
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
        assert!(effects.contains(&"c.service kill Unit 15".to_string()));
        // The start half checks the condition, once the stop is done.
        let effects = t.exit("c.service", 10, 0);
        assert!(
            effects
                .iter()
                .any(|e| e.contains("skipped, ConditionPathExists=")),
            "{effects:?}"
        );
        assert_eq!(effects.last().unwrap(), "c.service restart done");
        assert_eq!(t.state("c.service"), "inactive");
        assert!(t.ex.jobs().iter().all(|j| j.unit != n("c.service")));
        // An assert fails the restart, once the stop is done.
        t.request("a.service", JobType::Restart);
        let effects = t.exit("a.service", 20, 0);
        assert_eq!(effects.last().unwrap(), "a.service restart assert");
        assert_eq!(t.state("a.service"), "inactive");
        // A target is stopped and not started again.
        let effects = t.request("t.target", JobType::Restart);
        assert_eq!(effects.last().unwrap(), "t.target restart done");
        assert_eq!(t.state("t.target"), "inactive");
    }

    /// A restart of what a unit waiting to restart on its own requires and is ordered after
    /// (measured, `restart-order-autorestart`): the unit's restart stops it there, and its start
    /// waits for the other's, instead of the `RestartSec=` timer starting it in between.
    #[test]
    fn a_restart_keeps_a_unit_waiting_to_restart_on_its_own_from_starting_out_of_order() {
        let mut t = units(&[
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            (
                "u.service",
                "Requires=b.service\nAfter=b.service\n[Service]\nExecStart=/bin/u\nRestart=always\nRestartSec=1\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "u.service", 11);
        t.exit("u.service", 11, 1);
        assert_eq!(t.state("u.service"), "activating");
        // u has nothing left to stop: its stop half is done at once, and b's runs.
        assert_eq!(
            t.request("b.service", JobType::Restart),
            [
                "u.service timer off",
                "b.service kill Unit 15",
                "b.service kill Unit 18",
                "b.service timer on"
            ]
        );
        assert_eq!(t.state("u.service"), "inactive");
        // The RestartSec= timer is gone: nothing starts u while b is down.
        let later = t.now + std::time::Duration::from_secs(2);
        assert!(!show(&t.ex.timer(&n("u.service"), later))
            .iter()
            .any(|e| e.starts_with("u.service spawn")));
        assert_eq!(t.state("u.service"), "inactive");
        t.exit("b.service", 10, 0);
        // u starts once b is up, as a start job does (NRestarts zeroed).
        let effects = t.spawned("b.service", Role::Main, 12);
        assert_eq!(effects.last().unwrap(), "u.service spawn Main /bin/u");
        assert_eq!(
            t.spawned("u.service", Role::Main, 13),
            ["u.service timer off", "u.service restart done"]
        );
        let Some(Kind::Service(u)) = t.ex.units.get(&n("u.service")) else {
            panic!("u.service is a service");
        };
        assert_eq!(u.restarts(), 0);
    }

    /// `FileDescriptorStorePreserve=restart` keeps the store across a restart job's stop for its
    /// start; a start half that never starts the service lets go of it, as a stop does.
    #[test]
    fn a_restart_whose_start_half_never_starts_releases_the_store() {
        let dir = TempDir::new();
        let flag = dir.write("flag", "");
        let store = "FileDescriptorStoreMax=1\nFileDescriptorStorePreserve=restart\n";
        let mut t = units(&[
            (
                "c.service",
                &format!(
                    "ConditionPathExists={}\n[Service]\nExecStart=/bin/c\n{store}",
                    flag.display()
                ),
            ),
            (
                "k.service",
                &format!("[Service]\nExecStart=/bin/k\n{store}"),
            ),
            (
                "d.service",
                &format!("[Service]\nExecStart=/bin/d\n{store}"),
            ),
            (
                "e.service",
                &format!("JobTimeoutSec=5\n[Service]\nExecStart=/bin/e\n{store}"),
            ),
            (
                "w.service",
                "Before=d.service e.service\n[Service]\nExecStart=/bin/w\n",
            ),
            (
                "x.service",
                &format!("[Service]\nExecStart=/bin/x\n{store}"),
            ),
        ]);
        let released = |effects: &[String], unit: &str| {
            effects
                .iter()
                .any(|e| *e == format!("{unit} fd store Release"))
        };
        // The condition rules the start half out.
        t.up("c.service", 10);
        std::fs::remove_file(&flag).unwrap();
        assert!(!released(
            &t.request("c.service", JobType::Restart),
            "c.service"
        ));
        let effects = t.exit("c.service", 10, 0);
        // Released once the job is over, as systemd releases a unit's resources once nothing
        // more is to come for it.
        let tail = &effects[effects.len() - 2..];
        assert_eq!(
            tail,
            ["c.service restart done", "c.service fd store Release"]
        );
        // The start half starts it: kept.
        t.up("k.service", 20);
        t.request("k.service", JobType::Restart);
        let mut effects = t.exit("k.service", 20, 0);
        effects.extend(t.spawned("k.service", Role::Main, 21));
        assert!(!released(&effects, "k.service"), "{effects:?}");
        assert_eq!(effects.last().unwrap(), "k.service restart done");
        // Start halves waiting behind a unit still stopping: one times out, a stop replaces the
        // other.
        t.up("w.service", 30);
        t.up("d.service", 31);
        t.up("e.service", 32);
        t.request("w.service", JobType::Stop);
        t.request("d.service", JobType::Restart);
        let effects = t.exit("d.service", 31, 0);
        assert!(!released(&effects, "d.service"), "{effects:?}");
        assert_eq!(t.state("d.service"), "inactive");
        t.request("e.service", JobType::Restart);
        let effects = t.exit("e.service", 32, 0);
        assert!(!released(&effects, "e.service"), "{effects:?}");
        let job = t.job_id("e.service");
        let later = t.now + std::time::Duration::from_secs(10);
        let effects = show(&t.ex.job_timer(job, later));
        assert!(
            effects.contains(&"e.service restart timeout".to_string()),
            "{effects:?}"
        );
        assert!(released(&effects, "e.service"), "{effects:?}");
        assert_eq!(t.state("e.service"), "inactive");
        let effects = t.request("d.service", JobType::Stop);
        assert!(released(&effects, "d.service"), "{effects:?}");
        // A plain restart of a unit that is down keeps nothing back and releases nothing extra.
        let effects = t.request("x.service", JobType::Restart);
        assert!(!released(&effects, "x.service"), "{effects:?}");
    }

    #[test]
    fn units_that_run_nothing_restart_at_once() {
        let mut t = units(&[
            ("a.target", ""),
            ("x.socket", "[Socket]\nListenStream=/run/x\n"),
            ("t.path", "[Path]\nPathExists=/p\n"),
        ]);
        assert_eq!(
            t.request("a.target", JobType::Restart),
            ["a.target start done"]
        );
        assert_eq!(t.state("a.target"), "active");
        assert_eq!(
            t.request("a.target", JobType::Restart),
            ["a.target restart done"]
        );
        assert_eq!(t.state("a.target"), "active");
        assert_eq!(
            t.request("x.socket", JobType::Restart),
            [
                "log x.socket: ignoring ListenStream=/run/x (not implemented yet)",
                "x.socket start done"
            ]
        );
        assert_eq!(t.state("x.socket"), "active");
        let effects = t.request("t.path", JobType::Restart);
        assert_eq!(
            effects,
            [
                "log t.path: ignoring PathExists=/p (not implemented yet)",
                "log t.path: not started: path units are not supported by droidc yet",
                "t.path start done"
            ]
        );
        assert_eq!(t.state("t.path"), "inactive");
        // A try-restart of one that is up is a restart.
        assert_eq!(
            t.request("a.target", JobType::TryRestart),
            ["a.target restart done"]
        );
    }

    /// #12: an active timer starts its unit each time it elapses, and works out the next time
    /// from when that unit last came up.
    #[test]
    fn a_timer_starts_its_unit_each_time_it_elapses() {
        let mut t = units(&[
            ("a.timer", "[Timer]\nOnActiveSec=10\nOnUnitActiveSec=30\n"),
            (
                "a.service",
                "[Service]\nType=oneshot\nExecStart=/bin/tick\n",
            ),
        ]);
        let begin = t.now;
        t.ex.set_boot(begin);
        assert_eq!(
            t.request("a.timer", JobType::Start),
            ["a.timer timer on", "a.timer start done"]
        );
        assert_eq!(t.state("a.timer"), "active");
        assert_eq!(
            t.ex.next_timer(),
            Some((begin + Duration::from_secs(10), false))
        );
        // Asked too early, nothing starts and the same time stands.
        t.now = begin + Duration::from_secs(5);
        let early = show(&t.ex.timer(&n("a.timer"), t.now));
        assert_eq!(early, ["a.timer timer on"]);
        assert_eq!(t.state("a.service"), "inactive");

        t.now = begin + Duration::from_secs(10);
        let effects = show(&t.ex.timer(&n("a.timer"), t.now));
        assert_eq!(logs(&effects), ["a.service: starting: a.timer elapsed"]);
        assert!(
            effects.contains(&"a.service spawn Main /bin/tick".to_string()),
            "{effects:?}"
        );
        // The service came up at 10: thirty seconds on from that.
        assert_eq!(
            t.ex.next_timer(),
            Some((begin + Duration::from_secs(40), false))
        );
        t.spawned("a.service", Role::Main, 7);
        t.exit("a.service", 7, 0);

        t.now = begin + Duration::from_secs(40);
        let effects = show(&t.ex.timer(&n("a.timer"), t.now));
        assert!(
            effects.contains(&"a.service spawn Main /bin/tick".to_string()),
            "{effects:?}"
        );
        assert_eq!(
            t.ex.next_timer(),
            Some((begin + Duration::from_secs(70), false))
        );

        // Stopped, it elapses no more.
        t.request("a.timer", JobType::Stop);
        assert_eq!(t.ex.next_timer(), None);
        assert!(logs(&show(&t.ex.timer(&n("a.timer"), t.now))).is_empty());
    }

    /// `OnCalendar=` waits for the wall clock, and follows it when it is set again.
    #[test]
    fn a_calendar_timer_follows_the_wall_clock() {
        let mut t = units(&[
            (
                "wake.timer",
                "[Timer]\nOnCalendar=*-*-* 07:00\nUnit=alarm.service\nWakeSystem=yes\n",
            ),
            (
                "alarm.service",
                "[Service]\nType=oneshot\nExecStart=/bin/ring\n",
            ),
        ]);
        let effects = t.request("wake.timer", JobType::Start);
        assert!(
            effects.contains(
                &"log wake.timer: OnCalendar= waits for the wall clock, which was not given"
                    .to_string()
            ),
            "{effects:?}"
        );
        assert_eq!(t.ex.next_timer(), None);
        // 2026-12-24 00:00:00 UTC, local time two hours ahead: 07:00 local is in five hours.
        let midnight = 1_798_070_400;
        let set = show(&t.ex.set_wall_clock(t.now, midnight, 7200));
        assert_eq!(set, ["wake.timer timer on"]);
        let hour = Duration::from_secs(3600);
        assert_eq!(t.ex.next_timer(), Some((t.now + 5 * hour, true)));
        // Suspended for four and a half hours: the monotonic clock stood still, the wall clock
        // did not, and the caller says so.
        t.ex.set_wall_clock(t.now, midnight + 4 * 3600 + 1800, 7200);
        assert_eq!(t.ex.next_timer(), Some((t.now + hour / 2, true)));
        t.now += hour / 2;
        let effects = show(&t.ex.timer(&n("wake.timer"), t.now));
        assert_eq!(
            logs(&effects),
            ["alarm.service: starting: wake.timer elapsed"]
        );
        // And again the next day.
        assert_eq!(t.ex.next_timer(), Some((t.now + 24 * hour, true)));
    }

    #[test]
    fn a_timer_with_nothing_left_goes_inactive_only_if_it_asks_to() {
        for (setting, state) in [("", "active"), ("RemainAfterElapse=no\n", "inactive")] {
            let mut t = units(&[
                ("a.timer", &format!("[Timer]\nOnActiveSec=1\n{setting}")),
                (
                    "a.service",
                    "[Service]\nType=oneshot\nExecStart=/bin/once\n",
                ),
            ]);
            t.request("a.timer", JobType::Start);
            t.now += Duration::from_secs(1);
            t.ex.timer(&n("a.timer"), t.now);
            assert_eq!(t.state("a.timer"), state, "{setting:?}");
            assert_eq!(t.ex.next_timer(), None);
        }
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
        // Down: reload-or-restart starts it, planned and reported as a start; up, it reloads.
        let mut t = units(&[(
            "a.service",
            "[Service]\nExecStart=/bin/a\nExecReload=/bin/reload\n",
        )]);
        let effects = t.request("a.service", JobType::ReloadOrRestart);
        assert_eq!(effects.last().unwrap(), "a.service spawn Main /bin/a");
        assert_eq!(
            t.spawned("a.service", Role::Main, 10),
            ["a.service timer off", "a.service start done"]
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
        // Ordered as a stop, it runs first, finds nothing to stop, and waits again as the start
        // it is now.
        let w = t.ex.jobs().into_iter().find(|j| j.unit == n("w.target"));
        assert_eq!(w.map(|j| j.ty), Some(JobType::Start));
        assert_eq!(t.state("w.target"), "inactive");
        // A reload of a running start can't join it: it waits behind.
        t.spawned("a.service", Role::Control, 10);
        let id = t.job_id("a.service");
        assert_eq!(t.request("a.service", JobType::Reload), [] as [String; 0]);
        let jobs = |t: &T| -> Vec<String> {
            t.ex.jobs()
                .iter()
                .filter(|j| j.unit == n("a.service"))
                .map(|j| j.ty.to_string())
                .collect()
        };
        assert_eq!(jobs(&t), ["start", "reload"]);
        // A restart makes the running start a restart, which runs again from its stop half,
        // stopping the start under way, as systemd re-runs a running job merged into a restart
        // (`tests/differential/restart-order-queued.case`); the reload still waits behind it.
        assert_eq!(
            t.request("a.service", JobType::Restart),
            ["a.service kill Unit 15", "a.service kill Unit 18"]
        );
        assert_eq!(t.job_id("a.service"), id);
        assert_eq!(jobs(&t), ["restart", "reload"]);
        // A start joins the running restart.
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
        assert_eq!(infos[0].ty, JobType::Restart);
        assert_eq!(infos[0].id, id);
        // A stop drops the waiting job and replaces the running one, joining its stop.
        assert_eq!(
            t.request("a.service", JobType::Stop),
            ["a.service reload canceled", "a.service restart canceled"]
        );
    }

    #[test]
    fn a_check_merged_into_a_waiting_try_restart_still_fails_on_a_unit_that_is_down() {
        let mut t = units(&[
            (
                "d.service",
                "After=b.service\n[Service]\nExecStart=/bin/d\nExecStop=/bin/dstop\n",
            ),
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            ("a.target", "Requisite=b.service\nAfter=b.service\n"),
        ]);
        run_simple(&mut t, "d.service", 10);
        t.request("d.service", JobType::Stop);
        t.spawned("d.service", Role::Control, 11);
        // b's try-restart, ordered as a stop, waits for d's stop; a's check of b merges into it.
        assert_eq!(
            t.request("b.service", JobType::TryRestart),
            [] as [String; 0]
        );
        let id = t.job_id("b.service");
        assert_eq!(t.request("a.target", JobType::Start), [] as [String; 0]);
        assert_eq!(t.job_id("b.service"), id);
        // b is down when it runs: the try-restart does nothing, and the check fails a.
        t.exit("d.service", 11, 0);
        let effects = t.exit("d.service", 10, 0);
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
                "d.service",
                "After=b.service\n[Service]\nExecStart=/bin/d\nExecStop=/bin/dstop\n",
            ),
            ("b.service", "[Service]\nExecStart=/bin/b\n"),
            ("a.target", "Requisite=b.service\nAfter=b.service\n"),
        ]);
        t.up("b.service", 20);
        run_simple(&mut t, "d.service", 10);
        t.request("d.service", JobType::Stop);
        t.spawned("d.service", Role::Control, 11);
        t.request("b.service", JobType::TryRestart);
        t.request("a.target", JobType::Start);
        // Up, b is restarted (reported as a restart, as systemd collapses it), and a starts once
        // it is.
        t.exit("d.service", 11, 0);
        let effects = t.exit("d.service", 10, 0);
        assert!(effects.contains(&"b.service kill Unit 15".to_string()));
        t.ex.exited(&n("b.service"), 20, None, Some(15), t.now);
        t.ex.processes_gone(&n("b.service"), t.now);
        assert_eq!(
            t.spawned("b.service", Role::Main, 21),
            [
                "b.service timer off",
                "b.service restart done",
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
            ["r.service timer off", "r.service start done"]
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
            ["r.service timer off", "r.service start done"]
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

    /// The log lines among `effects`, without the `log ` prefix.
    fn logs(effects: &[String]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|e| e.strip_prefix("log "))
            .collect()
    }

    /// Starts `unit`, a simple service, with `pid` as its main process.
    fn run_simple(t: &mut T, unit: &str, pid: u32) {
        t.request(unit, JobType::Start);
        t.spawned(unit, Role::Main, pid);
        assert_eq!(t.state(unit), "active", "{unit}");
    }

    /// `systemd.unit(5)`, `BindsTo=`: besides what `Requires=` does, it "also does so when a
    /// listed unit stops unexpectedly (which includes when it fails)". `Requires=` and `PartOf=`
    /// don't: a unit deactivating on its own "is not propagated to units having a Requires=
    /// dependency", and `PartOf=` is "limited to stopping and restarting of units".
    #[test]
    fn binds_to_stops_the_binding_unit_when_the_bound_one_stops_or_fails_on_its_own() {
        for (code, state) in [(0, "inactive"), (1, "failed")] {
            let mut t = units(&[
                ("b.service", "[Service]\nExecStart=/bin/b\n"),
                (
                    "a.service",
                    "BindsTo=b.service\n[Service]\nExecStart=/bin/a\n",
                ),
                (
                    "r.service",
                    "Requires=b.service\n[Service]\nExecStart=/bin/r\n",
                ),
                (
                    "p.service",
                    "PartOf=b.service\n[Service]\nExecStart=/bin/p\n",
                ),
            ]);
            run_simple(&mut t, "b.service", 10);
            run_simple(&mut t, "a.service", 11);
            run_simple(&mut t, "r.service", 12);
            run_simple(&mut t, "p.service", 13);
            let effects = t.exit("b.service", 10, code);
            assert_eq!(
                logs(&effects),
                [format!(
                    "a.service: stopping: b.service, which it is bound to (BindsTo=), is {state}"
                )]
            );
            assert!(effects.contains(&"a.service kill Unit 15".to_string()));
            assert_eq!(t.state("b.service"), state);
            assert_eq!(t.state("a.service"), "deactivating");
            assert_eq!(t.state("r.service"), "active");
            assert_eq!(t.state("p.service"), "active");
            assert_eq!(
                t.exit("a.service", 11, 0),
                ["a.service timer off", "a.service stop done"]
            );
            assert_eq!(t.state("a.service"), "inactive");
        }
    }

    /// A stop job on the bound unit stops the binding one in the same transaction (planned by
    /// [`crate::job`]), so going down through it adds no second stop; `PartOf=` units go with it.
    #[test]
    fn a_stop_job_on_a_bound_unit_is_not_propagated_twice() {
        let mut t = units(&[
            ("b.target", ""),
            ("a.target", "BindsTo=b.target\n"),
            ("p.target", "PartOf=b.target\n"),
        ]);
        t.request("a.target", JobType::Start);
        t.request("p.target", JobType::Start);
        let effects = t.request("b.target", JobType::Stop);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        for unit in ["a.target", "b.target", "p.target"] {
            assert_eq!(t.state(unit), "inactive", "{unit}");
        }
    }

    /// `BindsTo=` on a unit a condition skipped, as systemd 262 does it
    /// (`tests/differential/bindsto-condition.case`, `bindsto-inactive.case`): a start ordered
    /// after it fails with `dependency` before it runs, and a unit not ordered after it is stopped
    /// once it is active. Types the stand-in doesn't run neither fail nor stop anything, as they
    /// don't fail a `Requisite=` check, and a path unit bound to the skipped unit is skipped as ever.
    #[test]
    fn binds_to_a_unit_a_condition_skipped() {
        let mut t = units(&[
            (
                "all.target",
                "Wants=a.target c.target d.target e.target y.path\n",
            ),
            (
                "b.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/b\n",
            ),
            ("a.target", "BindsTo=b.service\nAfter=b.service\n"),
            ("c.target", "BindsTo=b.service\n"),
            ("d.target", "BindsTo=x.path\nAfter=x.path\n"),
            ("e.target", "BindsTo=x.path\n"),
            ("x.path", ""),
            ("y.path", "BindsTo=b.service\nAfter=b.service\n"),
        ]);
        let effects = t.request("all.target", JobType::Start);
        let logs = logs(&effects);
        for line in [
            "a.target: dependency failed: bound to b.service (BindsTo=, After=), which is inactive",
            "c.target: stopping: b.service, which it is bound to (BindsTo=), is inactive",
        ] {
            assert!(logs.contains(&line), "{line}: {effects:?}");
        }
        assert_eq!(logs.iter().filter(|l| l.contains("BindsTo=")).count(), 2);
        for job in [
            "a.target start dependency",
            "c.target start done",
            "c.target stop done",
            "y.path start done",
        ] {
            assert!(effects.contains(&job.to_string()), "{job}: {effects:?}");
        }
        for (unit, state) in [
            ("b.service", "inactive"),
            ("a.target", "inactive"),
            ("c.target", "inactive"),
            ("d.target", "active"),
            ("e.target", "active"),
            ("all.target", "active"),
        ] {
            assert_eq!(t.state(unit), state, "{unit}");
        }
    }

    /// `OnFailure=`: "units that are activated when this unit enters the "failed" state";
    /// `OnSuccess=`: "... the "inactive" state". They start as dependencies, so
    /// `RefuseManualStart=` doesn't refuse them.
    #[test]
    fn on_failure_and_on_success_start_their_units() {
        let mut t = units(&[
            (
                "a.service",
                "OnFailure=fail.service\nOnSuccess=ok.target\n[Service]\nExecStart=/bin/a\n",
            ),
            (
                "fail.service",
                "RefuseManualStart=yes\n[Service]\nType=oneshot\nExecStart=/bin/handle\n",
            ),
            ("ok.target", ""),
        ]);
        run_simple(&mut t, "a.service", 10);
        let effects = t.exit("a.service", 10, 1);
        assert_eq!(
            logs(&effects),
            ["fail.service: starting: a.service is failed (OnFailure=)"]
        );
        assert!(effects.contains(&"fail.service spawn Main /bin/handle".to_string()));
        assert_eq!(t.state("ok.target"), "inactive");
        // A clean exit, and an explicit stop, end inactive.
        run_simple(&mut t, "a.service", 11);
        let effects = t.exit("a.service", 11, 0);
        assert_eq!(
            logs(&effects),
            ["ok.target: starting: a.service is inactive (OnSuccess=)"]
        );
        assert_eq!(t.state("ok.target"), "active");
        t.request("ok.target", JobType::Stop);
        run_simple(&mut t, "a.service", 12);
        t.request("a.service", JobType::Stop);
        let effects = t.exit("a.service", 12, 0);
        assert!(logs(&effects).contains(&"ok.target: starting: a.service is inactive (OnSuccess=)"));
        assert_eq!(t.state("ok.target"), "active");
        // The handler was started, refused manual starts notwithstanding, and is still running.
        assert_eq!(t.state("fail.service"), "activating");
        // `systemctl reset-failed` takes a unit from failed to inactive without it having run:
        // nothing is started.
        t.request("ok.target", JobType::Stop);
        run_simple(&mut t, "a.service", 13);
        t.exit("a.service", 13, 1);
        t.request("ok.target", JobType::Stop);
        t.ex.reset_failed(&n("a.service"));
        assert_eq!(t.state("a.service"), "inactive");
        assert!(t.ex.timer(&n("a.service"), t.now).is_empty());
        assert_eq!(t.state("ok.target"), "inactive");
    }

    /// A restart job's stop half passes through `inactive`, or `failed` when the stop fails, as
    /// systemd's does (`tests/differential/restart-passes-down.case`, #36): `OnSuccess=` or
    /// `OnFailure=` units start, and what is bound to the unit isn't stopped.
    #[test]
    fn a_restart_passes_through_inactive_or_failed() {
        let mut t = units(&[
            (
                "a.service",
                "OnFailure=fail.target\nOnSuccess=ok.target\n[Service]\nExecStart=/bin/a\n\
                 ExecStop=/bin/stop\n",
            ),
            ("fail.target", ""),
            ("ok.target", ""),
            (
                "b.service",
                "BindsTo=a.service\n[Service]\nExecStart=/bin/b\n",
            ),
        ]);
        run_simple(&mut t, "a.service", 10);
        run_simple(&mut t, "b.service", 20);
        t.request("a.service", JobType::Restart);
        t.spawned("a.service", Role::Control, 11);
        t.exit("a.service", 11, 0);
        let effects = t.exit("a.service", 10, 0);
        assert_eq!(
            logs(&effects),
            ["ok.target: starting: a.service is inactive (OnSuccess=)"]
        );
        assert_eq!(t.state("ok.target"), "active");
        assert_eq!(t.state("fail.target"), "inactive");
        assert_eq!(t.state("a.service"), "activating");
        t.spawned("a.service", Role::Main, 12);
        assert_eq!(t.state("a.service"), "active");
        // b was restarted with it (a restart propagates as a try-restart), not stopped.
        assert!(t
            .ex
            .jobs()
            .iter()
            .any(|j| j.unit == n("b.service") && j.ty == JobType::Restart));
        // A stop that fails: through failed, and the new start's result is success.
        t.request("ok.target", JobType::Stop);
        t.request("a.service", JobType::Restart);
        t.spawned("a.service", Role::Control, 13);
        t.exit("a.service", 13, 1);
        let effects = t.exit("a.service", 12, 0);
        assert_eq!(
            logs(&effects),
            ["fail.target: starting: a.service is failed (OnFailure=)"]
        );
        assert_eq!(t.state("fail.target"), "active");
        assert_eq!(t.state("ok.target"), "inactive");
        t.spawned("a.service", Role::Main, 14);
        let s = t.ex.service(&n("a.service")).unwrap();
        assert_eq!(s.result().as_str(), "success");
        assert_eq!(t.state("a.service"), "active");
    }

    /// A restart whose start the start limit refuses: the service passes through inactive (or
    /// failed, its stop failing) and then fails, and with no job left to bring it back, what is
    /// bound to it is stopped (`tests/differential/restart-refused.case`).
    #[test]
    fn a_refused_restart_stops_what_is_bound_to_the_unit() {
        for (stop_code, hook) in [(0, "ok.target"), (1, "fail.target")] {
            let mut t = units(&[
                (
                    "a.service",
                    "StartLimitBurst=1\nOnSuccess=ok.target\nOnFailure=fail.target\n\
                     [Service]\nExecStart=/bin/a\nExecStop=/bin/stop\n",
                ),
                ("ok.target", ""),
                ("fail.target", ""),
                (
                    "b.service",
                    "BindsTo=a.service\n[Service]\nExecStart=/bin/b\n",
                ),
            ]);
            run_simple(&mut t, "a.service", 10);
            run_simple(&mut t, "b.service", 20);
            t.request("a.service", JobType::Restart);
            // b is restarted with it (a try-restart), and is up again first.
            t.exit("b.service", 20, 0);
            t.spawned("b.service", Role::Main, 21);
            assert_eq!(t.state("b.service"), "active");
            t.spawned("a.service", Role::Control, 11);
            t.exit("a.service", 11, stop_code);
            let effects = t.exit("a.service", 10, 0);
            assert!(
                effects.contains(&"a.service restart failed".to_string()),
                "{effects:?}"
            );
            assert_eq!(t.state("a.service"), "failed");
            assert_eq!(t.state(hook), "active", "{stop_code}");
            let (passed, kind) = if stop_code == 0 {
                ("inactive", "OnSuccess")
            } else {
                ("failed", "OnFailure")
            };
            let mut expected = vec![
                "a.service: start request repeated too quickly (StartLimitBurst=1 within 10s), \
                 refusing to start"
                    .to_string(),
                format!("{hook}: starting: a.service is {passed} ({kind}=)"),
                format!(
                    "b.service: stopping: a.service, which it is bound to (BindsTo=), is {passed}"
                ),
            ];
            if stop_code == 0 {
                // Then failed, by the start limit.
                expected.push("fail.target: starting: a.service is failed (OnFailure=)".into());
            }
            assert_eq!(logs(&effects), expected, "{stop_code}");
        }
    }

    /// A restart of a service with nothing to run on start (`RemainAfterExit=yes`, only
    /// `ExecStop=`): the restart job is done within the call that ends the stop, before the pass
    /// through inactive is reacted to, and still what is bound to it isn't stopped
    /// (`tests/differential/restart-instant.case`).
    #[test]
    fn a_restart_done_at_once_spares_what_is_bound_to_the_unit() {
        let mut t = units(&[
            (
                "a.service",
                "OnSuccess=ok.target\n[Service]\nType=oneshot\nRemainAfterExit=yes\n\
                 ExecStop=/bin/stop\n",
            ),
            ("ok.target", ""),
            (
                "b.service",
                "BindsTo=a.service\n[Service]\nExecStart=/bin/b\n",
            ),
        ]);
        t.request("a.service", JobType::Start);
        assert_eq!(t.state("a.service"), "active");
        run_simple(&mut t, "b.service", 20);
        t.request("a.service", JobType::Restart);
        t.exit("b.service", 20, 0);
        t.spawned("b.service", Role::Main, 21);
        assert_eq!(t.state("b.service"), "active");
        t.spawned("a.service", Role::Control, 11);
        let effects = t.exit("a.service", 11, 0);
        assert!(
            effects.contains(&"a.service restart done".to_string()),
            "{effects:?}"
        );
        assert_eq!(
            logs(&effects),
            ["ok.target: starting: a.service is inactive (OnSuccess=)"]
        );
        assert_eq!(t.state("a.service"), "active");
        assert_eq!(t.state("b.service"), "active");
    }

    /// A start job that waits for a service stopping on its own: the service goes down in
    /// between, starting its `OnSuccess=` units, before the start.
    #[test]
    fn a_start_waiting_for_a_service_to_stop_passes_through_inactive() {
        let mut t = units(&[
            (
                "a.service",
                "OnSuccess=ok.target\n[Service]\nExecStart=/bin/a\nExecStopPost=/bin/post\n",
            ),
            ("ok.target", ""),
        ]);
        run_simple(&mut t, "a.service", 10);
        t.exit("a.service", 10, 0);
        assert_eq!(t.state("a.service"), "deactivating");
        t.request("a.service", JobType::Start);
        t.spawned("a.service", Role::Control, 11);
        let effects = t.exit("a.service", 11, 0);
        assert_eq!(
            logs(&effects),
            ["ok.target: starting: a.service is inactive (OnSuccess=)"]
        );
        assert_eq!(t.state("ok.target"), "active");
        assert_eq!(t.state("a.service"), "activating");
    }

    /// A restart of an active target stops and starts it: its `OnSuccess=` units start, what is
    /// bound to it stays up, and what it upholds and is down is started again (here a target a
    /// condition keeps down).
    #[test]
    fn a_target_restart_passes_through_inactive() {
        let mut t = units(&[
            ("t.target", "OnSuccess=ok.target\nUpholds=u.target\n"),
            ("ok.target", ""),
            ("u.target", "ConditionPathExists=/nonexistent/rookery\n"),
            ("b.target", "BindsTo=t.target\n"),
        ]);
        t.request("t.target", JobType::Start);
        t.request("b.target", JobType::Start);
        assert_eq!(t.state("u.target"), "inactive");
        let effects = t.request("t.target", JobType::Restart);
        let logs = logs(&effects);
        assert!(
            logs.contains(&"ok.target: starting: t.target is inactive (OnSuccess=)"),
            "{logs:?}"
        );
        assert!(
            logs.contains(&"u.target: starting: t.target upholds it (Upholds=)"),
            "{logs:?}"
        );
        assert!(
            !logs.iter().any(|l| l.starts_with("b.target: stopping")),
            "{logs:?}"
        );
        assert!(effects.contains(&"t.target restart done".to_string()));
        assert_eq!(t.state("t.target"), "active");
        assert_eq!(t.state("ok.target"), "active");
        assert_eq!(t.state("b.target"), "active");
    }

    /// `OnFailureJobMode=`/`OnSuccessJobMode=`: how the units "will be enqueued", `replace` by
    /// default; with `isolate` "only a single unit may be listed".
    #[test]
    fn on_failure_job_modes() {
        let mut t = units(&[
            (
                "a.service",
                "OnFailure=h.target i.target\nOnFailureJobMode=isolate\n[Service]\nExecStart=/bin/a\n",
            ),
            (
                "b.service",
                "OnFailure=h.target\nOnFailureJobMode=fail\n[Service]\nExecStart=/bin/b\n",
            ),
            ("h.target", "Conflicts=x.target\n"),
            ("i.target", ""),
            ("x.target", "After=s.service\n"),
            ("s.service", "[Service]\nExecStart=/bin/s\n"),
        ]);
        run_simple(&mut t, "a.service", 10);
        let effects = t.exit("a.service", 10, 1);
        assert_eq!(
            logs(&effects),
            ["a.service: OnFailureJobMode=isolate allows one unit in OnFailure=, not 2; starting none"]
        );
        assert_eq!(t.state("h.target"), "inactive");
        // In fail mode, a start that would reverse a queued job is refused and logged: here the
        // start of x.target, waiting for s.service, which h.target conflicts with.
        run_simple(&mut t, "b.service", 11);
        t.request("s.service", JobType::Start);
        t.request("x.target", JobType::Start);
        assert_eq!(t.ex.jobs().len(), 2);
        let effects = t.exit("b.service", 11, 1);
        assert_eq!(
            logs(&effects),
            ["h.target: starting: b.service is failed (OnFailure=); not queued: transaction would reverse the queued start job of x.target"]
        );
        assert_eq!(t.state("h.target"), "inactive");
        assert_eq!(t.ex.jobs().len(), 2);
    }

    /// `systemd.service(5)`, `RestartMode=`: `normal` "restarts by going through a failed/inactive
    /// state"; `direct` skips it, and "OnSuccess= and OnFailure= are skipped". Units bound to it
    /// stop under `normal` like for any unit going down.
    #[test]
    fn automatic_restarts_pass_through_failed_unless_restart_mode_is_direct() {
        let mut t = units(&[
            (
                "n.service",
                "OnFailure=h.target\n[Service]\nExecStart=/bin/n\nRestart=on-failure\n",
            ),
            (
                "d.service",
                "OnFailure=h.target\n[Service]\nExecStart=/bin/d\nRestart=on-failure\nRestartMode=direct\n",
            ),
            ("bn.target", "BindsTo=n.service\n"),
            ("bd.target", "BindsTo=d.service\n"),
            ("h.target", ""),
        ]);
        run_simple(&mut t, "d.service", 10);
        t.request("bd.target", JobType::Start);
        let effects = t.exit("d.service", 10, 1);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(
            t.ex.service(&n("d.service")).unwrap().state(),
            SubState::AutoRestart
        );
        assert_eq!(t.state("h.target"), "inactive");
        assert_eq!(t.state("bd.target"), "active");
        run_simple(&mut t, "n.service", 11);
        t.request("bn.target", JobType::Start);
        let effects = t.exit("n.service", 11, 1);
        assert_eq!(
            logs(&effects),
            [
                "h.target: starting: n.service is failed (OnFailure=)",
                "bn.target: stopping: n.service, which it is bound to (BindsTo=), is failed",
            ]
        );
        assert_eq!(
            t.ex.service(&n("n.service")).unwrap().state(),
            SubState::AutoRestart
        );
        assert_eq!(t.state("h.target"), "active");
        assert_eq!(t.state("bn.target"), "inactive");
    }

    /// `Upholds=`: "as long as this unit is up, all units listed in Upholds= are started whenever
    /// found to be inactive or failed, and no job is queued for them ... The restart happens
    /// without delay, and usual per-unit rate-limit applies."
    #[test]
    fn upholds_restarts_a_unit_until_its_start_limit() {
        let mut t = units(&[
            ("h.target", "Upholds=u.service\n"),
            (
                "u.service",
                "StartLimitBurst=2\nStartLimitIntervalSec=1h\n[Service]\nExecStart=/bin/u\n",
            ),
        ]);
        t.request("h.target", JobType::Start);
        t.spawned("u.service", Role::Main, 10);
        assert_eq!(t.state("u.service"), "active");
        let effects = t.exit("u.service", 10, 0);
        assert_eq!(
            logs(&effects),
            ["u.service: starting: h.target upholds it (Upholds=)"]
        );
        assert!(effects.contains(&"u.service spawn Main /bin/u".to_string()));
        t.spawned("u.service", Role::Main, 11);
        // The third start in the interval is refused, and a refused start changes nothing, so
        // nothing tries again.
        let effects = t.exit("u.service", 11, 1);
        let lines = logs(&effects);
        assert_eq!(
            lines[0],
            "u.service: starting: h.target upholds it (Upholds=)"
        );
        assert!(lines[1].contains("refusing to start"), "{lines:?}");
        assert_eq!(lines.len(), 2);
        assert_eq!(t.state("u.service"), "failed");
        assert!(t.ex.jobs().is_empty());
        // Only while the holder is up.
        t.ex.reset_failed(&n("u.service"));
        t.request("h.target", JobType::Stop);
        t.request("u.service", JobType::Start);
        t.spawned("u.service", Role::Main, 12);
        let effects = t.exit("u.service", 12, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("u.service"), "inactive");
    }

    /// A holder coming up starts what it upholds that is down with no job, once: a start skipped
    /// by a condition or of a type the stand-in doesn't run leaves the unit down without changing
    /// it, so it isn't tried again until something changes.
    #[test]
    fn upholds_starts_down_units_when_the_holder_comes_up_without_looping() {
        let mut t = units(&[
            ("h.target", "Upholds=c.service x.timer\n"),
            (
                "c.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/c\n",
            ),
            ("x.timer", ""),
        ]);
        let effects = t.request("h.target", JobType::Start);
        let lines = logs(&effects);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("c.service: starting"))
                .count(),
            1,
            "{lines:?}"
        );
        assert_eq!(t.state("h.target"), "active");
        assert_eq!(t.state("c.service"), "inactive");
        assert!(t.ex.jobs().is_empty());
    }

    /// `StopWhenUnneeded=`: "this unit will be stopped when it is no longer used ... if no other
    /// active unit requires it".
    #[test]
    fn stop_when_unneeded_stops_a_unit_once_nothing_needs_it() {
        let mut t = units(&[
            ("n.target", "StopWhenUnneeded=yes\n"),
            ("v.service", "Wants=n.target\n[Service]\nExecStart=/bin/v\n"),
            (
                "w.service",
                "Requires=n.target\n[Service]\nExecStart=/bin/w\n",
            ),
        ]);
        run_simple(&mut t, "v.service", 10);
        assert_eq!(t.state("n.target"), "active");
        run_simple(&mut t, "w.service", 11);
        let effects = t.exit("v.service", 10, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("n.target"), "active");
        let effects = t.exit("w.service", 11, 0);
        assert_eq!(
            logs(&effects),
            ["n.target: stopping: no longer needed (StopWhenUnneeded=yes)"]
        );
        assert_eq!(t.state("n.target"), "inactive");
        // Started directly, with nothing that needs it, it is stopped as soon as it is up.
        let effects = t.request("n.target", JobType::Start);
        assert!(
            logs(&effects).contains(&"n.target: stopping: no longer needed (StopWhenUnneeded=yes)")
        );
        assert_eq!(t.state("n.target"), "inactive");
        // A unit with a start queued needs it: started together, it stays.
        t.request("w.service", JobType::Start);
        assert_eq!(t.state("n.target"), "active");
        assert_eq!(t.state("w.service"), "activating");
    }

    /// The same with services that take a while to stop: the bound unit's stop is ordered first
    /// (`After=` reversed for stops), so it is down while the binding unit's stop still waits. That
    /// unit is up with a stop queued, and isn't stopped a second time.
    #[test]
    fn a_waiting_stop_of_a_binding_service_is_not_queued_again() {
        let mut t = units(&[
            (
                "b.service",
                "After=a.service\n[Service]\nExecStart=/bin/b\nExecStop=/bin/stop-b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\n[Service]\nExecStart=/bin/a\nExecStop=/bin/stop-a\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "a.service", 11);
        let effects = t.request("b.service", JobType::Stop);
        assert!(
            effects.contains(&"b.service spawn Control /bin/stop-b MAINPID=10 success".to_string()),
            "{effects:?}"
        );
        assert_eq!(t.state("a.service"), "active");
        let queued = t.ex.jobs();
        assert_eq!(queued.len(), 2, "{queued:?}");
        t.spawned("b.service", Role::Control, 20);
        let mut effects = show(&t.ex.exited(&n("b.service"), 20, Some(0), None, t.now));
        effects.extend(t.exit("b.service", 10, 0));
        assert_eq!(t.state("b.service"), "inactive");
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert!(
            effects.contains(&"a.service spawn Control /bin/stop-a MAINPID=11 success".to_string()),
            "{effects:?}"
        );
        assert_eq!(t.ex.jobs().len(), 1);
    }

    /// `OnFailure=` units start when the unit "enters the "failed" state", whatever it was before:
    /// also from `inactive`, when a start (here one `Upholds=` asks for) is refused by the start
    /// limit. Nothing bound to it reacts, and a refused start of a unit already failed is silent.
    #[test]
    fn on_failure_fires_when_the_start_limit_refuses_a_start_of_an_inactive_unit() {
        let mut t = units(&[
            ("h.target", "Upholds=u.service\n"),
            (
                "u.service",
                "StartLimitBurst=2\nStartLimitIntervalSec=1h\nOnFailure=handler.target\nOnSuccess=ok.target\n[Service]\nExecStart=/bin/u\n",
            ),
            ("handler.target", ""),
            ("ok.target", ""),
        ]);
        t.request("h.target", JobType::Start);
        t.spawned("u.service", Role::Main, 10);
        t.exit("u.service", 10, 0);
        t.spawned("u.service", Role::Main, 11);
        t.request("ok.target", JobType::Stop);
        let effects = t.exit("u.service", 11, 0);
        let lines = logs(&effects);
        assert_eq!(
            lines[0],
            "ok.target: starting: u.service is inactive (OnSuccess=)"
        );
        assert_eq!(
            lines[1],
            "u.service: starting: h.target upholds it (Upholds=)"
        );
        assert!(lines[2].contains("refusing to start"), "{lines:?}");
        assert_eq!(
            lines[3],
            "handler.target: starting: u.service is failed (OnFailure=)"
        );
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(t.state("u.service"), "failed");
        assert_eq!(t.state("handler.target"), "active");
        // Failed to failed: nothing.
        t.request("handler.target", JobType::Stop);
        let tx = Transaction::plan(
            t.ex.graph(),
            &t.ex.snapshot(),
            &n("u.service"),
            JobType::Start,
            JobMode::Replace,
        )
        .unwrap();
        let (_, effects) = t.ex.enqueue(&tx, t.now);
        let effects = show(&effects);
        assert!(
            effects.contains(&"u.service start failed".to_string()),
            "{effects:?}"
        );
        assert!(
            !logs(&effects).iter().any(|l| l.contains("OnFailure")),
            "{effects:?}"
        );
        assert_eq!(t.state("handler.target"), "inactive");
    }

    /// `Restart=always` with clean exits: the automatic restart the start limit refuses ends
    /// `failed`, and `OnFailure=` runs.
    #[test]
    fn on_failure_fires_when_the_start_limit_ends_automatic_restarts() {
        let mut t = units(&[
            (
                "r.service",
                "StartLimitBurst=2\nStartLimitIntervalSec=1h\nOnFailure=handler.target\n[Service]\nExecStart=/bin/r\nRestart=always\n",
            ),
            ("handler.target", ""),
        ]);
        run_simple(&mut t, "r.service", 10);
        t.exit("r.service", 10, 0);
        assert_eq!(
            t.ex.service(&n("r.service")).unwrap().state(),
            SubState::AutoRestart
        );
        t.ex.timer(&n("r.service"), t.now + std::time::Duration::from_secs(1));
        t.spawned("r.service", Role::Main, 11);
        assert_eq!(t.state("r.service"), "active");
        t.exit("r.service", 11, 0);
        let effects = show(
            &t.ex
                .timer(&n("r.service"), t.now + std::time::Duration::from_secs(2)),
        );
        assert!(
            logs(&effects)
                .iter()
                .any(|l| l.contains("refusing to start")),
            "{effects:?}"
        );
        assert!(
            logs(&effects).contains(&"handler.target: starting: r.service is failed (OnFailure=)"),
            "{effects:?}"
        );
        assert_eq!(t.state("r.service"), "failed");
        assert_eq!(t.state("handler.target"), "active");
    }

    /// `Upholds=` acts only while the holder is up: one with a stop queued (waiting here for a unit
    /// that needs it to stop first) doesn't start what it upholds again.
    #[test]
    fn upholds_does_not_restart_a_unit_while_the_holder_is_stopping() {
        let mut t = units(&[
            ("h.service", "Upholds=u.service\n[Service]\nExecStart=/bin/h\n"),
            ("u.service", "[Service]\nExecStart=/bin/u\n"),
            (
                "x.service",
                "Requires=h.service\nAfter=h.service\n[Service]\nExecStart=/bin/x\nExecStop=/bin/stop-x\n",
            ),
        ]);
        t.request("h.service", JobType::Start);
        t.spawned("h.service", Role::Main, 10);
        t.spawned("u.service", Role::Main, 11);
        assert_eq!(t.state("u.service"), "active");
        run_simple(&mut t, "x.service", 12);
        t.request("h.service", JobType::Stop);
        assert_eq!(t.state("h.service"), "active");
        assert_eq!(t.ex.jobs().len(), 2);
        let effects = t.exit("u.service", 11, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("u.service"), "inactive");
        assert_eq!(t.ex.jobs().len(), 2);
    }

    /// `OnSuccess=` reacts to entering `inactive`: a target coming up starts nothing, one stopped
    /// starts its units. With `OnFailureJobMode=replace` every unit listed starts; with `isolate`
    /// and a single unit, that unit is isolated.
    #[test]
    fn handlers_start_only_on_their_state_and_in_their_mode() {
        let mut t = units(&[
            ("u.target", "OnSuccess=s.target\n"),
            ("s.target", ""),
            (
                "two.service",
                "OnFailure=h1.target h2.target\n[Service]\nExecStart=/bin/two\n",
            ),
            (
                "one.service",
                "OnFailure=rescue.target\nOnFailureJobMode=isolate\n[Service]\nExecStart=/bin/one\n",
            ),
            ("h1.target", ""),
            ("h2.target", ""),
            ("rescue.target", "AllowIsolate=yes\n"),
            ("other.target", ""),
        ]);
        let effects = t.request("u.target", JobType::Start);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("s.target"), "inactive");
        let effects = t.request("u.target", JobType::Stop);
        assert_eq!(
            logs(&effects),
            ["s.target: starting: u.target is inactive (OnSuccess=)"]
        );
        run_simple(&mut t, "two.service", 10);
        t.exit("two.service", 10, 1);
        assert_eq!(t.state("h1.target"), "active");
        assert_eq!(t.state("h2.target"), "active");
        t.request("other.target", JobType::Start);
        run_simple(&mut t, "one.service", 11);
        let effects = t.exit("one.service", 11, 1);
        assert_eq!(
            logs(&effects),
            ["rescue.target: starting: one.service is failed (OnFailure=)"]
        );
        assert_eq!(t.state("rescue.target"), "active");
        assert_eq!(t.state("other.target"), "inactive");
    }

    /// `Upholds=` starts only units that are "inactive or failed, and no job is queued for them":
    /// a holder coming up leaves an active upheld unit alone, and once a holder service is up it
    /// starts again a unit that failed while it was still starting.
    #[test]
    fn upholds_starts_only_down_units_when_a_holder_comes_up() {
        let mut t = units(&[
            ("h.target", "Upholds=u.service\n"),
            (
                "hs.service",
                "Upholds=v.service\n[Service]\nExecStart=/bin/hs\n",
            ),
            ("u.service", "[Service]\nExecStart=/bin/u\n"),
            ("v.service", "[Service]\nExecStart=/bin/v\n"),
        ]);
        run_simple(&mut t, "u.service", 10);
        let effects = t.request("h.target", JobType::Start);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        // v.service fails to spawn while hs.service is activating: nothing upholds it yet.
        t.request("hs.service", JobType::Start);
        assert_eq!(t.state("hs.service"), "activating");
        let effects = show(&t.ex.spawn_failed(&n("v.service"), Role::Main, t.now));
        assert!(
            effects.contains(&"v.service start failed".to_string()),
            "{effects:?}"
        );
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("v.service"), "failed");
        let effects = t.spawned("hs.service", Role::Main, 11);
        assert_eq!(
            logs(&effects),
            ["v.service: starting: hs.service upholds it (Upholds=)"]
        );
        assert_eq!(t.state("v.service"), "activating");
    }

    /// `BindsTo=` stops the binding unit when the bound one "stops unexpectedly", not when it goes
    /// down with a start of its own queued (here a restart's start half waiting for a unit it is
    /// ordered after). a.service, not ordered against b.service, is restarted along with it and
    /// up again, with no job, by then.
    #[test]
    fn binds_to_leaves_the_binding_unit_alone_while_the_bound_one_is_coming_back() {
        let mut t = units(&[
            ("x.service", "[Service]\nExecStart=/bin/x\n"),
            (
                "b.service",
                "After=x.service\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\n[Service]\nExecStart=/bin/a\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "a.service", 11);
        t.request("x.service", JobType::Start);
        // b's stop half doesn't wait for x's start; a's restart runs alongside.
        let effects = t.request("b.service", JobType::Restart);
        assert!(effects.contains(&"b.service kill Unit 15".to_string()));
        assert!(effects.contains(&"a.service kill Unit 15".to_string()));
        t.exit("a.service", 11, 0);
        t.spawned("a.service", Role::Main, 12);
        assert_eq!(t.state("a.service"), "active");
        let effects = t.exit("b.service", 10, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("b.service"), "inactive");
        assert_eq!(t.state("a.service"), "active");
        // Its start half waits for x.service, and then brings it back.
        assert_eq!(t.ex.jobs().len(), 2);
        t.spawned("x.service", Role::Main, 13);
        t.spawned("b.service", Role::Main, 14);
        assert_eq!(t.state("b.service"), "active");
        assert_eq!(t.state("a.service"), "active");
    }

    /// The same with a.service ordered after b.service: a's restart stops it first and its start
    /// half waits for b's, which waits for x.service; b going down finds a down with a job, and
    /// both come back in order.
    #[test]
    fn binds_to_with_after_restarts_the_binding_unit_around_the_bound_one_coming_back() {
        let mut t = units(&[
            ("x.service", "[Service]\nExecStart=/bin/x\n"),
            (
                "b.service",
                "After=x.service\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\nAfter=b.service\n[Service]\nExecStart=/bin/a\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "a.service", 11);
        t.request("x.service", JobType::Start);
        let effects = t.request("b.service", JobType::Restart);
        assert!(effects.contains(&"a.service kill Unit 15".to_string()));
        assert!(!effects.contains(&"b.service kill Unit 15".to_string()));
        let effects = t.exit("a.service", 11, 0);
        assert!(effects.contains(&"b.service kill Unit 15".to_string()));
        let effects = t.exit("b.service", 10, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("a.service"), "inactive");
        assert_eq!(t.state("b.service"), "inactive");
        assert_eq!(t.ex.jobs().len(), 3);
        assert_eq!(
            t.spawned("x.service", Role::Main, 12).last().unwrap(),
            "b.service spawn Main /bin/b"
        );
        assert_eq!(
            t.spawned("b.service", Role::Main, 13).last().unwrap(),
            "a.service spawn Main /bin/a"
        );
        assert_eq!(
            t.spawned("a.service", Role::Main, 14),
            ["a.service timer off", "a.service restart done"]
        );
        assert_eq!(t.state("b.service"), "active");
    }

    /// `BindsTo=` with `After=` on a service whose bound unit a condition skipped: the start ends
    /// `dependency` and nothing is spawned.
    #[test]
    fn binds_to_with_after_fails_a_service_before_it_runs() {
        let mut t = units(&[
            (
                "b.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\nAfter=b.service\n[Service]\nExecStartPre=/bin/pre\nExecStart=/bin/a\n",
            ),
        ]);
        let effects = t.request("a.service", JobType::Start);
        assert!(
            effects.contains(&"a.service start dependency".to_string()),
            "{effects:?}"
        );
        assert!(!effects.iter().any(|e| e.contains("spawn")), "{effects:?}");
        assert_eq!(t.state("a.service"), "inactive");
    }

    /// Without `After=`, a service bound to a unit a condition skipped comes up and is stopped
    /// once it is active: not while it is still activating (its start ends done, not canceled).
    #[test]
    fn binds_to_stops_an_unordered_service_once_it_is_active() {
        let mut t = units(&[
            (
                "b.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/a\n",
            ),
        ]);
        t.request("a.service", JobType::Start);
        let effects = t.spawned("a.service", Role::Main, 10);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("a.service"), "activating");
        let effects = t.exit("a.service", 10, 0);
        assert_eq!(
            logs(&effects),
            ["a.service: stopping: b.service, which it is bound to (BindsTo=), is inactive"]
        );
        assert!(
            effects.contains(&"a.service start done".to_string()),
            "{effects:?}"
        );
        assert!(
            effects.contains(&"a.service stop done".to_string()),
            "{effects:?}"
        );
        assert_eq!(t.state("a.service"), "inactive");
    }

    /// A unit that comes up with a job left (a restart queued behind its start, waiting for a
    /// unit it is ordered after) isn't stopped for a bound unit that is down: systemd leaves
    /// units with a job alone. Once the job is done it is.
    #[test]
    fn binds_to_leaves_a_unit_with_a_job_alone() {
        let mut t = units(&[
            ("x.service", "[Service]\nExecStart=/bin/x\n"),
            (
                "b.service",
                "ConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\nAfter=x.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/a\nExecReload=/bin/r\n",
            ),
        ]);
        t.request("a.service", JobType::Start);
        t.spawned("a.service", Role::Main, 10);
        t.request("x.service", JobType::Start);
        // A reload can't join the running start: it waits behind it, and then for x.service.
        t.request("a.service", JobType::Reload);
        let effects = t.exit("a.service", 10, 0);
        assert!(
            effects.contains(&"a.service start done".to_string()),
            "{effects:?}"
        );
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("a.service"), "active");
        t.spawned("x.service", Role::Main, 11);
        t.spawned("a.service", Role::Control, 12);
        let effects = t.exit("a.service", 12, 0);
        assert_eq!(
            logs(&effects),
            ["a.service: stopping: b.service, which it is bound to (BindsTo=), is inactive"]
        );
    }

    /// The check is made when the binding unit changes state, not when the bound unit's job ends:
    /// a unit that comes up while its bound unit's start still waits stays up when that start is
    /// then skipped by a condition (`bound-late` in `tests/differential/bindsto-inactive.case`).
    #[test]
    fn binds_to_leaves_a_unit_up_when_its_bound_unit_is_skipped_later() {
        let mut t = units(&[
            ("x.service", "[Service]\nExecStart=/bin/x\n"),
            (
                "b.service",
                "Wants=x.service\nAfter=x.service\nConditionPathExists=/nonexistent\n[Service]\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\n[Service]\nExecStart=/bin/a\n",
            ),
        ]);
        t.request("a.service", JobType::Start);
        let effects = t.spawned("a.service", Role::Main, 10);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("a.service"), "active");
        let effects = t.spawned("x.service", Role::Main, 11);
        assert!(
            effects.contains(&"b.service start done".to_string()),
            "{effects:?}"
        );
        assert!(
            !logs(&effects).iter().any(|l| l.contains("stopping")),
            "{effects:?}"
        );
        assert_eq!(t.state("b.service"), "inactive");
        assert_eq!(t.state("a.service"), "active");
        // Its own job ending is checked, though: a start of it while it is up (which starts
        // b.service again, skipped again) stops it (checkpoint 5 of that case).
        let effects = t.request("a.service", JobType::Start);
        assert!(
            logs(&effects).contains(
                &"a.service: stopping: b.service, which it is bound to (BindsTo=), is inactive"
            ),
            "{effects:?}"
        );
        assert!(
            effects.contains(&"a.service start done".to_string()),
            "{effects:?}"
        );
    }

    /// A restart of a unit a condition now skips reaches what is bound to it and ordered after it
    /// as a try-restart, whose start half fails with `dependency`: the unit is stopped and not
    /// started again (`tests/differential/bindsto-restart.case`).
    #[test]
    fn binds_to_with_after_fails_the_restart_of_a_unit_whose_bound_unit_is_skipped() {
        let dir = TempDir::new();
        let flag = dir.write("flag", "");
        let mut t = units(&[
            (
                "g.target",
                &format!("ConditionPathExists={}\n", flag.display()),
            ),
            (
                "h.service",
                "BindsTo=g.target\nAfter=g.target\n[Service]\nExecStart=/bin/h\n",
            ),
            ("k.target", "BindsTo=g.target\nAfter=g.target\n"),
        ]);
        run_simple(&mut t, "h.service", 10);
        t.request("k.target", JobType::Start);
        assert_eq!(t.state("g.target"), "active");
        assert_eq!(t.state("k.target"), "active");
        std::fs::remove_file(&flag).unwrap();
        let mut effects = t.request("g.target", JobType::Restart);
        effects.extend(t.exit("h.service", 10, 0));
        for line in [
            "g.target restart done",
            "h.service restart dependency",
            "k.target restart dependency",
        ] {
            assert!(effects.contains(&line.to_string()), "{line}: {effects:?}");
        }
        assert!(
            logs(&effects).contains(
                &"h.service: dependency failed: bound to g.target (BindsTo=, After=), which is inactive"
            ),
            "{effects:?}"
        );
        assert!(!effects.iter().any(|e| e.contains("spawn")), "{effects:?}");
        for unit in ["g.target", "h.service", "k.target"] {
            assert_eq!(t.state(unit), "inactive", "{unit}");
        }
    }

    /// A start of a unit that is already up is done, even while a unit it is bound to and ordered
    /// after isn't active (here waiting to restart on its own, which `RestartMode=direct` does
    /// without going down).
    #[test]
    fn binds_to_with_after_lets_a_start_of_a_unit_already_up_succeed() {
        let mut t = units(&[
            (
                "b.service",
                "[Service]\nRestart=always\nRestartSec=10\nRestartMode=direct\nExecStart=/bin/b\n",
            ),
            (
                "a.service",
                "BindsTo=b.service\nAfter=b.service\n[Service]\nExecStart=/bin/a\n",
            ),
        ]);
        run_simple(&mut t, "b.service", 10);
        run_simple(&mut t, "a.service", 11);
        t.exit("b.service", 10, 1);
        assert_ne!(t.state("b.service"), "active");
        assert_eq!(t.state("a.service"), "active");
        let effects = t.request("a.service", JobType::Start);
        assert!(
            effects.contains(&"a.service start done".to_string()),
            "{effects:?}"
        );
        assert_eq!(t.state("a.service"), "active");
    }

    /// `Upholds=` acts "as long as this unit is up": a holder still activating starts nothing; it
    /// does once it is active.
    #[test]
    fn upholds_waits_for_the_holder_to_be_active() {
        // A condition keeps u.target down, so each start of it shows in the log.
        let mut t = units(&[
            (
                "h.service",
                "Upholds=u.target\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/h\n",
            ),
            ("u.target", "ConditionPathExists=/nonexistent\n"),
        ]);
        let mut effects = t.request("h.service", JobType::Start);
        effects.extend(t.spawned("h.service", Role::Main, 10));
        assert_eq!(
            logs(&effects),
            ["u.target: skipped, ConditionPathExists=/nonexistent not met"]
        );
        assert_eq!(t.state("h.service"), "activating");
        let effects = t.exit("h.service", 10, 0);
        assert_eq!(
            logs(&effects),
            [
                "u.target: starting: h.service upholds it (Upholds=)",
                "u.target: skipped, ConditionPathExists=/nonexistent not met"
            ]
        );
        assert_eq!(t.state("h.service"), "active");
    }

    /// A unit without `StopWhenUnneeded=yes` stays when nothing needs it any more.
    #[test]
    fn only_units_that_ask_are_stopped_when_unneeded() {
        let mut t = units(&[
            ("m.target", ""),
            ("v.service", "Wants=m.target\n[Service]\nExecStart=/bin/v\n"),
        ]);
        run_simple(&mut t, "v.service", 10);
        let effects = t.exit("v.service", 10, 0);
        assert_eq!(logs(&effects), [] as [&str; 0]);
        assert_eq!(t.state("m.target"), "active");
    }

    /// Events handed in through `bus_name_acquired` are reacted to too.
    #[test]
    fn a_dbus_service_coming_up_is_reacted_to() {
        let mut t = units(&[
            (
                "d.service",
                "Upholds=x.target\n[Service]\nType=dbus\nBusName=org.example.D\nExecStart=/bin/d\n",
            ),
            ("dbus.socket", ""),
            ("x.target", "ConditionPathExists=/nonexistent\n"),
        ]);
        t.request("d.service", JobType::Start);
        t.spawned("d.service", Role::Main, 10);
        assert_eq!(t.state("d.service"), "activating");
        let effects = show(&t.ex.bus_name_acquired(&n("d.service"), t.now));
        assert!(
            effects.contains(&"d.service start done".to_string()),
            "{effects:?}"
        );
        assert!(
            logs(&effects).contains(&"x.target: starting: d.service upholds it (Upholds=)"),
            "{effects:?}"
        );
    }
}
