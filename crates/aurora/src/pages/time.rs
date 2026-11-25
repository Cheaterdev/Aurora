//! Times in pages: UTC text on the server; the script rewrites it to local time.

/// `2026-11-20 14:03 UTC` for unix milliseconds.
pub fn utc_text(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60
    )
}

/// `3 hours ago`, `just now`, `in the future` for a time before or after `now`.
pub fn ago(now: i64, then: i64) -> String {
    let secs = (now - then).div_euclid(1000);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs {
        i64::MIN..=-61 => "in the future".to_string(),
        -60..=59 => "just now".to_string(),
        60..=3599 => plural(secs / 60, "minute"),
        3600..=86_399 => plural(secs / 3600, "hour"),
        _ => plural(secs / 86_400, "day"),
    }
}

/// A time as `3 hours ago` with the exact UTC time in `title`; the script
/// replaces the title with the viewer's local time (`data-ts`).
pub fn when_tag(then: i64) -> maud::Markup {
    maud::html! {
        time.when datetime=(utc_iso(then)) title=(utc_text(then)) data-ts=(then) {
            (ago(aurora_store::now_millis(), then))
        }
    }
}

/// `2026-11-20T14:03:00Z`, for the `datetime` attribute.
pub fn utc_iso(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to (year, month, day); proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::utc_text;

    #[test]
    fn formats_known_instants() {
        assert_eq!(utc_text(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_text(1_000_000_000_000), "2001-09-09 01:46 UTC");
        assert_eq!(utc_text(1_709_164_800_000), "2024-02-29 00:00 UTC");
        assert_eq!(utc_text(-1), "1969-12-31 23:59 UTC");
    }
}
