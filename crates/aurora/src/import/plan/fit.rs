//! Making source values fit Aurora: times, text limits and nesting depth.

use std::collections::{BTreeMap, BTreeSet};

/// Ends a text that was cut.
pub const CUT_MARKER: &str = "\n[cut by the importer]";

/// `text` cut to `max` characters, the marker included; `None` if it fits.
pub fn cut(text: &str, max: usize, marker: &str) -> Option<String> {
    if text.chars().count() <= max {
        return None;
    }
    let keep = max.saturating_sub(marker.chars().count());
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(marker);
    Some(out)
}

/// Howard Hinnant's date algorithms, proleptic Gregorian, day 0 = 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Unix milliseconds of `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`.
pub fn millis(text: &str) -> Option<i64> {
    let number = |from: usize, len: usize| -> Option<i64> {
        let part = text.get(from..from + len)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 2)?, number(8, 2)?);
    let (hour, minute, second) = (number(11, 2)?, number(14, 2)?, number(17, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let mut rest = text.get(19..)?;
    let mut fraction = 0;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let first: String = after[..digits]
            .chars()
            .chain("000".chars())
            .take(3)
            .collect();
        fraction = first.parse().ok()?;
        rest = &after[digits..];
    }
    let offset = match rest {
        "Z" => 0,
        _ => {
            let sign = match rest.get(..1)? {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            let hours: i64 = rest.get(1..3)?.parse().ok()?;
            let minutes: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (hours * 60 + minutes)
        }
    };
    let minutes = (days_from_civil(year, month, day) * 24 + hour) * 60 + minute - offset;
    Some((minutes * 60 + second) * 1000 + fraction)
}

/// The UTC timestamp of `millis`, as the source writes them.
pub fn timestamp(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let of_day = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
        millis.rem_euclid(1000)
    )
}

/// Parents changed so that no chain is longer than `levels`: whatever lies
/// deeper is hung on its ancestor one level above the limit. Parents missing
/// from the map and loops are cut. Returns the ids whose parent changed.
pub fn flatten(parents: &mut BTreeMap<i64, Option<i64>>, levels: usize) -> BTreeSet<i64> {
    let mut changed = BTreeSet::new();
    let ids: Vec<i64> = parents.keys().copied().collect();
    for &id in &ids {
        let mut seen = BTreeSet::from([id]);
        let mut at = id;
        while let Some(Some(above)) = parents.get(&at).copied() {
            if !parents.contains_key(&above) || !seen.insert(above) {
                parents.insert(at, None);
                changed.insert(at);
                break;
            }
            at = above;
        }
    }
    let original = parents.clone();
    for &id in &ids {
        // From the top-level ancestor down to the object itself.
        let mut chain = vec![id];
        let mut at = id;
        while let Some(Some(above)) = original.get(&at) {
            at = *above;
            chain.push(at);
        }
        chain.reverse();
        if chain.len() > levels && levels >= 2 {
            parents.insert(id, Some(chain[levels - 2]));
            changed.insert(id);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse_and_print() {
        assert_eq!(millis("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(millis("2030-03-01T12:34:56.789Z"), Some(1_898_598_896_789));
        assert_eq!(
            millis("2030-03-01T14:34:56.789123+02:00"),
            Some(1_898_598_896_789)
        );
        assert_eq!(timestamp(1_898_598_896_789), "2030-03-01T12:34:56.789Z");
        assert_eq!(millis("2030-03-01"), None);
        assert_eq!(millis("not a time at all, no"), None);
    }

    #[test]
    fn cuts_keep_the_limit() {
        assert_eq!(cut("abc", 3, CUT_MARKER), None);
        let cut = cut(&"é".repeat(100), 40, CUT_MARKER).unwrap();
        assert_eq!(cut.chars().count(), 40);
        assert!(cut.ends_with(CUT_MARKER));
    }

    #[test]
    fn deep_chains_and_loops_are_flattened() {
        let mut parents: BTreeMap<i64, Option<i64>> =
            (1..=6).map(|n| (n, (n > 1).then(|| n - 1))).collect();
        parents.insert(7, Some(99));
        parents.insert(8, Some(9));
        parents.insert(9, Some(8));
        let changed = flatten(&mut parents, 3);
        assert_eq!(parents[&3], Some(2));
        for deep in 4..=6 {
            assert_eq!(parents[&deep], Some(2));
        }
        assert_eq!(parents[&7], None);
        assert!(parents[&8].is_none() || parents[&9].is_none());
        assert!(changed.contains(&4) && !changed.contains(&3));
    }
}
