//! `Type=forking` with `PIDFile=` through the runner with real processes (#5): the start waits for
//! the file to name the daemon, takes only a process of the unit's own, and fails on the timeout,
//! or with result `protocol` when nothing is left to name.
//! Its own test binary, because it makes the process a child subreaper, which is process-wide.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::executor::JobResult;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::{ActiveState, ServiceResult};
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::become_subreaper;
use rookery::{Loader, UnitName};

/// The manager's environment block for the tests: on Android, where the engine's default `$PATH`
/// holds none of the tools (`sleep`, `mkfifo` are in `/system/bin`), one of its own, as the other
/// tests set it.
fn manager_environment() -> Vec<(String, String)> {
    if cfg!(target_os = "android") {
        vec![("PATH".into(), "/system/bin:/system/xbin".into())]
    } else {
        Vec::new()
    }
}

fn n(s: &str) -> UnitName {
    UnitName::parse(s).unwrap()
}

/// Kills what the units left running, by pid, however the test ends.
struct Guard<'a>(&'a mut Runner, Vec<UnitName>, PathBuf);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        for unit in &self.1 {
            for pid in self.0.tracker().pids(unit) {
                let _ = self.0.tracker().signal_pid(pid, 9);
            }
        }
        let _ = std::fs::remove_dir_all(&self.2);
    }
}

/// A forking service with a `PIDFile=` in the test's directory, and a start timeout of a second.
fn forking(dir: &Path, name: &str, start: &str, more: &str) {
    let unit = format!(
        "[Unit]\nDefaultDependencies=no\n[Service]\nType=forking\nTimeoutStartSec=1s\nPIDFile=DIR/{name}.pid\nExecStart=/bin/sh -c '{start}'\n{more}"
    );
    std::fs::write(
        dir.join("units").join(format!("{name}.service")),
        unit.replace("DIR", &dir.display().to_string()),
    )
    .unwrap();
}

fn pid_in(dir: &Path, name: &str) -> u32 {
    std::fs::read_to_string(dir.join(format!("{name}.pid")))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn a_forking_start_waits_for_its_pid_file() {
    become_subreaper().unwrap();
    let dir = std::env::temp_dir().join(format!("rookery-pidfile-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    let d = dir.display().to_string();

    // The file is there when the start command exits.
    forking(
        &dir,
        "now",
        &format!("(sleep 30 & echo $! > {d}/now.pid)"),
        "",
    );
    // It appears half a second later.
    forking(
        &dir,
        "late",
        &format!(
            "(sleep 30 & echo $! > {d}/late.tmp; (sleep 0.5; cp {d}/late.tmp {d}/late.pid) &)"
        ),
        "",
    );
    // It is written by `ExecStartPost=`, a moment after the command that started the daemon.
    forking(
        &dir,
        "post",
        &format!("(sleep 30 & echo $! > {d}/post.tmp)"),
        &format!("ExecStartPost=/bin/sh -c 'sleep 0.3; cp {d}/post.tmp {d}/post.pid'\n"),
    );
    // A symlink to the file is not followed.
    forking(
        &dir,
        "link",
        &format!("(sleep 30 & echo $! > {d}/link.real; ln -s {d}/link.real {d}/link.pid)"),
        "",
    );
    // Too late for the timeout.
    forking(
        &dir,
        "too-late",
        &format!("(sleep 30 & echo $! > {d}/too-late.tmp; (sleep 3; cp {d}/too-late.tmp {d}/too-late.pid) &)"),
        "",
    );
    // No file at all, and one that isn't a pid.
    forking(&dir, "missing", "(sleep 30 &)", "");
    forking(
        &dir,
        "garbage",
        &format!("(sleep 30 &); echo not-a-pid > {d}/garbage.pid"),
        "",
    );
    // A file that names a live process, though not one of the unit's.
    forking(&dir, "foreign", "(sleep 30 &)", "");
    std::fs::write(dir.join("foreign.pid"), format!("{}\n", std::process::id())).unwrap();
    // A file that can't be read without blocking.
    forking(
        &dir,
        "fifo",
        &format!("(sleep 30 &); mkfifo {d}/fifo.pid"),
        "",
    );
    // Nothing left of the service for the file to name.
    forking(&dir, "gone", "exit 0", "");

    let names = [
        "now", "late", "post", "link", "too-late", "missing", "garbage", "foreign", "fifo", "gone",
    ];
    let units: Vec<UnitName> = names.iter().map(|u| n(&format!("{u}.service"))).collect();
    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let first = units[0].clone();
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: manager_environment(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: None,
        host: Host::default(),
        facts: SpecContext::for_unit(first.clone(), Scope::System),
    };
    let mut runner = Runner::new(
        DependencyGraph::load(&loader, &first, Scope::System),
        config,
    )
    .unwrap();
    let guard = Guard(&mut runner, units.clone(), dir.clone());
    let r = &mut *guard.0;
    for unit in &units[1..] {
        r.merge(DependencyGraph::load(&loader, unit, Scope::System));
    }
    let started = Instant::now();
    for unit in &units {
        r.request(unit, JobType::Start, JobMode::Replace).unwrap();
    }
    let deadline = started + Duration::from_secs(10);
    while !r.is_idle() {
        assert!(Instant::now() < deadline, "timed out: {:?}", r.take_log());
        r.step(Duration::from_millis(50));
    }
    let results: std::collections::BTreeMap<String, JobResult> = r
        .take_finished()
        .into_iter()
        .map(|(job, result)| (job.unit.to_string(), result))
        .collect();
    let log = r.take_log();
    let result = |u: &str| results[&format!("{u}.service")];
    let service = |u: &str| r.executor().service(&n(&format!("{u}.service"))).unwrap();

    for up in ["now", "late", "post"] {
        assert_eq!(result(up), JobResult::Done, "{up}: {log:?}");
        assert_eq!(service(up).active_state(), ActiveState::Active, "{up}");
        assert_eq!(service(up).main_pid(), Some(pid_in(&dir, up)), "{up}");
        assert!(!r.executor().awaiting_pid_file(&n(&format!("{up}.service"))));
    }
    for (failed, why) in [
        ("too-late", ServiceResult::Timeout),
        ("missing", ServiceResult::Timeout),
        ("garbage", ServiceResult::Timeout),
        ("foreign", ServiceResult::Timeout),
        ("fifo", ServiceResult::Timeout),
        ("link", ServiceResult::Timeout),
        ("gone", ServiceResult::Protocol),
    ] {
        assert_eq!(result(failed), JobResult::Failed, "{failed}: {log:?}");
        assert_eq!(service(failed).active_state(), ActiveState::Failed);
        assert_eq!(service(failed).result(), why, "{failed}");
        assert_eq!(service(failed).main_pid(), None, "{failed}");
    }
    // The waits took the timeout, and the one that found nothing to name took none.
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // Why, once per start, in the journal's words.
    let said = |unit: &str, what: &str| {
        log.iter()
            .filter(|l| l.starts_with(&format!("{unit}.service: ")) && l.contains(what))
            .count()
    };
    assert_eq!(said("missing", "Can't open PID file"), 1, "{log:?}");
    assert_eq!(said("garbage", "Failed to create reference"), 1, "{log:?}");
    assert_eq!(
        said("foreign", "not one of the unit's processes"),
        1,
        "{log:?}"
    );
    assert_eq!(said("link", "Failed to create reference"), 1, "{log:?}");
    assert_eq!(said("late", "Can't open PID file"), 1, "{log:?}");
    assert_eq!(said("now", "PID"), 0, "{log:?}");

    // The daemons the failed starts left are gone with them: a start that failed stops its processes.
    for failed in ["too-late", "missing", "garbage", "fifo", "link", "gone"] {
        assert!(
            r.tracker()
                .pids(&n(&format!("{failed}.service")))
                .is_empty(),
            "{failed}"
        );
    }
}

/// A start that leaves nothing for its `PIDFile=` to name fails at once, though no process is
/// tracked and the runner is told it may wait long: the look that decides it is made on the tick,
/// not at the unit's timeout.
#[test]
fn a_start_with_nothing_left_is_decided_on_the_tick() {
    become_subreaper().unwrap();
    let dir = std::env::temp_dir().join(format!("rookery-pidfile-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    forking(&dir, "gone", "exit 0", "");
    let unit = n("gone.service");
    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: manager_environment(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: None,
        host: Host::default(),
        facts: SpecContext::for_unit(unit.clone(), Scope::System),
    };
    let mut runner =
        Runner::new(DependencyGraph::load(&loader, &unit, Scope::System), config).unwrap();
    let guard = Guard(&mut runner, vec![unit.clone()], dir.clone());
    let r = &mut *guard.0;
    let started = Instant::now();
    r.request(&unit, JobType::Start, JobMode::Replace).unwrap();
    while !r.is_idle() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            r.take_log()
        );
        r.step(Duration::from_secs(5));
    }
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    let service = r.executor().service(&unit).unwrap();
    assert_eq!(service.result(), ServiceResult::Protocol);
}
