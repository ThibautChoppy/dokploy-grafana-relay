//! RFC 3339 timestamps as the engine writes them (`2026-12-02T21:55:01.123456789Z`, or with a numeric offset).

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Whole seconds since the Unix epoch and the nanoseconds after them. The engine's "unset" value,
/// `0001-01-01T00:00:00Z`, and anything malformed give `None`.
pub fn unix_parts(timestamp: &str) -> Option<(i64, u32)> {
    let (date, rest) = timestamp.split_once('T')?;
    let mut parts = date.splitn(3, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let (clock, offset) = match rest.strip_suffix('Z') {
        Some(clock) => (clock, 0),
        None => {
            let (clock, zone) = rest.split_at(rest.rfind(['+', '-'])?);
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let (hours, minutes) = zone[1..].split_once(':')?;
            (
                clock,
                sign * (hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60),
            )
        }
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    if fraction.is_empty() || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut clock = whole.splitn(3, ':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset;
    // Nine digits are nanoseconds: a longer fraction is cut, a shorter one padded.
    let nanos: u32 = format!("{fraction:0<9}")[..9].parse().ok()?;
    (seconds > 0).then_some((seconds, nanos))
}

/// Unix seconds, with the fraction.
pub fn unix_seconds(timestamp: &str) -> Option<f64> {
    unix_parts(timestamp).map(|(seconds, nanos)| seconds as f64 + f64::from(nanos) / 1e9)
}

/// Unix nanoseconds, exactly.
pub fn unix_nanos(timestamp: &str) -> Option<i64> {
    unix_parts(timestamp).map(|(seconds, nanos)| seconds * 1_000_000_000 + i64::from(nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds() {
        assert_eq!(unix_seconds("1970-01-01T00:00:01Z"), Some(1.0));
        assert_eq!(unix_seconds("2026-12-02T21:55:01Z"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2026-12-02T21:55:01.5Z"), Some(1_796_248_501.5));
        assert_eq!(unix_seconds("2026-12-02T22:55:01+01:00"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2026-12-02T16:55:01-05:00"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2024-02-29T12:00:00Z"), Some(1_709_208_000.0));
        let nanos = unix_seconds("2024-02-29T12:00:00.123456789Z").expect("nanoseconds");
        assert!((nanos - 1_709_208_000.123_456_8).abs() < 1e-3, "{nanos}");
    }

    #[test]
    fn nanoseconds_are_exact() {
        assert_eq!(
            unix_nanos("2024-02-29T12:00:00.123456789Z"),
            Some(1_709_208_000_123_456_789)
        );
        assert_eq!(unix_nanos("2024-02-29T12:00:00.5Z"), Some(1_709_208_000_500_000_000));
        assert_eq!(unix_nanos("2024-02-29T12:00:00Z"), Some(1_709_208_000_000_000_000));
        // Past nine digits the fraction is cut, not rounded.
        assert_eq!(
            unix_nanos("2024-02-29T12:00:00.1234567899Z"),
            Some(1_709_208_000_123_456_789)
        );
    }

    #[test]
    fn unset_malformed_or_impossible() {
        for bad in [
            "0001-01-01T00:00:00Z",
            "",
            "yesterday",
            "2026-13-02T00:00:00Z",
            "2026-12-02T25:00:00Z",
            "2026-12-02T21:55:01.Z",
            "2026-12-02T21:55:01.5x",
        ] {
            assert_eq!(unix_seconds(bad), None, "{bad}");
            assert_eq!(unix_nanos(bad), None, "{bad}");
        }
    }
}
