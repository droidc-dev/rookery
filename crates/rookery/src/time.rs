//! Time spans as unit files write them (`systemd.time(7)`): `5s`, `1min 30s`, `100ms`, `2h`,
//! `1.5s`, a bare number of seconds, or `infinity`.

use std::fmt;
use std::time::Duration;

/// A parsed time span. `None` means `infinity`: no limit.
pub type Span = Option<Duration>;

/// Why a time span didn't parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanError(pub String);

impl fmt::Display for SpanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid time span '{}'", self.0)
    }
}

impl std::error::Error for SpanError {}

/// Units and their length in microseconds, longest names first where one is a prefix of another.
const UNITS: &[(&str, u64)] = &[
    ("usec", 1),
    ("us", 1),
    ("µs", 1),
    ("μs", 1),
    ("msec", 1_000),
    ("ms", 1_000),
    ("seconds", 1_000_000),
    ("second", 1_000_000),
    ("sec", 1_000_000),
    ("s", 1_000_000),
    ("minutes", 60_000_000),
    ("minute", 60_000_000),
    ("min", 60_000_000),
    ("months", 2_629_800_000_000),
    ("month", 2_629_800_000_000),
    ("M", 2_629_800_000_000),
    ("m", 60_000_000),
    ("hours", 3_600_000_000),
    ("hour", 3_600_000_000),
    ("hr", 3_600_000_000),
    ("h", 3_600_000_000),
    ("days", 86_400_000_000),
    ("day", 86_400_000_000),
    ("d", 86_400_000_000),
    ("weeks", 604_800_000_000),
    ("week", 604_800_000_000),
    ("w", 604_800_000_000),
    ("years", 31_557_600_000_000),
    ("year", 31_557_600_000_000),
    ("y", 31_557_600_000_000),
];

/// Parses a time span with seconds as the unit of a bare number, as most settings use.
///
/// # Errors
///
/// A [`SpanError`] for anything but numbers with known units, or one that overflows.
pub fn parse(value: &str) -> Result<Span, SpanError> {
    parse_with_default(value, 1_000_000)
}

/// Parses a time span whose bare numbers are in microseconds (`EXTEND_TIMEOUT_USEC=` and the other
/// `*_USEC` values of `sd_notify(3)`).
///
/// # Errors
///
/// As [`parse`].
pub fn parse_usec(value: &str) -> Result<Span, SpanError> {
    parse_with_default(value, 1)
}

fn parse_with_default(value: &str, default_unit: u64) -> Result<Span, SpanError> {
    let err = || SpanError(value.to_string());
    let text = value.trim();
    if text == "infinity" {
        return Ok(None);
    }
    if text.is_empty() {
        return Err(err());
    }
    let mut total: u128 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number = &rest[..number_len];
        if number.is_empty() || number.matches('.').count() > 1 {
            return Err(err());
        }
        rest = rest[number_len..].trim_start();
        let unit_len = rest
            .find(|c: char| c.is_whitespace() || c.is_ascii_digit())
            .unwrap_or(rest.len());
        let unit = &rest[..unit_len];
        let per = if unit.is_empty() {
            default_unit
        } else {
            UNITS
                .iter()
                .find(|(name, _)| *name == unit)
                .map(|(_, us)| *us)
                .ok_or_else(err)?
        };
        rest = rest[unit_len..].trim_start();
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let whole: u128 = if whole.is_empty() {
            0
        } else {
            whole.parse().map_err(|_| err())?
        };
        let mut part = whole * u128::from(per);
        // Each fractional digit is a tenth of the one before, down to a microsecond.
        let mut scale = u128::from(per);
        for digit in fraction.chars() {
            scale /= 10;
            part += u128::from(digit.to_digit(10).ok_or_else(err)?) * scale;
        }
        total = total.checked_add(part).ok_or_else(err)?;
    }
    let micros = u64::try_from(total).map_err(|_| err())?;
    Ok(Some(Duration::from_micros(micros)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Duration {
        parse(v).unwrap().unwrap()
    }

    #[test]
    fn units_and_combinations() {
        assert_eq!(s("5"), Duration::from_secs(5));
        assert_eq!(s("5s"), Duration::from_secs(5));
        assert_eq!(s("100ms"), Duration::from_millis(100));
        assert_eq!(s("1min 30s"), Duration::from_secs(90));
        assert_eq!(s("1min30s"), Duration::from_secs(90));
        assert_eq!(s("2h"), Duration::from_secs(7200));
        assert_eq!(s("1d"), Duration::from_secs(86_400));
        assert_eq!(s("1w"), Duration::from_secs(604_800));
        assert_eq!(s("3m"), Duration::from_secs(180));
        assert_eq!(s("1M"), Duration::from_micros(2_629_800_000_000));
        assert_eq!(s("1y"), Duration::from_micros(31_557_600_000_000));
        assert_eq!(s("2 minutes"), Duration::from_secs(120));
        assert_eq!(s("1.5s"), Duration::from_millis(1500));
        assert_eq!(s(".5s"), Duration::from_millis(500));
        assert_eq!(s("1.25"), Duration::from_millis(1250));
        assert_eq!(s("10us"), Duration::from_micros(10));
        assert_eq!(s("  7sec "), Duration::from_secs(7));
        assert_eq!(s("0"), Duration::ZERO);
    }

    #[test]
    fn infinity_and_errors() {
        assert_eq!(parse("infinity").unwrap(), None);
        for bad in [
            "",
            "5 parsecs",
            "1..5s",
            "s",
            "-1s",
            "99999999999999999999y",
        ] {
            assert_eq!(parse(bad), Err(SpanError(bad.into())), "{bad}");
        }
        assert_eq!(SpanError("x".into()).to_string(), "invalid time span 'x'");
    }

    #[test]
    fn microsecond_default() {
        assert_eq!(
            parse_usec("1500").unwrap(),
            Some(Duration::from_micros(1500))
        );
        assert_eq!(parse_usec("2s").unwrap(), Some(Duration::from_secs(2)));
    }
}
