//! Loads every unit the machine running the tests has, if it has systemd units at all. A real distro's
//! units are the best check that the parser and loader accept what images ship.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rookery::graph::{DependencyGraph, DependencyKind};
use rookery::loader::LoadState;
use rookery::paths::UserDirs;
use rookery::{options, Loader, Scope, SearchPath, UnitName};

#[test]
fn loads_every_host_system_unit() {
    if !Path::new("/usr/lib/systemd/system").is_dir() {
        eprintln!("no /usr/lib/systemd/system here, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(Scope::System, &UserDirs::default(), None));
    let mut loaded = 0;
    for name in loader.unit_file_names() {
        let unit = loader
            .load_str(&name)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            matches!(
                unit.state,
                LoadState::Loaded | LoadState::Masked | LoadState::NotFound
            ),
            "{name}: {:?}",
            unit.state
        );
        if unit.state == LoadState::Loaded {
            loaded += 1;
            // Notices must be producible for anything a distro ships.
            let _ = options::notices(&unit);
        }
    }
    eprintln!("loaded {loaded} host units");
}

/// A differential check against the machine's running systemd, where there is one (CI runners have
/// it; containers usually don't): every name Rookery gives a unit, systemd gives it too. Asking with
/// `systemctl show` is read-only; systemd loads an unloaded unit for the answer and drops it again.
///
/// Only plain units are compared: instances need an instance to be asked about.
#[test]
fn unit_names_match_the_running_systemd() {
    if !Path::new("/usr/lib/systemd/system").is_dir() || !manager_reachable(Scope::System) {
        eprintln!("no running systemd to compare with, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(Scope::System, &UserDirs::default(), None));
    let mut ours: Vec<(String, BTreeSet<String>)> = Vec::new();
    for name in loader.unit_file_names() {
        let unit = loader.load_str(&name).unwrap();
        if unit.state != LoadState::Loaded || unit.id.is_template() || unit.id.is_instance() {
            continue;
        }
        let names = unit.names.iter().map(ToString::to_string).collect();
        ours.push((unit.id.to_string(), names));
    }
    ours.sort();
    ours.dedup();
    let mut mismatches = Vec::new();
    let mut runtime = Vec::new();
    let mut fewer = Vec::new();
    for chunk in ours.chunks(64) {
        let theirs = systemd_show(
            Scope::System,
            "Names",
            chunk.iter().map(|(id, _)| id.as_str()),
        );
        for ((id, names), systemd) in chunk.iter().zip(theirs) {
            let missing: Vec<&String> = names.difference(&systemd).collect();
            if !missing.is_empty() {
                let line = format!("{id}: systemd lacks {missing:?} (has {systemd:?})");
                if explained_by_runtime_state(&loader, Scope::System, id, &missing) {
                    runtime.push(line);
                } else {
                    mismatches.push(line);
                }
            }
            // Names systemd has and Rookery doesn't come from what isn't a link on the search path
            // (for example `[Install] Alias=` of a disabled unit, or names systemd adds itself).
            // Reported, not failed.
            if systemd.len() > names.len() {
                fewer.push(format!(
                    "{id}: {:?}",
                    systemd.difference(names).collect::<Vec<_>>()
                ));
            }
        }
    }
    eprintln!("compared the names of {} units with systemd", ours.len());
    report("names only systemd has", &fewer);
    report("differences systemd's runtime state explains", &runtime);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn report(what: &str, lines: &[String]) {
    eprintln!("{what}, for {} units:", lines.len());
    for line in lines {
        eprintln!("  {line}");
    }
}

/// Whether systemd's view of `id` lags its unit files: it hasn't reloaded since they changed, or
/// each of the `missing` names is still a unit of its own there, loaded from another file than the
/// one now first on the search path. A running manager can't merge a name into another unit while
/// that name is loaded, so an alias made on a running system (a package that links `dbus.service`
/// to a replacement while dbus-daemon runs) shows only after a restart. A name systemd loaded from
/// the same file Rookery found is a real disagreement, not this.
fn explained_by_runtime_state(
    loader: &Loader,
    scope: Scope,
    id: &str,
    missing: &[&String],
) -> bool {
    let stale = systemd_show(scope, "NeedDaemonReload", [id].into_iter())
        .first()
        .is_some_and(|v| v.contains("yes"));
    stale
        || missing.iter().all(|name| {
            let first_on_path = loader
                .search_path()
                .dirs()
                .iter()
                .map(|d| d.join(name.as_str()))
                .find(|p| p.symlink_metadata().is_ok());
            let separate = systemd_show(scope, "Id", [name.as_str()].into_iter())
                .first()
                .is_some_and(|ids| !ids.contains(id));
            let fragment = systemd_show(scope, "FragmentPath", [name.as_str()].into_iter())
                .into_iter()
                .next()
                .unwrap_or_default();
            separate && first_on_path.is_some_and(|p| !fragment.contains(&p.display().to_string()))
        })
}

/// `systemctl`, talking to the manager of `scope`.
fn systemctl(scope: Scope) -> Command {
    let mut cmd = Command::new("systemctl");
    if scope == Scope::User {
        cmd.arg("--user");
    }
    cmd
}

/// Whether a manager of `scope` answers and sees the same unit files as the tests. In a container,
/// `systemctl` can reach the host's manager (distrobox shares the runtime directory), which loads
/// the host's units, not the container's.
fn manager_reachable(scope: Scope) -> bool {
    let in_container = std::env::var_os("container").is_some()
        || Path::new("/run/.containerenv").exists()
        || Path::new("/.dockerenv").exists();
    !in_container
        && systemctl(scope)
            .args(["show", "-p", "Version", "--value"])
            .output()
            .is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
}

/// One list property of each unit, in order, from one `systemctl show`.
fn systemd_show<'a>(
    scope: Scope,
    property: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Vec<BTreeSet<String>> {
    let out = systemctl(scope)
        .args(["show", "-p", property, "--"])
        .args(ids)
        .output()
        .expect("systemctl show");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let prefix = format!("{property}=");
    String::from_utf8_lossy(&out.stdout)
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .lines()
                .filter_map(|l| l.strip_prefix(prefix.as_str()))
                .flat_map(str::split_whitespace)
                .map(unquote)
                .collect()
        })
        .collect()
}

/// The other differential check: the dependencies of everything `default.target` reaches. Every
/// edge Rookery records, declared or default, systemd has too, on the same unit. systemd also lists
/// the mirrored side of `Before=`/`After=` and `Conflicts=`, and implicit dependencies of unit types
/// Rookery doesn't model yet, so only this direction is checked, plus the reverse properties
/// (`BoundBy=`, `ConsistsOf=`, `UpheldBy=`, `OnFailureOf=`, `OnSuccessOf=`) of the edges whose
/// two units were both compared. Units systemd hasn't reloaded since
/// their files changed are reported, not compared.
#[test]
fn system_default_target_dependencies_match_the_running_systemd() {
    compare_default_target(Scope::System);
}

/// The same for the user manager, where the tests run in a session that has one.
#[test]
fn user_default_target_dependencies_match_the_running_systemd() {
    compare_default_target(Scope::User);
}

fn compare_default_target(scope: Scope) {
    if !Path::new("/usr/lib/systemd/system").is_dir() || !manager_reachable(scope) {
        eprintln!("no running {scope:?} systemd to compare with, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(scope, &UserDirs::from_env(), None));
    let root = UnitName::parse("default.target").unwrap();
    let graph = DependencyGraph::load(&loader, &root, scope);
    let loaded: Vec<String> = graph
        .units()
        .values()
        .filter(|u| u.state == LoadState::Loaded)
        .map(|u| u.id.to_string())
        .collect();
    let mut ids = Vec::new();
    let mut stale = Vec::new();
    for chunk in loaded.chunks(64) {
        let reload = systemd_show(scope, "NeedDaemonReload", chunk.iter().map(String::as_str));
        for (id, need) in chunk.iter().zip(reload) {
            if need.contains("yes") {
                stale.push(id.clone());
            } else {
                ids.push(id.as_str());
            }
        }
    }
    let loaded_at = units_loaded_at(scope);
    let mut mismatches = Vec::new();
    let mut changed = Vec::new();
    let mut edges = 0;
    for kind in DependencyKind::ALL {
        for chunk in ids.chunks(64) {
            let theirs = systemd_show(scope, kind.key(), chunk.iter().copied());
            for (id, systemd) in chunk.iter().zip(theirs) {
                let from = UnitName::parse(id).unwrap();
                for edge in graph.of(&from, kind) {
                    edges += 1;
                    if !systemd.contains(&edge.to.to_string()) {
                        let default = if edge.implicit { " (default)" } else { "" };
                        let line = format!(
                            "{id}: {}={}{default} not in systemd's {systemd:?}",
                            kind.key(),
                            edge.to
                        );
                        let mut names = graph
                            .unit(&from)
                            .map(|u| u.names.clone())
                            .unwrap_or_default();
                        names.extend(
                            graph
                                .unit(&edge.to)
                                .map_or_else(|| vec![edge.to.clone()], |u| u.names.clone()),
                        );
                        if loaded_at.is_some_and(|t| changed_since(&loader, &names, t)) {
                            changed.push(line);
                        } else {
                            mismatches.push(line);
                        }
                    }
                }
            }
        }
    }
    // The automatic reverse properties of the dependencies the executor reacts to
    // (`systemd.unit(5)`'s table of dependencies and their inverses): the unit named sees the
    // declaring one, as Rookery's `DependencyGraph::on` does.
    let fresh: BTreeSet<String> = ids.iter().map(|id| (*id).to_string()).collect();
    for (kind, reverse) in [
        (DependencyKind::BindsTo, "BoundBy"),
        (DependencyKind::PartOf, "ConsistsOf"),
        (DependencyKind::Upholds, "UpheldBy"),
        (DependencyKind::OnFailure, "OnFailureOf"),
        (DependencyKind::OnSuccess, "OnSuccessOf"),
    ] {
        let targets: Vec<String> = graph
            .dependencies()
            .filter(|d| d.kind == kind)
            .filter(|d| fresh.contains(&d.from.to_string()) && fresh.contains(&d.to.to_string()))
            .map(|d| d.to.to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for chunk in targets.chunks(64) {
            let theirs = systemd_show(scope, reverse, chunk.iter().map(String::as_str));
            for (id, systemd) in chunk.iter().zip(theirs) {
                let to = UnitName::parse(id).unwrap();
                for edge in graph.on(&to, kind) {
                    if !fresh.contains(&edge.from.to_string()) {
                        continue;
                    }
                    edges += 1;
                    if !systemd.contains(&edge.from.to_string()) {
                        let line =
                            format!("{id}: {reverse}={} not in systemd's {systemd:?}", edge.from);
                        let mut names =
                            graph.unit(&to).map(|u| u.names.clone()).unwrap_or_default();
                        names.extend(
                            graph
                                .unit(&edge.from)
                                .map(|u| u.names.clone())
                                .unwrap_or_default(),
                        );
                        if loaded_at.is_some_and(|t| changed_since(&loader, &names, t)) {
                            changed.push(line);
                        } else {
                            mismatches.push(line);
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "compared {edges} dependencies of {} units with the {scope:?} systemd",
        ids.len()
    );
    report("units systemd needs to reload", &stale);
    report(
        "differences in files changed since systemd loaded its units",
        &changed,
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// When the manager of `scope` last loaded its units (at start or `daemon-reload`), from
/// `UnitsLoadFinishTimestamp`, in microseconds since the epoch.
fn units_loaded_at(scope: Scope) -> Option<SystemTime> {
    let mut cmd = Command::new("busctl");
    if scope == Scope::User {
        cmd.arg("--user");
    }
    let out = cmd
        .args([
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "UnitsLoadFinishTimestamp",
        ])
        .output()
        .ok()?;
    let usec: u64 = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    (usec > 0).then(|| UNIX_EPOCH + Duration::from_micros(usec))
}

/// Whether any file that makes up a unit of these `names` (its file or link, drop-ins, dependency
/// directories) changed after `t`. A running manager doesn't see a link a package added after it
/// loaded its units (CI installs PipeWire and dbus-broker while the runner's systemd runs), and
/// `NeedDaemonReload` doesn't cover `.wants/` directories.
fn changed_since(loader: &Loader, names: &[UnitName], t: SystemTime) -> bool {
    let newer = |p: &Path| {
        p.symlink_metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|m| m > t)
    };
    loader.search_path().dirs().iter().any(|dir| {
        names.iter().any(|name| {
            let name = name.to_string();
            newer(&dir.join(&name))
                || [".d", ".wants", ".requires", ".upholds"]
                    .iter()
                    .any(|suffix| {
                        let sub = dir.join(format!("{name}{suffix}"));
                        newer(&sub)
                            || std::fs::read_dir(&sub)
                                .into_iter()
                                .flatten()
                                .flatten()
                                .any(|e| newer(&e.path()))
                    })
        })
    })
}

/// systemctl prints a name with a backslash in it quoted, its backslashes doubled.
fn unquote(word: &str) -> String {
    match word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
        Some(inner) => inner.replace("\\\\", "\\"),
        None => word.to_string(),
    }
}
