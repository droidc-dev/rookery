//! The dependency graph a transaction is planned on: the units a start of one unit reaches, and every
//! relationship they declare or get by default.
//!
//! Loading follows the relationships that start another unit (`Wants=`, `Requires=`, `BindsTo=`,
//! `Upholds=` and the `.wants/`, `.requires/`, `.upholds/` directories), so the graph holds what a
//! start of the root would pull in. Units named by `OnFailure=` and `OnSuccess=` are followed the
//! same way, because the executor starts them when the declaring unit fails or stops, and plans that
//! start on this graph. Units named by `Requisite=` are loaded too, because the job engine checks
//! them, but what they pull in is not followed. The other relationships (`PartOf=`, `Conflicts=`, reload propagation, `After=`,
//! `Before=`) are recorded without loading their units, as `After=` alone doesn't start anything.
//!
//! Every edge names the declaring unit and the canonical name of the other one (after alias
//! resolution), and keeps the direction it was declared in: `Before=` stays `Before=` rather than
//! becoming the other unit's `After=`, and `Conflicts=` is not mirrored. The job engine treats them
//! as the symmetric relationships they are.
//!
//! Default and implicit dependencies are added as `systemd.unit(5)`, `systemd.service(5)` and
//! `systemd.target(5)` describe, and flagged [`Dependency::implicit`]:
//!
//! - A service with `DefaultDependencies=yes` (the default): `Requires=` and `After=` on
//!   `sysinit.target` (`Requires=basic.target` in the user manager, which has no `sysinit.target`),
//!   `After=basic.target`, `Conflicts=` and `Before=` on `shutdown.target`.
//! - A service with `Type=dbus`, whatever its `DefaultDependencies=`: `Requires=` and `After=` on
//!   `dbus.socket`.
//! - A target with `DefaultDependencies=yes`: `Conflicts=` and `Before=` on `shutdown.target`, and
//!   `After=` on each unit it `Wants=` or `Requires=`, unless that unit has `DefaultDependencies=no`,
//!   the two are already ordered the other way by an explicit `Before=`/`After=`, or the unit didn't
//!   load (the man pages don't say so; a running systemd does it).
//!
//! Unit names in dependency settings keep their `\` escapes ([`syntax::split_unit_names`]), and a
//! template is filled with the declaring unit's instance, or its name if it has none.
//!
//! Other unit types are not phase 1 of the stand-in (`docs/design/systemd-standin.md`) and get no
//! default dependencies here yet.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::loader::{LoadState, LoadedUnit, Loader};
use crate::name::{UnitName, UnitType};
use crate::paths::Scope;
use crate::specifier::{self, SpecContext};
use crate::syntax;

/// A relationship between two units, named after the `[Unit]` setting that declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyKind {
    Wants,
    Requires,
    Requisite,
    BindsTo,
    Upholds,
    PartOf,
    Conflicts,
    OnFailure,
    OnSuccess,
    PropagatesReloadTo,
    ReloadPropagatedFrom,
    PropagatesStopTo,
    StopPropagatedFrom,
    After,
    Before,
}

impl DependencyKind {
    /// Every kind, in the order a unit's settings are read.
    pub const ALL: [DependencyKind; 15] = [
        DependencyKind::Wants,
        DependencyKind::Requires,
        DependencyKind::Requisite,
        DependencyKind::BindsTo,
        DependencyKind::Upholds,
        DependencyKind::PartOf,
        DependencyKind::Conflicts,
        DependencyKind::OnFailure,
        DependencyKind::OnSuccess,
        DependencyKind::PropagatesReloadTo,
        DependencyKind::ReloadPropagatedFrom,
        DependencyKind::PropagatesStopTo,
        DependencyKind::StopPropagatedFrom,
        DependencyKind::After,
        DependencyKind::Before,
    ];

    /// The `[Unit]` setting that declares it.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            DependencyKind::Wants => "Wants",
            DependencyKind::Requires => "Requires",
            DependencyKind::Requisite => "Requisite",
            DependencyKind::BindsTo => "BindsTo",
            DependencyKind::Upholds => "Upholds",
            DependencyKind::PartOf => "PartOf",
            DependencyKind::Conflicts => "Conflicts",
            DependencyKind::OnFailure => "OnFailure",
            DependencyKind::OnSuccess => "OnSuccess",
            DependencyKind::PropagatesReloadTo => "PropagatesReloadTo",
            DependencyKind::ReloadPropagatedFrom => "ReloadPropagatedFrom",
            DependencyKind::PropagatesStopTo => "PropagatesStopTo",
            DependencyKind::StopPropagatedFrom => "StopPropagatedFrom",
            DependencyKind::After => "After",
            DependencyKind::Before => "Before",
        }
    }

    /// Whether starting the declaring unit starts the other one.
    #[must_use]
    pub fn pulls_in(self) -> bool {
        matches!(
            self,
            DependencyKind::Wants
                | DependencyKind::Requires
                | DependencyKind::BindsTo
                | DependencyKind::Upholds
        )
    }

    /// Whether the other unit's own relationships are read too: those it pulls in, and those the
    /// executor starts when the declaring unit fails or stops.
    fn walks_target(self) -> bool {
        self.pulls_in() || matches!(self, DependencyKind::OnFailure | DependencyKind::OnSuccess)
    }

    /// Whether the other unit is loaded with the graph: those it pulls in, plus the ones the job
    /// engine checks or starts on the declaring unit's behalf.
    fn loads_target(self) -> bool {
        self.pulls_in()
            || matches!(
                self,
                DependencyKind::Requisite | DependencyKind::OnFailure | DependencyKind::OnSuccess
            )
    }
}

/// A relationship `from` declared (or was given by default) on `to`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Dependency {
    pub from: UnitName,
    pub kind: DependencyKind,
    pub to: UnitName,
    /// Added by the manager (default or implicit dependencies), not written in a unit file.
    pub implicit: bool,
}

/// A dependency setting that names no unit and was dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphWarning {
    pub unit: UnitName,
    pub key: String,
    pub value: String,
    pub message: String,
}

/// The units a start of [`DependencyGraph::root`] reaches, and their relationships.
///
/// Missing and masked units stay in the graph, so the job engine can fail or skip them according to
/// the relationship that named them.
#[derive(Clone, Debug)]
pub struct DependencyGraph {
    root: UnitName,
    units: BTreeMap<UnitName, LoadedUnit>,
    /// Every name looked up, alias or not, to the unit's id.
    ids: BTreeMap<UnitName, UnitName>,
    dependencies: BTreeSet<Dependency>,
    warnings: Vec<GraphWarning>,
}

impl DependencyGraph {
    /// The graph of `root` for a manager of `scope`, expanding specifiers with only the units' own
    /// facts. A specifier that needs a fact about the machine (`%H`, `%u`) is a warning here; use
    /// [`DependencyGraph::load_with`] to provide them.
    pub fn load(loader: &Loader, root: &UnitName, scope: Scope) -> DependencyGraph {
        DependencyGraph::load_with(loader, root, &SpecContext::for_unit(root.clone(), scope))
    }

    /// The graph of `root`, expanding specifiers with the machine facts in `facts`; its `unit` and
    /// `fragment` are replaced by each unit's own.
    pub fn load_with(loader: &Loader, root: &UnitName, facts: &SpecContext) -> DependencyGraph {
        GraphBuilder::new(loader, root, facts).build()
    }

    #[must_use]
    pub fn root(&self) -> &UnitName {
        &self.root
    }

    /// The loaded units, by id.
    #[must_use]
    pub fn units(&self) -> &BTreeMap<UnitName, LoadedUnit> {
        &self.units
    }

    /// A loaded unit by id or by any name the graph met it under.
    #[must_use]
    pub fn unit(&self, name: &UnitName) -> Option<&LoadedUnit> {
        self.units
            .get(name)
            .or_else(|| self.ids.get(name).and_then(|id| self.units.get(id)))
    }

    /// Every edge, sorted by declaring unit, kind and other unit.
    pub fn dependencies(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter()
    }

    /// The edges `from` declared, or was given, of `kind`.
    pub fn of<'a>(
        &'a self,
        from: &'a UnitName,
        kind: DependencyKind,
    ) -> impl Iterator<Item = &'a Dependency> + 'a {
        self.dependencies
            .iter()
            .filter(move |d| &d.from == from && d.kind == kind)
    }

    /// The edges of `kind` other units declared, or were given, on `to`: the reverse of
    /// [`DependencyGraph::of`].
    pub fn on<'a>(
        &'a self,
        to: &'a UnitName,
        kind: DependencyKind,
    ) -> impl Iterator<Item = &'a Dependency> + 'a {
        self.dependencies
            .iter()
            .filter(move |d| &d.to == to && d.kind == kind)
    }

    /// Adds another graph's units and edges, so one graph can hold every unit the manager has
    /// loaded: stopping a unit reaches the units that require it, which a start of this graph's
    /// root may never have loaded. The root stays this graph's.
    pub fn merge(&mut self, other: DependencyGraph) {
        for (id, unit) in other.units {
            self.units.entry(id).or_insert(unit);
        }
        for (name, id) in other.ids {
            self.ids.entry(name).or_insert(id);
        }
        self.dependencies.extend(other.dependencies);
        self.warnings.extend(other.warnings);
    }

    #[must_use]
    pub fn has(&self, from: &UnitName, kind: DependencyKind, to: &UnitName) -> bool {
        self.of(from, kind).any(|d| &d.to == to)
    }

    #[must_use]
    pub fn warnings(&self) -> &[GraphWarning] {
        &self.warnings
    }
}

struct GraphBuilder<'a> {
    loader: &'a Loader,
    facts: &'a SpecContext,
    root: UnitName,
    units: BTreeMap<UnitName, LoadedUnit>,
    ids: BTreeMap<UnitName, UnitName>,
    /// Units whose relationships are still to be read.
    queue: VecDeque<UnitName>,
    /// Units already queued, so each is read once.
    walked: BTreeSet<UnitName>,
    dependencies: BTreeSet<Dependency>,
    warnings: Vec<GraphWarning>,
}

impl<'a> GraphBuilder<'a> {
    fn new(loader: &'a Loader, root: &UnitName, facts: &'a SpecContext) -> GraphBuilder<'a> {
        let unit = loader.load(root);
        let root = unit.id.clone();
        let mut ids: BTreeMap<UnitName, UnitName> = unit
            .names
            .iter()
            .map(|name| (name.clone(), unit.id.clone()))
            .collect();
        ids.insert(root.clone(), root.clone());
        GraphBuilder {
            loader,
            facts,
            ids,
            units: BTreeMap::from([(root.clone(), unit)]),
            queue: VecDeque::from([root.clone()]),
            walked: BTreeSet::from([root.clone()]),
            root,
            dependencies: BTreeSet::new(),
            warnings: Vec::new(),
        }
    }

    fn build(mut self) -> DependencyGraph {
        while let Some(name) = self.queue.pop_front() {
            let unit = self.units[&name].clone();
            if unit.state == LoadState::Loaded {
                self.read(&unit);
            }
        }
        self.complement_targets();
        DependencyGraph {
            root: self.root,
            units: self.units,
            ids: self.ids,
            dependencies: self.dependencies,
            warnings: self.warnings,
        }
    }

    /// Records what `unit` declares and is given by default, and queues what it pulls in.
    fn read(&mut self, unit: &LoadedUnit) {
        let mut context = self.facts.clone();
        context.unit = unit.id.clone();
        context.fragment.clone_from(&unit.fragment);
        for kind in DependencyKind::ALL {
            for assignment in unit.list("Unit", kind.key()) {
                let Some(words) = syntax::split_unit_names(&assignment.value) else {
                    self.warn(unit, kind, &assignment.value, "unterminated quote");
                    continue;
                };
                for word in words {
                    match specifier::expand(&word, &context) {
                        Ok(value) => self.add(unit, kind, &value, false),
                        Err(e) => self.warn(unit, kind, &word, &e.to_string()),
                    }
                }
            }
        }
        for (kind, names) in [
            (DependencyKind::Wants, &unit.wants_dir),
            (DependencyKind::Requires, &unit.requires_dir),
            (DependencyKind::Upholds, &unit.upholds_dir),
        ] {
            for name in names {
                self.add(unit, kind, &name.to_string(), false);
            }
        }
        self.add_defaults(unit);
    }

    fn warn(&mut self, unit: &LoadedUnit, kind: DependencyKind, value: &str, message: &str) {
        self.warnings.push(GraphWarning {
            unit: unit.id.clone(),
            key: kind.key().to_string(),
            value: value.to_string(),
            message: message.to_string(),
        });
    }

    fn add(&mut self, from: &LoadedUnit, kind: DependencyKind, value: &str, implicit: bool) {
        let mut requested = match UnitName::parse(value) {
            Ok(name) => name,
            Err(e) => return self.warn(from, kind, value, &e.to_string()),
        };
        // A template named in a dependency is instantiated with the declaring unit's instance, or
        // with its name when it has none (not in the man pages; a running systemd shows
        // `Before=sshd@.service` in `sshd-keygen.service` as `sshd@sshd-keygen.service`).
        if requested.is_template() {
            let instance = if from.id.is_instance() {
                from.id.instance()
            } else {
                from.id.prefix()
            };
            if let Some(name) = requested.instantiate(instance) {
                requested = name;
            }
        }
        let to = match self.ids.get(&requested) {
            Some(id) => id.clone(),
            None => self.insert(&requested, kind.loads_target()),
        };
        if kind.loads_target() && !self.units.contains_key(&to) {
            self.insert(&to, true);
        }
        if implicit && to == from.id {
            return;
        }
        if kind.walks_target() && self.walked.insert(to.clone()) {
            self.queue.push_back(to.clone());
        }
        self.dependencies.insert(Dependency {
            from: from.id.clone(),
            kind,
            to,
            implicit,
        });
    }

    /// Loads `name`, remembers all its names, and keeps the unit if `keep`. Returns its id.
    fn insert(&mut self, name: &UnitName, keep: bool) -> UnitName {
        let unit = self.loader.load(name);
        let id = unit.id.clone();
        self.ids.insert(name.clone(), id.clone());
        for alias in &unit.names {
            self.ids.insert(alias.clone(), id.clone());
        }
        if keep {
            self.units.entry(id.clone()).or_insert(unit);
        }
        id
    }

    fn add_defaults(&mut self, unit: &LoadedUnit) {
        let defaults = unit.bool("Unit", "DefaultDependencies").unwrap_or(true);
        match unit.id.ty() {
            UnitType::Service => {
                if defaults {
                    let base = match self.facts.scope {
                        Scope::System => "sysinit.target",
                        Scope::User => "basic.target",
                    };
                    self.add(unit, DependencyKind::Requires, base, true);
                    self.add(unit, DependencyKind::After, base, true);
                    self.add(unit, DependencyKind::After, "basic.target", true);
                    self.add(unit, DependencyKind::Conflicts, "shutdown.target", true);
                    self.add(unit, DependencyKind::Before, "shutdown.target", true);
                }
                if unit.value("Service", "Type") == Some("dbus") {
                    self.add(unit, DependencyKind::Requires, "dbus.socket", true);
                    self.add(unit, DependencyKind::After, "dbus.socket", true);
                }
            }
            UnitType::Target if defaults => {
                self.add(unit, DependencyKind::Conflicts, "shutdown.target", true);
                self.add(unit, DependencyKind::Before, "shutdown.target", true);
            }
            UnitType::Timer => {
                // `systemd.timer(5)`: a timer is ordered before the unit it activates, whatever
                // `DefaultDependencies=` says. The executor starts that unit when the timer
                // elapses, and plans the start on this graph, so it is loaded and followed too.
                let target = crate::timer::triggered(unit);
                self.add(unit, DependencyKind::Before, &target, true);
                if let Ok(name) = UnitName::parse(&target) {
                    let to = match self.ids.get(&name) {
                        Some(id) => id.clone(),
                        None => self.insert(&name, true),
                    };
                    if !self.units.contains_key(&to) {
                        self.insert(&to, true);
                    }
                    if self.walked.insert(to.clone()) {
                        self.queue.push_back(to);
                    }
                }
                if defaults {
                    // The user manager has no early boot to wait for, and systemd adds nothing there.
                    if self.facts.scope == Scope::System {
                        self.add(unit, DependencyKind::Requires, "sysinit.target", true);
                        self.add(unit, DependencyKind::After, "sysinit.target", true);
                    }
                    self.add(unit, DependencyKind::Before, "timers.target", true);
                    self.add(unit, DependencyKind::Conflicts, "shutdown.target", true);
                    self.add(unit, DependencyKind::Before, "shutdown.target", true);
                }
            }
            _ => {}
        }
    }

    /// A target is ordered after what it wants or requires (`systemd.target(5)`), once every unit
    /// is loaded, because whether a unit opts out is in its own file.
    fn complement_targets(&mut self) {
        let mut added = Vec::new();
        for edge in &self.dependencies {
            if edge.from.ty() != UnitType::Target
                || !matches!(edge.kind, DependencyKind::Wants | DependencyKind::Requires)
                || edge.from == edge.to
            {
                continue;
            }
            let target = &self.units[&edge.from];
            if target.bool("Unit", "DefaultDependencies") == Some(false) {
                continue;
            }
            // A unit that didn't load (missing or masked) isn't ordered either, as a running
            // systemd shows for a dangling link in a `.wants/` directory.
            let opted_out = self.units.get(&edge.to).is_none_or(|u| {
                u.state != LoadState::Loaded || u.bool("Unit", "DefaultDependencies") == Some(false)
            });
            let ordered_otherwise = self.ordered(&edge.from, DependencyKind::Before, &edge.to)
                || self.ordered(&edge.to, DependencyKind::After, &edge.from);
            if !opted_out && !ordered_otherwise {
                added.push(Dependency {
                    from: edge.from.clone(),
                    kind: DependencyKind::After,
                    to: edge.to.clone(),
                    implicit: true,
                });
            }
        }
        self.dependencies.extend(added);
    }

    fn ordered(&self, from: &UnitName, kind: DependencyKind, to: &UnitName) -> bool {
        self.dependencies
            .iter()
            .any(|d| &d.from == from && d.kind == kind && &d.to == to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::paths::SearchPath;

    fn setup() -> (TempDir, Loader) {
        let t = TempDir::new();
        std::fs::create_dir_all(t.path().join("units")).unwrap();
        let loader = Loader::new(SearchPath::from_dirs([t.path().join("units")]));
        (t, loader)
    }

    fn n(value: &str) -> UnitName {
        UnitName::parse(value).unwrap()
    }

    fn load(loader: &Loader, root: &str) -> DependencyGraph {
        DependencyGraph::load(loader, &n(root), Scope::System)
    }

    /// The explicit edges, as `from Kind to` strings, for compact assertions.
    fn explicit(g: &DependencyGraph) -> Vec<String> {
        g.dependencies()
            .filter(|d| !d.implicit)
            .map(|d| format!("{} {} {}", d.from, d.kind.key(), d.to))
            .collect()
    }

    fn implicit(g: &DependencyGraph) -> Vec<String> {
        g.dependencies()
            .filter(|d| d.implicit)
            .map(|d| format!("{} {} {}", d.from, d.kind.key(), d.to))
            .collect()
    }

    fn loaded(g: &DependencyGraph) -> Vec<String> {
        g.units().keys().map(ToString::to_string).collect()
    }

    #[test]
    fn follows_what_pulls_units_in_and_only_records_ordering() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nWants=a.service\nRequires=b.service\nBindsTo=c.service\nUpholds=d.service\nAfter=e.service\nBefore=f.service\n",
        );
        for u in ["a", "b", "c", "d"] {
            t.write(
                &format!("units/{u}.service"),
                &format!("[Unit]\nDefaultDependencies=no\nWants={u}-dep.service\n"),
            );
        }
        t.write("units/e.service", "[Unit]\nWants=never.service\n");
        let g = load(&l, "top.target");
        assert_eq!(g.root(), &n("top.target"));
        assert_eq!(
            loaded(&g),
            [
                "a.service",
                "a-dep.service",
                "b.service",
                "b-dep.service",
                "c.service",
                "c-dep.service",
                "d.service",
                "d-dep.service",
                "top.target"
            ]
        );
        assert!(g.has(&n("top.target"), DependencyKind::After, &n("e.service")));
        assert!(g.has(&n("top.target"), DependencyKind::Before, &n("f.service")));
        assert!(g.has(&n("c.service"), DependencyKind::Wants, &n("c-dep.service")));
        assert_eq!(g.warnings(), []);
    }

    #[test]
    fn loads_checked_units_without_following_them() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nRequisite=r.service\nPartOf=p.service\nConflicts=c.service\nPropagatesReloadTo=pr.service\nReloadPropagatedFrom=rp.service\nPropagatesStopTo=ps.service\nStopPropagatedFrom=sp.service\n",
        );
        for u in ["r", "p", "c"] {
            t.write(
                &format!("units/{u}.service"),
                "[Unit]\nWants=not-followed.service\n",
            );
        }
        let g = load(&l, "top.target");
        assert_eq!(loaded(&g), ["r.service", "top.target"]);
        assert_eq!(
            explicit(&g),
            [
                "top.target Requisite r.service",
                "top.target PartOf p.service",
                "top.target Conflicts c.service",
                "top.target PropagatesReloadTo pr.service",
                "top.target ReloadPropagatedFrom rp.service",
                "top.target PropagatesStopTo ps.service",
                "top.target StopPropagatedFrom sp.service",
            ]
        );
    }

    /// `systemd.unit(5)`: `OnFailure=`/`OnSuccess=` units "are activated when this unit enters the
    /// "failed"/"inactive" state", so the executor plans their start on this graph: what they pull
    /// in, and their default dependencies, are loaded with them.
    #[test]
    fn follows_the_units_on_failure_and_on_success_start() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nOnFailure=f.service\nOnSuccess=s.service\n",
        );
        t.write(
            "units/f.service",
            "[Unit]\nDefaultDependencies=no\nRequires=f-dep.service\n",
        );
        t.write("units/s.service", "[Unit]\nWants=s-dep.service\n");
        let g = load(&l, "top.target");
        assert_eq!(
            loaded(&g),
            [
                "f.service",
                "f-dep.service",
                "s.service",
                "s-dep.service",
                "sysinit.target",
                "top.target"
            ]
        );
        assert_eq!(
            explicit(&g),
            [
                "f.service Requires f-dep.service",
                "s.service Wants s-dep.service",
                "top.target OnFailure f.service",
                "top.target OnSuccess s.service",
            ]
        );
        assert!(g.has(
            &n("s.service"),
            DependencyKind::Requires,
            &n("sysinit.target")
        ));
    }

    #[test]
    fn directories_masks_missing_units_and_cycles() {
        let (t, l) = setup();
        t.write("units/top.target", "[Unit]\nDefaultDependencies=no\n");
        t.write(
            "units/a.service",
            "[Unit]\nDefaultDependencies=no\nRequires=top.target m.service\n",
        );
        t.write("units/top.target.wants/a.service", "");
        t.write("units/top.target.requires/gone.service", "");
        t.write("units/top.target.upholds/up.service", "");
        t.link("units/m.service", "/dev/null");
        let g = load(&l, "top.target");
        assert_eq!(
            explicit(&g),
            [
                "a.service Requires m.service",
                "a.service Requires top.target",
                "top.target Wants a.service",
                "top.target Requires gone.service",
                "top.target Upholds up.service",
            ]
        );
        assert_eq!(g.unit(&n("m.service")).unwrap().state, LoadState::Masked);
        assert_eq!(
            g.unit(&n("gone.service")).unwrap().state,
            LoadState::NotFound
        );
        assert_eq!(g.unit(&n("up.service")).unwrap().state, LoadState::NotFound);
    }

    #[test]
    fn service_defaults_in_each_manager() {
        let (t, l) = setup();
        t.write("units/s.service", "[Unit]\n");
        t.write("units/sysinit.target", "[Unit]\nDefaultDependencies=no\n");
        t.write("units/basic.target", "[Unit]\nDefaultDependencies=no\n");
        let g = load(&l, "s.service");
        assert_eq!(
            implicit(&g),
            [
                "s.service Requires sysinit.target",
                "s.service Conflicts shutdown.target",
                "s.service After basic.target",
                "s.service After sysinit.target",
                "s.service Before shutdown.target",
            ]
        );
        // Pulled in and loaded; only ordered against, so not loaded.
        assert!(g.unit(&n("sysinit.target")).is_some());
        assert!(g.unit(&n("basic.target")).is_none());
        assert!(g.unit(&n("shutdown.target")).is_none());

        let g = DependencyGraph::load(&l, &n("s.service"), Scope::User);
        assert_eq!(
            implicit(&g),
            [
                "s.service Requires basic.target",
                "s.service Conflicts shutdown.target",
                "s.service After basic.target",
                "s.service Before shutdown.target",
            ]
        );
        assert!(g.unit(&n("sysinit.target")).is_none());
    }

    #[test]
    fn default_dependencies_no_opts_out_but_type_dbus_still_applies() {
        let (t, l) = setup();
        t.write(
            "units/bus.service",
            "[Unit]\nDefaultDependencies=no\n[Service]\nType=dbus\nBusName=org.example\n",
        );
        let g = load(&l, "bus.service");
        assert_eq!(
            implicit(&g),
            [
                "bus.service Requires dbus.socket",
                "bus.service After dbus.socket"
            ]
        );
        t.write("units/plain.service", "[Unit]\nDefaultDependencies=no\n");
        assert_eq!(implicit(&load(&l, "plain.service")), Vec::<String>::new());
    }

    #[test]
    fn targets_are_ordered_after_what_they_pull_in() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nWants=a.service early.service\nRequires=b.service gone.service\nBefore=early.service\nBindsTo=c.service bound.service\n",
        );
        t.write("units/top.target.wants/d.service", "");
        for u in ["a", "b", "c", "d"] {
            t.write(
                &format!("units/{u}.service"),
                "[Unit]\nDefaultDependencies=no\n",
            );
        }
        // Ordered the other way by the target's own Before=, with default dependencies of its own.
        t.write("units/early.service", "[Unit]\n");
        // Bound, not wanted or required, with default dependencies of its own.
        t.write("units/bound.service", "[Unit]\n");
        // Opts out of the target's ordering...
        t.write("units/top.target.wants/no.service", "");
        t.write("units/no.service", "[Unit]\nDefaultDependencies=no\n");
        // ...but only the other unit's own setting counts.
        t.write("units/a.service", "[Unit]\nDefaultDependencies=yes\n");
        t.write("units/late.target", "[Unit]\nWants=after-me.service\n");
        t.write("units/after-me.service", "[Unit]\nAfter=late.target\n");
        let g = load(&l, "top.target");
        let after: Vec<String> = g
            .of(&n("top.target"), DependencyKind::After)
            .map(|d| d.to.to_string())
            .collect();
        // b and d have DefaultDependencies=no; early is ordered the other way; BindsTo= is no
        // Wants=/Requires=; gone.service didn't load.
        assert_eq!(after, ["a.service"]);
        assert!(g.has(
            &n("top.target"),
            DependencyKind::Conflicts,
            &n("shutdown.target")
        ));
        assert!(g.has(
            &n("top.target"),
            DependencyKind::Before,
            &n("shutdown.target")
        ));
        assert!(!g.has(
            &n("top.target"),
            DependencyKind::After,
            &n("shutdown.target")
        ));

        // A unit ordered after the target by its own After= isn't also put before it.
        let g = load(&l, "late.target");
        assert_eq!(g.of(&n("late.target"), DependencyKind::After).count(), 0);

        // A target with DefaultDependencies=no gets none of this.
        t.write(
            "units/bare.target",
            "[Unit]\nDefaultDependencies=no\nWants=a.service\n",
        );
        let g = load(&l, "bare.target");
        assert!(!g
            .dependencies()
            .any(|d| d.implicit && d.from == n("bare.target")));
    }

    #[test]
    fn specifiers_are_expanded_and_names_resolved_through_aliases() {
        let (t, l) = setup();
        t.write(
            "units/demo@.service",
            "[Unit]\nDefaultDependencies=no\nWants=helper@%i.service\nRequires=%N-setup.service\nAfter=alias@%i.service\nBefore=%p-done.target\n",
        );
        t.write("units/helper@.service", "[Unit]\nDefaultDependencies=no\n");
        t.write(
            "units/demo@blue-setup.service",
            "[Unit]\nDefaultDependencies=no\n",
        );
        t.write("units/real@.service", "[Unit]\nDefaultDependencies=no\n");
        t.link("units/alias@.service", "real@.service");
        let g = load(&l, "demo@blue.service");
        assert_eq!(
            explicit(&g),
            [
                "demo@blue.service Wants helper@blue.service",
                "demo@blue.service Requires demo@blue-setup.service",
                "demo@blue.service After real@blue.service",
                "demo@blue.service Before demo-done.target",
            ]
        );
        // Only ordered against, so not loaded.
        assert!(g.unit(&n("real@blue.service")).is_none());
    }

    #[test]
    fn a_unit_pulled_in_by_an_alias_is_read_once_with_every_name() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nOnFailure=real.service\nWants=alias.service real.service\n",
        );
        t.write("units/real.service", "[Unit]\nDefaultDependencies=no\n");
        t.link("units/alias.service", "real.service");
        t.write(
            "units/alias.service.d/extra.conf",
            "[Unit]\nWants=extra.service\n",
        );
        let g = load(&l, "top.target");
        assert!(g.has(
            &n("real.service"),
            DependencyKind::Wants,
            &n("extra.service")
        ));
        assert_eq!(
            explicit(&g),
            [
                "real.service Wants extra.service",
                "top.target Wants real.service",
                "top.target OnFailure real.service",
            ]
        );
        // The alias name finds the same unit.
        assert_eq!(g.unit(&n("alias.service")).unwrap().id, n("real.service"));
    }

    #[test]
    fn bad_references_are_warnings() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nWants=bad.service* ok.service\nAfter=bad\nBefore=\"unterminated\nRequires=%H.service\n",
        );
        let g = load(&l, "top.target");
        let w = |key: &str, value: &str, message: &str| GraphWarning {
            unit: n("top.target"),
            key: key.into(),
            value: value.into(),
            message: message.into(),
        };
        assert_eq!(
            g.warnings(),
            [
                w("Wants", "bad.service*", "unknown unit type 'service*'"),
                w(
                    "Requires",
                    "%H.service",
                    &specifier::expand("%H", &SpecContext::for_unit(n("x.service"), Scope::System))
                        .unwrap_err()
                        .to_string()
                ),
                w("After", "bad", "unit name has no type suffix"),
                w("Before", "\"unterminated", "unterminated quote"),
            ]
        );
        assert_eq!(explicit(&g), ["top.target Wants ok.service"]);
    }

    #[test]
    fn templates_are_filled_from_the_declaring_unit() {
        let (t, l) = setup();
        t.write(
            "units/sshd-keygen.service",
            "[Unit]\nDefaultDependencies=no\nBefore=sshd@.service\nWants=helper@.service\n",
        );
        t.write(
            "units/getty@.service",
            "[Unit]\nDefaultDependencies=no\nAfter=setup@.service\n",
        );
        let g = load(&l, "sshd-keygen.service");
        assert_eq!(
            explicit(&g),
            [
                "sshd-keygen.service Wants helper@sshd-keygen.service",
                "sshd-keygen.service Before sshd@sshd-keygen.service",
            ]
        );
        let g = load(&l, "getty@tty1.service");
        assert_eq!(
            explicit(&g),
            ["getty@tty1.service After setup@tty1.service"]
        );
    }

    #[test]
    fn escaped_names_are_kept() {
        let (t, l) = setup();
        t.write(
            "units/boot.mount",
            "[Unit]\nDefaultDependencies=no\nRequires=systemd-fsck@dev-disk-by\\x2duuid-1E18.service\n",
        );
        let g = load(&l, "boot.mount");
        assert_eq!(
            explicit(&g),
            [r"boot.mount Requires systemd-fsck@dev-disk-by\x2duuid-1E18.service"]
        );
    }

    #[test]
    fn machine_facts_expand_specifiers() {
        let (t, l) = setup();
        t.write(
            "units/top.target",
            "[Unit]\nDefaultDependencies=no\nWants=host-%H.service\n",
        );
        let mut facts = SpecContext::for_unit(n("ignored.service"), Scope::System);
        facts.hostname = Some("seal".into());
        let g = DependencyGraph::load_with(&l, &n("top.target"), &facts);
        assert_eq!(explicit(&g), ["top.target Wants host-seal.service"]);
    }

    #[test]
    fn merged_graphs_answer_reverse_lookups() {
        let (t, l) = setup();
        t.write(
            "units/a.service",
            "[Unit]\nDefaultDependencies=no\nRequires=c.service\n",
        );
        t.write(
            "units/b.service",
            "[Unit]\nDefaultDependencies=no\nBindsTo=c.service\nWants=a.service\n",
        );
        t.write("units/c.service", "[Unit]\nDefaultDependencies=no\n");
        let mut g = load(&l, "a.service");
        assert_eq!(g.on(&n("c.service"), DependencyKind::BindsTo).count(), 0);
        g.merge(load(&l, "b.service"));
        assert_eq!(g.root(), &n("a.service"));
        assert_eq!(loaded(&g), ["a.service", "b.service", "c.service"]);
        let requirers: Vec<_> = g
            .on(&n("c.service"), DependencyKind::Requires)
            .chain(g.on(&n("c.service"), DependencyKind::BindsTo))
            .map(|d| d.from.to_string())
            .collect();
        assert_eq!(requirers, ["a.service", "b.service"]);
        // What either graph knew stays: the first graph's copy of a unit both loaded is kept.
        assert!(g.has(&n("b.service"), DependencyKind::Wants, &n("a.service")));
        assert_eq!(g.unit(&n("b.service")).unwrap().id, n("b.service"));
        let mut broken = load(&l, "c.service");
        t.write(
            "units/d.service",
            "[Unit]\nDefaultDependencies=no\nWants=bad@@.service\n",
        );
        broken.merge(load(&l, "d.service"));
        assert_eq!(broken.warnings().len(), 1);
    }

    /// `systemd.timer(5)`: a timer is ordered before the unit it activates. The executor starts
    /// that unit on this graph, so it and what it pulls in are loaded.
    #[test]
    fn follows_the_unit_a_timer_activates() {
        let (t, l) = setup();
        t.write(
            "units/a.timer",
            "[Unit]\nDefaultDependencies=no\n[Timer]\nOnBootSec=1\n",
        );
        t.write(
            "units/a.service",
            "[Unit]\nDefaultDependencies=no\nWants=dep.service\n",
        );
        t.write("units/dep.service", "[Unit]\nDefaultDependencies=no\n");
        t.write(
            "units/b.timer",
            "[Unit]\nDefaultDependencies=no\n[Timer]\nOnBootSec=1\nUnit=other.target\n",
        );
        t.write("units/other.target", "[Unit]\nDefaultDependencies=no\n");
        let mut g = load(&l, "a.timer");
        g.merge(load(&l, "b.timer"));
        let name = |s: &str| UnitName::parse(s).unwrap();
        for unit in ["a.service", "dep.service", "other.target"] {
            assert!(g.unit(&name(unit)).is_some(), "{unit} is loaded");
        }
        let before: Vec<String> = g
            .of(&name("a.timer"), DependencyKind::Before)
            .map(|d| d.to.to_string())
            .collect();
        assert_eq!(before, ["a.service"]);
    }

    #[test]
    fn only_the_system_managers_timers_wait_for_sysinit() {
        let (t, l) = setup();
        t.write("units/a.timer", "[Timer]\nOnBootSec=1\n");
        t.write("units/a.service", "[Unit]\nDefaultDependencies=no\n");
        let requires = |scope| {
            DependencyGraph::load(&l, &n("a.timer"), scope)
                .of(&n("a.timer"), DependencyKind::Requires)
                .map(|d| d.to.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(requires(Scope::System), ["sysinit.target"]);
        assert_eq!(requires(Scope::User), [""; 0]);
    }

    #[test]
    fn kinds_and_keys() {
        assert_eq!(DependencyKind::ALL.len(), 15);
        for kind in DependencyKind::ALL {
            assert_eq!(
                kind.pulls_in(),
                matches!(kind.key(), "Wants" | "Requires" | "BindsTo" | "Upholds"),
                "{kind:?}"
            );
        }
    }
}
