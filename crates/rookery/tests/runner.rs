//! The job runner with real processes: a target's dependencies started in order, a failed
//! requirement, the unit types the stand-in doesn't run, a forking daemon, an automatic restart,
//! reload and restart jobs, and stops.
//! Its own test binary, because it makes the process a child subreaper, which is process-wide.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::executor::JobResult;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::ActiveState;
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::become_subreaper;
use rookery::{Loader, UnitName};

/// The manager's environment block for the tests. The engine's default `$PATH` is systemd's
/// (`/usr/bin` and friends), which holds none of Android's tools (`sleep`, `touch`, `cut` are in
/// `/system/bin`), so on Android the tests give the manager a `$PATH` of its own (what a platform's
/// `DefaultEnvironment=` would set); elsewhere the block stays empty and the default applies.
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

const UNITS: &[&str] = &[
    "boot.target",
    "prep.service",
    "late.service",
    "daemon.service",
    "fails.service",
    "needs-fails.service",
    "forking.service",
    "flaky.service",
    "x.socket",
    "t.timer",
];

/// Kills what the units left running, by pid, however the test ends.
struct Guard<'a>(&'a mut Runner, PathBuf);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        // Through the tracker, which signals a pid only while it is still the process it
        // tracked.
        for unit in UNITS {
            for pid in self.0.tracker().pids(&n(unit)) {
                let _ = self.0.tracker().signal_pid(pid, 9);
            }
        }
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(
        dir.join("units").join(name),
        format!(
            "[Unit]\nDefaultDependencies=no\n{}",
            body.replace("DIR", &dir.display().to_string())
        ),
    )
    .unwrap();
}

/// Steps until `done`, or five seconds pass.
fn run_until(r: &mut Runner, what: &str, done: impl Fn(&Runner) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(r) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?}",
            r.take_log()
        );
        r.step(Duration::from_millis(50));
    }
}

#[test]
fn running_a_target() {
    become_subreaper().unwrap();
    // Short enough for a socket path wherever the temporary directory is.
    let dir = std::env::temp_dir().join(format!("rookery-runner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    write(
        &dir,
        "boot.target",
        "Wants=prep.service late.service daemon.service fails.service needs-fails.service forking.service flaky.service\nRequires=x.socket t.timer\n",
    );
    write(
        &dir,
        "prep.service",
        "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'sleep 0.2; echo ready > DIR/prep'\n",
    );
    write(
        &dir,
        "late.service",
        "After=prep.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'test -e DIR/prep && echo \"$INVOCATION_ID\" > DIR/late'\n",
    );
    write(
        &dir,
        "daemon.service",
        "[Service]\nExecStart=/bin/sleep 30\nExecReload=/bin/sh -c 'echo $MAINPID >> DIR/reloads'\nRestartKillSignal=SIGINT\nExecStopPost=/bin/sh -c 'echo \"$SERVICE_RESULT $EXIT_CODE $EXIT_STATUS\" > DIR/daemon-stop'\n",
    );
    write(
        &dir,
        "fails.service",
        "[Service]\nType=oneshot\nExecStart=/bin/false\n",
    );
    write(
        &dir,
        "needs-fails.service",
        "Requires=fails.service\nAfter=fails.service\n[Service]\nType=oneshot\nExecStart=/bin/true\n",
    );
    write(
        &dir,
        "forking.service",
        "[Service]\nType=forking\nPIDFile=DIR/fork.pid\nExecStart=/bin/sh -c 'sleep 30 & echo $! > DIR/fork.pid'\n",
    );
    write(
        &dir,
        "flaky.service",
        "[Service]\nType=oneshot\nRemainAfterExit=yes\nRestart=on-failure\nRestartSec=50ms\nExecStart=/bin/sh -c 'echo \"$INVOCATION_ID\" >> DIR/flaky-ids; test -e DIR/flaky && exit 0; touch DIR/flaky; exit 1'\n",
    );
    write(&dir, "x.socket", "[Socket]\nListenStream=DIR/x.sock\n");
    write(&dir, "t.timer", "[Timer]\nOnBootSec=1h\n");
    write(
        &dir,
        "extra.service",
        "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\n",
    );

    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let graph = DependencyGraph::load(&loader, &n("boot.target"), Scope::System);
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: manager_environment(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: Some(dir.join("notify")),
        host: Host::default(),
        facts: SpecContext::for_unit(n("boot.target"), Scope::System),
    };
    let mut runner = Runner::new(graph, config).unwrap();
    let guard = Guard(&mut runner, dir.clone());
    let r = &mut *guard.0;

    r.request(&n("boot.target"), JobType::Start, JobMode::Replace)
        .unwrap();
    run_until(r, "the boot jobs", Runner::is_idle);
    let results: BTreeMap<String, JobResult> = r
        .take_finished()
        .into_iter()
        .map(|(job, result)| (format!("{} {}", job.unit, job.ty), result))
        .collect();
    let expected: BTreeMap<String, JobResult> = [
        ("boot.target start", JobResult::Done),
        ("prep.service start", JobResult::Done),
        ("late.service start", JobResult::Done),
        ("daemon.service start", JobResult::Done),
        ("fails.service start", JobResult::Failed),
        ("needs-fails.service start", JobResult::Dependency),
        ("forking.service start", JobResult::Done),
        // The first run fails the start job; the service restarts on its own.
        ("flaky.service start", JobResult::Failed),
        ("x.socket start", JobResult::Done),
        ("t.timer start", JobResult::Done),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(results, expected);
    // The timer runs: it waits an hour for a service that isn't there, so nothing is said.
    let log = r.take_log();
    assert!(!log.iter().any(|l| l.starts_with("t.timer:")), "{log:?}");

    let state = |r: &Runner, unit: &str| r.executor().active_state(&n(unit));
    assert_eq!(state(r, "x.socket"), ActiveState::Active);
    assert_eq!(state(r, "t.timer"), ActiveState::Active);
    assert_eq!(state(r, "fails.service"), ActiveState::Failed);
    assert_eq!(state(r, "needs-fails.service"), ActiveState::Inactive);
    // late.service ran after prep.service, with its own invocation id.
    let late_id = std::fs::read_to_string(dir.join("late")).unwrap();
    assert_eq!(late_id.trim(), r.invocation_id(&n("late.service")).unwrap());
    assert_ne!(
        r.invocation_id(&n("late.service")),
        r.invocation_id(&n("prep.service"))
    );

    // The forking daemon is the PIDFile's, and its unit keeps it.
    let daemon: u32 = std::fs::read_to_string(dir.join("fork.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let forking = r.executor().service(&n("forking.service")).unwrap();
    assert_eq!(forking.main_pid(), Some(daemon));
    assert_eq!(state(r, "forking.service"), ActiveState::Active);

    // The flaky service comes up on its second run, under a new invocation id.
    run_until(r, "flaky.service to restart", |r| {
        r.executor().active_state(&n("flaky.service")) == ActiveState::Active
    });
    assert_eq!(
        r.executor()
            .service(&n("flaky.service"))
            .unwrap()
            .restarts(),
        1
    );
    let ids = std::fs::read_to_string(dir.join("flaky-ids")).unwrap();
    let ids: Vec<&str> = ids.lines().collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_ne!(ids[0], ids[1]);
    assert_eq!(Some(ids[1]), r.invocation_id(&n("flaky.service")));

    // A unit outside the boot graph can be started once the manager has loaded it.
    assert!(r
        .request(&n("extra.service"), JobType::Start, JobMode::Replace)
        .is_err());
    r.merge(DependencyGraph::load(
        &loader,
        &n("extra.service"),
        Scope::System,
    ));
    r.request(&n("extra.service"), JobType::Start, JobMode::Replace)
        .unwrap();
    run_until(r, "extra.service", Runner::is_idle);
    assert_eq!(state(r, "extra.service"), ActiveState::Active);
    r.take_finished();

    // A reload runs ExecReload= with $MAINPID, and leaves the daemon running.
    let main = |r: &Runner| {
        r.executor()
            .service(&n("daemon.service"))
            .unwrap()
            .main_pid()
    };
    let first = main(r).unwrap();
    r.request(&n("daemon.service"), JobType::Reload, JobMode::Replace)
        .unwrap();
    run_until(r, "the reload", Runner::is_idle);
    let finished: Vec<String> = r
        .take_finished()
        .into_iter()
        .map(|(job, result)| format!("{} {} {result}", job.unit, job.ty))
        .collect();
    assert_eq!(finished, ["daemon.service reload done"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("reloads")).unwrap(),
        format!("{first}\n")
    );
    assert_eq!(main(r), Some(first));
    // A restart stops it with RestartKillSignal= and starts a new process, under a new
    // invocation id; one job, one result.
    let first_id = r.invocation_id(&n("daemon.service")).unwrap().to_string();
    r.request(&n("daemon.service"), JobType::Restart, JobMode::Replace)
        .unwrap();
    run_until(r, "the restart", Runner::is_idle);
    let finished: Vec<String> = r
        .take_finished()
        .into_iter()
        .map(|(job, result)| format!("{} {} {result}", job.unit, job.ty))
        .collect();
    assert_eq!(finished, ["daemon.service restart done"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("daemon-stop")).unwrap(),
        "success killed INT\n"
    );
    assert_eq!(state(r, "daemon.service"), ActiveState::Active);
    assert_ne!(main(r), Some(first));
    assert_ne!(r.invocation_id(&n("daemon.service")).unwrap(), first_id);
    // try-restart of a unit that is down does nothing.
    r.request(
        &n("needs-fails.service"),
        JobType::TryRestart,
        JobMode::Replace,
    )
    .unwrap();
    run_until(r, "the try-restart", Runner::is_idle);
    assert_eq!(state(r, "needs-fails.service"), ActiveState::Inactive);
    r.take_finished();

    // Stops: the daemon's ExecStopPost= sees how it ended.
    r.request(&n("daemon.service"), JobType::Stop, JobMode::Replace)
        .unwrap();
    r.request(&n("forking.service"), JobType::Stop, JobMode::Replace)
        .unwrap();
    run_until(r, "the stops", Runner::is_idle);
    let results: Vec<String> = r
        .take_finished()
        .into_iter()
        .map(|(job, result)| format!("{} {} {result}", job.unit, job.ty))
        .collect();
    assert_eq!(
        results.iter().filter(|l| l.ends_with("stop done")).count(),
        2,
        "{results:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("daemon-stop")).unwrap(),
        "success killed TERM\n"
    );
    assert_eq!(state(r, "daemon.service"), ActiveState::Inactive);
    assert_eq!(state(r, "forking.service"), ActiveState::Inactive);
    assert!(r.tracker().pids(&n("forking.service")).is_empty());
    assert!(rustix::process::test_kill_process(
        rustix::process::Pid::from_raw(i32::try_from(daemon).unwrap()).unwrap()
    )
    .is_err());
}
