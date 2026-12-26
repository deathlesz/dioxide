//! Calendar parsing shared by providers that report usage reset instants.

/// Parse a fixed-width `YYYY-MM-DDTHH:MM:SS[.fff]` instant to Unix seconds.
///
/// `numeric_offsets` selects the accepted suffix syntax: `false` requires a
/// trailing uppercase `Z`, while `true` also accepts lowercase `z` and an
/// explicit `+HH:MM` / `-HH:MM` offset that is converted to UTC.
pub fn parse_utc_instant(value: &str, numeric_offsets: bool) -> Option<u64> {
    let value = value.trim();
    let (body, offset_seconds) = parse_offset(value, numeric_offsets)?;
    let (date, time) = body.split_once('T')?;
    let mut date_parts = date.split('-');
    let year = parse_digits(date_parts.next()?, 4)?;
    let month = parse_digits(date_parts.next()?, 2)?;
    let day = parse_digits(date_parts.next()?, 2)?;

    if date_parts.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }

    let (clock, fraction) = match time.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (time, None),
    };
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    let mut time_parts = clock.split(':');
    let hour = parse_digits(time_parts.next()?, 2)?;
    let minute = parse_digits(time_parts.next()?, 2)?;
    let second = parse_digits(time_parts.next()?, 2)?;

    if time_parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let utc = seconds.checked_sub(offset_seconds)?;

    u64::try_from(utc).ok()
}

fn parse_digits(value: &str, width: usize) -> Option<i64> {
    if value.len() != width || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    value.parse().ok()
}

/// Split an instant into its local date-time body and the offset in seconds
/// east of UTC.
fn parse_offset(value: &str, numeric_offsets: bool) -> Option<(&str, i64)> {
    if let Some(body) = value.strip_suffix('Z') {
        return Some((body, 0));
    }
    if !numeric_offsets {
        return None;
    }
    if let Some(body) = value.strip_suffix('z') {
        return Some((body, 0));
    }

    if value.len() < 6 || !value.is_char_boundary(value.len() - 6) {
        return None;
    }

    let (body, offset) = value.split_at(value.len() - 6);
    let sign = match offset.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = offset[1..].split_once(':')?;
    let hours = parse_digits(hours, 2)?;
    let minutes = parse_digits(minutes, 2)?;

    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return None;
    }

    Some((body, sign * (hours * 3_600 + minutes * 60)))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}
