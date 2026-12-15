//! The orphan reaper with real processes: a child nobody tracks is reaped by its pid while the
//! tracked ones keep their exit statuses.
//!
//! This is its own test binary, with a single test function, because the subreaper and the reaper
//! are process-wide: `waitid(P_ALL)` sees every child of the process, so another test running in a
//! thread of the same process could lose a child to it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::exec::{self, ExecPlan, StreamPlan};
use rookery::executor::JobResult;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::{become_subreaper, Event, Tracker};
use rookery::{Loader, UnitName};

fn n(s: &str) -> UnitName {
    UnitName::parse(s).unwrap()
}

/// `$PATH` for the test commands: systemd's default, except on Android, where the tools (`sleep`)
/// are in `/system/bin`.
fn test_path() -> &'static str {
    if cfg!(target_os = "android") {
        "/system/bin:/system/xbin"
    } else {
        exec::DEFAULT_PATH
    }
}

/// `sh -c script` with `INVOCATION_ID=id`.
fn sh(script: &str, id: &str) -> ExecPlan {
    ExecPlan {
        program: "/bin/sh".into(),
        argv: vec!["sh".into(), "-c".into(), script.into()],
        environment: vec![
            ("PATH".into(), test_path().into()),
            ("INVOCATION_ID".into(), id.into()),
        ],
        working_directory: PathBuf::from("/"),
        stdin: StreamPlan::Null,
        stdout: StreamPlan::Null,
        stderr: StreamPlan::Manager,
        no_new_privileges: false,
        notices: Vec::new(),
    }
}

/// `(state, ppid)` of `pid` from `/proc/<pid>/stat`, or `None` if there is no such process.
fn stat(pid: u32) -> Option<(char, u32)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = text[text.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    Some((state, fields.next()?.parse().ok()?))
}

/// The zombies among this process's children.
fn zombie_children() -> Vec<u32> {
    let me = std::process::id();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| stat(*pid).is_some_and(|(state, ppid)| state == 'Z' && ppid == me))
        .collect()
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Polls `t` until `done` says the events so far are enough, or ten seconds pass.
fn poll_until(t: &mut Tracker, events: &mut Vec<Event>, done: impl Fn(&[Event]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        events.extend(t.poll());
        if done(events) {
            return;
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    panic!("timed out; events so far: {events:?}");
}

/// Kills what a test leaves running, by pid: only those still this process's own children or
/// orphans re-parented to it (it is their subreaper), so a pid reused by another process since is
/// never signalled.
struct Cleanup(Vec<u32>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            if !stat(*pid).is_some_and(|(state, ppid)| state != 'Z' && ppid == std::process::id()) {
                continue;
            }
            if let Some(p) = rustix::process::Pid::from_raw(i32::try_from(*pid).unwrap()) {
                let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
            }
        }
    }
}

#[test]
fn orphans_nobody_claims_are_reaped_and_tracked_statuses_kept() {
    become_subreaper().unwrap();
    let dir = std::env::temp_dir().join(format!("rookery-reaper-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cleanup = Cleanup(Vec::new());
    let mut t = Tracker::new();

    // A grandchild that double-forks and exits, with no tracked ancestor and no `$INVOCATION_ID`,
    // so no unit claims it. Its parent, a child of ours that nobody tracks either, exits at once,
    // leaving the grandchild to us.
    let a_pid = dir.join("a.pid");
    let maker = exec::spawn(&sh(
        &format!(
            "(unset INVOCATION_ID; sh -c 'echo $$ > {}; exit 7' &) ; exit 0",
            a_pid.display()
        ),
        "unused",
    ))
    .unwrap();
    cleanup.0.push(maker);
    let mut events = Vec::new();

    // Off by default: both stay zombies for as long as the manager lives.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(read_pid(&a_pid).is_some_and(|pid| stat(pid).is_some_and(|(s, _)| s == 'Z'))
            && stat(maker).is_some_and(|(s, _)| s == 'Z'))
    {
        events.extend(t.poll());
        std::thread::sleep(Duration::from_millis(5));
    }
    let orphan = read_pid(&a_pid).unwrap();
    cleanup.0.push(orphan);
    for _ in 0..5 {
        events.extend(t.poll());
    }
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(stat(orphan).map(|(state, _)| state), Some('Z'));
    assert_eq!(stat(maker).map(|(state, _)| state), Some('Z'));
    assert!(t.take_log().is_empty());

    // On: the next poll reaps both, with their statuses discarded, and a line says so for each.
    // They were zombies already, as the ones the tracker only finds on arrival are.
    t.set_reap_orphans(true);
    assert!(t.poll().is_empty());
    assert_eq!(stat(orphan), None, "reaped");
    assert_eq!(stat(maker), None, "reaped");
    assert!(zombie_children().is_empty());
    let log = t.take_log();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log.iter()
            .any(|l| l.contains(&format!("pid {orphan},")) && l.contains("status 7")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l.contains(&format!("pid {maker},")) && l.contains("status 0")),
        "{log:?}"
    );

    // Racing exits. Tracked children (each its own unit, exit code i), tracked units whose daemon
    // is claimed by the invocation id after its start command left (the daemon's status is the
    // unit's), and untracked children with untracked orphans of their own, all wait for a file
    // and exit together, while the tracker polls as fast as it can.
    let go = dir.join("go");
    let go2 = dir.join("go2");
    let wait_for_go = format!("while [ ! -e {} ]; do sleep 0.01; done", go.display());
    const TRACKED: i32 = 12;
    let mut expected: BTreeMap<u32, (UnitName, i32)> = BTreeMap::new();
    for i in 1..=TRACKED {
        let unit = n(&format!("t{i}.service"));
        let pid = exec::spawn(&sh(&format!("{wait_for_go}; exit {i}"), &format!("t{i}"))).unwrap();
        cleanup.0.push(pid);
        t.track(&unit, pid, Some(&format!("t{i}")));
        expected.insert(pid, (unit, i));
    }
    let mut daemons = Vec::new();
    let mut starts = Vec::new();
    for i in 1..=TRACKED {
        let unit = n(&format!("d{i}.service"));
        let file = dir.join(format!("d{i}.pid"));
        let start = exec::spawn(&sh(
            &format!(
                "sh -c 'echo $$ > {}; {wait_for_go}; exit {}' & exit 0",
                file.display(),
                50 + i
            ),
            &format!("d{i}"),
        ))
        .unwrap();
        cleanup.0.push(start);
        t.track(&unit, start, Some(&format!("d{i}")));
        starts.push((start, (unit.clone(), 0)));
        daemons.push((unit, file, 50 + i));
    }
    let mut untracked = Vec::new();
    for i in 1..=2 * TRACKED {
        let file = dir.join(format!("u{i}.pid"));
        // The child exits at once, leaving an orphan (no invocation id) that waits for the file;
        // the child itself isn't tracked either, and is reaped as soon as it exits.
        let pid = exec::spawn(&sh(
            &format!(
                "unset INVOCATION_ID; sh -c 'echo $$ > {}; {wait_for_go}; exit 9' & exit 0",
                file.display()
            ),
            "unused",
        ))
        .unwrap();
        cleanup.0.push(pid);
        untracked.push(file);
    }
    // Everything is waiting: the daemons are claimed (they carry their units' ids) before they go.
    let mut seen: Vec<Event> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        seen.extend(t.poll());
        let started = daemons
            .iter()
            .all(|(unit, file, _)| read_pid(file).is_some_and(|pid| t.pids(unit).contains(&pid)))
            && untracked.iter().all(|f| read_pid(f).is_some());
        if started {
            break;
        }
        assert!(Instant::now() < deadline, "children didn't start");
        std::thread::sleep(Duration::from_millis(5));
    }
    for (unit, file, code) in &daemons {
        let pid = read_pid(file).unwrap();
        cleanup.0.push(pid);
        expected.insert(pid, (unit.clone(), *code));
    }
    expected.extend(starts);
    let orphans: Vec<u32> = untracked.iter().filter_map(|f| read_pid(f)).collect();
    cleanup.0.extend(&orphans);
    std::fs::write(&go, "").unwrap();

    poll_until(&mut t, &mut seen, |e| {
        expected.keys().all(|pid| {
            e.iter()
                .any(|e| matches!(e, Event::Exited { pid: p, .. } if p == pid))
        })
    });
    // Everything has gone: the tracked processes with their statuses, the units empty.
    for (pid, (unit, code)) in &expected {
        let exits: Vec<_> = seen
            .iter()
            .filter(|e| matches!(e, Event::Exited { pid: p, .. } if p == pid))
            .collect();
        assert_eq!(
            exits,
            [&Event::Exited {
                unit: unit.clone(),
                pid: *pid,
                code: Some(*code),
                signal: None
            }],
            "{unit}: status lost or wrong; events: {seen:?}"
        );
    }
    // The untracked ones never reach the lifecycle: the only other exits are the `sleep`s the
    // tracked shells ran, which are the units' descendants and not our children (no status).
    let strays: Vec<_> = seen
        .iter()
        .filter(|e| matches!(e, Event::Exited { pid, .. } if !expected.contains_key(pid)))
        .collect();
    assert!(
        strays.iter().all(|e| matches!(
            e,
            Event::Exited {
                code: None,
                signal: None,
                ..
            }
        )),
        "{strays:?}"
    );
    // The untracked orphans and the untracked children that started them are gone, none a zombie.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        seen.extend(t.poll());
        if orphans.iter().all(|pid| stat(*pid).is_none()) && zombie_children().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "zombies left: {:?}",
            zombie_children()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    for unit in expected.values().map(|(u, _)| u) {
        assert!(
            seen.contains(&Event::Gone(unit.clone())),
            "{unit}: {seen:?}"
        );
    }
    assert!(t.is_idle());
    // Each untracked orphan was logged once, and the 24 children that left them too.
    let log = t.take_log();
    for pid in &orphans {
        assert_eq!(
            log.iter()
                .filter(|l| l.contains(&format!("pid {pid},")) && l.contains("status 9"))
                .count(),
            1,
            "{log:?}"
        );
    }
    assert_eq!(log.len(), orphans.len() + untracked.len(), "{log:?}");

    // Through a runner: orphans nobody claims are reaped while a unit's exit status still reaches
    // its job. `SuccessExitStatus=3` makes the start job succeed only if the status 3 was seen.
    std::fs::create_dir_all(dir.join("units")).unwrap();
    std::fs::write(
        dir.join("units/status.service"),
        "[Unit]\nDefaultDependencies=no\n[Service]\nType=oneshot\nSuccessExitStatus=3\n\
         ExecStart=/bin/sh -c 'while [ ! -e GO ]; do sleep 0.01; done; exit 3'\n"
            .replace("GO", &go2.display().to_string()),
    )
    .unwrap();
    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let graph = DependencyGraph::load(&loader, &n("status.service"), Scope::System);
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: if cfg!(target_os = "android") {
            vec![("PATH".into(), "/system/bin:/system/xbin".into())]
        } else {
            Vec::new()
        },
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: None,
        host: Host::default(),
        facts: SpecContext::for_unit(n("status.service"), Scope::System),
    };
    let mut runner = Runner::new(graph, config).unwrap();
    // Off, as it starts: an orphan that nobody tracks stays a zombie.
    let b_pid = dir.join("b.pid");
    let maker = exec::spawn(&sh(
        &format!(
            "(unset INVOCATION_ID; sh -c 'echo $$ > {}; exit 9' &) ; exit 0",
            b_pid.display()
        ),
        "unused",
    ))
    .unwrap();
    cleanup.0.push(maker);
    runner
        .request(&n("status.service"), JobType::Start, JobMode::Replace)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !read_pid(&b_pid).is_some_and(|pid| stat(pid).is_some_and(|(s, _)| s == 'Z')) {
        assert!(Instant::now() < deadline, "no orphan");
        runner.step(Duration::from_millis(10));
    }
    for _ in 0..5 {
        runner.step(Duration::from_millis(10));
    }
    let orphan = read_pid(&b_pid).unwrap();
    assert_eq!(stat(orphan).map(|(s, _)| s), Some('Z'));
    assert!(runner.take_log().is_empty());
    // On: the zombies go, the line is in the runner's log, and the unit's status 3 arrives.
    runner.reap_orphans(true);
    std::fs::write(&go2, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !runner.is_idle() || stat(orphan).is_some() || stat(maker).is_some() {
        assert!(Instant::now() < deadline, "{:?}", runner.take_log());
        runner.step(Duration::from_millis(10));
    }
    let finished: Vec<_> = runner.take_finished().into_iter().map(|(_, r)| r).collect();
    assert_eq!(finished, [JobResult::Done]);
    let log = runner.take_log();
    assert!(
        log.iter()
            .any(|l| l.contains(&format!("pid {orphan},")) && l.contains("status 9")),
        "{log:?}"
    );
    assert!(zombie_children().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}
