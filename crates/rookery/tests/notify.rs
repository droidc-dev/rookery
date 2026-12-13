//! `Type=notify` services through the runner on a real notify socket: the state sequence a
//! service's `sd_notify` messages drive, and who may send them (`NotifyAccess=`, the sender's pid
//! from `SO_PASSCRED`).
//!
//! The services are this test binary again: run with `--exact helper_process` and a script of steps
//! as its last argument, [`helper_process`] plays a service (it does nothing in a normal run), so
//! the test needs no tools from the host. Steps are separated by `;`, their fields by `:`, and
//! inside a message `|` is a newline, `NOW` the monotonic clock in microseconds and `CHILD` the
//! pid of the process started last:
//!
//! - `send:MSG`, `sendfd:MSG:FILE` (with a descriptor of `FILE`), `sendsock:MSG` (with one end of a
//!   socket pair) and `dropsocks:` (close the far ends), `child:MSG` (a process of its
//!   own sends it, and is waited for) and `daemon:NAME` (a process left running until `stop-NAME`
//!   exists);
//! - `wait:FILE` and `touch:FILE`, `sleep:MS`, `exit:CODE`;
//! - `self:FILE` and `pid:FILE` (write this process's pid, and the last started one's),
//!   `env:NAME:FILE` and `readfd:N:FILE` (write what a variable or a descriptor passed on as `$LISTEN_FDS` holds, or
//!   `unset`).
//!
//! Files are in the directory the test and its services share. Its own test binary, because it
//! makes the process a child subreaper, which is process-wide.

use std::fs::File;
use std::io::{IoSlice, Read};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::executor::JobResult;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::{ActiveState, SubState};
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::become_subreaper;
use rookery::{Loader, UnitName};

/// One runner at a time: the subreaper setting is shared and the tests wait on real clocks.
static SERIAL: Mutex<()> = Mutex::new(());

fn n(s: &str) -> UnitName {
    UnitName::parse(s).unwrap()
}

// ---- The service side.

/// Plays a service when the manager runs this binary for one; see the module documentation.
#[test]
fn helper_process() {
    let Some(dir) = std::env::var_os("ROOKERY_NOTIFY_DIR").map(PathBuf::from) else {
        return;
    };
    let script = std::env::args().next_back().unwrap_or_default();
    let mut last: Option<Child> = None;
    // The far ends of the sockets `sendsock` sent.
    let mut peers: Vec<UnixStream> = Vec::new();
    for step in script.split(';').filter(|s| !s.is_empty()) {
        let mut fields = step.splitn(3, ':');
        let op = fields.next().unwrap_or_default();
        let a = fields.next().unwrap_or_default();
        let b = fields.next().unwrap_or_default();
        let child_pid = last.as_ref().map_or(0, Child::id);
        let message = |m: &str| {
            m.replace('|', "\n")
                .replace("NOW", &monotonic_usec().to_string())
                .replace("CHILD", &child_pid.to_string())
        };
        match op {
            "send" => send(&message(a), None::<&File>),
            "sendfd" => send(&message(a), Some(&File::open(dir.join(b)).unwrap())),
            "sendsock" => {
                let (mine, peer) = UnixStream::pair().unwrap();
                send(&message(a), Some(&mine));
                peers.push(peer);
            }
            "dropsocks" => peers.clear(),
            "child" => {
                let mut child = spawn_helper(&dir, &format!("send:{a};sleep:300"));
                assert!(child.wait().unwrap().success());
            }
            "daemon" => last = Some(spawn_helper(&dir, &format!("wait:stop-{a}"))),
            "wait" => wait_for(&dir.join(a)),
            "touch" => std::fs::write(dir.join(a), "").unwrap(),
            "sleep" => std::thread::sleep(Duration::from_millis(a.parse().unwrap())),
            "exit" => std::process::exit(a.parse().unwrap()),
            "pid" => std::fs::write(dir.join(a), child_pid.to_string()).unwrap(),
            "self" => std::fs::write(dir.join(a), std::process::id().to_string()).unwrap(),
            "env" => {
                let value = std::env::var(a).unwrap_or_else(|_| "unset".into());
                std::fs::write(dir.join(b), value).unwrap();
            }
            "readfd" => {
                let fd: i32 = a.parse().unwrap();
                // Only the descriptors `$LISTEN_FDS` counts are the manager's to hand down: what
                // else is open there (the test runner's own, say) may block a read forever.
                let listen_fds: i32 = std::env::var("LISTEN_FDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                if fd < 3 || fd >= 3 + listen_fds {
                    std::fs::write(dir.join(b), "unset").unwrap();
                    continue;
                }
                // SAFETY: the manager's descriptors were handed down to this process, which
                // owns them; if there is none the read fails and `unset` is written, and closing it
                // is not attempted.
                let mut f = ManuallyDrop::new(File::from(unsafe { OwnedFd::from_raw_fd(fd) }));
                let mut text = String::new();
                let got = f.read_to_string(&mut text).map_or("unset".into(), |_| text);
                std::fs::write(dir.join(b), got).unwrap();
            }
            other => panic!("unknown step {other:?}"),
        }
    }
}

fn spawn_helper(dir: &Path, script: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "helper_process", "--nocapture", script])
        .env("ROOKERY_NOTIFY_DIR", dir)
        .spawn()
        .unwrap()
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        if Instant::now() > deadline {
            eprintln!("helper: gave up waiting for {}", path.display());
            std::process::exit(99);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn monotonic_usec() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    u64::try_from(t.tv_sec).unwrap() * 1_000_000 + u64::try_from(t.tv_nsec).unwrap() / 1000
}

/// `sd_notify(3)`: one datagram to `$NOTIFY_SOCKET`, with a descriptor if given.
fn send(message: &str, fd: Option<&impl AsFd>) {
    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    let socket = UnixDatagram::unbound().unwrap();
    socket
        .connect(std::env::var("NOTIFY_SOCKET").expect("no $NOTIFY_SOCKET"))
        .unwrap();
    let Some(fd) = fd else {
        socket.send(message.as_bytes()).unwrap();
        return;
    };
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    sendmsg(
        &socket,
        &[IoSlice::new(message.as_bytes())],
        &mut control,
        SendFlags::empty(),
    )
    .unwrap();
}

// ---- The manager side.

/// A runner over one service, and what the test saw it do.
struct Rig {
    runner: Runner,
    dir: PathBuf,
    unit: UnitName,
    /// The unit's active states in the order it entered them.
    seen: Vec<ActiveState>,
    finished: Vec<(JobType, JobResult)>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // Through the tracker, which signals a pid only while it is still the process it tracked.
        for pid in self.runner.tracker().pids(&self.unit) {
            let _ = self.runner.tracker().signal_pid(pid, 9);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The command line that makes this binary play a service running `script`.
fn helper(script: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        "\"{}\" --exact helper_process --nocapture \"{script}\"",
        exe.display()
    )
}

impl Rig {
    /// `name` with `[Service]` section `service`; `Environment=` for the helper is added.
    fn new(test: &str, name: &str, service: &str) -> Rig {
        become_subreaper().unwrap();
        // Short enough for a socket path wherever the temporary directory is.
        let dir = std::env::temp_dir().join(format!("rk-notify-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("units")).unwrap();
        let body = format!(
            "[Unit]\nDefaultDependencies=no\n[Service]\nEnvironment=ROOKERY_NOTIFY_DIR={}\nStandardOutput=null\n{service}",
            dir.display()
        );
        std::fs::write(dir.join("units").join(name), body).unwrap();
        let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
        let graph = DependencyGraph::load(&loader, &n(name), Scope::System);
        let config = RunnerConfig {
            scope: Scope::System,
            // The helper needs no tools, so no `$PATH` of Android's is needed either.
            manager_environment: Vec::new(),
            process_environment: Vec::new(),
            home: None,
            shell: None,
            notify_socket: Some(dir.join("notify")),
            host: Host::default(),
            facts: SpecContext::for_unit(n(name), Scope::System),
        };
        Rig {
            runner: Runner::new(graph, config).unwrap(),
            dir,
            unit: n(name),
            seen: vec![Inactive],
            finished: Vec::new(),
        }
    }

    fn request(&mut self, ty: JobType) {
        self.runner
            .request(&self.unit, ty, JobMode::Replace)
            .unwrap();
        self.watch();
    }

    fn state(&self) -> ActiveState {
        self.runner.executor().active_state(&self.unit)
    }

    fn status(&self) -> Option<String> {
        self.service().status().map(str::to_string)
    }

    fn service(&self) -> &rookery::lifecycle::Service {
        self.runner.executor().service(&self.unit).unwrap()
    }

    fn watch(&mut self) {
        let state = self.state();
        if self.seen.last() != Some(&state) {
            self.seen.push(state);
        }
        for (job, result) in self.runner.take_finished() {
            self.finished.push((job.ty, result));
        }
    }

    /// Steps the runner until `done`, or ten seconds pass.
    fn until(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:?} {:?} {:?}",
                self.seen,
                self.status(),
                self.runner.take_log()
            );
            self.runner.step(Duration::from_millis(20));
            self.watch();
        }
    }

    /// Steps the runner for `d`, to let what is in flight arrive.
    fn settle(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.runner.step(Duration::from_millis(20));
            self.watch();
        }
    }

    fn marker(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    /// Lets the service's script go on past `wait:name`.
    fn gate(&self, name: &str) {
        std::fs::write(self.dir.join(name), "").unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap()
    }
}

use ActiveState::{Activating, Active, Deactivating, Failed, Inactive, Reloading};

#[test]
fn a_notify_service_goes_activating_active_reloading_active_and_records_its_status() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let main = "send:STATUS=booting;wait:go-ready;send:READY=1|STATUS=serving;\
        wait:reload-requested;send:RELOADING=1|MONOTONIC_USEC=NOW|STATUS=reloading;\
        wait:go-reloaded;send:READY=1|STATUS=reloaded;\
        wait:go-self;send:RELOADING=1|MONOTONIC_USEC=NOW|STATUS=on-its-own;\
        wait:go-self-done;send:READY=1|STATUS=done;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "states",
        "svc.service",
        &format!(
            "Type=notify-reload\nReloadSignal=SIGCONT\nTimeoutStartSec=10\nExecStart={}\nExecReload={}\n",
            helper(main),
            helper("touch:reload-requested"),
        ),
    );
    rig.request(JobType::Start);

    // Not ready yet: the start job waits, and the status is already there.
    rig.until("STATUS= before READY=1", |r| {
        r.status().as_deref() == Some("booting")
    });
    assert_eq!(rig.state(), Activating);
    assert!(rig.finished.is_empty(), "{:?}", rig.finished);
    assert!(rig.service().main_pid().is_some());

    rig.gate("go-ready");
    rig.until("READY=1", |r| r.state() == Active);
    assert_eq!(rig.finished, [(JobType::Start, JobResult::Done)]);
    assert_eq!(rig.status().as_deref(), Some("serving"));

    // A reload job: ExecReload=, the signal, then the service announces it and is done at READY=1.
    rig.request(JobType::Reload);
    rig.until("RELOADING=1", |r| {
        r.state() == Reloading && r.status().as_deref() == Some("reloading")
    });
    assert!(rig.marker("reload-requested"));
    assert_eq!(rig.finished.len(), 1, "the reload job is still running");
    rig.gate("go-reloaded");
    rig.until("READY=1 after the reload", |r| r.state() == Active);
    assert_eq!(rig.status().as_deref(), Some("reloaded"));
    assert_eq!(rig.finished[1], (JobType::Reload, JobResult::Done));

    // The service reloads on its own: no job, and the same states.
    rig.gate("go-self");
    rig.until("a reload of its own", |r| r.state() == Reloading);
    assert_eq!(rig.finished.len(), 2);
    rig.gate("go-self-done");
    rig.until("READY=1 after it", |r| {
        r.state() == Active && r.status().as_deref() == Some("done")
    });

    rig.gate("go-exit");
    rig.until("the exit", |r| r.state() == Inactive);
    assert_eq!(
        rig.seen,
        [Inactive, Activating, Active, Reloading, Active, Reloading, Active, Inactive]
    );
}

#[test]
fn a_new_main_pid_is_honoured_and_the_old_ones_exit_does_not_end_the_service() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The daemon-in-waiting forks the real service and hands over, as a classic launcher does.
    let main =
        "self:launcher-pid;daemon:d;pid:daemon-pid;send:MAINPID=CHILD|READY=1|STATUS=handed-over;\
        wait:go-exit-launcher;exit:0";
    let mut rig = Rig::new(
        "mainpid",
        "svc.service",
        &format!("Type=notify\nExecStart={}\n", helper(main)),
    );
    rig.request(JobType::Start);
    rig.until("the start job", |r| !r.finished.is_empty());
    assert_eq!(rig.finished, [(JobType::Start, JobResult::Done)]);
    let daemon: u32 = rig.read("daemon-pid").parse().unwrap();
    let launcher: u32 = rig.read("launcher-pid").parse().unwrap();
    assert_eq!(rig.service().main_pid(), Some(daemon));
    assert_ne!(launcher, daemon);

    // The launcher exits cleanly: the service runs on, under the new main pid.
    rig.gate("go-exit-launcher");
    rig.until("the launcher's exit", |r| {
        !r.runner.tracker().pids(&r.unit).contains(&launcher)
    });
    rig.settle(Duration::from_millis(300));
    assert_eq!(rig.state(), Active);
    assert_eq!(rig.service().main_pid(), Some(daemon));

    // The new main pid ending ends the service.
    rig.gate("stop-d");
    rig.until("the daemon's exit", |r| r.state() == Inactive);
    assert_eq!(rig.service().result().as_str(), "success");
}

#[test]
fn extend_timeout_usec_keeps_a_slow_start_alive_and_its_absence_times_out() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut slow = Rig::new(
        "extend",
        "slow.service",
        &format!(
            "Type=notify\nTimeoutStartSec=1s\nExecStart={}\n",
            helper("send:EXTEND_TIMEOUT_USEC=5000000|STATUS=extending;wait:go;send:READY=1;wait:go-exit;exit:0")
        ),
    );
    slow.request(JobType::Start);
    slow.until("the extension", |r| {
        r.status().as_deref() == Some("extending")
    });
    // Well past TimeoutStartSec=: still starting.
    slow.settle(Duration::from_millis(1600));
    assert_eq!(slow.state(), Activating);
    assert!(slow.finished.is_empty(), "{:?}", slow.finished);
    slow.gate("go");
    slow.until("READY=1", |r| r.state() == Active);
    assert_eq!(slow.finished, [(JobType::Start, JobResult::Done)]);
    drop(slow);

    // Without the extension the same service times out.
    let mut plain = Rig::new(
        "noextend",
        "plain.service",
        &format!(
            "Type=notify\nTimeoutStartSec=500ms\nExecStart={}\n",
            helper("send:STATUS=slow;wait:go;send:READY=1")
        ),
    );
    plain.request(JobType::Start);
    plain.until("the timeout", |r| !r.finished.is_empty());
    assert_eq!(plain.finished, [(JobType::Start, JobResult::Failed)]);
    assert_eq!(plain.service().result().as_str(), "timeout");
}

/// Who may notify under `NotifyAccess=access`: the main process, a process the main one started, a
/// control process (`ExecStartPost=`) and one that belongs to no unit (this test).
fn credentials(access: &str) {
    let main = "child:STATUS=from-child|MAINPID=1;touch:child-done;wait:go-main;\
        send:STATUS=from-main;send:READY=1;wait:go-exit;exit:0";
    let post = "send:STATUS=from-control;sleep:300";
    let mut rig = Rig::new(
        &format!("cred-{access}"),
        "svc.service",
        &format!(
            "Type=notify\nNotifyAccess={access}\nExecStart={}\nExecStartPost={}\n",
            helper(main),
            helper(post)
        ),
    );
    let from_child = (access == "all").then(|| "from-child".to_string());
    rig.request(JobType::Start);
    rig.until("the child's message", |r| r.marker("child-done"));
    rig.settle(Duration::from_millis(200));
    assert_eq!(rig.status(), from_child, "NotifyAccess={access}: child");
    // `MAINPID=1` from the child is not taken, whatever its message did otherwise.
    assert_ne!(rig.service().main_pid(), Some(1));

    // This process is no unit's: neither its status nor its READY=1 counts.
    let socket = UnixDatagram::unbound().unwrap();
    socket
        .send_to(b"STATUS=outsider\nREADY=1", rig.dir.join("notify"))
        .unwrap();
    rig.settle(Duration::from_millis(200));
    assert_eq!(rig.status(), from_child, "NotifyAccess={access}: outsider");
    assert_eq!(rig.state(), Activating);
    let log = rig.runner.take_log();
    assert!(
        log.iter().any(|l| l.contains("belongs to no unit")),
        "{log:?}"
    );

    rig.gate("go-main");
    rig.until("the start job", |r| !r.finished.is_empty());
    assert_eq!(rig.finished, [(JobType::Start, JobResult::Done)]);
    let expected = if access == "main" {
        "from-main"
    } else {
        "from-control"
    };
    assert_eq!(
        rig.status().as_deref(),
        Some(expected),
        "NotifyAccess={access}"
    );
    rig.gate("go-exit");
    rig.until("the exit", |r| r.state() == Inactive);
}

#[test]
fn notify_access_decides_whose_messages_count() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for access in ["main", "exec", "all"] {
        credentials(access);
    }
}

#[test]
fn notify_access_none_gets_no_socket_and_main_gets_one() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Type=simple defaults to NotifyAccess=none: no $NOTIFY_SOCKET.
    let mut none = Rig::new(
        "none",
        "svc.service",
        &format!(
            "ExecStart={}\n",
            helper("env:NOTIFY_SOCKET:socket;touch:up;wait:go-exit;exit:0")
        ),
    );
    none.request(JobType::Start);
    none.until("the service", |r| r.marker("up"));
    assert_eq!(none.read("socket"), "unset");
    drop(none);

    // NotifyAccess=main on it: the socket, and its STATUS= is recorded though the type is simple.
    let mut main = Rig::new(
        "simple-main",
        "svc.service",
        &format!(
            "NotifyAccess=main\nExecStart={}\n",
            helper("env:NOTIFY_SOCKET:socket;send:STATUS=hello;touch:up;wait:go-exit;exit:0")
        ),
    );
    main.request(JobType::Start);
    main.until("the service", |r| r.marker("up"));
    main.until("its status", |r| r.status().as_deref() == Some("hello"));
    assert_eq!(
        main.read("socket"),
        main.dir.join("notify").display().to_string()
    );
    assert_eq!(main.state(), Active);
}

/// `FDSTORE=1`: systemd keeps the descriptor in the unit's store
/// while `FileDescriptorStoreMax=` allows, and hands it to the next start as `$LISTEN_FDS`.
#[test]
fn a_stored_descriptor_comes_back_on_the_next_start() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = "env:LISTEN_FDS:listen-fds;readfd:3:fd3;sendfd:FDSTORE=1|FDNAME=stash:payload;\
        send:READY=1;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "fdstore",
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=4\nExecStart={}\n",
            helper(script)
        ),
    );
    std::fs::write(rig.dir.join("payload"), "kept").unwrap();
    rig.request(JobType::Start);
    rig.until("the first start", |r| r.state() == Active);
    assert_eq!(rig.read("listen-fds"), "unset");
    rig.settle(Duration::from_millis(200));

    // A restart keeps the store (FileDescriptorStorePreserve=restart).
    rig.finished.clear();
    rig.request(JobType::Restart);
    rig.until("the restart", |r| !r.finished.is_empty());
    assert_eq!(rig.read("listen-fds"), "1");
    assert_eq!(rig.read("fd3"), "kept");
}

/// The unit's `fds` file, what `$LISTEN_FDS` was in its last run. The script writes it first
/// thing, so a service that is up has written it.
const STORING: &str =
    "env:LISTEN_FDS:fds;sendfd:FDSTORE=1:payload;send:READY=1;wait:go-exit;exit:CODE";

/// A rig for a service that stores `payload` on every run, with `service` settings added.
fn storing(test: &str, service: &str, code: i32) -> Rig {
    let script = STORING.replace("CODE", &code.to_string());
    let rig = Rig::new(
        test,
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=4\n{service}ExecStart={}\n",
            helper(&script)
        ),
    );
    std::fs::write(rig.dir.join("payload"), "kept").unwrap();
    rig
}

/// Starts the service, then `then`, and gives what its next run found in `$LISTEN_FDS`.
fn next_run(rig: &mut Rig, then: impl FnOnce(&mut Rig)) -> String {
    rig.request(JobType::Start);
    rig.until("the first start", |r| r.state() == Active);
    assert_eq!(rig.read("fds"), "unset");
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored"]);
    std::fs::remove_file(rig.dir.join("fds")).unwrap();
    then(rig);
    rig.until("the next run", |r| r.marker("fds") && r.state() == Active);
    rig.read("fds")
}

fn restart(rig: &mut Rig) {
    rig.request(JobType::Restart);
}

fn stop_and_start(rig: &mut Rig) {
    rig.request(JobType::Stop);
    rig.until("the stop", |r| r.state() == Inactive);
    rig.request(JobType::Start);
}

#[test]
fn the_default_keeps_the_store_across_a_restart_and_drops_it_on_a_stop() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        next_run(&mut storing("preserve-restart", "", 0), restart),
        "1"
    );
    let mut rig = storing("preserve-stop", "", 0);
    assert_eq!(next_run(&mut rig, stop_and_start), "unset");
}

#[test]
fn a_crash_with_restart_keeps_the_store_and_a_failure_without_one_drops_it() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let crash = |rig: &mut Rig| {
        rig.gate("go-exit");
        rig.until("the restart to be pending", |r| {
            r.service().state() == SubState::AutoRestart
        });
        // The next run must not leave at once.
        std::fs::remove_file(rig.dir.join("go-exit")).unwrap();
    };
    let mut rig = storing(
        "crash-restarts",
        "Restart=on-failure\nRestartSec=300ms\n",
        1,
    );
    assert_eq!(next_run(&mut rig, crash), "1");

    let mut rig = storing("crash-stays-down", "", 1);
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored"]);
    rig.gate("go-exit");
    rig.until("the failure", |r| r.state() == ActiveState::Failed);
    assert_eq!(rig.runner.fd_store_names(&rig.unit), [] as [String; 0]);
}

#[test]
fn preserve_no_drops_the_store_on_a_restart_and_yes_keeps_it_through_a_stop() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = storing("preserve-no", "FileDescriptorStorePreserve=no\n", 0);
    assert_eq!(next_run(&mut rig, restart), "unset");

    let mut rig = storing("preserve-yes", "FileDescriptorStorePreserve=yes\n", 0);
    assert_eq!(next_run(&mut rig, stop_and_start), "1");
    rig.request(JobType::Stop);
    rig.until("the stop", |r| r.state() == Inactive);
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored"]);
    // `systemctl clean --what=fdstore`.
    rig.runner.release_fd_store(&rig.unit);
    assert_eq!(rig.runner.fd_store_names(&rig.unit), [] as [String; 0]);
}

#[test]
fn stored_descriptors_arrive_newest_first_with_their_names_and_only_in_exec_start() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let pre = "env:LISTEN_FDS:pre-fds;env:LISTEN_PID:pre-pid";
    let main = "env:LISTEN_FDS:fds;env:LISTEN_FDNAMES:names;env:LISTEN_PID:listen-pid;\
        self:me;readfd:3:fd3;readfd:4:fd4;readfd:5:fd5;\
        sendfd:FDSTORE=1|FDNAME=first:payload;sendfd:FDSTORE=1:second;\
        send:READY=1;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "listen",
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=4\nExecStartPre={}\nExecStart={}\n",
            helper(pre),
            helper(main)
        ),
    );
    std::fs::write(rig.dir.join("payload"), "one").unwrap();
    std::fs::write(rig.dir.join("second"), "two").unwrap();
    rig.request(JobType::Start);
    rig.until("the first start", |r| r.state() == Active);
    assert_eq!(rig.read("fds"), "unset");
    assert_eq!(rig.read("listen-pid"), "unset");
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored", "first"]);

    rig.finished.clear();
    rig.request(JobType::Restart);
    rig.until("the restart", |r| !r.finished.is_empty());
    assert_eq!(rig.read("fds"), "2");
    assert_eq!(rig.read("names"), "stored:first");
    // The descriptor store sent again isn't stored twice.
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored", "first"]);
    // `$LISTEN_PID` is the service's own pid, and the descriptors are fd 3 and 4, open on exec
    // though they were received close-on-exec.
    assert_eq!(rig.read("listen-pid"), rig.read("me"));
    assert_eq!(rig.read("fd3"), "two");
    assert_eq!(rig.read("fd4"), "one");
    assert_eq!(rig.read("fd5"), "unset");
    // `ExecStartPre=` is not handed them.
    assert_eq!(rig.read("pre-fds"), "unset");
    assert_eq!(rig.read("pre-pid"), "unset");
}

#[test]
fn the_limit_removal_and_names_decide_what_is_kept() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = "sendfd:FDSTORE=1|FDNAME=a:payload;sendfd:FDSTORE=1|FDNAME=b:second;\
        sendfd:FDSTORE=1|FDNAME=c:third;send:FDSTOREREMOVE=1|FDNAME=b;\
        sendfd:FDSTORE=1|FDNAME=b\u{e9}:fourth;send:READY=1;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "limit",
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=2\nExecStart={}\n",
            helper(script)
        ),
    );
    for f in ["payload", "second", "third", "fourth"] {
        std::fs::write(rig.dir.join(f), f).unwrap();
    }
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    // `c` found the store full; once `b` was removed there was room again, for a descriptor
    // whose name was not valid and so is `stored`.
    rig.settle(Duration::from_millis(200));
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["stored", "a"]);
    // The refusal is logged; nothing else was refused.
    assert_eq!(
        rig.runner.take_log(),
        ["svc.service: not storing 1 descriptor(s) named c: FileDescriptorStoreMax=2 reached, or already stored"]
    );
}

#[test]
fn nothing_is_stored_without_a_limit() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = "sendfd:FDSTORE=1:payload;send:READY=1;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "nolimit",
        "svc.service",
        &format!("Type=notify\nExecStart={}\n", helper(script)),
    );
    std::fs::write(rig.dir.join("payload"), "x").unwrap();
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    rig.settle(Duration::from_millis(200));
    assert_eq!(rig.runner.fd_store_names(&rig.unit), [] as [String; 0]);
}

#[test]
fn a_stored_descriptor_whose_peer_hung_up_is_dropped_unless_polling_is_off() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = "sendsock:FDSTORE=1|FDNAME=polled;sendsock:FDSTORE=1|FDNAME=unpolled|FDPOLL=0;\
        send:READY=1;wait:go-close;dropsocks:;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "hangup",
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=4\nExecStart={}\n",
            helper(script)
        ),
    );
    rig.request(JobType::Start);
    rig.until("both stored", |r| {
        r.state() == Active && r.runner.fd_store_names(&r.unit).len() == 2
    });
    rig.gate("go-close");
    rig.until("the hangup to be noticed", |r| {
        r.runner.fd_store_names(&r.unit) == ["unpolled"]
    });
    rig.settle(Duration::from_millis(200));
    assert_eq!(rig.runner.fd_store_names(&rig.unit), ["unpolled"]);
}

#[test]
fn a_service_that_is_not_type_notify_may_store_descriptors_with_the_default_notify_access() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // `Type=simple`: `FileDescriptorStoreMax=` makes `NotifyAccess=main` the default, so the socket
    // is there and `FDSTORE=1` is heard; the service says nothing else.
    let script = "env:LISTEN_FDS:fds;sendfd:FDSTORE=1:payload;touch:sent;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "simple-store",
        "svc.service",
        &format!(
            "Type=simple\nFileDescriptorStoreMax=2\nExecStart={}\n",
            helper(script)
        ),
    );
    std::fs::write(rig.dir.join("payload"), "kept").unwrap();
    rig.request(JobType::Start);
    rig.until("the store", |r| {
        r.marker("sent") && r.runner.fd_store_names(&r.unit) == ["stored"]
    });
    std::fs::remove_file(rig.dir.join("sent")).unwrap();
    rig.request(JobType::Restart);
    rig.until("the next run", |r| r.marker("sent") && r.state() == Active);
    assert_eq!(rig.read("fds"), "1");
}

#[test]
fn a_descriptor_that_hung_up_is_not_passed_on_by_a_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = "env:LISTEN_FDS:fds;sendsock:FDSTORE=1|FDNAME=sock;send:READY=1;\
        wait:go-close;dropsocks:;touch:closed;wait:go-exit;exit:0";
    let mut rig = Rig::new(
        "hangup-restart",
        "svc.service",
        &format!(
            "Type=notify\nFileDescriptorStoreMax=4\nExecStart={}\n",
            helper(script)
        ),
    );
    rig.request(JobType::Start);
    rig.until("the store", |r| {
        r.state() == Active && r.runner.fd_store_names(&r.unit) == ["sock"]
    });
    rig.gate("go-close");
    // Without stepping the runner, which would notice the hangup.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rig.marker("closed") {
        assert!(Instant::now() < deadline, "the service didn't close");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(rig.dir.join("closed")).unwrap();
    std::fs::remove_file(rig.dir.join("go-close")).unwrap();
    rig.finished.clear();
    rig.request(JobType::Restart);
    rig.until("the restart", |r| !r.finished.is_empty());
    assert_eq!(rig.read("fds"), "unset");
}

// ---- The watchdog (`WatchdogSec=`, `WATCHDOG=`). The services are killed with `SIGTERM` (this
// test binary would dump core on the default `SIGABRT`); the default signal is the lifecycle's to
// test.

fn watchdog_result(rig: &Rig) -> &'static str {
    rig.service().result().as_str()
}

#[test]
fn a_service_that_pings_in_time_stays_up_and_one_that_stops_pinging_fails_with_watchdog() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Eight pings 250ms apart under a one second watchdog: well past it, and still up.
    let pings = "send:WATCHDOG=1;sleep:250;".repeat(8);
    let script = format!("send:READY=1;{pings}touch:pinged;wait:go-exit;exit:0");
    let mut rig = Rig::new(
        "watchdog-pings",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=1s\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper(&script)
        ),
    );
    rig.request(JobType::Start);
    rig.until("the pings", |r| r.marker("pinged"));
    assert_eq!(rig.state(), Active);
    assert_eq!(watchdog_result(&rig), "success");
    assert_eq!(rig.finished, [(JobType::Start, JobResult::Done)]);

    // The same service, now silent: it is stopped for the watchdog a second after its last ping.
    std::fs::remove_file(rig.dir.join("pinged")).unwrap();
    rig.gate("go-exit");
    rig.until("the exit", |r| r.state() == Inactive);
    let mut rig = Rig::new(
        "watchdog-silent",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=400ms\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper("send:READY=1;sleep:100;send:WATCHDOG=1;wait:never")
        ),
    );
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    let began = Instant::now();
    rig.until("the watchdog", |r| r.state() == Failed);
    assert!(
        began.elapsed() >= Duration::from_millis(250),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(watchdog_result(&rig), "watchdog");
    assert_eq!(rig.service().main_pid(), None);
    assert!(rig.runner.tracker().pids(&rig.unit).is_empty());
    assert_eq!(
        rig.seen,
        [Inactive, Activating, Active, Deactivating, Failed]
    );
}

#[test]
fn a_notify_service_has_no_watchdog_until_it_is_ready() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::new(
        "watchdog-ready",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=300ms\nWatchdogSignal=SIGTERM\nTimeoutStartSec=20s\nExecStart={}\n",
            helper("wait:go-ready;send:READY=1;wait:never")
        ),
    );
    rig.request(JobType::Start);
    // Four times the watchdog and still starting.
    rig.settle(Duration::from_millis(1200));
    assert_eq!(rig.state(), Activating);
    assert!(rig.finished.is_empty());
    rig.gate("go-ready");
    rig.until("READY=1", |r| r.state() == Active);
    assert_eq!(rig.finished, [(JobType::Start, JobResult::Done)]);
    // The watchdog started with READY=1.
    rig.until("the watchdog", |r| r.state() == Failed);
    assert_eq!(watchdog_result(&rig), "watchdog");
}

#[test]
fn watchdog_trigger_stops_a_service_that_has_no_watchdog() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::new(
        "watchdog-trigger",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSignal=SIGTERM\nExecStop={}\nExecStart={}\n",
            helper("touch:exec-stop-ran"),
            helper("send:READY=1;wait:go-trigger;send:WATCHDOG=trigger;wait:never")
        ),
    );
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    rig.gate("go-trigger");
    rig.until("the trigger", |r| r.state() == Failed);
    assert_eq!(watchdog_result(&rig), "watchdog");
    // The service is killed, not stopped by the book.
    assert!(!rig.marker("exec-stop-ran"));
}

#[test]
fn a_new_watchdog_usec_sets_the_interval_for_the_rest_of_the_run() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // A day's watchdog, cut to a fifth of a second by the service itself, which then goes quiet.
    let mut rig = Rig::new(
        "watchdog-usec",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=1d\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper("send:READY=1|WATCHDOG_USEC=200000;wait:never")
        ),
    );
    rig.request(JobType::Start);
    rig.until("the watchdog", |r| r.state() == Failed);
    assert_eq!(watchdog_result(&rig), "watchdog");
    // And the other way: no watchdog is a watchdog that was asked for, and turned off again.
    let mut rig = Rig::new(
        "watchdog-off",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=300ms\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper("send:READY=1|WATCHDOG_USEC=0;touch:off;wait:go-exit;exit:0")
        ),
    );
    rig.request(JobType::Start);
    rig.until("the message", |r| r.marker("off"));
    rig.settle(Duration::from_millis(900));
    assert_eq!(rig.state(), Active);
    rig.gate("go-exit");
    rig.until("the exit", |r| r.state() == Inactive);
    assert_eq!(watchdog_result(&rig), "success");
}

#[test]
fn restart_on_watchdog_starts_the_service_again() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::new(
        "watchdog-restart",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=300ms\nWatchdogSignal=SIGTERM\nRestart=on-watchdog\nRestartSec=50ms\nStartLimitBurst=100\nExecStart={}\n",
            helper("send:READY=1;wait:never")
        ),
    );
    rig.request(JobType::Start);
    rig.until("two restarts", |r| r.service().restarts() >= 2);
    assert_eq!(rig.service().activations(), rig.service().restarts() + 1);
    rig.request(JobType::Stop);
    rig.until("the stop", |r| r.state() == Inactive);
}

#[test]
fn execstart_gets_the_watchdog_in_its_environment_and_the_other_commands_do_not() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::new(
        "watchdog-env",
        "svc.service",
        &format!(
            "Type=notify\nWatchdogSec=7s\nExecStartPre={}\nExecStart={}\nExecStartPost={}\nExecStop={}\n",
            helper("env:WATCHDOG_USEC:pre-usec;env:WATCHDOG_PID:pre-pid"),
            helper("env:WATCHDOG_USEC:usec;env:WATCHDOG_PID:wpid;self:me;send:READY=1;wait:go-exit;exit:0"),
            helper("env:WATCHDOG_USEC:post-usec;touch:post-done"),
            helper("env:WATCHDOG_USEC:stop-usec;touch:stop-done"),
        ),
    );
    rig.request(JobType::Start);
    rig.until("the start", |r| {
        r.state() == Active && r.marker("post-done")
    });
    assert_eq!(rig.read("usec"), "7000000");
    assert_eq!(rig.read("wpid"), rig.read("me"));
    for name in ["pre-usec", "pre-pid", "post-usec"] {
        assert_eq!(rig.read(name), "unset", "{name}");
    }
    rig.request(JobType::Stop);
    rig.until("the stop", |r| r.state() == Inactive);
    assert_eq!(rig.read("stop-usec"), "unset");
}

#[test]
fn a_service_without_a_watchdog_gets_none_in_its_environment() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::new(
        "watchdog-none",
        "svc.service",
        &format!(
            "Type=notify\nExecStart={}\n",
            helper("env:WATCHDOG_USEC:usec;env:WATCHDOG_PID:wpid;send:READY=1;wait:go-exit;exit:0")
        ),
    );
    rig.request(JobType::Start);
    rig.until("the start", |r| r.state() == Active);
    assert_eq!(rig.read("usec"), "unset");
    assert_eq!(rig.read("wpid"), "unset");
}

#[test]
fn only_the_main_process_may_ping_by_default() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // `WatchdogSec=` makes `NotifyAccess=main` the default: the pings of a child, several
    // intervals' worth of them, don't count...
    let pings = "child:WATCHDOG=1;".repeat(6);
    let mut rig = Rig::new(
        "watchdog-access",
        "svc.service",
        &format!(
            "Type=simple\nWatchdogSec=1s\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper(&format!("{pings}wait:never"))
        ),
    );
    rig.request(JobType::Start);
    rig.until("the watchdog", |r| r.state() == Failed);
    assert_eq!(watchdog_result(&rig), "watchdog");

    // ...and with `NotifyAccess=all` they do: the same pings keep it up.
    let mut rig = Rig::new(
        "watchdog-access-all",
        "svc.service",
        &format!(
            "Type=simple\nWatchdogSec=1s\nNotifyAccess=all\nWatchdogSignal=SIGTERM\nExecStart={}\n",
            helper(&format!("{pings}touch:pinged;wait:go-exit;exit:0"))
        ),
    );
    rig.request(JobType::Start);
    rig.until("the pings", |r| r.marker("pinged"));
    assert_eq!(rig.state(), Active);
    assert_eq!(watchdog_result(&rig), "success");
}
