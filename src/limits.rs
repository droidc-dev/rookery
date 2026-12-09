//! A unit's `[Unit]` limits on its jobs (`systemd.unit(5)`): `JobTimeoutSec=` and
//! `JobRunningTimeoutSec=`.
//!
//! A job timeout cancels the job and leaves the unit as it is: "the job will be cancelled, the unit
//! however will not change state or even enter the failed mode". `JobTimeoutAction=` is honoured
//! only as `none`; another action gets a notice from [`crate::options`].

use std::fmt;
use std::time::Duration;

use crate::loader::LoadedUnit;
use crate::time;

/// A setting whose value couldn't be used; it keeps its default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitWarning {
    pub key: String,
    pub value: String,
}

impl fmt::Display for LimitWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}: invalid time span, ignored", self.key, self.value)
    }
}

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
    }
}
