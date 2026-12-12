//! A differential check of `[Service]` parsing against the machine's running systemd, where there is
//! one: for every plain service on the search path, the settings Rookery reads are the ones systemd
//! reports with `systemctl show` (read-only). Skipped where no manager is reachable, and inside
//! containers, where `systemctl` may reach the host's manager while the files are the container's.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rookery::loader::LoadState;
use rookery::paths::UserDirs;
use rookery::service::{can_reload, KillMode, NotifyAccess, Restart, ServiceConfig, ServiceType};
use rookery::specifier::SpecContext;
use rookery::{time, Loader, Scope, SearchPath, UnitType};

const PROPERTIES: &str = "Type,Restart,RemainAfterExit,NotifyAccess,KillMode,KillSignal,TimeoutStartUSec,RestartUSec,NeedDaemonReload,LoadState,CanReload,StartLimitBurst,StartLimitIntervalUSec,RuntimeMaxUSec";

#[test]
fn service_settings_match_the_running_systemd() {
    if !Path::new("/usr/lib/systemd/system").is_dir() || !manager_reachable() {
        eprintln!("no running systemd to compare with, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(Scope::System, &UserDirs::default(), None));
    let mut ours = Vec::new();
    for name in loader.unit_file_names() {
        let unit = loader.load_str(&name).unwrap();
        if unit.state != LoadState::Loaded
            || unit.id.ty() != UnitType::Service
            || unit.id.is_template()
            || unit.id.is_instance()
            || unit.id.to_string() != name
        {
            continue;
        }
        let ctx = SpecContext::for_unit(unit.id.clone(), Scope::System);
        let (config, _) = ServiceConfig::read(&unit, &ctx);
        let explicit_timeout = ["TimeoutStartSec", "TimeoutSec"]
            .iter()
            .any(|k| unit.value("Service", k).is_some());
        let reloadable = can_reload(&unit);
        ours.push((name, config, explicit_timeout, reloadable));
    }
    let mut mismatches = Vec::new();
    let mut compared = 0;
    for chunk in ours.chunks(32) {
        let theirs = show(chunk.iter().map(|(n, _, _, _)| n.as_str()));
        let exec_starts = exec_start_lines(chunk.iter().map(|(n, _, _, _)| n.as_str()));
        for ((name, c, explicit_timeout, reloadable), props) in chunk.iter().zip(theirs) {
            // A file changed since systemd loaded it, or installed after systemd found it missing
            // (the CI runner installs dbus-broker after boot), says nothing about parsing.
            let stale = props.get("NeedDaemonReload").map(String::as_str) == Some("yes")
                || props.get("LoadState").map(String::as_str) != Some("loaded");
            if stale {
                continue;
            }
            compared += 1;
            let mut check = |what: &str, ours: String| {
                let theirs = props.get(what).cloned().unwrap_or_default();
                if ours != theirs {
                    mismatches.push(format!(
                        "{name}: {what} is {ours:?}, systemd says {theirs:?}"
                    ));
                }
            };
            check("Type", type_name(c.service_type).into());
            check("Restart", restart_name(c.restart).into());
            check(
                "RemainAfterExit",
                if c.remain_after_exit { "yes" } else { "no" }.into(),
            );
            check("NotifyAccess", access_name(c.notify_access).into());
            check("KillMode", kill_mode_name(c.kill_mode).into());
            check("KillSignal", c.kill_signal.to_string());
            check("CanReload", if *reloadable { "yes" } else { "no" }.into());
            check("StartLimitBurst", c.start_limit.burst.to_string());
            let interval = props
                .get("StartLimitIntervalUSec")
                .and_then(|v| time::parse(v).ok());
            if interval != Some(c.start_limit.interval) {
                mismatches.push(format!(
                    "{name}: StartLimitInterval is {:?}, systemd says {interval:?}",
                    c.start_limit.interval
                ));
            }
            let runtime_max = props
                .get("RuntimeMaxUSec")
                .and_then(|v| time::parse(v).ok());
            if runtime_max != Some(c.runtime_max) {
                mismatches.push(format!(
                    "{name}: RuntimeMax is {:?}, systemd says {runtime_max:?}",
                    c.runtime_max
                ));
            }
            if *explicit_timeout {
                let theirs = props
                    .get("TimeoutStartUSec")
                    .and_then(|v| time::parse(v).ok());
                if theirs != Some(c.timeout_start) {
                    mismatches.push(format!(
                        "{name}: TimeoutStart is {:?}, systemd says {theirs:?}",
                        c.timeout_start
                    ));
                }
            }
            let restart = props.get("RestartUSec").and_then(|v| time::parse(v).ok());
            if restart != Some(Some(c.restart_sec)) && c.restart_sec != Duration::MAX {
                mismatches.push(format!(
                    "{name}: RestartSec is {:?}, systemd says {restart:?}",
                    c.restart_sec
                ));
            }
            // systemd resolves a bare command name to a path; compare the absolute ones.
            let theirs: Vec<String> = exec_starts
                .get(name.as_str())
                .into_iter()
                .flatten()
                .filter_map(|v| exec_path(v))
                .collect();
            let ours: Vec<&str> = c.exec_start.iter().map(|e| e.path.as_str()).collect();
            let differs = ours.len() != theirs.len()
                || ours
                    .iter()
                    .zip(&theirs)
                    .any(|(o, t)| o.starts_with('/') && o != t);
            if differs {
                mismatches.push(format!(
                    "{name}: ExecStart paths are {ours:?}, systemd says {theirs:?}"
                ));
            }
        }
    }
    eprintln!("compared the settings of {compared} services with systemd");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn type_name(t: ServiceType) -> &'static str {
    match t {
        ServiceType::Simple => "simple",
        ServiceType::Exec => "exec",
        ServiceType::Forking => "forking",
        ServiceType::Oneshot => "oneshot",
        ServiceType::Dbus => "dbus",
        ServiceType::Notify => "notify",
        ServiceType::NotifyReload => "notify-reload",
        ServiceType::Idle => "idle",
    }
}

fn restart_name(r: Restart) -> &'static str {
    match r {
        Restart::No => "no",
        Restart::OnSuccess => "on-success",
        Restart::OnFailure => "on-failure",
        Restart::OnAbnormal => "on-abnormal",
        Restart::OnWatchdog => "on-watchdog",
        Restart::OnAbort => "on-abort",
        Restart::Always => "always",
    }
}

fn access_name(a: NotifyAccess) -> &'static str {
    match a {
        NotifyAccess::None => "none",
        NotifyAccess::Main => "main",
        NotifyAccess::Exec => "exec",
        NotifyAccess::All => "all",
    }
}

fn kill_mode_name(k: KillMode) -> &'static str {
    match k {
        KillMode::ControlGroup => "control-group",
        KillMode::Mixed => "mixed",
        KillMode::Process => "process",
        KillMode::None => "none",
    }
}

/// `path=` from systemctl's `{ path=/usr/bin/x ; argv[]=... }`.
fn exec_path(value: &str) -> Option<String> {
    let rest = value.split("path=").nth(1)?;
    Some(rest.split([' ', ';']).next()?.to_string())
}

fn manager_reachable() -> bool {
    let in_container = std::env::var_os("container").is_some()
        || Path::new("/run/.containerenv").exists()
        || Path::new("/.dockerenv").exists();
    !in_container
        && Command::new("systemctl")
            .args(["show", "-p", "Version", "--value"])
            .output()
            .is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
}

/// Each unit's `ExecStart=` lines (one per command), by unit name.
fn exec_start_lines<'a>(ids: impl Iterator<Item = &'a str>) -> BTreeMap<String, Vec<String>> {
    let out = Command::new("systemctl")
        .args(["show", "-p", "Id,ExecStart", "--"])
        .args(ids)
        .output()
        .expect("systemctl show");
    let mut map = BTreeMap::new();
    for block in String::from_utf8_lossy(&out.stdout).split("\n\n") {
        let mut id = None;
        let mut lines = Vec::new();
        for line in block.lines() {
            if let Some(v) = line.strip_prefix("Id=") {
                id = Some(v.to_string());
            } else if let Some(v) = line.strip_prefix("ExecStart=") {
                lines.push(v.to_string());
            }
        }
        if let Some(id) = id {
            map.insert(id, lines);
        }
    }
    map
}

/// Each unit's properties, in order, from one `systemctl show`.
fn show<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<BTreeMap<String, String>> {
    let out = Command::new("systemctl")
        .args(["show", "-p", PROPERTIES, "--"])
        .args(ids)
        .output()
        .expect("systemctl show");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        })
        .collect()
}
