//! Timer units with real processes and the real clock (#12): a calendar timer and a monotonic one
//! each start their service, and a stopped timer starts nothing more.
//! Its own test binary, because it makes the process a child subreaper, which is process-wide.

use std::path::Path;
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::ActiveState;
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::become_subreaper;
use rookery::{Loader, UnitName};

fn n(s: &str) -> UnitName {
    UnitName::parse(s).unwrap()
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

fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[test]
fn timers_start_their_services_on_time() {
    become_subreaper().unwrap();
    let dir = std::env::temp_dir().join(format!("rookery-timer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    write(&dir, "boot.target", "Wants=every.timer soon.timer\n");
    // Every second of the wall clock, and once a fifth of a second after the timer starts.
    write(
        &dir,
        "every.timer",
        "[Timer]\nOnCalendar=*:*:*\nUnit=tick.service\n",
    );
    write(&dir, "soon.timer", "[Timer]\nOnActiveSec=200ms\n");
    let sh = if cfg!(target_os = "android") {
        "/system/bin/sh"
    } else {
        "/bin/sh"
    };
    for (unit, file) in [("tick.service", "ticks"), ("soon.service", "soon")] {
        write(
            &dir,
            unit,
            &format!("[Service]\nType=oneshot\nExecStart={sh} -c 'echo x >> DIR/{file}'\n"),
        );
    }
    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let graph = DependencyGraph::load(&loader, &n("boot.target"), Scope::System);
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: Vec::new(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: None,
        host: Host::default(),
        facts: SpecContext::for_unit(n("boot.target"), Scope::System),
    };
    let mut r = Runner::new(graph, config).unwrap();
    r.request(&n("boot.target"), JobType::Start, JobMode::Replace)
        .unwrap();
    let wait = |r: &mut Runner, what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                r.take_log()
            );
            r.step(Duration::from_millis(50));
        }
    };
    let (ticks, soon) = (dir.join("ticks"), dir.join("soon"));
    wait(&mut r, "the monotonic timer", &|| lines(&soon) == 1);
    wait(&mut r, "two calendar elapses", &|| lines(&ticks) >= 2);
    assert_eq!(lines(&soon), 1, "OnActiveSec= elapses once");
    assert_eq!(
        r.executor().active_state(&n("every.timer")),
        ActiveState::Active
    );
    assert!(r.executor().next_timer().is_some());

    // Stopped, the calendar timer starts nothing more.
    r.request(&n("every.timer"), JobType::Stop, JobMode::Replace)
        .unwrap();
    // A tick already started may still be writing its line.
    for _ in 0..10 {
        r.step(Duration::from_millis(50));
    }
    let before = lines(&ticks);
    let until = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < until {
        r.step(Duration::from_millis(50));
    }
    assert_eq!(lines(&ticks), before);
    assert_eq!(
        r.executor().active_state(&n("every.timer")),
        ActiveState::Inactive
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A manager with other work passes a descriptor: once it can be read, the step ends at once
/// instead of waiting out its time.
#[test]
fn a_readable_wake_descriptor_ends_the_wait() {
    let dir = std::env::temp_dir().join(format!("rookery-wake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    write(&dir, "boot.target", "");
    let path = SearchPath::from_dirs(vec![dir.join("units")]);
    let graph = DependencyGraph::load(&Loader::new(path), &n("boot.target"), Scope::User);
    let config = RunnerConfig {
        scope: Scope::User,
        manager_environment: Vec::new(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: None,
        host: Host::default(),
        facts: SpecContext::for_unit(n("boot.target"), Scope::User),
    };
    let mut runner = Runner::new(graph, config).unwrap();
    let (read, write_end) = std::os::unix::net::UnixStream::pair().unwrap();

    use std::io::Write as _;
    use std::os::fd::AsFd as _;
    let began = Instant::now();
    runner.step_with(Duration::from_millis(300), Some(read.as_fd()));
    assert!(
        began.elapsed() >= Duration::from_millis(250),
        "nothing to read: the wait runs its time"
    );
    (&write_end).write_all(b"x").unwrap();
    let began = Instant::now();
    runner.step_with(Duration::from_secs(30), Some(read.as_fd()));
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
