//! Calendar events as `OnCalendar=` writes them (`systemd.time(7)`, "Calendar Events"), and when
//! one next elapses. No I/O and no clock: the caller says what time it is.
//!
//! An event is `[weekdays] [year-month-day] [hour:minute[:second]] [UTC]`. Each number is `*`, a
//! value, a range `a..b`, any of those with a step `/n`, or a comma-separated list of them.
//! Weekdays are English names, in lists and ranges (`Mon..Fri`, `Sat,Sun`). The shorthands
//! `minutely`, `hourly`, `daily`, `weekly`, `monthly`, `quarterly`, `semiannually` and `yearly`
//! (with `annually`) stand for their events.
//!
//! What is not read, each refused with an error that says so: time zones other than `UTC`
//! (the event's times are wall-clock times, and which wall clock is the caller's business: see
//! [`Calendar::utc`]), days counted from the end of the month (`~`), fractions of a second, and
//! years before 1970.

use std::fmt;

/// A wall-clock time: no zone, no leap seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Civil {
    pub year: i32,
    /// 1 to 12.
    pub month: u8,
    /// 1 to 31.
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Days from 1970-01-01 to the given date in the proleptic Gregorian calendar.
#[must_use]
pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days in a month of a year.
#[must_use]
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

/// The weekday of a date: 0 is Monday, 6 is Sunday.
#[must_use]
pub fn weekday(year: i32, month: u8, day: u8) -> u8 {
    // 1970-01-01 was a Thursday.
    u8::try_from((days_from_civil(year, month, day) + 3).rem_euclid(7)).unwrap_or(0)
}

impl Civil {
    /// The time as seconds since 1970-01-01 00:00:00, reading it as UTC.
    #[must_use]
    pub fn to_unix(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// The UTC wall-clock time of seconds since 1970-01-01 00:00:00.
    #[must_use]
    pub fn from_unix(secs: i64) -> Civil {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let n = |v: i64| u8::try_from(v).unwrap_or(0);
        Civil {
            year: i32::try_from(year).unwrap_or(i32::MAX),
            month: n(month),
            day: n(day),
            hour: n(rem / 3_600),
            minute: n(rem % 3_600 / 60),
            second: n(rem % 60),
        }
    }
}

/// Why a calendar event didn't parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarError(pub String);

impl fmt::Display for CalendarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid calendar event: {}", self.0)
    }
}

impl std::error::Error for CalendarError {}

fn err<T>(m: impl Into<String>) -> Result<T, CalendarError> {
    Err(CalendarError(m.into()))
}

/// One number of an event: the values it matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// `None` for `*`: every value.
    parts: Option<Vec<Part>>,
}

/// `start`, `start..stop`, either with `/step`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    start: u32,
    /// Where a range or a stepped value stops, inclusive.
    stop: u32,
    /// 0 when there is no step and no range: the one value.
    step: u32,
}

impl Field {
    const ANY: Field = Field { parts: None };

    fn one(v: u32) -> Field {
        Field {
            parts: Some(vec![Part {
                start: v,
                stop: v,
                step: 0,
            }]),
        }
    }

    fn parse(text: &str, min: u32, max: u32, what: &str) -> Result<Field, CalendarError> {
        if text.contains('~') {
            return err("days counted from the end of the month ('~') are not read");
        }
        let mut parts = Vec::new();
        for item in text.split(',') {
            let (range, step) = match item.split_once('/') {
                Some((r, s)) => {
                    let step: u32 = s
                        .parse()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| CalendarError(format!("bad step in {what} '{item}'")))?;
                    (r, Some(step))
                }
                None => (item, None),
            };
            let num = |s: &str| -> Result<u32, CalendarError> {
                if s.contains('.') {
                    return err("fractions of a second are not read");
                }
                s.parse::<u32>()
                    .ok()
                    .filter(|v| (min..=max).contains(v))
                    .ok_or_else(|| CalendarError(format!("bad {what} '{s}'")))
            };
            let part = if range == "*" {
                match step {
                    // A bare `*` among other values still means every value.
                    None => return Ok(Field::ANY),
                    Some(step) => Part {
                        start: min,
                        stop: max,
                        step,
                    },
                }
            } else if let Some((a, b)) = range.split_once("..") {
                let (start, stop) = (num(a)?, num(b)?);
                if stop < start {
                    return err(format!("{what} range '{range}' runs backwards"));
                }
                Part {
                    start,
                    stop,
                    step: step.unwrap_or(1),
                }
            } else {
                let start = num(range)?;
                match step {
                    Some(step) => Part {
                        start,
                        stop: max,
                        step,
                    },
                    None => Part {
                        start,
                        stop: start,
                        step: 0,
                    },
                }
            };
            parts.push(part);
        }
        Ok(Field { parts: Some(parts) })
    }

    fn matches(&self, v: u32) -> bool {
        self.parts.as_ref().is_none_or(|parts| {
            parts.iter().any(|p| {
                v >= p.start && v <= p.stop && (p.step == 0 || (v - p.start) % p.step == 0)
            })
        })
    }

    /// The smallest matching value from `from` up to `max`.
    fn next(&self, from: u32, max: u32) -> Option<u32> {
        (from..=max).find(|&v| self.matches(v))
    }
}

/// A parsed calendar event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Calendar {
    /// Bit 0 is Monday, bit 6 Sunday. All set when no weekday is named.
    weekdays: u8,
    year: Field,
    month: Field,
    day: Field,
    hour: Field,
    minute: Field,
    second: Field,
    /// The event ended in `UTC`: its times are UTC whatever the system's zone. Otherwise they are
    /// the system's local time, which the caller converts to and from.
    pub utc: bool,
}

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const FULL: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];
/// The last year an event is looked for in.
const LAST_YEAR: i32 = 2199;

fn day_index(name: &str) -> Option<u8> {
    let n = name.to_ascii_lowercase();
    (0u8..7).find(|&i| DAYS[usize::from(i)] == n || FULL[usize::from(i)] == n)
}

fn parse_weekdays(text: &str) -> Result<u8, CalendarError> {
    let mut mask = 0u8;
    for item in text.split(',').filter(|s| !s.is_empty()) {
        let bad = || CalendarError(format!("bad weekday '{item}'"));
        match item.split_once("..") {
            Some((a, b)) => {
                let (a, b) = (day_index(a).ok_or_else(bad)?, day_index(b).ok_or_else(bad)?);
                if b < a {
                    return err(format!("weekday range '{item}' runs backwards"));
                }
                for d in a..=b {
                    mask |= 1 << d;
                }
            }
            None => mask |= 1 << day_index(item).ok_or_else(bad)?,
        }
    }
    if mask == 0 {
        return err("no weekday named");
    }
    Ok(mask)
}

impl Calendar {
    /// Parses a calendar event.
    ///
    /// # Errors
    ///
    /// A [`CalendarError`] for anything `systemd.time(7)` doesn't describe, and for the forms the
    /// module's documentation lists as not read.
    pub fn parse(text: &str) -> Result<Calendar, CalendarError> {
        let mut words: Vec<&str> = text.split_whitespace().collect();
        let utc = words.last().is_some_and(|w| w.eq_ignore_ascii_case("UTC"));
        if utc {
            words.pop();
        }
        if let [word] = words.as_slice() {
            let shorthand = match word.to_ascii_lowercase().as_str() {
                "minutely" => Some("*-*-* *:*:00"),
                "hourly" => Some("*-*-* *:00:00"),
                "daily" => Some("*-*-* 00:00:00"),
                "weekly" => Some("Mon *-*-* 00:00:00"),
                "monthly" => Some("*-*-01 00:00:00"),
                "quarterly" => Some("*-01,04,07,10-01 00:00:00"),
                "semiannually" => Some("*-01,07-01 00:00:00"),
                "yearly" | "annually" => Some("*-01-01 00:00:00"),
                _ => None,
            };
            if let Some(event) = shorthand {
                words = event.split_whitespace().collect();
            }
        }
        if words.is_empty() {
            return err("empty");
        }
        let mut cal = Calendar {
            weekdays: 0x7f,
            year: Field::ANY,
            month: Field::ANY,
            day: Field::ANY,
            hour: Field::one(0),
            minute: Field::one(0),
            second: Field::one(0),
            utc,
        };
        let mut words = words.into_iter().peekable();
        if let Some(w) = words.peek() {
            if w.starts_with(|c: char| c.is_ascii_alphabetic()) {
                cal.weekdays = parse_weekdays(w)?;
                words.next();
            }
        }
        if let Some(w) = words.peek() {
            if w.contains('-') || (!w.contains(':') && *w == "*") {
                let fields: Vec<&str> = w.split('-').collect();
                let (y, m, d) = match fields.as_slice() {
                    [y, m, d] => (Some(*y), *m, *d),
                    [m, d] => (None, *m, *d),
                    _ => return err(format!("bad date '{w}'")),
                };
                if let Some(y) = y {
                    cal.year =
                        Field::parse(y, 1970, u32::try_from(LAST_YEAR).unwrap_or(2199), "year")?;
                }
                cal.month = Field::parse(m, 1, 12, "month")?;
                cal.day = Field::parse(d, 1, 31, "day")?;
                words.next();
            }
        }
        if let Some(w) = words.next() {
            let fields: Vec<&str> = w.split(':').collect();
            let (h, m, s) = match fields.as_slice() {
                [h, m, s] => (*h, *m, Some(*s)),
                [h, m] => (*h, *m, None),
                _ => return err(format!("bad time '{w}'")),
            };
            cal.hour = Field::parse(h, 0, 23, "hour")?;
            cal.minute = Field::parse(m, 0, 59, "minute")?;
            if let Some(s) = s {
                cal.second = Field::parse(s, 0, 59, "second")?;
            }
        }
        if let Some(extra) = words.next() {
            return err(format!(
                "'{extra}' is not read (time zones other than UTC are not)"
            ));
        }
        Ok(cal)
    }

    /// The first time strictly after `after` the event matches, in the same wall clock as
    /// `after`. `None` when there is none up to the year 2199.
    #[must_use]
    pub fn next_after(&self, after: Civil) -> Option<Civil> {
        // The first candidate is one second later; fields then only ever move forward.
        let start = Civil::from_unix(after.to_unix() + 1);
        let mut year = start.year.max(1970);
        while year <= LAST_YEAR {
            let y = self
                .year
                .next(u32::try_from(year).ok()?, u32::try_from(LAST_YEAR).ok()?)?;
            let y = i32::try_from(y).ok()?;
            let same_year = y == start.year;
            let first_month = if same_year { u32::from(start.month) } else { 1 };
            for month in first_month..=12 {
                if !self.month.matches(month) {
                    continue;
                }
                let m = u8::try_from(month).ok()?;
                let same_month = same_year && m == start.month;
                let first_day = if same_month { u32::from(start.day) } else { 1 };
                for day in first_day..=u32::from(days_in_month(y, m)) {
                    let d = u8::try_from(day).ok()?;
                    if !self.day.matches(day) || self.weekdays & (1 << weekday(y, m, d)) == 0 {
                        continue;
                    }
                    let from = if same_month && d == start.day {
                        (start.hour, start.minute, start.second)
                    } else {
                        (0, 0, 0)
                    };
                    if let Some((hour, minute, second)) = self.time_from(from) {
                        return Some(Civil {
                            year: y,
                            month: m,
                            day: d,
                            hour,
                            minute,
                            second,
                        });
                    }
                }
            }
            year = y + 1;
        }
        None
    }

    /// The first matching time of day at or after `from`.
    fn time_from(&self, from: (u8, u8, u8)) -> Option<(u8, u8, u8)> {
        let n = |v: u32| u8::try_from(v).ok();
        let (fh, fm, fs) = (u32::from(from.0), u32::from(from.1), u32::from(from.2));
        let mut hour = self.hour.next(fh, 23)?;
        loop {
            let min_from = if hour == fh { fm } else { 0 };
            let mut minute = self.minute.next(min_from, 59);
            while let Some(m) = minute {
                let sec_from = if hour == fh && m == fm { fs } else { 0 };
                if let Some(s) = self.second.next(sec_from, 59) {
                    return Some((n(hour)?, n(m)?, n(s)?));
                }
                minute = self.minute.next(m + 1, 59);
            }
            hour = self.hour.next(hour + 1, 23)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Civil {
        let n: Vec<i32> = s
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap())
            .collect();
        let b = |i: usize| u8::try_from(n[i]).unwrap();
        Civil {
            year: n[0],
            month: b(1),
            day: b(2),
            hour: b(3),
            minute: b(4),
            second: b(5),
        }
    }

    fn next(event: &str, after: &str) -> Option<Civil> {
        Calendar::parse(event).unwrap().next_after(at(after))
    }

    #[test]
    fn dates_convert_both_ways() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(weekday(1970, 1, 1), 3, "a Thursday");
        assert_eq!(weekday(2026, 12, 24), 3, "a Thursday");
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        for s in [
            "1970-01-01 00:00:00",
            "2024-02-29 23:59:59",
            "2199-12-31 12:00:00",
        ] {
            assert_eq!(Civil::from_unix(at(s).to_unix()), at(s));
        }
        assert_eq!(at("2026-12-24 00:00:00").to_unix(), 1_798_070_400);
    }

    #[test]
    fn the_shorthands_are_their_events() {
        let after = "2026-12-24 10:30:15";
        assert_eq!(next("minutely", after), Some(at("2026-12-24 10:31:00")));
        assert_eq!(next("hourly", after), Some(at("2026-12-24 11:00:00")));
        assert_eq!(next("daily", after), Some(at("2026-12-25 00:00:00")));
        assert_eq!(
            next("weekly", after),
            Some(at("2026-12-28 00:00:00")),
            "a Monday"
        );
        assert_eq!(next("monthly", after), Some(at("2027-01-01 00:00:00")));
        assert_eq!(
            next("quarterly", "2026-02-01 00:00:00"),
            Some(at("2026-04-01 00:00:00"))
        );
        assert_eq!(next("semiannually", after), Some(at("2027-01-01 00:00:00")));
        assert_eq!(next("yearly", after), Some(at("2027-01-01 00:00:00")));
        assert_eq!(Calendar::parse("annually"), Calendar::parse("yearly"));
    }

    #[test]
    fn an_event_elapses_strictly_after_now() {
        assert_eq!(
            next("*-*-* 07:30", "2026-12-24 07:29:59"),
            Some(at("2026-12-24 07:30:00"))
        );
        assert_eq!(
            next("*-*-* 07:30", "2026-12-24 07:30:00"),
            Some(at("2026-12-25 07:30:00"))
        );
        assert_eq!(
            next("07:30", "2026-12-31 08:00:00"),
            Some(at("2027-01-01 07:30:00"))
        );
    }

    #[test]
    fn weekdays_lists_ranges_and_steps() {
        // 2026-12-24 is a Thursday.
        let after = "2026-12-24 12:00:00";
        assert_eq!(
            next("Mon..Fri 09:00", after),
            Some(at("2026-12-25 09:00:00"))
        );
        assert_eq!(
            next("Sat,Sun 09:00", after),
            Some(at("2026-12-26 09:00:00"))
        );
        assert_eq!(next("Sunday", after), Some(at("2026-12-27 00:00:00")));
        assert_eq!(
            next("*-*-* *:00/15:00", after),
            Some(at("2026-12-24 12:15:00"))
        );
        assert_eq!(
            next("*-*-* 08..17/4:00", after),
            Some(at("2026-12-24 16:00:00"))
        );
        assert_eq!(
            next("*:0/20", "2026-12-24 12:40:00"),
            Some(at("2026-12-24 13:00:00"))
        );
        assert_eq!(
            next("*-*-1,15 06:00", after),
            Some(at("2027-01-01 06:00:00"))
        );
        assert_eq!(next("01-01", after), Some(at("2027-01-01 00:00:00")));
        assert_eq!(
            next("*-*-* 12:00:30", after),
            Some(at("2026-12-24 12:00:30"))
        );
        // A Friday the 13th: both the weekday and the date have to match.
        assert_eq!(next("Fri *-*-13", after), Some(at("2027-08-13 00:00:00")));
    }

    #[test]
    fn short_months_and_leap_days() {
        assert_eq!(
            next("*-*-31 00:00", "2026-01-31 00:00:00"),
            Some(at("2026-03-31 00:00:00"))
        );
        assert_eq!(
            next("*-02-29", "2026-12-24 00:00:00"),
            Some(at("2028-02-29 00:00:00"))
        );
        assert_eq!(
            next("2026-06-01", "2026-12-24 00:00:00"),
            None,
            "already past"
        );
        assert_eq!(
            next("2030-06-01 10:00", "2026-12-24 00:00:00"),
            Some(at("2030-06-01 10:00:00"))
        );
        assert_eq!(next("*-02-30", "2026-12-24 00:00:00"), None, "never");
    }

    #[test]
    fn utc_is_noted_and_the_rest_refused() {
        assert!(Calendar::parse("daily UTC").unwrap().utc);
        assert!(Calendar::parse("*-*-* 03:00 UTC").unwrap().utc);
        assert!(!Calendar::parse("*-*-* 03:00").unwrap().utc);
        for bad in [
            "",
            "sometimes",
            "*-*-* 25:00",
            "*-13-01",
            "*-*-* 10:00 Europe/Berlin",
            "*-02~01",
            "*-*-* 10:00:00.5",
            "Fri..Mon",
            "*-*-* 10..8:00",
            "*-*-* */0:00",
            "1969-01-01",
            "1:2:3:4",
        ] {
            assert!(Calendar::parse(bad).is_err(), "{bad:?} should not parse");
        }
        assert_eq!(
            Calendar::parse("*-*-* 10:00 Europe/Berlin").unwrap_err().to_string(),
            "invalid calendar event: 'Europe/Berlin' is not read (time zones other than UTC are not)"
        );
    }
}
