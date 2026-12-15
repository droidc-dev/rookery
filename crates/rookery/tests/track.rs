//! Process tracking with real processes: reaping, orphans claimed by `$INVOCATION_ID`, descendants,
//! and signalling a unit. This is its own test binary because it makes the process a child
//! subreaper, which is process-wide.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rookery::exec::{self, ExecPlan, StreamPlan};
use rookery::track::{become_subreaper, Event, Tracker};
use rookery::UnitName;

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

/// Kills what a test leaves running, by pid: only those still this process's own children (it is
/// their subreaper), so a pid reused by another process since is never signalled.
struct Cleanup(Vec<u32>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            if !is_own_child(*pid) {
                continue;
            }
            if let Some(p) = rustix::process::Pid::from_raw(i32::try_from(*pid).unwrap()) {
                let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
            }
        }
    }
}

/// Whether `pid` is a running child of this process, from `/proc/<pid>/stat`.
fn is_own_child(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
        return false;
    };
    let mut fields = rest.split_whitespace();
    let state = fields.next();
    let ppid = fields.next().and_then(|p| p.parse::<u32>().ok());
    !matches!(state, Some("Z" | "X") | None) && ppid == Some(std::process::id())
}

/// Polls until `done` says the events so far are enough, or five seconds pass.
fn poll_until(t: &mut Tracker, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        events.extend(t.poll());
        if done(&events) {
            return events;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out; events so far: {events:?}");
}

fn gone(events: &[Event], unit: &UnitName) -> bool {
    events.contains(&Event::Gone(unit.clone()))
}

#[test]
fn tracking_real_processes() {
    become_subreaper().unwrap();
    let mut cleanup = Cleanup(Vec::new());
    let mut t = Tracker::new();

    // A process that exits: reaped with its status, then the unit is empty.
    let a = n("a.service");
    let pid = exec::spawn(&sh("exit 3", "a0")).unwrap();
    cleanup.0.push(pid);
    t.track(&a, pid, Some("a0"));
    assert!(t.wake_fds().count() <= 1);
    let events = poll_until(&mut t, |e| gone(e, &a));
    assert_eq!(
        events,
        [
            Event::Exited {
                unit: a.clone(),
                pid,
                code: Some(3),
                signal: None
            },
            Event::Gone(a.clone())
        ]
    );

    // A daemon that double-forks: the start command exits, the daemon is re-parented to us and
    // claimed by its invocation id, so the unit isn't empty.
    let b = n("b.service");
    let dir = std::env::temp_dir().join(format!("rookery-track-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("daemon.pid");
    let start = exec::spawn(&sh(
        &format!("(sleep 30 & echo $! > {}) ; exit 0", pidfile.display()),
        "b0",
    ))
    .unwrap();
    cleanup.0.push(start);
    t.track(&b, start, Some("b0"));
    let events = poll_until(&mut t, |e| {
        e.iter()
            .any(|e| matches!(e, Event::Exited { pid, .. } if *pid == start))
    });
    let daemon: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    cleanup.0.push(daemon);
    assert!(!gone(&events, &b), "{events:?}");
    let events = t.poll();
    assert!(!gone(&events, &b), "{events:?}");
    assert_eq!(t.pids(&b), [daemon]);
    assert_eq!(t.unit_of(daemon), Some(&b));

    // A process with a child of its own: both belong to the unit, and stopping the unit signals
    // both.
    let c = n("c.service");
    let parent = exec::spawn(&sh("sleep 30 & wait", "c0")).unwrap();
    cleanup.0.push(parent);
    t.track(&c, parent, Some("c0"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while t.pids(&c).len() < 2 && Instant::now() < deadline {
        t.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
    let pids = t.pids(&c);
    assert_eq!(pids.len(), 2, "{pids:?}");
    cleanup.0.extend(&pids);
    assert_eq!(t.signal(&c, 15), 2);
    let events = poll_until(&mut t, |e| gone(e, &c));
    assert!(
        events.contains(&Event::Exited {
            unit: c.clone(),
            pid: parent,
            code: None,
            signal: Some(15)
        }),
        "{events:?}"
    );

    // The orphan goes the same way, reaped by us now that we are its parent.
    assert_eq!(t.signal(&b, 9), 1);
    let events = poll_until(&mut t, |e| gone(e, &b));
    assert_eq!(
        events,
        [
            Event::Exited {
                unit: b.clone(),
                pid: daemon,
                code: None,
                signal: Some(9)
            },
            Event::Gone(b.clone())
        ]
    );
    assert_eq!(t.signal(&b, 9), 0);

    // A real-time signal, by the number this C library gives `SIGRTMIN+1` and `SIGRTMAX`: its
    // default action ends the process, and it is reported as the signal it died of.
    let (min, max) = rookery::service::rt_range();
    for (i, sig) in [min + 1, max].into_iter().enumerate() {
        let r = n(&format!("rt{i}.service"));
        let id = format!("rt{i}");
        let pid = exec::spawn(&sh("exec sleep 30", &id)).unwrap();
        cleanup.0.push(pid);
        t.track(&r, pid, Some(&id));
        assert_eq!(t.signal(&r, sig), 1, "signal {sig}");
        let events = poll_until(&mut t, |e| gone(e, &r));
        assert_eq!(
            events,
            [
                Event::Exited {
                    unit: r.clone(),
                    pid,
                    code: None,
                    signal: Some(sig)
                },
                Event::Gone(r.clone())
            ]
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
