//! Process tracking without cgroups: which processes belong to which unit, when they exit, and
//! signalling them (`docs/design/systemd-standin.md`, "Process tracking without cgroups").
//!
//! The rules, from the design doc and what `cgroups.rs` learned:
//!
//! - The manager is a child subreaper ([`become_subreaper`]), so a process whose parent exits is
//!   re-parented to it rather than to the host's init.
//! - A process the manager starts is tracked under its unit ([`Tracker::track`]), and so is every
//!   descendant of a tracked process, found from `/proc/<pid>/task/*/children` (or, where the kernel
//!   has no such file, from each process's parent in `/proc/<pid>/stat`), never by watching all pids.
//! - An orphan re-parented to the manager is claimed by the `$INVOCATION_ID` in its
//!   `/proc/<pid>/environ`, which survives `setsid` and double forks. A process that clears its
//!   environment and double-forks escapes, as it does today.
//! - Children are reaped each by its pid, never with `waitpid(-1)`, which would take the status of
//!   a child that is the tracker's, or one another part of the manager waits for. By default only
//!   the tracked ones are waited for (the orphan reaper above is the one exception). Other
//!   tracked processes are reaped by their parents; the tracker notices them gone from `/proc`,
//!   checking the start time so a reused pid isn't mistaken for the old process.
//! - With [`Tracker::set_reap_orphans`] (opt-in, for a manager that owns its whole process), a
//!   child nobody tracks is reaped by its pid and its status discarded. Each poll first peeks at
//!   the waitable children with `waitid(P_ALL, WEXITED | WNOHANG | WNOWAIT)`; a tracked pid is left
//!   for the tracker's own `waitpid(pid)`, so its status reaches the lifecycle, and only an
//!   unknown pid is waited for. Without it the unclaimed orphans stay zombies, as before.
//! - A pidfd is kept for each child, where the kernel and proot allow `pidfd_open`, so a driver can
//!   wake when one exits ([`Tracker::wake_fds`]) and signals reach the right process. Elsewhere,
//!   and on Android, where rustix offers no pidfds, it polls.
//!
//! [`Tracker::poll`] reports what changed: every tracked process that exited, then every unit
//! whose last process went, in the order [`crate::lifecycle::Service`] wants them (`exited`, then
//! `processes_gone`). A re-parented orphan is claimed in the same poll that reaps its parent, so a
//! forking daemon's unit doesn't look empty when the start command exits.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::io::Errno;
use rustix::process::{kill_process, waitpid, Pid, Signal, WaitOptions};

use crate::name::UnitName;
use crate::service::{KERNEL_SIGMAX, KERNEL_SIGRTMIN};

/// Makes the calling process the subreaper of its descendants (`PR_SET_CHILD_SUBREAPER`).
///
/// # Errors
///
/// The `prctl` failing.
pub fn become_subreaper() -> io::Result<()> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    Ok(())
}

/// How many unknown children one poll reaps, so a flood of orphans can't hold up the runner.
const MAX_ORPHANS_PER_POLL: usize = 1024;

/// How many times one poll lets the tracker take a tracked child that stood in front of an unknown
/// one (see [`Tracker::reap_unclaimed`]) before it leaves the rest for the next poll.
const MAX_PEEK_ROUNDS: usize = 3;

/// A signal number as rustix's type: the standard signals by name, and the kernel's real-time
/// signals (32 to 64, which rustix only builds unchecked).
#[must_use]
pub fn signal_from_raw(signal: i32) -> Option<Signal> {
    if (KERNEL_SIGRTMIN..=KERNEL_SIGMAX).contains(&signal) {
        // SAFETY: a valid signal number. The C library's own real-time signals (`SIGRTMIN()` is
        // above 32) are for its use in this process: the `Signal` is only ever sent to a unit's
        // other processes (`kill`, `pidfd_send_signal`), never raised, consumed or blocked here.
        return Some(unsafe { Signal::from_raw_unchecked(signal) });
    }
    Some(match signal {
        1 => Signal::HUP,
        2 => Signal::INT,
        3 => Signal::QUIT,
        4 => Signal::ILL,
        5 => Signal::TRAP,
        6 => Signal::ABORT,
        7 => Signal::BUS,
        8 => Signal::FPE,
        9 => Signal::KILL,
        10 => Signal::USR1,
        11 => Signal::SEGV,
        12 => Signal::USR2,
        13 => Signal::PIPE,
        14 => Signal::ALARM,
        15 => Signal::TERM,
        16 => Signal::STKFLT,
        17 => Signal::CHILD,
        18 => Signal::CONT,
        19 => Signal::STOP,
        20 => Signal::TSTP,
        21 => Signal::TTIN,
        22 => Signal::TTOU,
        23 => Signal::URG,
        24 => Signal::XCPU,
        25 => Signal::XFSZ,
        26 => Signal::VTALARM,
        27 => Signal::PROF,
        28 => Signal::WINCH,
        29 => Signal::IO,
        30 => Signal::POWER,
        31 => Signal::SYS,
        _ => return None,
    })
}

/// What a [`Tracker::poll`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A tracked process ended. `code` and `signal` are known for the manager's own children;
    /// both are `None` for a process its parent reaped.
    Exited {
        unit: UnitName,
        pid: u32,
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// The unit has no processes left.
    Gone(UnitName),
}

#[derive(Debug)]
struct Tracked {
    unit: UnitName,
    /// `starttime` from `/proc/<pid>/stat`, to tell a reused pid from the process.
    start_time: Option<u64>,
    /// The manager's own child, which only the tracker reaps.
    child: bool,
    /// `waitpid` said it isn't the manager's child (someone else reaped it): watch it in `/proc`.
    not_waitable: bool,
    pidfd: Option<OwnedFd>,
}

/// One state line of `/proc/<pid>/stat`.
struct Stat {
    ppid: u32,
    live: bool,
    start_time: u64,
}

/// The processes of every unit the manager runs.
#[derive(Debug)]
pub struct Tracker {
    proc: PathBuf,
    manager: u32,
    /// Whether `proc` is the kernel's, so pids are real (pidfds, signals).
    real: bool,
    procs: BTreeMap<u32, Tracked>,
    invocations: BTreeMap<String, UnitName>,
    /// Units that had processes at the last poll.
    populated: BTreeSet<UnitName>,
    /// Whether children nobody tracks are reaped (see [`Tracker::set_reap_orphans`]).
    reap_orphans: bool,
    /// Lines about what the tracker did on its own, taken with [`Tracker::take_log`].
    log: Vec<String>,
}

impl Default for Tracker {
    fn default() -> Tracker {
        Tracker::new()
    }
}

impl Tracker {
    /// A tracker for the calling process's descendants, reading `/proc`.
    #[must_use]
    pub fn new() -> Tracker {
        let manager = rustix::process::getpid().as_raw_nonzero().get();
        let mut t = Tracker::with_proc("/proc".into(), manager.unsigned_abs());
        t.real = true;
        t
    }

    /// A tracker reading a `/proc`-shaped tree at `proc`, for `manager`'s descendants. Pids from
    /// it aren't given pidfds or signals.
    #[must_use]
    pub fn with_proc(proc: PathBuf, manager: u32) -> Tracker {
        Tracker {
            proc,
            manager,
            real: false,
            procs: BTreeMap::new(),
            invocations: BTreeMap::new(),
            populated: BTreeSet::new(),
            reap_orphans: false,
            log: Vec::new(),
        }
    }

    /// Turns the orphan reaper on or off. It is off by default: the library never takes a child
    /// that isn't tracked unless the manager asks.
    ///
    /// On, every [`Tracker::poll`] reaps each child of the process that is not tracked, by its pid,
    /// and throws its status away, logging a line ([`Tracker::take_log`]). That is the orphans
    /// nobody claims (re-parented to the subreaper without the unit's `$INVOCATION_ID`, or already
    /// zombies when first looked at), and also the children of a unit that was
    /// [`forgotten`](Tracker::forget). Only enable it in a process that is a child subreaper
    /// ([`become_subreaper`]) and whose own code doesn't wait for children it starts without
    /// tracking them: a status taken here never reaches the code that waits for it, and the pid may
    /// be someone else's by then. Spawn and [`Tracker::track`] a child before the next poll, and
    /// poll from the thread that spawns. A tracker over a fake `/proc` ([`Tracker::with_proc`])
    /// has no real children and never waits.
    pub fn set_reap_orphans(&mut self, enabled: bool) {
        self.reap_orphans = enabled;
    }

    /// The lines logged since the last call: the orphans that were reaped.
    pub fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }

    /// Tracks `pid`, a child the manager started for `unit`, and remembers the unit's
    /// `invocation_id` to claim its orphans by.
    pub fn track(&mut self, unit: &UnitName, pid: u32, invocation_id: Option<&str>) {
        if let Some(id) = invocation_id {
            self.invocations.insert(id.to_string(), unit.clone());
        }
        let start_time = self.stat(pid).map(|s| s.start_time);
        self.insert(unit, pid, true, start_time);
    }

    fn insert(&mut self, unit: &UnitName, pid: u32, child: bool, start_time: Option<u64>) {
        let pidfd = if child && self.real {
            open_pidfd(pid)
        } else {
            None
        };
        self.procs.insert(
            pid,
            Tracked {
                unit: unit.clone(),
                start_time,
                child,
                not_waitable: false,
                pidfd,
            },
        );
        self.populated.insert(unit.clone());
    }

    /// Claims orphans that carry `invocation_id` for `unit`, as well as those of its earlier
    /// invocations.
    pub fn remember_invocation(&mut self, unit: &UnitName, invocation_id: &str) {
        self.invocations
            .insert(invocation_id.to_string(), unit.clone());
    }

    /// Tracks `pid`, found for `unit` some other way (a `PIDFile=`), if it is the unit's own:
    /// tracked for it already, or carrying one of its invocation ids in its environment. Only then
    /// is it the manager's child to reap, if it is one. Returns whether `pid` is now one of the
    /// unit's processes; a pid that is gone, another unit's, or no unit's is left alone.
    pub fn adopt(&mut self, unit: &UnitName, pid: u32) -> bool {
        if let Some(t) = self.procs.get(&pid) {
            return &t.unit == unit && self.is_process(pid);
        }
        let Some(stat) = self.stat(pid).filter(|s| s.live) else {
            return false;
        };
        let ours =
            invocation_id(&self.proc, pid).and_then(|id| self.invocations.get(&id)) == Some(unit);
        // Still the process whose environment was read.
        let same = self
            .stat(pid)
            .is_some_and(|s| s.live && s.start_time == stat.start_time);
        if !(ours && same) {
            return false;
        }
        self.insert(unit, pid, stat.ppid == self.manager, Some(stat.start_time));
        true
    }

    /// The unit `pid` belongs to: a tracked process's, if the pid is still that process, or that
    /// of the `$INVOCATION_ID` in its environment, which tracks it from now on. For a notification
    /// from a process forked since the last poll.
    pub fn claim(&mut self, pid: u32) -> Option<UnitName> {
        if let Some(t) = self.procs.get(&pid) {
            // A pid reused since the last poll: the stale entry is pruned at the next one, and the
            // new process isn't taken for the old one's unit.
            return self.is_process(pid).then(|| t.unit.clone());
        }
        let unit =
            invocation_id(&self.proc, pid).and_then(|id| self.invocations.get(&id).cloned())?;
        self.adopt(&unit, pid);
        Some(unit)
    }

    /// Stops tracking `unit`: its processes are left alone and its orphans no longer claimed.
    pub fn forget(&mut self, unit: &UnitName) {
        self.procs.retain(|_, t| &t.unit != unit);
        self.invocations.retain(|_, u| u != unit);
        self.populated.remove(unit);
    }

    /// The unit `pid` belongs to, if it is tracked.
    #[must_use]
    pub fn unit_of(&self, pid: u32) -> Option<&UnitName> {
        self.procs.get(&pid).map(|t| &t.unit)
    }

    /// `unit`'s tracked processes, as of the last poll.
    #[must_use]
    pub fn pids(&self, unit: &UnitName) -> Vec<u32> {
        self.procs
            .iter()
            .filter(|(_, t)| &t.unit == unit)
            .map(|(pid, _)| *pid)
            .collect()
    }

    /// Whether no process at all is tracked.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.procs.is_empty()
    }

    /// Whether `unit` has no tracked processes.
    #[must_use]
    pub fn is_empty(&self, unit: &UnitName) -> bool {
        !self.procs.values().any(|t| &t.unit == unit)
    }

    /// Descriptors that become readable when a child exits, for a driver to wait on.
    pub fn wake_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.procs
            .values()
            .filter_map(|t| t.pidfd.as_ref().map(AsFd::as_fd))
    }

    /// Reaps exited children, claims re-parented orphans and new descendants, drops processes
    /// that are gone, and reports what ended. With [`Tracker::set_reap_orphans`], also reaps the
    /// children nobody tracks, after the tracked ones, so a tracked child's status is never taken.
    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = self.reap();
        self.refresh();
        if self.reap_orphans && self.real {
            for _ in 0..MAX_PEEK_ROUNDS {
                if !self.reap_unclaimed() {
                    break;
                }
                // A tracked child exited since `reap` looked, or was found to be ours by `refresh`
                // only now: take it, and look again.
                events.extend(self.reap());
                self.refresh();
            }
        }
        events.extend(self.prune());
        for unit in self.populated.clone() {
            if self.is_empty(&unit) {
                self.populated.remove(&unit);
                events.push(Event::Gone(unit));
            }
        }
        events
    }

    /// Sends `signal` to every process of `unit`, after looking for descendants forked since the
    /// last poll (only of processes that are still the ones tracked: a reused pid's children aren't
    /// the unit's). Returns how many were signalled.
    pub fn signal(&mut self, unit: &UnitName, signal: i32) -> usize {
        self.refresh();
        self.pids(unit)
            .into_iter()
            .filter(|pid| self.signal_pid(*pid, signal).is_ok())
            .count()
    }

    /// Sends `signal` to `pid`, a tracked process.
    ///
    /// # Errors
    ///
    /// `ESRCH` for a pid that isn't tracked or is gone, `Unsupported` for a number that is no signal, and
    /// what `kill` or `pidfd_send_signal` returns.
    pub fn signal_pid(&self, pid: u32, signal: i32) -> io::Result<()> {
        let tracked = self.procs.get(&pid).ok_or(Errno::SRCH)?;
        if !self.real {
            return Err(Errno::SRCH.into());
        }
        let sig = signal_from_raw(signal).ok_or(io::ErrorKind::Unsupported)?;
        if let Some(fd) = &tracked.pidfd {
            return send_through_pidfd(fd, sig);
        }
        // Without a pidfd, make sure the pid is still the process that was tracked.
        let same = self
            .stat(pid)
            .is_some_and(|s| s.live && Some(s.start_time) == tracked.start_time);
        if !same {
            return Err(Errno::SRCH.into());
        }
        Ok(kill_process(raw_pid(pid).ok_or(Errno::SRCH)?, sig)?)
    }

    /// Reaps the children nobody tracks. Returns whether it stopped at a tracked child that has
    /// exited, which the caller takes with [`Tracker::reap`] before calling again.
    ///
    /// `waitid(P_ALL, .., WNOWAIT)` reports the first waitable child without consuming it, so a
    /// tracked child at the front of the queue hides the ones behind it until it is reaped; the
    /// tracked pid is never waited for here, and the rest wait for the next round or poll.
    fn reap_unclaimed(&mut self) -> bool {
        for _ in 0..MAX_ORPHANS_PER_POLL {
            let Ok(Some(pid)) = peek_exited() else {
                return false;
            };
            if self.procs.contains_key(&pid) {
                return true;
            }
            let Some(p) = raw_pid(pid) else {
                return false;
            };
            // By its pid. If another thread took it meanwhile there is nothing to reap; don't peek
            // at the same child again and again.
            let Ok(Some((_, status))) = waitpid(Some(p), WaitOptions::NOHANG) else {
                return false;
            };
            let how = match (status.exit_status(), status.terminating_signal()) {
                (Some(code), _) => format!("exited with status {code}"),
                (_, Some(signal)) => format!("killed by signal {signal}"),
                _ => "ended".to_string(),
            };
            self.log.push(format!(
                "reaped orphan pid {pid}, which no unit tracks: {how}"
            ));
        }
        false
    }

    /// Waits, without blocking, for each tracked child.
    fn reap(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let children: Vec<u32> = self
            .procs
            .iter()
            .filter(|(_, t)| t.child)
            .map(|(pid, _)| *pid)
            .collect();
        for pid in children {
            // A child stays a zombie, with its start time, until it is reaped; if the pid is
            // missing or another process's, someone else reaped it, and waiting on the pid could
            // take a child that isn't the tracker's. (A child whose start time couldn't be read
            // when it was started is waited for on its pid alone.)
            let known = self.procs.get(&pid).is_some_and(|t| t.start_time.is_some());
            if known && !self.is_process(pid) {
                if let Some(t) = self.procs.get_mut(&pid) {
                    t.child = false;
                    t.not_waitable = true;
                }
                continue;
            }
            let Some(p) = raw_pid(pid) else { continue };
            match waitpid(Some(p), WaitOptions::NOHANG) {
                Ok(Some((_, status))) => {
                    let (code, signal) = (status.exit_status(), status.terminating_signal());
                    if code.is_none() && signal.is_none() {
                        continue;
                    }
                    let tracked = self.procs.remove(&pid).expect("tracked");
                    events.push(Event::Exited {
                        unit: tracked.unit,
                        pid,
                        code,
                        signal,
                    });
                }
                Ok(None) => {}
                // Not the manager's child after all (or reaped elsewhere): watch it in /proc.
                Err(_) => {
                    if let Some(t) = self.procs.get_mut(&pid) {
                        t.child = false;
                        t.not_waitable = true;
                    }
                }
            }
        }
        events
    }

    /// Claims re-parented orphans and every descendant of a tracked process.
    ///
    /// A tracked pid that is no longer the process that was tracked (it ended, and the pid may
    /// have been reused) is left for [`Tracker::prune`] to report: it isn't made the manager's
    /// child, and its children aren't taken for the unit's. Nor is a process that has already
    /// ended (a zombie its parent hasn't reaped, still listed in the parent's `children` file).
    fn refresh(&mut self) {
        let proc = self.proc.clone();
        let mut view = ProcView::new(&proc);
        for pid in view.children(self.manager) {
            if self.procs.contains_key(&pid) {
                // A zombie is still the process (and the manager's to reap): its start time stays.
                let same = self.is_process(pid);
                let t = self.procs.get_mut(&pid).expect("tracked");
                if same && !t.child && !t.not_waitable {
                    t.child = true;
                    if self.real {
                        t.pidfd = open_pidfd(pid);
                    }
                }
                continue;
            }
            let unit =
                invocation_id(&self.proc, pid).and_then(|id| self.invocations.get(&id).cloned());
            if let Some(unit) = unit {
                let start_time = self.stat(pid).map(|s| s.start_time);
                self.insert(&unit, pid, true, start_time);
            }
        }
        let mut work: Vec<u32> = self.procs.keys().copied().collect();
        while let Some(pid) = work.pop() {
            if !self.is_same(pid) {
                continue;
            }
            let children = view.children(pid);
            // Still the same process after its children were read, so they are its own.
            if !self.is_same(pid) {
                continue;
            }
            let unit = self.procs[&pid].unit.clone();
            for child in children {
                if self.procs.contains_key(&child) {
                    continue;
                }
                let Some(stat) = self.stat(child).filter(|s| s.live) else {
                    continue;
                };
                self.insert(&unit, child, false, Some(stat.start_time));
                work.push(child);
            }
        }
    }

    /// Whether tracked `pid` is still the process that was tracked, running: live, with the same
    /// start time.
    fn is_same(&self, pid: u32) -> bool {
        self.is_process(pid) && self.stat(pid).is_some_and(|s| s.live)
    }

    /// Whether tracked `pid` is still the process that was tracked, running or a zombie: its start
    /// time is the same.
    fn is_process(&self, pid: u32) -> bool {
        let Some(t) = self.procs.get(&pid) else {
            return false;
        };
        t.start_time.is_some() && self.stat(pid).map(|s| s.start_time) == t.start_time
    }

    /// Drops tracked processes other than the manager's children that are gone.
    fn prune(&mut self) -> Vec<Event> {
        let gone: Vec<u32> = self
            .procs
            .iter()
            .filter(|(pid, t)| {
                !t.child
                    && !self
                        .stat(**pid)
                        .is_some_and(|s| s.live && Some(s.start_time) == t.start_time)
            })
            .map(|(pid, _)| *pid)
            .collect();
        gone.into_iter()
            .map(|pid| {
                let t = self.procs.remove(&pid).expect("tracked");
                Event::Exited {
                    unit: t.unit,
                    pid,
                    code: None,
                    signal: None,
                }
            })
            .collect()
    }

    fn stat(&self, pid: u32) -> Option<Stat> {
        read_stat(&self.proc, pid)
    }
}

/// The kernel's `siginfo_t` (128 bytes on every Linux and Android architecture), as `waitid` fills
/// it in: `si_signo`, `si_errno` and `si_code`, then the union whose `SIGCHLD` member starts with
/// `si_pid`. The union holds pointers, so it starts at the pointer size's alignment: offset 16 on
/// 64-bit targets, 12 on 32-bit ones.
#[repr(C, align(8))]
struct SigInfo([u8; 128]);

impl SigInfo {
    fn pid(&self) -> i32 {
        let at = if cfg!(target_pointer_width = "64") {
            16
        } else {
            12
        };
        i32::from_ne_bytes(self.0[at..at + 4].try_into().expect("four bytes"))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
extern "C" {
    /// `int waitid(idtype_t, id_t, siginfo_t *, int)`, for the one thing rustix's `waitid` doesn't
    /// give: the pid it found (`WaitIdStatus` has no accessor for it), so the peek can leave a
    /// tracked child alone. `P_ALL` is 0.
    fn waitid(idtype: u32, id: u32, info: *mut SigInfo, options: i32) -> i32;
}

/// The pid of a child of the process that has exited and not been waited for yet, without waiting
/// for it: `waitid(P_ALL, WEXITED | WNOHANG | WNOWAIT)`. `None` when there is none, or no children.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peek_exited() -> io::Result<Option<u32>> {
    use rustix::process::WaitIdOptions;
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let mut info = SigInfo([0; 128]);
    // SAFETY: `info` is a writable, zeroed buffer of the size of the kernel's `siginfo_t`, which is
    // what `waitid` writes into, and it outlives the call.
    let result = unsafe { waitid(0, 0, &mut info, options.bits() as i32) };
    if result == -1 {
        let error = io::Error::last_os_error();
        let errno = error.raw_os_error();
        // No children at all; or interrupted, and the next poll looks again.
        return if errno == Some(Errno::CHILD.raw_os_error())
            || errno == Some(Errno::INTR.raw_os_error())
        {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // With `WNOHANG` and nothing waitable, `waitid` succeeds and leaves `si_pid` zero.
    Ok(u32::try_from(info.pid()).ok().filter(|pid| *pid != 0))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peek_exited() -> io::Result<Option<u32>> {
    Ok(None)
}

/// A pidfd for `pid`, where the kernel (and proot) allow one.
#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> Option<OwnedFd> {
    rustix::process::pidfd_open(raw_pid(pid)?, rustix::process::PidfdFlags::empty()).ok()
}

/// rustix has pidfds on Linux only, not on Android, where the tracker polls instead.
#[cfg(not(target_os = "linux"))]
fn open_pidfd(_pid: u32) -> Option<OwnedFd> {
    None
}

#[cfg(target_os = "linux")]
fn send_through_pidfd(fd: &OwnedFd, sig: Signal) -> io::Result<()> {
    Ok(rustix::process::pidfd_send_signal(fd, sig)?)
}

#[cfg(not(target_os = "linux"))]
fn send_through_pidfd(_fd: &OwnedFd, _sig: Signal) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn raw_pid(pid: u32) -> Option<Pid> {
    Pid::from_raw(i32::try_from(pid).ok()?)
}

/// `/proc/<pid>/stat`: `pid (comm) state ppid ...`, `comm` possibly holding spaces and
/// parentheses; `starttime` is the 22nd field.
fn read_stat(proc: &Path, pid: u32) -> Option<Stat> {
    let text = fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(Stat {
        live: !matches!(*fields.first()?, "Z" | "X"),
        ppid: fields.get(1)?.parse().ok()?,
        start_time: fields.get(19)?.parse().ok()?,
    })
}

/// `$INVOCATION_ID` from `/proc/<pid>/environ`.
fn invocation_id(proc: &Path, pid: u32) -> Option<String> {
    let env = fs::read(proc.join(pid.to_string()).join("environ")).ok()?;
    env.split(|&b| b == 0)
        .find_map(|kv| kv.strip_prefix(b"INVOCATION_ID="))
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

/// Children of processes, read once per poll.
struct ProcView<'a> {
    proc: &'a Path,
    /// Every live process's children, from `stat`, when the kernel has no `children` files.
    by_parent: Option<BTreeMap<u32, Vec<u32>>>,
}

impl<'a> ProcView<'a> {
    fn new(proc: &'a Path) -> ProcView<'a> {
        ProcView {
            proc,
            by_parent: None,
        }
    }

    fn children(&mut self, pid: u32) -> Vec<u32> {
        let tasks = self.proc.join(pid.to_string()).join("task");
        let mut out = BTreeSet::new();
        let mut found_file = false;
        for task in fs::read_dir(&tasks).into_iter().flatten().flatten() {
            if let Ok(text) = fs::read_to_string(task.path().join("children")) {
                found_file = true;
                out.extend(
                    text.split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
        if !found_file && tasks.is_dir() {
            out.extend(self.by_parent().get(&pid).into_iter().flatten().copied());
        }
        out.into_iter().collect()
    }

    fn by_parent(&mut self) -> &BTreeMap<u32, Vec<u32>> {
        let proc = self.proc;
        self.by_parent.get_or_insert_with(|| {
            let mut map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for entry in fs::read_dir(proc).into_iter().flatten().flatten() {
                let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                    continue;
                };
                if let Some(stat) = read_stat(proc, pid) {
                    if stat.live {
                        map.entry(stat.ppid).or_default().push(pid);
                    }
                }
            }
            map
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;

    fn n(s: &str) -> UnitName {
        UnitName::parse(s).unwrap()
    }

    /// A fake `/proc`.
    struct Proc {
        t: TempDir,
        children_files: bool,
    }

    impl Proc {
        fn new(children_files: bool) -> Proc {
            Proc {
                t: TempDir::new(),
                children_files,
            }
        }

        fn root(&self) -> PathBuf {
            self.t.path().to_path_buf()
        }

        /// Process `pid`, child of `ppid`, in `state`, started at `start`.
        fn add(&self, pid: u32, ppid: u32, state: &str, start: u64, env: &str) {
            let mut fields = vec![state.to_string(), ppid.to_string()];
            fields.extend((0..17).map(|_| "0".to_string()));
            fields.push(start.to_string());
            fields.push("0".into());
            self.t.write(
                &format!("{pid}/stat"),
                &format!("{pid} (a (b) c) {}\n", fields.join(" ")),
            );
            self.t
                .write(&format!("{pid}/environ"), &env.replace(' ', "\0"));
            std::fs::create_dir_all(self.t.path().join(format!("{pid}/task/{pid}"))).unwrap();
            self.set_children(pid, &[]);
        }

        fn set_children(&self, pid: u32, children: &[u32]) {
            if self.children_files {
                let list: Vec<String> = children.iter().map(ToString::to_string).collect();
                self.t
                    .write(&format!("{pid}/task/{pid}/children"), &list.join(" "));
            }
        }

        fn remove(&self, pid: u32) {
            std::fs::remove_dir_all(self.t.path().join(pid.to_string())).unwrap();
        }
    }

    fn exited(unit: &str, pid: u32) -> Event {
        Event::Exited {
            unit: n(unit),
            pid,
            code: None,
            signal: None,
        }
    }

    fn descendants_are_tracked_and_dropped(children_files: bool) {
        let p = Proc::new(children_files);
        // The manager (1) runs 1001 (a.service); 1001 has forked 1002, which forked 1003.
        p.add(1, 0, "S", 1, "");
        p.add(1001, 1, "S", 10, "INVOCATION_ID=aaa");
        p.add(1002, 1001, "S", 11, "INVOCATION_ID=aaa");
        p.add(1003, 1002, "S", 12, "");
        // Not ours: a sibling under the manager without an id, and a process elsewhere.
        p.add(1100, 1, "S", 13, "");
        p.add(2000, 5, "S", 14, "INVOCATION_ID=aaa");
        p.set_children(1, &[1001, 1100]);
        p.set_children(1001, &[1002]);
        p.set_children(1002, &[1003]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.track(&n("a.service"), 1001, Some("aaa"));
        assert_eq!(t.poll(), []);
        assert_eq!(t.pids(&n("a.service")), [1001, 1002, 1003]);
        assert_eq!(t.unit_of(1003), Some(&n("a.service")));
        assert_eq!(t.unit_of(1100), None);
        // 1003 becomes a zombie its parent hasn't reaped: it counts as gone.
        p.add(1003, 1002, "Z", 12, "");
        assert_eq!(t.poll(), [exited("a.service", 1003)]);
        // 1002's pid is reused by another process, which has a child of its own: also gone, and
        // neither it nor its child is taken for the unit's, not even by a signal's look for new
        // descendants.
        p.add(1002, 5, "S", 99, "");
        p.add(1500, 1002, "S", 100, "");
        p.set_children(1002, &[1500]);
        p.set_children(1001, &[]);
        assert_eq!(t.signal(&n("a.service"), 15), 0);
        assert_eq!(t.unit_of(1500), None);
        assert_eq!(t.poll(), [exited("a.service", 1002)]);
        assert_eq!(t.pids(&n("a.service")), [1001]);
        assert_eq!(t.unit_of(1500), None);
        // 1001 was tracked as the manager's child, which only waitpid reaps; waitpid says it isn't
        // one (it's made up), so the tracker watches /proc instead and drops it once it is gone.
        assert_eq!(t.poll(), []);
        p.remove(1001);
        p.set_children(1, &[1100]);
        assert_eq!(
            t.poll(),
            [exited("a.service", 1001), Event::Gone(n("a.service"))]
        );
        assert!(t.is_empty(&n("a.service")));
        // Only once.
        assert_eq!(t.poll(), []);
    }

    #[test]
    fn descendants_are_tracked_and_dropped_with_children_files() {
        descendants_are_tracked_and_dropped(true);
    }

    #[test]
    fn descendants_are_tracked_and_dropped_without_children_files() {
        descendants_are_tracked_and_dropped(false);
    }

    fn a_reused_pid_under_the_manager_is_not_taken_for_its_child(children_files: bool) {
        let p = Proc::new(children_files);
        p.add(1, 0, "S", 1, "");
        p.add(1001, 1, "S", 10, "INVOCATION_ID=aaa");
        p.add(1002, 1001, "S", 11, "INVOCATION_ID=aaa");
        p.set_children(1, &[1001]);
        p.set_children(1001, &[1002]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.track(&n("a.service"), 1001, Some("aaa"));
        assert_eq!(t.poll(), []);
        assert_eq!(t.pids(&n("a.service")), [1001, 1002]);
        // 1002 ends, and its pid goes to a process of the manager's that isn't the unit's: it must
        // not become a child the tracker reaps, or be signalled as the unit's.
        p.add(1002, 1, "S", 99, "");
        p.set_children(1001, &[]);
        p.set_children(1, &[1001, 1002]);
        assert_eq!(t.poll(), [exited("a.service", 1002)]);
        assert_eq!(t.unit_of(1002), None);
        assert_eq!(t.pids(&n("a.service")), [1001]);
    }

    #[test]
    fn a_reused_pid_under_the_manager_is_not_taken_for_its_child_with_children_files() {
        a_reused_pid_under_the_manager_is_not_taken_for_its_child(true);
    }

    #[test]
    fn a_reused_pid_under_the_manager_is_not_taken_for_its_child_without_children_files() {
        a_reused_pid_under_the_manager_is_not_taken_for_its_child(false);
    }

    #[test]
    fn zombie_descendants_are_reported_once() {
        let p = Proc::new(true);
        p.add(1, 0, "S", 1, "");
        p.add(1001, 1, "S", 10, "");
        p.add(1002, 1001, "S", 11, "");
        p.set_children(1, &[1001]);
        p.set_children(1001, &[1002]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.track(&n("a.service"), 1001, None);
        assert_eq!(t.poll(), []);
        // The kernel's children file still lists a zombie its parent hasn't reaped.
        p.add(1002, 1001, "Z", 11, "");
        p.set_children(1001, &[1002]);
        assert_eq!(t.poll(), [exited("a.service", 1002)]);
        assert_eq!(t.poll(), []);
        assert_eq!(t.pids(&n("a.service")), [1001]);
    }

    #[test]
    fn orphans_are_claimed_by_invocation_id() {
        let p = Proc::new(true);
        p.add(1, 0, "S", 1, "");
        p.add(1001, 1, "S", 10, "A=1 INVOCATION_ID=aaa");
        p.add(1002, 1, "S", 11, "INVOCATION_ID=bbb");
        p.add(1003, 1, "S", 12, "INVOCATION_ID=ccc");
        p.add(1004, 1003, "S", 13, "");
        p.set_children(1, &[1001, 1002, 1003]);
        p.set_children(1003, &[1004]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.track(&n("a.service"), 1001, Some("aaa"));
        t.track(&n("b.service"), 1002, Some("bbb"));
        // An orphan of b.service's earlier invocation, and what it forked.
        t.remember_invocation(&n("b.service"), "ccc");
        assert_eq!(t.poll(), []);
        assert_eq!(t.pids(&n("b.service")), [1002, 1003, 1004]);
        // Forgetting a unit leaves its processes alone and stops claiming them.
        t.forget(&n("b.service"));
        assert_eq!(t.poll(), []);
        assert_eq!(t.pids(&n("b.service")), [] as [u32; 0]);
        assert_eq!(t.pids(&n("a.service")), [1001]);
    }

    #[test]
    fn only_a_units_own_processes_are_adopted() {
        let p = Proc::new(true);
        p.add(1, 0, "S", 1, "");
        // The manager's child, but not the unit's: a PID file naming it must not get it signalled
        // or reaped as the unit's.
        p.add(1001, 1, "S", 10, "");
        p.add(1002, 77, "S", 11, "INVOCATION_ID=aaa");
        p.add(1003, 77, "Z", 12, "INVOCATION_ID=aaa");
        p.add(1004, 77, "S", 13, "INVOCATION_ID=zzz");
        p.add(1005, 1, "S", 14, "INVOCATION_ID=aaa");
        p.add(1006, 1, "S", 15, "INVOCATION_ID=bbb");
        p.set_children(1, &[1001, 1005, 1006]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.remember_invocation(&n("a.service"), "aaa");
        t.remember_invocation(&n("b.service"), "bbb");
        assert!(!t.adopt(&n("a.service"), 1001));
        assert!(!t.procs.contains_key(&1001));
        // Carrying the unit's invocation id: the unit's, and the manager's child to reap if it is
        // one.
        assert!(t.adopt(&n("a.service"), 1005));
        assert!(t.procs[&1005].child);
        assert!(t.adopt(&n("a.service"), 1002));
        assert!(!t.procs[&1002].child);
        // Another unit's, by id or because it is tracked for it already; or gone.
        assert!(!t.adopt(&n("a.service"), 1006));
        assert!(!t.adopt(&n("a.service"), 1004));
        assert!(!t.adopt(&n("b.service"), 1005));
        assert!(!t.adopt(&n("a.service"), 1003));
        assert!(!t.adopt(&n("a.service"), 9999));
        assert_eq!(t.unit_of(1005), Some(&n("a.service")));
        assert_eq!(t.pids(&n("a.service")), [1002, 1005]);
        // Already tracked for the unit.
        assert!(t.adopt(&n("a.service"), 1005));

        // Notifications: a tracked process's unit, or a new one's by its invocation id.
        assert_eq!(t.claim(1005), Some(n("a.service")));
        assert_eq!(t.claim(1006), Some(n("b.service")));
        assert_eq!(t.pids(&n("b.service")), [1006]);
        // Gone already: attributed by its environment, but not tracked. And someone else's.
        assert_eq!(t.claim(1003), Some(n("a.service")));
        assert_eq!(t.pids(&n("a.service")), [1002, 1005]);
        assert_eq!(t.claim(1004), None);
        assert_eq!(t.claim(1001), None);
        assert_eq!(t.claim(9999), None);
        // A tracked pid reused by another process since the last poll isn't the unit's, for a
        // notification or a PID file.
        p.add(1002, 77, "S", 99, "");
        assert_eq!(t.claim(1002), None);
        assert!(!t.adopt(&n("a.service"), 1002));
    }

    #[test]
    fn fake_pids_are_never_signalled() {
        let p = Proc::new(true);
        p.add(1, 0, "S", 1, "");
        p.add(1001, 1, "S", 10, "");
        p.set_children(1, &[1001]);
        let mut t = Tracker::with_proc(p.root(), 1);
        t.track(&n("a.service"), 1001, None);
        assert_eq!(t.signal(&n("a.service"), 15), 0);
        assert_eq!(
            t.signal_pid(1001, 15).unwrap_err().raw_os_error(),
            Some(Errno::SRCH.raw_os_error())
        );
        assert_eq!(
            t.signal_pid(4242, 15).unwrap_err().raw_os_error(),
            Some(Errno::SRCH.raw_os_error())
        );
        assert_eq!(t.wake_fds().count(), 0);
    }

    #[test]
    fn signals_by_number() {
        for n in 1..=31 {
            assert_eq!(signal_from_raw(n).map(Signal::as_raw), Some(n));
        }
        for n in KERNEL_SIGRTMIN..=KERNEL_SIGMAX {
            assert_eq!(signal_from_raw(n).map(Signal::as_raw), Some(n));
        }
        assert_eq!(signal_from_raw(0), None);
        assert_eq!(signal_from_raw(-1), None);
        assert_eq!(signal_from_raw(KERNEL_SIGMAX + 1), None);
    }

    #[test]
    fn stat_lines_with_odd_command_names() {
        let p = Proc::new(true);
        p.add(7, 3, "R", 1234, "");
        let s = read_stat(&p.root(), 7).unwrap();
        assert_eq!((s.ppid, s.live, s.start_time), (3, true, 1234));
        assert!(read_stat(&p.root(), 8).is_none());
        // The real one parses too.
        let me = std::process::id();
        let s = read_stat(Path::new("/proc"), me).unwrap();
        assert!(s.live && s.start_time > 0);
    }
}
