//! The system's time zone, for `OnCalendar=` events written in local time: how far local time is
//! ahead of UTC at a given moment.
//!
//! Read from a TZif file (`tzfile(5)`, RFC 8536): `/etc/localtime`, or what `$TZ` names. Times
//! past the file's last transition follow its footer, a POSIX `TZ` string
//! (`EST5EDT,M3.2.0,M11.1.0`), which `$TZ` may also hold directly. Anything unreadable is UTC.

use crate::calendar::{days_from_civil, days_in_month, weekday, Civil};
use std::path::{Path, PathBuf};

/// When daylight saving starts or ends in a year.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Day {
    /// `Mm.w.d`: weekday `d` (0 is Sunday) of week `w` (5 is the last) of month `m`.
    Month(u8, u8, u8),
    /// `Jn`: day 1 to 365, February 29 never counted.
    Julian(u16),
    /// `n`: day 0 to 365, February 29 counted.
    Zero(u16),
}

impl Day {
    /// Days from 1970-01-01 to this day of `year`.
    fn days(self, year: i32) -> i64 {
        let jan1 = days_from_civil(year, 1, 1);
        let leap = days_in_month(year, 2) == 29;
        match self {
            Day::Zero(n) => jan1 + i64::from(n),
            Day::Julian(n) => jan1 + i64::from(n) - 1 + i64::from(leap && n >= 60),
            Day::Month(m, w, d) => {
                // `weekday` has Monday as 0; the rule has Sunday as 0.
                let first = (weekday(year, m, 1) + 1) % 7;
                let mut day = 1 + (7 + d - first) % 7 + 7 * (w - 1);
                while day > days_in_month(year, m) {
                    day -= 7;
                }
                days_from_civil(year, m, day)
            }
        }
    }
}

/// A day of the year and a local time of day on it, in seconds.
type Change = (Day, i32);

/// A POSIX `TZ` rule: standard time, and daylight saving if the zone has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rule {
    /// Seconds ahead of UTC in standard time.
    std: i32,
    /// Seconds ahead of UTC in daylight saving time, with when it starts and ends: the day and
    /// the local time of day in seconds.
    dst: Option<(i32, Change, Change)>,
}

/// Reads `[+-]hh[:mm[:ss]]` from the front of `s`: the seconds and the rest.
fn hms(s: &str) -> Option<(i32, &str)> {
    let (sign, mut rest) = match s.as_bytes().first()? {
        b'-' => (-1, &s[1..]),
        b'+' => (1, &s[1..]),
        _ => (1, s),
    };
    let mut total = 0;
    for (i, unit) in [3600, 60, 1].into_iter().enumerate() {
        if i > 0 {
            match rest.strip_prefix(':') {
                Some(r) => rest = r,
                None => break,
            }
        }
        let len = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let n: i32 = rest[..len].parse().ok().filter(|n| *n < 1000)?;
        total += n * unit;
        rest = &rest[len..];
    }
    Some((sign * total, rest))
}

/// Skips a zone abbreviation: letters, or anything between `<` and `>`.
fn name(s: &str) -> Option<&str> {
    if let Some(r) = s.strip_prefix('<') {
        return r.split_once('>').map(|(_, rest)| rest);
    }
    let len = s
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(s.len());
    (len >= 3).then(|| &s[len..])
}

fn day(s: &str) -> Option<Change> {
    let (date, time) = s.split_once('/').unwrap_or((s, "2"));
    let (secs, rest) = hms(time)?;
    if !rest.is_empty() {
        return None;
    }
    let day = if let Some(m) = date.strip_prefix('M') {
        let mut parts = m.split('.').map(|p| p.parse::<u8>().ok());
        let (m, w, d) = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
            return None;
        }
        Day::Month(m, w, d)
    } else if let Some(j) = date.strip_prefix('J') {
        Day::Julian(j.parse().ok().filter(|n| (1..=365).contains(n))?)
    } else {
        Day::Zero(date.parse().ok().filter(|n| *n <= 365)?)
    };
    Some((day, secs))
}

impl Rule {
    fn parse(text: &str) -> Option<Rule> {
        let (zone, rules) = text.split_once(',').unwrap_or((text, ""));
        // The offset is hours behind UTC: `EST5` is five hours behind.
        let (west, rest) = hms(name(zone)?)?;
        let std = -west;
        if rest.is_empty() {
            return rules.is_empty().then_some(Rule { std, dst: None });
        }
        let rest = name(rest)?;
        let dst = if rest.is_empty() {
            std + 3600
        } else {
            let (west, rest) = hms(rest)?;
            if !rest.is_empty() {
                return None;
            }
            -west
        };
        // Without rules the dates are the implementation's choice: the United States' since 2007.
        let rules = if rules.is_empty() {
            "M3.2.0,M11.1.0"
        } else {
            rules
        };
        let (start, end) = rules.split_once(',')?;
        Some(Rule {
            std,
            dst: Some((dst, day(start)?, day(end)?)),
        })
    }

    fn offset_at(&self, unix: i64) -> i32 {
        let Some((dst, (start_day, start_time), (end_day, end_time))) = self.dst else {
            return self.std;
        };
        let year = Civil::from_unix(unix + i64::from(self.std)).year;
        // Each change is written in the local time in force just before it.
        let start = start_day.days(year) * 86_400 + i64::from(start_time) - i64::from(self.std);
        let end = end_day.days(year) * 86_400 + i64::from(end_time) - i64::from(dst);
        let in_dst = if start <= end {
            (start..end).contains(&unix)
        } else {
            // The southern hemisphere: daylight saving runs over the new year.
            !(end..start).contains(&unix)
        };
        if in_dst {
            dst
        } else {
            self.std
        }
    }
}

/// A time zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// Each change: when, and the seconds ahead of UTC from then on. In order.
    transitions: Vec<(i64, i32)>,
    /// Before the first change.
    first: i32,
    /// After the last.
    rule: Option<Rule>,
}

fn be(bytes: &[u8]) -> i64 {
    bytes.iter().fold(0i64, |v, b| (v << 8) | i64::from(*b))
}

impl Zone {
    /// UTC.
    #[must_use]
    pub fn utc() -> Zone {
        Zone {
            transitions: Vec::new(),
            first: 0,
            rule: None,
        }
    }

    /// A zone from a POSIX `TZ` string.
    #[must_use]
    pub fn from_rule(text: &str) -> Option<Zone> {
        let rule = Rule::parse(text)?;
        Some(Zone {
            transitions: Vec::new(),
            first: rule.std,
            rule: Some(rule),
        })
    }

    /// A zone from the bytes of a TZif file. `None` if they aren't one.
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Zone> {
        let header = |at: usize| -> Option<(u8, [usize; 6])> {
            let h = data.get(at..at + 44)?;
            if &h[..4] != b"TZif" {
                return None;
            }
            let mut counts = [0usize; 6];
            for (i, c) in counts.iter_mut().enumerate() {
                *c = usize::try_from(be(&h[20 + 4 * i..24 + 4 * i])).ok()?;
            }
            Some((h[4], counts))
        };
        let size = |c: &[usize; 6], time: usize| {
            c[3] * time + c[3] + c[4] * 6 + c[5] + c[2] * (time + 4) + c[1] + c[0]
        };
        let (version, v1) = header(0)?;
        // Version 2 and later repeat everything with 64-bit times after the 32-bit data.
        let (at, counts, time) = if version >= b'2' {
            let at = 44 + size(&v1, 4);
            (at, header(at)?.1, 8)
        } else {
            (0, v1, 4)
        };
        let [_, _, _, timecnt, typecnt, _] = counts;
        let body = data.get(at + 44..at + 44 + size(&counts, time))?;
        let times = &body[..timecnt * time];
        let indexes = &body[timecnt * time..timecnt * time + timecnt];
        let types = &body[timecnt * time + timecnt..][..typecnt * 6];
        let offset = |index: usize| -> Option<i32> {
            let t = types.get(index * 6..index * 6 + 4)?;
            Some(i32::from_be_bytes([t[0], t[1], t[2], t[3]]))
        };
        let mut transitions = Vec::with_capacity(timecnt);
        for i in 0..timecnt {
            let raw = &times[i * time..(i + 1) * time];
            let when = if time == 8 {
                i64::from_be_bytes(raw.try_into().ok()?)
            } else {
                i64::from(i32::from_be_bytes(raw.try_into().ok()?))
            };
            transitions.push((when, offset(usize::from(indexes[i]))?));
        }
        let footer = data.get(at + 44 + size(&counts, time)..).unwrap_or(&[]);
        let rule = std::str::from_utf8(footer)
            .ok()
            .and_then(|f| f.strip_prefix('\n'))
            .and_then(|f| f.split('\n').next())
            .and_then(Rule::parse);
        Some(Zone {
            first: offset(0).or(rule.map(|r| r.std))?,
            transitions,
            rule,
        })
    }

    /// The system's zone: `$TZ` if set (a POSIX string, or a zone's name or file with or without
    /// a leading `:`), else `/etc/localtime`. UTC if that can't be read.
    #[must_use]
    pub fn system() -> Zone {
        let read = |path: &Path| std::fs::read(path).ok().and_then(|d| Zone::parse(&d));
        match std::env::var("TZ") {
            Ok(tz) if !tz.is_empty() => {
                let named = tz.strip_prefix(':').unwrap_or(&tz);
                let path = if named.starts_with('/') {
                    PathBuf::from(named)
                } else {
                    Path::new("/usr/share/zoneinfo").join(named)
                };
                // A name can't climb out of the zone directory.
                let safe = !named.split('/').any(|p| p == "..");
                safe.then(|| read(&path))
                    .flatten()
                    .or_else(|| Zone::from_rule(&tz))
                    .unwrap_or_else(Zone::utc)
            }
            _ => read(Path::new("/etc/localtime")).unwrap_or_else(Zone::utc),
        }
    }

    /// How many seconds local time is ahead of UTC at `unix` seconds since 1970.
    #[must_use]
    pub fn offset_at(&self, unix: i64) -> i32 {
        match self.transitions.last() {
            Some(&(last, offset)) if unix >= last => {
                self.rule.map_or(offset, |r| r.offset_at(unix))
            }
            Some(_) => {
                let after = self.transitions.partition_point(|&(when, _)| when <= unix);
                if after == 0 {
                    self.first
                } else {
                    self.transitions[after - 1].1
                }
            }
            None => self.rule.map_or(self.first, |r| r.offset_at(unix)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(y: i32, mo: u8, d: u8, h: u8, mi: u8) -> i64 {
        Civil {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
            second: 0,
        }
        .to_unix()
    }

    #[test]
    fn a_rule_gives_standard_and_daylight_time() {
        let ny = Zone::from_rule("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // 2026: daylight saving from March 8 02:00 EST (07:00 UTC) to November 1 02:00 EDT (06:00 UTC).
        assert_eq!(ny.offset_at(unix(2026, 3, 8, 6, 59)), -5 * 3600);
        assert_eq!(ny.offset_at(unix(2026, 3, 8, 7, 0)), -4 * 3600);
        assert_eq!(ny.offset_at(unix(2026, 11, 1, 5, 59)), -4 * 3600);
        assert_eq!(ny.offset_at(unix(2026, 11, 1, 6, 0)), -5 * 3600);
        assert_eq!(ny.offset_at(unix(2026, 12, 24, 0, 0)), -5 * 3600);
        // The last Sunday of March and October, changing at 01:00 UTC.
        let berlin = Zone::from_rule("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(berlin.offset_at(unix(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(berlin.offset_at(unix(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(berlin.offset_at(unix(2026, 10, 25, 0, 59)), 7200);
        assert_eq!(berlin.offset_at(unix(2026, 10, 25, 1, 0)), 3600);
        // Daylight saving over the new year, and a half-hour zone with none.
        let sydney = Zone::from_rule("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(sydney.offset_at(unix(2026, 12, 24, 0, 0)), 11 * 3600);
        assert_eq!(sydney.offset_at(unix(2026, 7, 1, 0, 0)), 10 * 3600);
        let kolkata = Zone::from_rule("IST-5:30").unwrap();
        assert_eq!(kolkata.offset_at(0), 19_800);
        assert_eq!(Zone::from_rule("<+03>-3").unwrap().offset_at(0), 3 * 3600);
        assert_eq!(Zone::utc().offset_at(unix(2026, 6, 1, 0, 0)), 0);
        for bad in [
            "",
            "X",
            "EST",
            "EST5EDT,M13.1.0,M11.1.0",
            "EST5EDT,M3.2.0",
            "EST5,M3.2.0,M11.1.0",
        ] {
            assert_eq!(Zone::from_rule(bad), None, "{bad:?}");
        }
    }

    /// A version 2 file: one change, at 1 000 000 000, from an hour ahead to two, and a footer.
    fn tzif(footer: &str) -> Vec<u8> {
        let header = |version: u8, timecnt: u32, typecnt: u32, charcnt: u32| {
            let mut h = b"TZif".to_vec();
            h.push(version);
            h.extend([0; 15]);
            for n in [0, 0, 0, timecnt, typecnt, charcnt] {
                h.extend(n.to_be_bytes());
            }
            h
        };
        let kind = |offset: i32| {
            let mut t = offset.to_be_bytes().to_vec();
            t.extend([0, 0]);
            t
        };
        // The 32-bit part: no changes, one type.
        let mut f = header(b'2', 0, 1, 4);
        f.extend(kind(3600));
        f.extend(b"AAA\0");
        f.extend(header(b'2', 1, 2, 4));
        f.extend(1_000_000_000i64.to_be_bytes());
        f.push(1);
        f.extend(kind(3600));
        f.extend(kind(7200));
        f.extend(b"AAA\0");
        f.extend(format!("\n{footer}\n").bytes());
        f
    }

    #[test]
    fn a_file_gives_its_changes_then_its_footer() {
        let zone = Zone::parse(&tzif("")).unwrap();
        assert_eq!(zone.offset_at(999_999_999), 3600);
        assert_eq!(zone.offset_at(1_000_000_000), 7200);
        assert_eq!(
            zone.offset_at(unix(2026, 7, 1, 0, 0)),
            7200,
            "no footer: the last change stands"
        );
        let ruled = Zone::parse(&tzif("CET-1CEST,M3.5.0,M10.5.0/3")).unwrap();
        assert_eq!(ruled.offset_at(999_999_999), 3600);
        assert_eq!(ruled.offset_at(unix(2026, 7, 1, 0, 0)), 7200);
        assert_eq!(ruled.offset_at(unix(2026, 12, 24, 0, 0)), 3600);
        assert_eq!(Zone::parse(b"not a zone"), None);
        assert_eq!(Zone::parse(&tzif("")[..60]), None, "cut short");
    }

    #[test]
    fn the_hosts_own_zone_file_reads_if_there_is_one() {
        if let Ok(data) = std::fs::read("/usr/share/zoneinfo/Europe/Berlin") {
            let zone = Zone::parse(&data).expect("a zone file");
            assert_eq!(zone.offset_at(unix(2026, 7, 1, 0, 0)), 7200);
            assert_eq!(zone.offset_at(unix(2026, 12, 24, 0, 0)), 3600);
            assert_eq!(zone.offset_at(unix(2000, 7, 1, 0, 0)), 7200);
        }
    }
}
