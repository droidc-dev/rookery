//! A timer unit's `[Timer]` settings, typed (`systemd.timer(5)`), and when it next elapses. No
//! I/O and no clock: the caller says what time it is and when things last happened.
//!
//! Read: `OnCalendar=` (see [`crate::calendar`]), the monotonic `OnActiveSec=`, `OnBootSec=`,
//! `OnStartupSec=`, `OnUnitActiveSec=` and `OnUnitInactiveSec=`, `Unit=`, `Persistent=`,
//! `WakeSystem=` and `RemainAfterElapse=`. An empty assignment to any `On…=` setting clears every
//! timer set before it, as the manual says.
//!
//! `AccuracySec=`, `RandomizedDelaySec=`, `FixedRandomDelay=` and the `OnClockChange=` and
//! `OnTimezoneChange=` triggers are not acted on: a timer elapses at its exact time.
//!
//! [`crate::executor`] runs timers with this; `Persistent=` and `WakeSystem=` are read here but
//! not acted on there yet.

use crate::calendar::{Calendar, Civil};
use crate::loader::LoadedUnit;
use crate::syntax;
use std::fmt;
use std::time::Duration;

/// A `[Timer]` setting that was not understood, and so ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerWarning {
    pub key: String,
    pub value: String,
    pub message: String,
}

impl fmt::Display for TimerWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}: {}", self.key, self.value, self.message)
    }
}

/// The name of the unit a timer activates: its `Unit=`, or the service named as the timer is.
#[must_use]
pub fn triggered(unit: &LoadedUnit) -> String {
    unit.value("Timer", "Unit").map_or_else(
        || {
            let name = unit.id.to_string();
            format!("{}.service", name.strip_suffix(".timer").unwrap_or(&name))
        },
        str::to_string,
    )
}

/// What a monotonic timer counts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    /// `OnActiveSec=`: when the timer unit itself was started.
    Active,
    /// `OnBootSec=`: when the machine (here, the container) started.
    Boot,
    /// `OnStartupSec=`: when the manager started.
    Startup,
    /// `OnUnitActiveSec=`: when the unit the timer starts was last started.
    UnitActive,
    /// `OnUnitInactiveSec=`: when it last stopped.
    UnitInactive,
}

/// When each [`Base`] last happened, as time since boot. `None`: not yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bases {
    pub active: Option<Duration>,
    pub startup: Option<Duration>,
    pub unit_active: Option<Duration>,
    pub unit_inactive: Option<Duration>,
}

/// What the manager needs from a timer unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerConfig {
    pub calendar: Vec<Calendar>,
    pub monotonic: Vec<(Base, Duration)>,
    /// The unit to start. `None`: the service with the timer's own name.
    pub unit: Option<String>,
    /// Start the unit at once if a calendar time passed while the timer wasn't running.
    pub persistent: bool,
    /// Wake a suspended system for the timer.
    pub wake_system: bool,
    /// Stay active after the last elapse.
    pub remain_after_elapse: bool,
}

impl TimerConfig {
    /// Reads the `[Timer]` section of a loaded unit.
    #[must_use]
    pub fn read(unit: &LoadedUnit) -> (TimerConfig, Vec<TimerWarning>) {
        let mut config = TimerConfig {
            calendar: Vec::new(),
            monotonic: Vec::new(),
            unit: unit.value("Timer", "Unit").map(str::to_string),
            persistent: false,
            wake_system: false,
            remain_after_elapse: true,
        };
        let mut warnings = Vec::new();
        let mut warn = |key: &str, value: &str, message: String| {
            warnings.push(TimerWarning {
                key: key.to_string(),
                value: value.to_string(),
                message,
            });
        };
        for a in unit.assignments.iter().filter(|a| a.section == "Timer") {
            let base = match a.key.as_str() {
                "OnActiveSec" => Some(Base::Active),
                "OnBootSec" => Some(Base::Boot),
                "OnStartupSec" => Some(Base::Startup),
                "OnUnitActiveSec" => Some(Base::UnitActive),
                "OnUnitInactiveSec" => Some(Base::UnitInactive),
                _ => None,
            };
            if (base.is_some() || a.key == "OnCalendar") && a.value.is_empty() {
                config.calendar.clear();
                config.monotonic.clear();
                continue;
            }
            if let Some(base) = base {
                match crate::time::parse(&a.value) {
                    Ok(Some(span)) => config.monotonic.push((base, span)),
                    Ok(None) => warn(&a.key, &a.value, "a timer can't wait forever".into()),
                    Err(e) => warn(&a.key, &a.value, e.to_string()),
                }
            } else if a.key == "OnCalendar" {
                match Calendar::parse(&a.value) {
                    Ok(c) => config.calendar.push(c),
                    Err(e) => warn(&a.key, &a.value, e.to_string()),
                }
            }
        }
        for (key, field) in [
            ("Persistent", &mut config.persistent),
            ("WakeSystem", &mut config.wake_system),
            ("RemainAfterElapse", &mut config.remain_after_elapse),
        ] {
            if let Some(v) = unit.value("Timer", key) {
                match syntax::parse_bool(v) {
                    Some(b) => *field = b,
                    None => warn(key, v, "not a boolean".into()),
                }
            }
        }
        (config, warnings)
    }

    /// The earliest monotonic elapse, as time since boot, that is after `last`: the timer's last
    /// elapse, so one that already fired doesn't fire again until its base moves. A result at or
    /// before now is due at once.
    #[must_use]
    pub fn next_monotonic(&self, bases: &Bases, last: Option<Duration>) -> Option<Duration> {
        self.monotonic
            .iter()
            .filter_map(|&(base, span)| {
                let from = match base {
                    Base::Boot => Some(Duration::ZERO),
                    Base::Active => bases.active,
                    Base::Startup => bases.startup,
                    Base::UnitActive => bases.unit_active,
                    Base::UnitInactive => bases.unit_inactive,
                }?;
                from.checked_add(span)
            })
            .filter(|&at| last.is_none_or(|l| at > l))
            .min()
    }

    /// The earliest calendar elapse strictly after `now`, both in seconds since 1970 UTC.
    /// `utc_offset` is what the system's local time is ahead of UTC by now, in seconds; it is used
    /// for the elapse too, so one on the far side of a daylight-saving change is an hour out until
    /// it is worked out again after the change.
    #[must_use]
    pub fn next_calendar(&self, now: i64, utc_offset: i64) -> Option<i64> {
        self.calendar
            .iter()
            .filter_map(|c| {
                let offset = if c.utc { 0 } else { utc_offset };
                c.next_after(Civil::from_unix(now + offset))
                    .map(|t| t.to_unix() - offset)
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::paths::SearchPath;
    use crate::Loader;

    fn read(text: &str) -> (TimerConfig, Vec<TimerWarning>) {
        let t = TempDir::new();
        t.write("units/a.timer", text);
        let loader = Loader::new(SearchPath::from_dirs([t.path().join("units")]));
        TimerConfig::read(&loader.load_str("a.timer").unwrap())
    }

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn settings_are_read_with_their_defaults() {
        let (c, w) = read("[Timer]\nOnCalendar=daily\n");
        assert_eq!(w, []);
        assert_eq!(c.calendar.len(), 1);
        assert!(!c.persistent && !c.wake_system && c.remain_after_elapse);
        assert_eq!(c.unit, None);

        let (c, w) = read(
            "[Timer]\nOnBootSec=5min\nOnUnitActiveSec=1h\nUnit=b.service\nPersistent=yes\n\
             WakeSystem=true\nRemainAfterElapse=no\n",
        );
        assert_eq!(w, []);
        assert_eq!(
            c.monotonic,
            [(Base::Boot, 300 * SEC), (Base::UnitActive, 3600 * SEC)]
        );
        assert_eq!(c.unit.as_deref(), Some("b.service"));
        assert!(c.persistent && c.wake_system && !c.remain_after_elapse);
    }

    #[test]
    fn an_empty_assignment_clears_every_timer_before_it() {
        let (c, w) =
            read("[Timer]\nOnCalendar=daily\nOnBootSec=1min\nOnActiveSec=\nOnCalendar=hourly\n");
        assert_eq!(w, []);
        assert_eq!(c.monotonic, []);
        assert_eq!(c.calendar, [Calendar::parse("hourly").unwrap()]);
    }

    #[test]
    fn what_is_not_understood_is_warned_about_and_ignored() {
        let (c, w) = read(
            "[Timer]\nOnCalendar=sometimes\nOnBootSec=soon\nOnActiveSec=infinity\nPersistent=maybe\nOnCalendar=daily\n",
        );
        assert_eq!(c.calendar.len(), 1);
        assert_eq!(c.monotonic, []);
        assert!(!c.persistent);
        let keys: Vec<&str> = w.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(
            keys,
            ["OnCalendar", "OnBootSec", "OnActiveSec", "Persistent"]
        );
        assert_eq!(
            w[2].to_string(),
            "OnActiveSec=infinity: a timer can't wait forever"
        );
    }

    #[test]
    fn the_next_monotonic_elapse_is_the_earliest_not_yet_fired() {
        let (c, _) = read("[Timer]\nOnBootSec=60\nOnUnitActiveSec=30\nOnActiveSec=10\n");
        let mut bases = Bases::default();
        assert_eq!(
            c.next_monotonic(&bases, None),
            Some(60 * SEC),
            "only boot is known"
        );
        bases.active = Some(100 * SEC);
        assert_eq!(c.next_monotonic(&bases, None), Some(60 * SEC));
        // It fired at 60 (late, at 100): boot's timer is spent, the timer's own start counts next.
        assert_eq!(c.next_monotonic(&bases, Some(100 * SEC)), Some(110 * SEC));
        bases.unit_active = Some(110 * SEC);
        assert_eq!(c.next_monotonic(&bases, Some(110 * SEC)), Some(140 * SEC));
        bases.unit_active = Some(140 * SEC);
        assert_eq!(
            c.next_monotonic(&bases, Some(140 * SEC)),
            Some(170 * SEC),
            "and again each run"
        );
        let (none, _) = read("[Timer]\nOnUnitInactiveSec=5\n");
        assert_eq!(
            none.next_monotonic(&Bases::default(), None),
            None,
            "never stopped yet"
        );
    }

    #[test]
    fn the_next_calendar_elapse_is_in_the_systems_time_unless_utc() {
        // 2026-12-24 00:00:00 UTC.
        let midnight = 1_798_070_400;
        let (local, _) = read("[Timer]\nOnCalendar=*-*-* 07:00\n");
        assert_eq!(local.next_calendar(midnight, 0), Some(midnight + 7 * 3600));
        // Two hours ahead of UTC it is already 02:00 there: 07:00 local is five hours off.
        assert_eq!(
            local.next_calendar(midnight, 7200),
            Some(midnight + 5 * 3600)
        );
        // Eight hours behind it is 16:00 the day before: 07:00 local is fifteen hours off.
        assert_eq!(
            local.next_calendar(midnight, -8 * 3600),
            Some(midnight + 15 * 3600)
        );
        let (utc, _) = read("[Timer]\nOnCalendar=*-*-* 07:00 UTC\n");
        assert_eq!(utc.next_calendar(midnight, 7200), Some(midnight + 7 * 3600));
        let (both, _) = read("[Timer]\nOnCalendar=*-*-* 07:00\nOnCalendar=*-*-* 03:30\n");
        assert_eq!(
            both.next_calendar(midnight, 0),
            Some(midnight + 3 * 3600 + 1800),
            "the earliest"
        );
        let (none, _) = read("[Timer]\nOnBootSec=1\n");
        assert_eq!(none.next_calendar(midnight, 0), None);
    }
}
