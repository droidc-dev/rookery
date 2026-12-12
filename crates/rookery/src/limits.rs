//! A unit's limits on its jobs (`systemd.unit(5)`): `JobTimeoutSec=` and `JobRunningTimeoutSec=`,
//! and how often it may start (`StartLimitIntervalSec=`, `StartLimitBurst=`).
//!
//! A job timeout cancels the job and leaves the unit as it is: "the job will be cancelled, the unit
//! however will not change state or even enter the failed mode". `JobTimeoutAction=` is honoured
//! only as `none`; another action gets a notice from [`crate::options`].

use std::fmt;
use std::time::{Duration, Instant};

use crate::loader::LoadedUnit;
use crate::time;

/// A setting whose value couldn't be used; it keeps its default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitWarning {
    pub key: String,
    pub value: String,
    pub message: &'static str,
}

impl fmt::Display for LimitWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}: {}", self.key, self.value, self.message)
    }
}

const BAD_SPAN: &str = "invalid time span, ignored";

/// How long a unit's jobs may take. `None` is `infinity`, the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobTimeouts {
    /// From when the job is queued (`JobTimeoutSec=`).
    pub queued: Option<Duration>,
    /// From when the job starts running (`JobRunningTimeoutSec=`).
    pub running: Option<Duration>,
}

impl JobTimeouts {
    /// Reads `unit`'s job timeouts. `0`, like `infinity`, means no timeout (systemd's convention
    /// for its other timeouts; the man page doesn't say).
    #[must_use]
    pub fn read(unit: &LoadedUnit) -> (JobTimeouts, Vec<LimitWarning>) {
        let mut warnings = Vec::new();
        let mut span = |key: &str| {
            let value = unit.value("Unit", key)?;
            match time::parse(value) {
                Ok(span) => span.filter(|d| !d.is_zero()),
                Err(_) => {
                    warnings.push(LimitWarning {
                        key: key.to_string(),
                        value: value.to_string(),
                        message: BAD_SPAN,
                    });
                    None
                }
            }
        };
        let timeouts = JobTimeouts {
            queued: span("JobTimeoutSec"),
            running: span("JobRunningTimeoutSec"),
        };
        (timeouts, warnings)
    }
}

/// systemd's `DefaultStartLimitIntervalSec=` and `DefaultStartLimitBurst=`.
pub const DEFAULT_START_LIMIT_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_START_LIMIT_BURST: u32 = 5;

/// How often a unit may start: at most `burst` starts within `interval` (`systemd.unit(5)`,
/// `StartLimitIntervalSec=`). Only services keep to it here; systemd exempts slices, targets,
/// devices and scopes, and the stand-in runs nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartLimit {
    /// `None` is `infinity`: the window never ends.
    pub interval: Option<Duration>,
    pub burst: u32,
}

impl Default for StartLimit {
    fn default() -> StartLimit {
        StartLimit {
            interval: Some(DEFAULT_START_LIMIT_INTERVAL),
            burst: DEFAULT_START_LIMIT_BURST,
        }
    }
}

impl StartLimit {
    /// Reads `unit`'s start limit. As in systemd, `StartLimitInterval=` is the old name of
    /// `StartLimitIntervalSec=`, and `[Service]` still takes the old settings from where they
    /// used to live, `StartLimitInterval=` and `StartLimitBurst=` (not `StartLimitIntervalSec=`,
    /// which systemd never read there). The last assignment of any of these wins; an empty one
    /// resets to the default.
    #[must_use]
    pub fn read(unit: &LoadedUnit) -> (StartLimit, Vec<LimitWarning>) {
        let mut limit = StartLimit::default();
        let mut warnings = Vec::new();
        let last = |keys: &[&str]| {
            unit.assignments.iter().rev().find(|a| {
                keys.contains(&a.key.as_str())
                    && match a.section.as_str() {
                        "Unit" => true,
                        "Service" => a.key != "StartLimitIntervalSec",
                        _ => false,
                    }
            })
        };
        if let Some(a) = last(&["StartLimitIntervalSec", "StartLimitInterval"]) {
            if !a.value.is_empty() {
                match time::parse(&a.value) {
                    Ok(span) => limit.interval = span,
                    Err(_) => warnings.push(LimitWarning {
                        key: a.key.clone(),
                        value: a.value.clone(),
                        message: BAD_SPAN,
                    }),
                }
            }
        }
        if let Some(a) = last(&["StartLimitBurst"]) {
            if !a.value.is_empty() {
                match a.value.parse() {
                    Ok(burst) => limit.burst = burst,
                    Err(_) => warnings.push(LimitWarning {
                        key: a.key.clone(),
                        value: a.value.clone(),
                        message: "not a number, ignored",
                    }),
                }
            }
        }
        (limit, warnings)
    }

    /// Whether the limit applies: an interval or a burst of 0 turns it off.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.burst > 0 && self.interval.is_none_or(|i| !i.is_zero())
    }
}

/// The starts counted against a [`StartLimit`] (systemd's `ratelimit_below()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartCounter {
    window: Option<Instant>,
    count: u32,
}

impl StartCounter {
    /// Counts a start at `now`: whether it is within `limit`. A window opens with the first start
    /// and lasts `interval`; the start after it opens the next.
    pub fn allow(&mut self, limit: StartLimit, now: Instant) -> bool {
        if !limit.enabled() {
            return true;
        }
        let expired = match (self.window, limit.interval) {
            (None, _) => true,
            (Some(begin), Some(interval)) => now.saturating_duration_since(begin) > interval,
            (Some(_), None) => false,
        };
        if expired {
            self.window = Some(now);
            self.count = 1;
            return true;
        }
        self.count = self.count.saturating_add(1);
        self.count <= limit.burst
    }

    /// Forgets the starts counted (`systemctl reset-failed`).
    pub fn reset(&mut self) {
        *self = StartCounter::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::loader::Loader;
    use crate::paths::SearchPath;

    fn read(body: &str) -> (JobTimeouts, Vec<LimitWarning>) {
        let dir = TempDir::new();
        dir.write("units/a.service", body);
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        JobTimeouts::read(&loader.load_str("a.service").unwrap())
    }

    #[test]
    fn job_timeouts() {
        assert_eq!(read("[Unit]\n"), (JobTimeouts::default(), vec![]));
        let (t, w) = read("[Unit]\nJobTimeoutSec=30min\nJobRunningTimeoutSec=5\n");
        assert_eq!(t.queued, Some(Duration::from_secs(1800)));
        assert_eq!(t.running, Some(Duration::from_secs(5)));
        assert!(w.is_empty());
        let (t, _) = read("[Unit]\nJobTimeoutSec=infinity\nJobRunningTimeoutSec=0\n");
        assert_eq!(t, JobTimeouts::default());
        // A later assignment wins; an empty one resets.
        let (t, _) = read("[Unit]\nJobTimeoutSec=5\nJobTimeoutSec=\n");
        assert_eq!(t.queued, None);
        // In `[Service]` it isn't a job timeout.
        let (t, _) = read("[Service]\nJobTimeoutSec=5\n");
        assert_eq!(t.queued, None);
    }

    #[test]
    fn bad_values_are_reported_and_ignored() {
        let (t, w) = read("[Unit]\nJobTimeoutSec=soon\n");
        assert_eq!(t.queued, None);
        assert_eq!(
            w.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["JobTimeoutSec=soon: invalid time span, ignored"]
        );
        let (l, w) = start_limit("[Unit]\nStartLimitIntervalSec=soon\nStartLimitBurst=many\n");
        assert_eq!(l, StartLimit::default());
        assert_eq!(
            w.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "StartLimitIntervalSec=soon: invalid time span, ignored",
                "StartLimitBurst=many: not a number, ignored"
            ]
        );
    }

    fn start_limit(body: &str) -> (StartLimit, Vec<LimitWarning>) {
        let dir = TempDir::new();
        dir.write("units/a.service", body);
        let loader = Loader::new(SearchPath::from_dirs([dir.path().join("units")]));
        StartLimit::read(&loader.load_str("a.service").unwrap())
    }

    #[test]
    fn start_limits_are_read_from_either_section_and_either_name() {
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(start_limit("[Unit]\n").0, StartLimit::default());
        let (l, w) = start_limit("[Unit]\nStartLimitIntervalSec=1min\nStartLimitBurst=2\n");
        assert_eq!((l.interval, l.burst), (secs(60), 2));
        assert!(w.is_empty());
        // The old names and the old section, as host units still use them.
        let l = start_limit("[Unit]\nStartLimitInterval=200\n").0;
        assert_eq!(l.interval, secs(200));
        let l = start_limit("[Service]\nStartLimitBurst=3\nStartLimitInterval=10min\n").0;
        assert_eq!((l.interval, l.burst), (secs(600), 3));
        // `[Service]` never had the new name.
        let l = start_limit(
            "[Unit]\nStartLimitIntervalSec=1min\n[Service]\nStartLimitIntervalSec=10min\n",
        )
        .0;
        assert_eq!(l.interval, secs(60));
        // The last assignment wins, whichever section or name it uses; an empty one resets.
        let l = start_limit(
            "[Unit]\nStartLimitIntervalSec=5\nStartLimitBurst=1\n[Service]\nStartLimitInterval=7\nStartLimitBurst=\n",
        )
        .0;
        assert_eq!((l.interval, l.burst), (secs(7), DEFAULT_START_LIMIT_BURST));
        assert_eq!(
            start_limit("[Unit]\nStartLimitIntervalSec=infinity\n")
                .0
                .interval,
            None
        );
        // Elsewhere it is something else.
        assert_eq!(
            start_limit("[Install]\nStartLimitBurst=1\n").0,
            StartLimit::default()
        );
    }

    #[test]
    fn a_start_limit_allows_burst_starts_per_interval() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let limit = StartLimit {
            interval: Some(Duration::from_secs(10)),
            burst: 3,
        };
        let mut c = StartCounter::default();
        assert!(c.allow(limit, at(0)));
        assert!(c.allow(limit, at(1)));
        assert!(c.allow(limit, at(2)));
        assert!(!c.allow(limit, at(3)));
        // The window is the first start's, and lasts the whole interval.
        assert!(!c.allow(limit, at(10)));
        // A new window.
        assert!(c.allow(limit, at(11)));
        assert!(c.allow(limit, at(12)));
        assert!(c.allow(limit, at(13)));
        assert!(!c.allow(limit, at(14)));
        // Reset, the count starts again.
        c.reset();
        assert!(c.allow(limit, at(14)));
        // An interval or burst of 0 turns it off; an infinite interval never ends the window.
        for off in [
            StartLimit {
                interval: Some(Duration::ZERO),
                burst: 1,
            },
            StartLimit {
                interval: Some(Duration::from_secs(10)),
                burst: 0,
            },
        ] {
            let mut c = StartCounter::default();
            assert!((0..100).all(|_| c.allow(off, at(0))));
        }
        let forever = StartLimit {
            interval: None,
            burst: 1,
        };
        let mut c = StartCounter::default();
        assert!(c.allow(forever, at(0)));
        assert!(!c.allow(forever, at(1_000_000)));
    }
}
