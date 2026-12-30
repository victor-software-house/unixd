//! Zero-dependency human-friendly duration parsing for daemon and cache
//! configurations.

use std::{error::Error, fmt, time::Duration};

/// Why parsing a configuration duration string failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseDurationError {
    kind: ErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ErrorKind {
    Empty,
    MissingUnit,
    ExpectedInteger,
    InvalidNumber,
    UnknownUnit(String),
    Overflow,
}

impl fmt::Display for ParseDurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::Empty => f.write_str("duration must not be empty"),
            ErrorKind::MissingUnit => f.write_str("duration value is missing a unit"),
            ErrorKind::ExpectedInteger => {
                f.write_str("expected a non-negative integer in duration")
            }
            ErrorKind::InvalidNumber => f.write_str("duration number is out of range"),
            ErrorKind::UnknownUnit(unit) => {
                write!(
                    f,
                    "unknown duration unit `{unit}`; expected d, h, m, s, ms, us, or ns"
                )
            }
            ErrorKind::Overflow => f.write_str("duration overflow"),
        }
    }
}

impl Error for ParseDurationError {}

/// Parses a non-negative duration string such as `30d`, `24h`, `10m`, `5s`,
/// `500ms`, `1h30m`, or `0s`.
///
/// # Errors
///
/// Returns [`ParseDurationError`] if the string is empty, lacks a valid unit,
/// contains a non-numeric amount, or overflows [`Duration`].
pub fn parse(input: &str) -> Result<Duration, ParseDurationError> {
    let mut rest = input.trim();
    if rest.is_empty() {
        return Err(ParseDurationError {
            kind: ErrorKind::Empty,
        });
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|ch: char| !ch.is_ascii_digit())
            .ok_or(ParseDurationError {
                kind: ErrorKind::MissingUnit,
            })?;
        if digits_end == 0 {
            return Err(ParseDurationError {
                kind: ErrorKind::ExpectedInteger,
            });
        }
        let (digits, after_digits) =
            rest.split_at_checked(digits_end)
                .ok_or(ParseDurationError {
                    kind: ErrorKind::InvalidNumber,
                })?;
        #[expect(
            clippy::map_err_ignore,
            reason = "integer parse error is always range overflow after checking ascii digits"
        )]
        let amount: u64 = digits.parse().map_err(|_| ParseDurationError {
            kind: ErrorKind::InvalidNumber,
        })?;
        let unit_end = after_digits
            .find(|ch: char| !ch.is_ascii_alphabetic())
            .unwrap_or(after_digits.len());
        let (unit, tail) = after_digits
            .split_at_checked(unit_end)
            .ok_or(ParseDurationError {
                kind: ErrorKind::MissingUnit,
            })?;
        rest = tail.trim_start();
        let part = parse_part(amount, unit)?;
        total = total.checked_add(part).ok_or(ParseDurationError {
            kind: ErrorKind::Overflow,
        })?;
    }
    Ok(total)
}

fn parse_part(amount: u64, unit: &str) -> Result<Duration, ParseDurationError> {
    let overflow = || ParseDurationError {
        kind: ErrorKind::Overflow,
    };
    match unit {
        "ns" => Ok(Duration::from_nanos(amount)),
        "us" => Ok(Duration::from_micros(amount)),
        "ms" => Ok(Duration::from_millis(amount)),
        "s" => Ok(Duration::from_secs(amount)),
        "m" => Ok(Duration::from_secs(
            amount.checked_mul(60).ok_or_else(overflow)?,
        )),
        "h" => Ok(Duration::from_secs(
            amount.checked_mul(3_600).ok_or_else(overflow)?,
        )),
        "d" => Ok(Duration::from_secs(
            amount.checked_mul(86_400).ok_or_else(overflow)?,
        )),
        other => Err(ParseDurationError {
            kind: ErrorKind::UnknownUnit(other.to_owned()),
        }),
    }
}

/// Serde deserializer for configuration duration strings parsed by [`parse`].
///
/// # Errors
///
/// Fails with a serde custom error if the value is not a string or fails
/// [`parse`].
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::{Deserialize as _, de::Error as DeError};

    let text = String::deserialize(deserializer)?;
    parse(&text).map_err(DeError::custom)
}
