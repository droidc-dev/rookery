//! Transactions: the jobs one start or stop request becomes, worked out from the units' requirement,
//! conflict and ordering dependencies before anything runs (`systemd.unit(5)`, and `systemctl(1)`
//! for `--job-mode=`).
//!
//! [`Transaction::plan`] takes a [`DependencyGraph`] holding every unit the manager has loaded (see
//! [`DependencyGraph::merge`]), because stopping a unit reaches the units that require it, and
//! starting one stops the units that declare a conflict with it; a start's own graph has neither.
//!
//! The rules, from the man pages:
//!
//! - A start pulls in a start of what the unit `Requires=`, `BindsTo=`, `Wants=` or `Upholds=`, a
//!   check of what it lists in `Requisite=`, and a stop of what it conflicts with, in either
//!   direction.
//! - A stop pulls in a stop of the units that `Requires=`, `BindsTo=` or are `PartOf=` it, and
//!   along `PropagatesStopTo=`/`StopPropagatedFrom=`.
//! - A job is *required* when the request can't succeed without it: it was asked for, or a chain of
//!   requirements, conflicts and stop propagation leads to it. What `Wants=` pulls in isn't.
//!   A required unit that isn't loaded fails the request; a wanted one is left out.
//! - A unit both started and stopped fails the request if both jobs are required. Otherwise the
//!   job that isn't required goes; if neither is, the unit that declared the conflict is started
//!   and the one it conflicts with is stopped.
//! - Jobs are ordered only where `After=`/`Before=` says so: starts in that order, stops in the
//!   reverse, and a stop before a start whichever way the ordering points.
//!
//! What the man pages leave open, decided here and not checked against systemd:
//!
//! - An ordering cycle is broken by dropping the first job on it, walking the cycle from its
//!   smallest unit name, that isn't required. A cycle of required jobs fails the request.
//! - A job with nothing to do (starting an active unit, stopping an inactive one, with no queued
//!   job it would reverse) is left out, but what it pulled in stays: starting an active unit still
//!   starts a requirement that has stopped. The requested job always stays.
//! - Isolating stops every other active unit without propagating those stops.
//!
//! Not here yet: restart and reload jobs, and the `lenient`, `replace-irreversibly`, `flush`,
//! `triggering` and `restart-dependencies` modes, which [`JobMode::parse`] refuses rather than
//! treating as `replace`. The planner is type-agnostic: whether the stand-in can run a unit of a
//! given type is the executor's question.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::graph::{DependencyGraph, DependencyKind};
use crate::loader::LoadState;
use crate::name::{UnitName, UnitType};

/// What a job does to its unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobType {
    Start,
    /// Fail unless the unit is already active (`Requisite=`); never starts it.
    VerifyActive,
    Stop,
}

impl JobType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobType::Start => "start",
            JobType::VerifyActive => "verify-active",
            JobType::Stop => "stop",
        }
    }

    fn is_stop(self) -> bool {
        self == JobType::Stop
    }
}

impl fmt::Display for JobType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a request treats dependencies and queued jobs (`systemctl --job-mode=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobMode {
    /// Queued jobs the transaction reverses are replaced. The default.
    Replace,
    /// Fail if the transaction would reverse a queued job.
    Fail,
    /// Start the unit and stop every other active unit (`systemctl isolate`).
    Isolate,
    /// Only the requested job: no dependencies, no ordering.
    IgnoreDependencies,
    /// Only the requested job, still ordered against others.
    IgnoreRequirements,
}

impl JobMode {
    /// Parses a `--job-mode=` value.
    ///
    /// # Errors
    ///
    /// [`TransactionError::UnsupportedMode`] for a mode systemd has and this planner doesn't, and
    /// [`TransactionError::InvalidMode`] for anything else.
    pub fn parse(value: &str) -> Result<JobMode, TransactionError> {
        match value {
            "replace" => Ok(JobMode::Replace),
            "fail" => Ok(JobMode::Fail),
            "isolate" => Ok(JobMode::Isolate),
            "ignore-dependencies" => Ok(JobMode::IgnoreDependencies),
            "ignore-requirements" => Ok(JobMode::IgnoreRequirements),
            "lenient"
            | "replace-irreversibly"
            | "flush"
            | "triggering"
            | "restart-dependencies" => Err(TransactionError::UnsupportedMode(value.to_string())),
            _ => Err(TransactionError::InvalidMode(value.to_string())),
        }
    }
}

/// What the manager knows about its units when a request comes in.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Units that are active, activating or reloading, by id.
    pub active: BTreeSet<UnitName>,
    /// Jobs still queued from earlier transactions, by unit id.
    pub pending: BTreeMap<UnitName, JobType>,
}

/// One planned job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub unit: UnitName,
    pub ty: JobType,
    /// The request fails if this job does.
    pub required: bool,
}

/// Why a request can't become a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionError {
    InvalidMode(String),
    UnsupportedMode(String),
    /// `isolate` with a stop request.
    IsolateNeedsStart,
    /// The unit doesn't set `AllowIsolate=yes`.
    IsolateRefused(UnitName),
    /// `RefuseManualStart=` or `RefuseManualStop=`.
    Refused {
        unit: UnitName,
        ty: JobType,
    },
    /// A unit the request needs is missing, masked or broken.
    NotLoaded(Box<Unloaded>),
    /// The request needs the unit both started and stopped.
    Conflicting(UnitName),
    /// An ordering cycle of required jobs.
    OrderingCycle(Vec<UnitName>),
    /// `fail` mode, and the transaction would reverse the unit's queued job.
    WouldReverse {
        unit: UnitName,
        pending: JobType,
    },
}

impl fmt::Display for TransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransactionError::InvalidMode(m) => write!(f, "unknown job mode '{m}'"),
            TransactionError::UnsupportedMode(m) => write!(f, "job mode '{m}' is not supported"),
            TransactionError::IsolateNeedsStart => f.write_str("isolate is only valid for start"),
            TransactionError::IsolateRefused(u) => write!(f, "{u} may not be isolated"),
            TransactionError::Refused { unit, ty } => {
                write!(
                    f,
                    "operation refused, {unit} may be requested by dependency only ({ty})"
                )
            }
            TransactionError::NotLoaded(unloaded) => {
                let Unloaded {
                    unit,
                    state,
                    needed_by,
                } = &**unloaded;
                let state = match state {
                    LoadState::NotFound => "not found".to_string(),
                    LoadState::Masked => "masked".to_string(),
                    LoadState::Loaded => "loaded".to_string(),
                    LoadState::Error(e) => format!("not loaded: {e}"),
                };
                match needed_by {
                    Some(by) => write!(f, "{unit}, which {by} requires, is {state}"),
                    None => write!(f, "{unit} is {state}"),
                }
            }
            TransactionError::Conflicting(u) => {
                write!(f, "transaction needs {u} both started and stopped")
            }
            TransactionError::OrderingCycle(units) => {
                let names: Vec<String> = units.iter().map(ToString::to_string).collect();
                write!(f, "ordering cycle of required jobs: {}", names.join(" → "))
            }
            TransactionError::WouldReverse { unit, pending } => {
                write!(
                    f,
                    "transaction would reverse the queued {pending} job of {unit}"
                )
            }
        }
    }
}

impl std::error::Error for TransactionError {}

/// A unit a request needs that didn't load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unloaded {
    pub unit: UnitName,
    pub state: LoadState,
    /// The unit whose requirement named it; `None` for the requested unit itself.
    pub needed_by: Option<UnitName>,
}

/// The jobs one request became, and the order between them.
#[derive(Clone, Debug)]
pub struct Transaction {
    anchor: UnitName,
    jobs: BTreeMap<UnitName, Job>,
    order: BTreeSet<(UnitName, UnitName)>,
    ignore_ordering: bool,
    warnings: Vec<String>,
}

impl Transaction {
    /// Plans a `ty` job on `unit` (by id or any name `graph` met it under) in `mode`.
    ///
    /// # Errors
    ///
    /// A [`TransactionError`] when the request can't be planned; nothing is queued then.
    pub fn plan(
        graph: &DependencyGraph,
        state: &Snapshot,
        unit: &UnitName,
        ty: JobType,
        mode: JobMode,
    ) -> Result<Transaction, TransactionError> {
        let found = graph.unit(unit);
        let id = found.map_or_else(|| unit.clone(), |u| u.id.clone());
        let load_state = found.map_or(LoadState::NotFound, |u| u.state.clone());
        if ty != JobType::Stop && load_state != LoadState::Loaded {
            return Err(TransactionError::NotLoaded(Box::new(Unloaded {
                unit: id,
                state: load_state,
                needed_by: None,
            })));
        }
        let refuse_key = match ty {
            JobType::Stop => "RefuseManualStop",
            _ => "RefuseManualStart",
        };
        if found.and_then(|u| u.bool("Unit", refuse_key)) == Some(true) {
            return Err(TransactionError::Refused { unit: id, ty });
        }
        if mode == JobMode::Isolate {
            if ty != JobType::Start {
                return Err(TransactionError::IsolateNeedsStart);
            }
            if found.and_then(|u| u.bool("Unit", "AllowIsolate")) != Some(true) {
                return Err(TransactionError::IsolateRefused(id));
            }
        }
        let mut planner = Planner {
            graph,
            state,
            anchor: (id.clone(), ty),
            jobs: BTreeMap::from([((id.clone(), ty), Vec::new())]),
            broken: Vec::new(),
            satisfied: BTreeSet::new(),
            warnings: Vec::new(),
        };
        let follow = !matches!(
            mode,
            JobMode::IgnoreDependencies | JobMode::IgnoreRequirements
        );
        if follow {
            planner.expand();
            planner.drop_broken()?;
            planner.merge_checks_into_starts();
        }
        if mode == JobMode::Isolate {
            planner.isolate();
        }
        planner.resolve_clashes()?;
        planner.mark_satisfied();
        let order = if mode == JobMode::IgnoreDependencies {
            BTreeSet::new()
        } else {
            planner.break_cycles()?
        };
        let jobs = planner.finish();
        if mode == JobMode::Fail {
            for job in jobs.values() {
                if let Some(&pending) = state.pending.get(&job.unit) {
                    if pending.is_stop() != job.ty.is_stop() {
                        return Err(TransactionError::WouldReverse {
                            unit: job.unit.clone(),
                            pending,
                        });
                    }
                }
            }
        }
        Ok(Transaction {
            anchor: id,
            jobs,
            order,
            ignore_ordering: mode == JobMode::IgnoreDependencies,
            warnings: planner.warnings,
        })
    }

    /// The requested unit's id.
    #[must_use]
    pub fn anchor(&self) -> &UnitName {
        &self.anchor
    }

    /// The jobs, one per unit, by unit id.
    #[must_use]
    pub fn jobs(&self) -> &BTreeMap<UnitName, Job> {
        &self.jobs
    }

    /// Pairs `(first, then)`: the job on `then` waits for the one on `first` to finish.
    #[must_use]
    pub fn order(&self) -> &BTreeSet<(UnitName, UnitName)> {
        &self.order
    }

    /// The units whose jobs must finish before `unit`'s job runs.
    pub fn waits_for<'a>(&'a self, unit: &'a UnitName) -> impl Iterator<Item = &'a UnitName> + 'a {
        self.order
            .iter()
            .filter(move |(_, then)| then == unit)
            .map(|(first, _)| first)
    }

    /// `ignore-dependencies`: the job runs without waiting for jobs already queued.
    #[must_use]
    pub fn ignores_ordering(&self) -> bool {
        self.ignore_ordering
    }

    /// What was left out and why: wanted units that didn't load, jobs dropped to break a cycle or
    /// to settle a conflict.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

type Key = (UnitName, JobType);

/// How one job pulled in another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pull {
    /// `Requires=`, `BindsTo=`, `Requisite=`.
    Requirement,
    /// `Wants=`, `Upholds=`.
    Want,
    /// A start stops what it conflicts with. `declared_here` when the stopped unit is the one whose
    /// file says `Conflicts=`.
    Conflict { declared_here: bool },
    /// A stop stops what requires the stopped unit, or what stop propagation names.
    Propagation,
    /// Isolating stops everything else.
    Isolate,
}

impl Pull {
    /// Whether the pulling job can't succeed without this one.
    fn matters(self) -> bool {
        matches!(
            self,
            Pull::Requirement | Pull::Conflict { .. } | Pull::Propagation
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reason {
    from: Key,
    pull: Pull,
}

struct Planner<'a> {
    graph: &'a DependencyGraph,
    state: &'a Snapshot,
    anchor: Key,
    /// Each job and the jobs that pulled it in.
    jobs: BTreeMap<Key, Vec<Reason>>,
    /// Jobs that need a unit that didn't load.
    broken: Vec<(Key, UnitName, LoadState)>,
    /// Jobs with nothing to do: kept while planning, so what they pulled in stays, but not run.
    satisfied: BTreeSet<Key>,
    warnings: Vec<String>,
}

impl Planner<'_> {
    fn expand(&mut self) {
        let mut queue = VecDeque::from([self.anchor.clone()]);
        while let Some(key) = queue.pop_front() {
            for (to, ty, pull) in self.pulls(&key) {
                if to != key.0 {
                    self.pull(&key, to, ty, pull, &mut queue);
                }
            }
        }
    }

    /// The jobs `key` pulls in, from the graph.
    fn pulls(&self, key: &Key) -> Vec<(UnitName, JobType, Pull)> {
        let (unit, ty) = key;
        let g = self.graph;
        let mut pulls = Vec::new();
        let forward = |kind| g.of(unit, kind).map(|d| d.to.clone());
        let reverse = |kind| g.on(unit, kind).map(|d| d.from.clone());
        match ty {
            JobType::Start => {
                for kind in [DependencyKind::Requires, DependencyKind::BindsTo] {
                    pulls.extend(forward(kind).map(|u| (u, JobType::Start, Pull::Requirement)));
                }
                pulls.extend(
                    forward(DependencyKind::Requisite)
                        .map(|u| (u, JobType::VerifyActive, Pull::Requirement)),
                );
                for kind in [DependencyKind::Wants, DependencyKind::Upholds] {
                    pulls.extend(forward(kind).map(|u| (u, JobType::Start, Pull::Want)));
                }
                pulls.extend(forward(DependencyKind::Conflicts).map(|u| {
                    (
                        u,
                        JobType::Stop,
                        Pull::Conflict {
                            declared_here: false,
                        },
                    )
                }));
                pulls.extend(reverse(DependencyKind::Conflicts).map(|u| {
                    (
                        u,
                        JobType::Stop,
                        Pull::Conflict {
                            declared_here: true,
                        },
                    )
                }));
            }
            JobType::Stop => {
                for kind in [
                    DependencyKind::Requires,
                    DependencyKind::BindsTo,
                    DependencyKind::PartOf,
                    DependencyKind::StopPropagatedFrom,
                ] {
                    pulls.extend(reverse(kind).map(|u| (u, JobType::Stop, Pull::Propagation)));
                }
                pulls.extend(
                    forward(DependencyKind::PropagatesStopTo)
                        .map(|u| (u, JobType::Stop, Pull::Propagation)),
                );
            }
            JobType::VerifyActive => {}
        }
        pulls
    }

    fn pull(
        &mut self,
        from: &Key,
        to: UnitName,
        ty: JobType,
        pull: Pull,
        queue: &mut VecDeque<Key>,
    ) {
        if !ty.is_stop() {
            let state = self
                .graph
                .unit(&to)
                .map_or(LoadState::NotFound, |u| u.state.clone());
            if state != LoadState::Loaded {
                if pull.matters() {
                    self.broken.push((from.clone(), to, state));
                } else {
                    self.warnings.push(format!(
                        "{to} is {}; {} {} goes ahead without it",
                        state.as_str(),
                        from.0,
                        from.1
                    ));
                }
                return;
            }
        }
        let key = (to, ty);
        let reason = Reason {
            from: from.clone(),
            pull,
        };
        if let Some(reasons) = self.jobs.get_mut(&key) {
            reasons.push(reason);
        } else {
            self.jobs.insert(key.clone(), vec![reason]);
            queue.push_back(key);
        }
    }

    /// Drops the jobs whose requirements didn't load, and the jobs that needed those.
    fn drop_broken(&mut self) -> Result<(), TransactionError> {
        for (key, unit, state) in std::mem::take(&mut self.broken) {
            if !self.jobs.contains_key(&key) {
                continue;
            }
            let error = TransactionError::NotLoaded(Box::new(Unloaded {
                unit: unit.clone(),
                state: state.clone(),
                needed_by: Some(key.0.clone()),
            }));
            self.delete(&key, &error)?;
            self.warnings.push(format!(
                "{} {} dropped: it requires {unit}, which is {}",
                key.0,
                key.1,
                state.as_str()
            ));
        }
        Ok(())
    }

    /// A start in the same transaction does what a check would.
    fn merge_checks_into_starts(&mut self) {
        let checked: Vec<UnitName> = self
            .jobs
            .keys()
            .filter(|(_, ty)| *ty == JobType::VerifyActive)
            .map(|(unit, _)| unit.clone())
            .collect();
        for unit in checked {
            let start = (unit.clone(), JobType::Start);
            if self.jobs.contains_key(&start) {
                let reasons = self.jobs.remove(&(unit, JobType::VerifyActive)).unwrap();
                self.jobs.get_mut(&start).unwrap().extend(reasons);
            }
        }
    }

    /// Stops every active unit without a job here, except those that ask to be left alone.
    fn isolate(&mut self) {
        let busy: BTreeSet<UnitName> = self.jobs.keys().map(|(u, _)| u.clone()).collect();
        let others: BTreeSet<UnitName> = self
            .state
            .active
            .iter()
            .chain(self.state.pending.keys())
            .filter(|u| !busy.contains(*u))
            .cloned()
            .collect();
        for unit in others {
            let ignore = self
                .graph
                .unit(&unit)
                .and_then(|u| u.bool("Unit", "IgnoreOnIsolate"))
                .unwrap_or_else(|| ignored_on_isolate_by_default(unit.ty()));
            if !ignore {
                self.jobs.insert(
                    (unit, JobType::Stop),
                    vec![Reason {
                        from: self.anchor.clone(),
                        pull: Pull::Isolate,
                    }],
                );
            }
        }
    }

    /// Settles units that are both started (or checked) and stopped.
    fn resolve_clashes(&mut self) -> Result<(), TransactionError> {
        loop {
            let clash = self.jobs.keys().find_map(|(unit, ty)| {
                if *ty == JobType::Stop {
                    return None;
                }
                let stop = (unit.clone(), JobType::Stop);
                self.jobs
                    .contains_key(&stop)
                    .then(|| ((unit.clone(), *ty), stop))
            });
            let Some((start, stop)) = clash else {
                return Ok(());
            };
            let required = self.required();
            let error = TransactionError::Conflicting(start.0.clone());
            let drop = match (required.contains(&start), required.contains(&stop)) {
                (true, true) => return Err(error),
                (true, false) => stop,
                (false, true) => start,
                (false, false) => {
                    let conflicted = self.jobs[&stop].iter().any(|r| {
                        r.pull
                            == Pull::Conflict {
                                declared_here: false,
                            }
                    });
                    if conflicted {
                        start
                    } else {
                        stop
                    }
                }
            };
            self.delete(&drop, &error)?;
            self.warnings.push(format!(
                "{} {} dropped: it conflicts with another job",
                drop.0, drop.1
            ));
        }
    }

    /// Jobs with nothing to do, given what's active and queued.
    fn mark_satisfied(&mut self) {
        for (unit, ty) in self.jobs.keys() {
            if (unit, *ty) == (&self.anchor.0, self.anchor.1) {
                continue;
            }
            let active = self.state.active.contains(unit);
            let pending = self.state.pending.get(unit).copied();
            let satisfied = if ty.is_stop() {
                !active && pending.is_none_or(JobType::is_stop)
            } else {
                active && pending.is_none_or(|p| !p.is_stop())
            };
            if satisfied {
                self.satisfied.insert((unit.clone(), *ty));
            }
        }
    }

    /// The order between the jobs to run, after dropping what breaks ordering cycles.
    fn break_cycles(&mut self) -> Result<BTreeSet<(UnitName, UnitName)>, TransactionError> {
        loop {
            let order = self.order();
            let Some(cycle) = find_cycle(&order) else {
                return Ok(order);
            };
            let required = self.required();
            let victim = cycle
                .iter()
                .map(|unit| self.job_on(unit))
                // The anchor is always required.
                .find(|key| !required.contains(key));
            let Some(victim) = victim else {
                return Err(TransactionError::OrderingCycle(cycle));
            };
            let names: Vec<String> = cycle.iter().map(ToString::to_string).collect();
            self.warnings.push(format!(
                "ordering cycle {}; {} {} dropped to break it",
                names.join(" → "),
                victim.0,
                victim.1
            ));
            let error = TransactionError::OrderingCycle(cycle);
            self.delete(&victim, &error)?;
        }
    }

    /// `(first, then)` for every pair of jobs to run whose units are ordered.
    fn order(&self) -> BTreeSet<(UnitName, UnitName)> {
        let running: BTreeMap<&UnitName, JobType> = self
            .jobs
            .keys()
            .filter(|key| !self.satisfied.contains(*key))
            .map(|(unit, ty)| (unit, *ty))
            .collect();
        let mut order = BTreeSet::new();
        for d in self.graph.dependencies() {
            let (before, after) = match d.kind {
                DependencyKind::Before => (&d.from, &d.to),
                DependencyKind::After => (&d.to, &d.from),
                _ => continue,
            };
            let Some(&later) = running.get(after) else {
                continue;
            };
            if !running.contains_key(before) {
                continue;
            }
            if before == after {
                continue;
            }
            // Starts follow the ordering, stops reverse it, and a stop goes before a start: all
            // of which comes down to reversing it when the later unit is being stopped.
            if later.is_stop() {
                order.insert((after.clone(), before.clone()));
            } else {
                order.insert((before.clone(), after.clone()));
            }
        }
        order
    }

    /// The job on `unit`; there is one once clashes are settled.
    fn job_on(&self, unit: &UnitName) -> Key {
        self.jobs
            .keys()
            .find(|(u, _)| u == unit)
            .cloned()
            .expect("an ordered unit has a job")
    }

    /// The jobs the anchor can't succeed without.
    fn required(&self) -> BTreeSet<Key> {
        let mut needs: BTreeMap<&Key, Vec<&Key>> = BTreeMap::new();
        for (key, reasons) in &self.jobs {
            for r in reasons.iter().filter(|r| r.pull.matters()) {
                needs.entry(&r.from).or_default().push(key);
            }
        }
        reachable(&self.anchor, &needs)
    }

    /// Deletes `key`, every job that can't succeed without it, and whatever is then left pulled in
    /// by nothing. Fails with `error` if that reaches the anchor.
    fn delete(&mut self, key: &Key, error: &TransactionError) -> Result<(), TransactionError> {
        let mut work = vec![key.clone()];
        while let Some(key) = work.pop() {
            if key == self.anchor {
                return Err(error.clone());
            }
            if let Some(reasons) = self.jobs.remove(&key) {
                work.extend(
                    reasons
                        .into_iter()
                        .filter(|r| r.pull.matters())
                        .map(|r| r.from),
                );
            }
        }
        self.collect_garbage();
        Ok(())
    }

    /// Removes the jobs no longer reachable from the anchor, and reasons naming removed jobs.
    fn collect_garbage(&mut self) {
        let mut pulled: BTreeMap<&Key, Vec<&Key>> = BTreeMap::new();
        for (key, reasons) in &self.jobs {
            for r in reasons {
                pulled.entry(&r.from).or_default().push(key);
            }
        }
        let live = reachable(&self.anchor, &pulled);
        self.jobs.retain(|key, _| live.contains(key));
        for reasons in self.jobs.values_mut() {
            reasons.retain(|r| live.contains(&r.from));
        }
    }

    fn finish(&self) -> BTreeMap<UnitName, Job> {
        let required = self.required();
        self.jobs
            .keys()
            .filter(|key| !self.satisfied.contains(*key))
            .map(|key| {
                let job = Job {
                    unit: key.0.clone(),
                    ty: key.1,
                    required: required.contains(key),
                };
                (key.0.clone(), job)
            })
            .collect()
    }
}

/// Every key reachable from `start` along `edges`, `start` included.
fn reachable(start: &Key, edges: &BTreeMap<&Key, Vec<&Key>>) -> BTreeSet<Key> {
    let mut seen = BTreeSet::from([start.clone()]);
    let mut work = vec![start];
    while let Some(key) = work.pop() {
        for next in edges.get(key).into_iter().flatten() {
            if seen.insert((*next).clone()) {
                work.push(next);
            }
        }
    }
    seen
}

/// A cycle in `order`, as the units along it starting from the smallest, or `None`.
fn find_cycle(order: &BTreeSet<(UnitName, UnitName)>) -> Option<Vec<UnitName>> {
    let mut next: BTreeMap<&UnitName, Vec<&UnitName>> = BTreeMap::new();
    for (first, then) in order {
        next.entry(first).or_default().push(then);
    }
    let mut done: BTreeSet<&UnitName> = BTreeSet::new();
    for &start in next.keys() {
        if done.contains(start) {
            continue;
        }
        // Depth-first, with the path so far; a unit met again on the path closes a cycle.
        let mut path: Vec<&UnitName> = vec![start];
        let mut branches: Vec<std::vec::IntoIter<&UnitName>> =
            vec![next.get(start).cloned().unwrap_or_default().into_iter()];
        while let Some(branch) = branches.last_mut() {
            let Some(unit) = branch.next() else {
                done.insert(path.pop().unwrap());
                branches.pop();
                continue;
            };
            if let Some(at) = path.iter().position(|u| *u == unit) {
                let mut cycle: Vec<UnitName> = path[at..].iter().map(|u| (*u).clone()).collect();
                let smallest = (0..cycle.len()).min_by_key(|&i| &cycle[i]).unwrap();
                cycle.rotate_left(smallest);
                return Some(cycle);
            }
            if !done.contains(unit) {
                path.push(unit);
                branches.push(next.get(unit).cloned().unwrap_or_default().into_iter());
            }
        }
    }
    None
}

/// `IgnoreOnIsolate=`'s default for a unit type (`systemd.unit(5)`).
fn ignored_on_isolate_by_default(ty: UnitType) -> bool {
    matches!(
        ty,
        UnitType::Slice
            | UnitType::Scope
            | UnitType::Device
            | UnitType::Swap
            | UnitType::Mount
            | UnitType::Automount
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::loader::Loader;
    use crate::paths::{Scope, SearchPath};

    fn n(value: &str) -> UnitName {
        UnitName::parse(value).unwrap()
    }

    /// Units written without default dependencies unless they say otherwise, so each test sees
    /// only its own edges.
    struct Units {
        t: TempDir,
        loader: Loader,
    }

    impl Units {
        fn new(files: &[(&str, &str)]) -> Units {
            let t = TempDir::new();
            std::fs::create_dir_all(t.path().join("units")).unwrap();
            for (name, body) in files {
                let body = if body.contains("DefaultDependencies") {
                    (*body).to_string()
                } else {
                    format!("[Unit]\nDefaultDependencies=no\n{body}")
                };
                t.write(&format!("units/{name}"), &body);
            }
            let loader = Loader::new(SearchPath::from_dirs([t.path().join("units")]));
            Units { t, loader }
        }

        /// The merged graph of `roots`, as a manager that loaded them would hold.
        fn graph(&self, roots: &[&str]) -> DependencyGraph {
            let _ = &self.t;
            let mut roots = roots.iter();
            let mut g =
                DependencyGraph::load(&self.loader, &n(roots.next().unwrap()), Scope::System);
            for root in roots {
                g.merge(DependencyGraph::load(&self.loader, &n(root), Scope::System));
            }
            g
        }
    }

    fn snapshot(active: &[&str]) -> Snapshot {
        Snapshot {
            active: active.iter().map(|u| n(u)).collect(),
            pending: BTreeMap::new(),
        }
    }

    fn plan(
        g: &DependencyGraph,
        s: &Snapshot,
        unit: &str,
        ty: JobType,
        mode: JobMode,
    ) -> Transaction {
        Transaction::plan(g, s, &n(unit), ty, mode).unwrap()
    }

    fn start(g: &DependencyGraph, active: &[&str], unit: &str) -> Transaction {
        plan(g, &snapshot(active), unit, JobType::Start, JobMode::Replace)
    }

    fn stop(g: &DependencyGraph, active: &[&str], unit: &str) -> Transaction {
        plan(g, &snapshot(active), unit, JobType::Stop, JobMode::Replace)
    }

    /// The jobs as `unit type` strings, `!` marking the required ones.
    fn jobs(t: &Transaction) -> Vec<String> {
        t.jobs()
            .values()
            .map(|j| format!("{} {}{}", j.unit, j.ty, if j.required { "!" } else { "" }))
            .collect()
    }

    fn order(t: &Transaction) -> Vec<String> {
        t.order()
            .iter()
            .map(|(a, b)| format!("{a} < {b}"))
            .collect()
    }

    fn error(
        g: &DependencyGraph,
        s: &Snapshot,
        unit: &str,
        ty: JobType,
        mode: JobMode,
    ) -> TransactionError {
        Transaction::plan(g, s, &n(unit), ty, mode).unwrap_err()
    }

    #[test]
    fn a_start_pulls_in_requirements_wants_and_checks() {
        let u = Units::new(&[
            ("a.service", "Requires=r.service\nBindsTo=b.service\nWants=w.service\nUpholds=u.service\nRequisite=q.service\nAfter=r.service a.service\n"),
            ("r.service", "Wants=r2.service\n"),
            ("b.service", ""),
            ("w.service", "Requires=w2.service\n"),
            ("w2.service", ""),
            ("r2.service", ""),
            ("u.service", ""),
            ("q.service", ""),
        ]);
        let g = u.graph(&["a.service"]);
        let t = start(&g, &[], "a.service");
        assert_eq!(t.anchor(), &n("a.service"));
        assert_eq!(
            jobs(&t),
            [
                "a.service start!",
                "b.service start!",
                "q.service verify-active!",
                "r.service start!",
                "r2.service start",
                "u.service start",
                "w.service start",
                "w2.service start"
            ]
        );
        // Only After=/Before= orders jobs.
        assert_eq!(order(&t), ["r.service < a.service"]);
        assert_eq!(
            t.waits_for(&n("a.service")).collect::<Vec<_>>(),
            [&n("r.service")]
        );
        assert!(!t.ignores_ordering());
        assert_eq!(t.warnings(), [] as [String; 0]);
    }

    #[test]
    fn a_check_and_a_start_of_one_unit_merge() {
        let u = Units::new(&[
            ("a.service", "Requisite=q.service\nWants=q.service\n"),
            ("q.service", ""),
        ]);
        let t = start(&u.graph(&["a.service"]), &[], "a.service");
        assert_eq!(jobs(&t), ["a.service start!", "q.service start!"]);
    }

    #[test]
    fn requirements_that_did_not_load_fail_the_request() {
        let u = Units::new(&[
            ("a.service", "Requires=missing.service\n"),
            ("b.service", "BindsTo=masked.service\n"),
            ("c.service", "Requisite=missing.service\n"),
        ]);
        std::os::unix::fs::symlink("/dev/null", u.t.path().join("units/masked.service")).unwrap();
        let g = u.graph(&["a.service", "b.service", "c.service"]);
        let s = Snapshot::default();
        let e = error(&g, &s, "a.service", JobType::Start, JobMode::Replace);
        assert_eq!(
            e,
            TransactionError::NotLoaded(Box::new(Unloaded {
                unit: n("missing.service"),
                state: LoadState::NotFound,
                needed_by: Some(n("a.service")),
            }))
        );
        assert_eq!(
            e.to_string(),
            "missing.service, which a.service requires, is not found"
        );
        let e = error(&g, &s, "b.service", JobType::Start, JobMode::Replace);
        assert_eq!(
            e.to_string(),
            "masked.service, which b.service requires, is masked"
        );
        assert!(matches!(
            error(&g, &s, "c.service", JobType::Start, JobMode::Replace),
            TransactionError::NotLoaded(_)
        ));
        // The requested unit itself.
        let e = error(&g, &s, "nope.service", JobType::Start, JobMode::Replace);
        assert_eq!(e.to_string(), "nope.service is not found");
        let e = error(&g, &s, "masked.service", JobType::Start, JobMode::Replace);
        assert_eq!(e.to_string(), "masked.service is masked");
        // Stopping a unit that isn't loaded is fine.
        let t = plan(
            &g,
            &snapshot(&["nope.service"]),
            "nope.service",
            JobType::Stop,
            JobMode::Replace,
        );
        assert_eq!(jobs(&t), ["nope.service stop!"]);
    }

    #[test]
    fn wanted_units_that_did_not_load_are_left_out() {
        let u = Units::new(&[
            ("a.service", "Wants=missing.service w.service\n"),
            // A wanted unit whose own requirement is missing goes, with what only it pulled in.
            ("w.service", "Requires=gone.service\nWants=x.service\n"),
            ("x.service", ""),
        ]);
        let t = start(&u.graph(&["a.service"]), &[], "a.service");
        assert_eq!(jobs(&t), ["a.service start!"]);
        assert_eq!(
            t.warnings(),
            [
                "missing.service is not-found; a.service start goes ahead without it",
                "w.service start dropped: it requires gone.service, which is not-found"
            ]
        );
    }

    #[test]
    fn a_start_stops_what_it_conflicts_with_either_way() {
        let u = Units::new(&[
            ("a.service", "Conflicts=x.service\n"),
            ("y.service", "Conflicts=a.service\n"),
            ("x.service", ""),
            ("z.service", "Conflicts=a.service\n"),
        ]);
        let g = u.graph(&["a.service", "y.service", "z.service"]);
        let t = start(&g, &["x.service", "y.service"], "a.service");
        // z isn't running, so stopping it is nothing to do. Conflicts= doesn't order.
        assert_eq!(
            jobs(&t),
            ["a.service start!", "x.service stop!", "y.service stop!"]
        );
        assert_eq!(order(&t), [] as [String; 0]);
    }

    #[test]
    fn conflicting_required_jobs_fail_the_request() {
        let u = Units::new(&[
            ("a.service", "Requires=b.service c.service\n"),
            ("b.service", ""),
            ("c.service", "Conflicts=b.service\n"),
        ]);
        let g = u.graph(&["a.service"]);
        let e = error(
            &g,
            &Snapshot::default(),
            "a.service",
            JobType::Start,
            JobMode::Replace,
        );
        // Stopping b.service stops a.service, which requires it: the first clash found.
        assert_eq!(e, TransactionError::Conflicting(n("a.service")));
        assert_eq!(
            e.to_string(),
            "transaction needs a.service both started and stopped"
        );
    }

    #[test]
    fn a_wanted_job_gives_way_to_a_required_one() {
        let u = Units::new(&[
            ("a.service", "Requires=b.service\nWants=c.service\n"),
            ("b.service", ""),
            ("c.service", "Conflicts=b.service\nWants=d.service\n"),
            ("d.service", ""),
            // The other way round: the required unit declares the conflict.
            ("e.service", "Requires=f.service\nWants=b.service\n"),
            ("f.service", "Conflicts=b.service\n"),
        ]);
        let g = u.graph(&["a.service", "e.service"]);
        let t = start(&g, &[], "a.service");
        assert_eq!(jobs(&t), ["a.service start!", "b.service start!"]);
        // Stopping b.service for c.service would stop a.service, which requires it. That stop
        // goes, and with it the stop of b.service and the start of c.service that needed it.
        assert_eq!(
            t.warnings(),
            ["a.service stop dropped: it conflicts with another job"]
        );
        let t = start(&g, &[], "e.service");
        assert_eq!(jobs(&t), ["e.service start!", "f.service start!"]);
    }

    #[test]
    fn between_wanted_jobs_the_declared_conflict_wins() {
        let u = Units::new(&[
            ("a.service", "Wants=x.service y.service\n"),
            ("x.service", "Conflicts=y.service\n"),
            ("y.service", ""),
        ]);
        let g = u.graph(&["a.service"]);
        let t = start(&g, &["y.service"], "a.service");
        assert_eq!(
            jobs(&t),
            ["a.service start!", "x.service start", "y.service stop"]
        );
        // Listed the other way round, the result is the same.
        let u = Units::new(&[
            ("a.service", "Wants=y.service x.service\n"),
            ("x.service", ""),
            ("y.service", "Conflicts=x.service\n"),
        ]);
        let t = start(&u.graph(&["a.service"]), &["x.service"], "a.service");
        assert_eq!(
            jobs(&t),
            ["a.service start!", "x.service stop", "y.service start"]
        );
    }

    #[test]
    fn a_stop_reaches_the_units_that_need_it() {
        let u = Units::new(&[
            ("b.service", "PropagatesStopTo=p.service\n"),
            ("r.service", "Requires=b.service\nAfter=b.service\n"),
            ("bound.service", "BindsTo=b.service\n"),
            ("part.service", "PartOf=b.service\n"),
            ("from.service", "StopPropagatedFrom=b.service\n"),
            ("p.service", ""),
            ("w.service", "Wants=b.service\n"),
            ("idle.service", "Requires=b.service\n"),
        ]);
        let g = u.graph(&[
            "b.service",
            "r.service",
            "bound.service",
            "part.service",
            "from.service",
            "w.service",
            "idle.service",
        ]);
        let active = [
            "b.service",
            "r.service",
            "bound.service",
            "part.service",
            "from.service",
            "p.service",
            "w.service",
        ];
        let t = stop(&g, &active, "b.service");
        // Wants= doesn't propagate a stop, and idle.service isn't running.
        assert_eq!(
            jobs(&t),
            [
                "b.service stop!",
                "bound.service stop!",
                "from.service stop!",
                "p.service stop!",
                "part.service stop!",
                "r.service stop!"
            ]
        );
        // Stops reverse the start order: r.service started after b.service, so it stops first.
        assert_eq!(order(&t), ["r.service < b.service"]);
    }

    #[test]
    fn a_stop_goes_before_a_start_whichever_way_they_are_ordered() {
        for (a, x) in [
            ("Before=x.service\n", ""),
            ("After=x.service\n", ""),
            ("", "Before=a.service\n"),
        ] {
            let u = Units::new(&[
                ("a.service", &format!("Conflicts=x.service\n{a}")),
                ("x.service", x),
            ]);
            let t = start(
                &u.graph(&["a.service", "x.service"]),
                &["x.service"],
                "a.service",
            );
            assert_eq!(order(&t), ["x.service < a.service"], "{a}{x}");
        }
    }

    #[test]
    fn starting_shutdown_target_stops_services_with_default_dependencies() {
        let u = Units::new(&[
            ("shutdown.target", "[Unit]\nDefaultDependencies=no\n"),
            ("sysinit.target", "[Unit]\nDefaultDependencies=no\n"),
            ("basic.target", "[Unit]\nDefaultDependencies=no\n"),
            ("svc.service", "[Unit]\nDefaultDependencies=yes\n"),
            ("other.service", "[Unit]\nDefaultDependencies=yes\n"),
            ("opted-out.service", ""),
        ]);
        let g = u.graph(&[
            "shutdown.target",
            "svc.service",
            "other.service",
            "opted-out.service",
        ]);
        let active = [
            "svc.service",
            "other.service",
            "opted-out.service",
            "sysinit.target",
            "basic.target",
        ];
        let t = start(&g, &active, "shutdown.target");
        assert_eq!(
            jobs(&t),
            [
                "other.service stop!",
                "shutdown.target start!",
                "svc.service stop!"
            ]
        );
        assert_eq!(
            order(&t),
            [
                "other.service < shutdown.target",
                "svc.service < shutdown.target"
            ]
        );
    }

    #[test]
    fn starts_follow_the_ordering_whichever_unit_declares_it() {
        let u = Units::new(&[
            ("a.service", "Wants=b.service c.service\nAfter=b.service\n"),
            ("b.service", ""),
            ("c.service", "Before=a.service\n"),
        ]);
        let t = start(&u.graph(&["a.service"]), &[], "a.service");
        assert_eq!(
            order(&t),
            ["b.service < a.service", "c.service < a.service"]
        );
    }

    #[test]
    fn an_ordering_cycle_loses_a_wanted_job() {
        let u = Units::new(&[
            (
                "a.service",
                "Requires=b.service\nWants=c.service\nAfter=b.service\n",
            ),
            ("b.service", "After=c.service\n"),
            ("c.service", "After=a.service\nWants=d.service\n"),
            ("d.service", ""),
        ]);
        let t = start(&u.graph(&["a.service"]), &[], "a.service");
        assert_eq!(jobs(&t), ["a.service start!", "b.service start!"]);
        assert_eq!(order(&t), ["b.service < a.service"]);
        assert_eq!(
            t.warnings(),
            ["ordering cycle a.service → c.service → b.service; c.service start dropped to break it"]
        );
    }

    #[test]
    fn an_ordering_cycle_of_required_jobs_fails() {
        let u = Units::new(&[
            ("a.service", "Requires=b.service\nAfter=b.service\n"),
            ("b.service", "After=a.service\n"),
        ]);
        let g = u.graph(&["a.service"]);
        let e = error(
            &g,
            &Snapshot::default(),
            "a.service",
            JobType::Start,
            JobMode::Replace,
        );
        assert_eq!(
            e,
            TransactionError::OrderingCycle(vec![n("a.service"), n("b.service")])
        );
        assert_eq!(
            e.to_string(),
            "ordering cycle of required jobs: a.service → b.service"
        );
    }

    #[test]
    fn jobs_with_nothing_to_do_are_left_out_but_not_what_they_pulled_in() {
        let u = Units::new(&[
            ("a.service", "Wants=b.service\nAfter=b.service\n"),
            ("b.service", "Requires=c.service\nRequisite=q.service\n"),
            ("c.service", ""),
            ("q.service", ""),
        ]);
        let g = u.graph(&["a.service"]);
        // b is running, c has stopped: c starts again, and a doesn't wait on b's empty job.
        let t = start(&g, &["a.service", "b.service", "q.service"], "a.service");
        assert_eq!(jobs(&t), ["a.service start!", "c.service start"]);
        assert_eq!(order(&t), [] as [String; 0]);
        // A queued stop makes a start of a running unit a job again.
        let mut s = snapshot(&["a.service", "b.service", "c.service", "q.service"]);
        s.pending.insert(n("b.service"), JobType::Stop);
        let t = plan(&g, &s, "a.service", JobType::Start, JobMode::Replace);
        assert_eq!(jobs(&t), ["a.service start!", "b.service start"]);
        // And a queued start makes a stop of a stopped unit one.
        let mut s = Snapshot::default();
        s.pending.insert(n("c.service"), JobType::Start);
        let t = plan(&g, &s, "c.service", JobType::Stop, JobMode::Replace);
        assert_eq!(jobs(&t), ["c.service stop!"]);
        let t = plan(
            &g,
            &snapshot(&[]),
            "b.service",
            JobType::Stop,
            JobMode::Replace,
        );
        assert_eq!(jobs(&t), ["b.service stop!"]);
    }

    #[test]
    fn fail_mode_refuses_to_reverse_queued_jobs() {
        let u = Units::new(&[("a.service", "Wants=b.service\n"), ("b.service", "")]);
        let g = u.graph(&["a.service"]);
        let mut s = Snapshot::default();
        s.pending.insert(n("b.service"), JobType::Stop);
        let e = error(&g, &s, "a.service", JobType::Start, JobMode::Fail);
        assert_eq!(
            e,
            TransactionError::WouldReverse {
                unit: n("b.service"),
                pending: JobType::Stop
            }
        );
        assert_eq!(
            e.to_string(),
            "transaction would reverse the queued stop job of b.service"
        );
        // A queued job of the same kind is fine, and replace mode replaces.
        s.pending.insert(n("b.service"), JobType::Start);
        assert_eq!(
            jobs(&plan(&g, &s, "a.service", JobType::Start, JobMode::Fail)).len(),
            2
        );
        s.pending.insert(n("b.service"), JobType::Stop);
        assert_eq!(
            jobs(&plan(&g, &s, "a.service", JobType::Start, JobMode::Replace)).len(),
            2
        );
        // A stop against a queued start fails too.
        let mut s = snapshot(&["a.service"]);
        s.pending.insert(n("a.service"), JobType::VerifyActive);
        assert!(matches!(
            error(&g, &s, "a.service", JobType::Stop, JobMode::Fail),
            TransactionError::WouldReverse { .. }
        ));
    }

    #[test]
    fn isolate_stops_everything_else_it_may() {
        let u = Units::new(&[
            ("rescue.target", "AllowIsolate=yes\nWants=keep.service\n"),
            ("keep.service", ""),
            ("other.service", ""),
            ("pinned.service", "IgnoreOnIsolate=yes\n"),
            ("loose.mount", "IgnoreOnIsolate=no\n"),
            ("plain.target", ""),
        ]);
        let g = u.graph(&[
            "rescue.target",
            "other.service",
            "pinned.service",
            "loose.mount",
            "plain.target",
        ]);
        let mut s = snapshot(&[
            "keep.service",
            "other.service",
            "pinned.service",
            "loose.mount",
            "boot.mount",
            "unknown.service",
        ]);
        s.pending.insert(n("plain.target"), JobType::Start);
        let t = plan(&g, &s, "rescue.target", JobType::Start, JobMode::Isolate);
        assert_eq!(
            jobs(&t),
            [
                "loose.mount stop",
                "other.service stop",
                "plain.target stop",
                "rescue.target start!",
                "unknown.service stop"
            ]
        );
        assert_eq!(
            error(&g, &s, "plain.target", JobType::Start, JobMode::Isolate),
            TransactionError::IsolateRefused(n("plain.target"))
        );
        assert_eq!(
            error(&g, &s, "rescue.target", JobType::Stop, JobMode::Isolate),
            TransactionError::IsolateNeedsStart
        );
    }

    #[test]
    fn ignoring_dependencies_plans_the_one_job() {
        let u = Units::new(&[(
            "a.service",
            "Requires=missing.service\nConflicts=x.service\nAfter=x.service\n",
        )]);
        let g = u.graph(&["a.service"]);
        let s = snapshot(&["x.service"]);
        let t = plan(
            &g,
            &s,
            "a.service",
            JobType::Start,
            JobMode::IgnoreDependencies,
        );
        assert_eq!(jobs(&t), ["a.service start!"]);
        assert!(t.ignores_ordering());
        let t = plan(
            &g,
            &s,
            "a.service",
            JobType::Start,
            JobMode::IgnoreRequirements,
        );
        assert_eq!(jobs(&t), ["a.service start!"]);
        assert!(!t.ignores_ordering());
    }

    #[test]
    fn manual_requests_can_be_refused() {
        let u = Units::new(&[
            ("a.service", "Requires=no-start.service no-stop.service\n"),
            ("no-start.service", "RefuseManualStart=yes\n"),
            ("no-stop.service", "RefuseManualStop=yes\n"),
        ]);
        let g = u.graph(&["a.service"]);
        let s = Snapshot::default();
        let e = error(&g, &s, "no-start.service", JobType::Start, JobMode::Replace);
        assert_eq!(
            e,
            TransactionError::Refused {
                unit: n("no-start.service"),
                ty: JobType::Start
            }
        );
        assert_eq!(
            e.to_string(),
            "operation refused, no-start.service may be requested by dependency only (start)"
        );
        assert!(matches!(
            error(&g, &s, "no-stop.service", JobType::Stop, JobMode::Replace),
            TransactionError::Refused { .. }
        ));
        // As a dependency, both are fine, and so is the request the other refuses.
        assert_eq!(jobs(&start(&g, &[], "a.service")).len(), 3);
        assert_eq!(jobs(&start(&g, &[], "no-stop.service")).len(), 1);
    }

    #[test]
    fn a_request_by_alias_plans_the_unit() {
        let u = Units::new(&[("real.service", "")]);
        std::os::unix::fs::symlink("real.service", u.t.path().join("units/alias.service")).unwrap();
        let g = u.graph(&["alias.service"]);
        let t = start(&g, &[], "alias.service");
        assert_eq!(t.anchor(), &n("real.service"));
        assert_eq!(jobs(&t), ["real.service start!"]);
    }

    #[test]
    fn job_modes() {
        for (value, mode) in [
            ("replace", JobMode::Replace),
            ("fail", JobMode::Fail),
            ("isolate", JobMode::Isolate),
            ("ignore-dependencies", JobMode::IgnoreDependencies),
            ("ignore-requirements", JobMode::IgnoreRequirements),
        ] {
            assert_eq!(JobMode::parse(value), Ok(mode));
        }
        for value in [
            "lenient",
            "replace-irreversibly",
            "flush",
            "triggering",
            "restart-dependencies",
        ] {
            let e = JobMode::parse(value).unwrap_err();
            assert_eq!(
                e.to_string(),
                format!("job mode '{value}' is not supported")
            );
        }
        let e = JobMode::parse("yolo").unwrap_err();
        assert_eq!(e.to_string(), "unknown job mode 'yolo'");
        assert_eq!(
            TransactionError::IsolateNeedsStart.to_string(),
            "isolate is only valid for start"
        );
        assert_eq!(
            TransactionError::IsolateRefused(n("a.target")).to_string(),
            "a.target may not be isolated"
        );
        let broken = TransactionError::NotLoaded(Box::new(Unloaded {
            unit: n("a.service"),
            state: LoadState::Error("bad".into()),
            needed_by: None,
        }));
        assert_eq!(broken.to_string(), "a.service is not loaded: bad");
    }

    #[test]
    fn cycles_are_found_from_their_smallest_unit() {
        let pairs = |list: &[(&str, &str)]| -> BTreeSet<(UnitName, UnitName)> {
            list.iter().map(|(a, b)| (n(a), n(b))).collect()
        };
        assert_eq!(
            find_cycle(&pairs(&[
                ("a.service", "b.service"),
                ("b.service", "c.service")
            ])),
            None
        );
        assert_eq!(
            find_cycle(&pairs(&[
                ("a.service", "c.service"),
                ("c.service", "d.service"),
                ("d.service", "b.service"),
                ("b.service", "c.service"),
            ])),
            Some(vec![n("b.service"), n("c.service"), n("d.service")])
        );
        // A unit reached twice without a cycle.
        assert_eq!(
            find_cycle(&pairs(&[
                ("a.service", "b.service"),
                ("a.service", "c.service"),
                ("b.service", "d.service"),
                ("c.service", "d.service"),
            ])),
            None
        );
    }

    #[test]
    fn isolate_defaults_by_type() {
        for (ty, ignored) in [
            (UnitType::Service, false),
            (UnitType::Target, false),
            (UnitType::Socket, false),
            (UnitType::Timer, false),
            (UnitType::Path, false),
            (UnitType::Slice, true),
            (UnitType::Scope, true),
            (UnitType::Device, true),
            (UnitType::Swap, true),
            (UnitType::Mount, true),
            (UnitType::Automount, true),
        ] {
            assert_eq!(ignored_on_isolate_by_default(ty), ignored, "{ty:?}");
        }
    }
}
