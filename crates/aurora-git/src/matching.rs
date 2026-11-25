//! Finding card keys (`TRK-25`) in free text.

/// The most keys taken from one event, so one odd message cannot fan out.
pub const MAX_KEYS: usize = 20;

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// A card key: letters and digits starting with a letter, a hyphen and a
/// number, standing alone (not inside a longer word such as `XTRK-1` or
/// `TRK-1a`). The project part is upper-cased, so `trk-25` finds `TRK-25`.
/// Each key is listed once, in the order first seen.
pub fn find_keys(texts: &[&str]) -> Vec<(String, i64)> {
    let mut found: Vec<(String, i64)> = Vec::new();
    for text in texts {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if !bytes[i].is_ascii_alphanumeric() {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let word_start = start == 0 || !is_word(bytes[start - 1]);
            if !word_start || !bytes[start].is_ascii_alphabetic() || bytes.get(i) != Some(&b'-') {
                continue;
            }
            let digits_start = i + 1;
            let mut end = digits_start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let word_end = end == bytes.len() || !is_word(bytes[end]);
            if end > digits_start
                && word_end
                && let Ok(number) = text[digits_start..end].parse::<i64>()
                && number > 0
            {
                let key = (text[start..i].to_ascii_uppercase(), number);
                if !found.contains(&key) && found.len() < MAX_KEYS {
                    found.push(key);
                }
            }
            i = end;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<String> {
        find_keys(&[text])
            .into_iter()
            .map(|(k, n)| format!("{k}-{n}"))
            .collect()
    }

    #[test]
    fn finds_keys_with_boundaries() {
        assert_eq!(keys("Fix TRK-25 and (TRK-26)."), ["TRK-25", "TRK-26"]);
        assert_eq!(keys("trk-25: done"), ["TRK-25"]);
        assert_eq!(keys("feature/TRK-25-git-ext"), ["TRK-25"]);
        assert_eq!(keys("TRK-25, TRK-25, trk-25"), ["TRK-25"]);
        assert_eq!(keys("refs #TRK-3"), ["TRK-3"]);
    }

    #[test]
    fn a_key_inside_a_longer_token_is_not_a_match() {
        // `XTRK` is a whole word, so a different project, not a match for TRK.
        assert_eq!(keys("XTRK-25"), ["XTRK-25"]);
        assert!(keys("my_TRK-25").is_empty());
        assert!(keys("TRK-25a").is_empty());
        assert!(keys("TRK-25_x").is_empty());
        assert!(keys("_TRK-25").is_empty());
        assert!(keys("TRK-").is_empty());
        assert!(keys("TRK-0").is_empty());
        assert!(keys("25-TRK").is_empty());
        assert!(keys("1TRK-2").is_empty());
        assert!(keys("TRK-99999999999999999999999").is_empty());
    }

    #[test]
    fn several_texts_and_the_cap() {
        let found = find_keys(&["a TRK-1", "b OPS-2 TRK-1"]);
        assert_eq!(found, [("TRK".to_string(), 1), ("OPS".to_string(), 2)]);
        let many: String = (1..=50).map(|n| format!("TRK-{n} ")).collect();
        assert_eq!(find_keys(&[&many]).len(), MAX_KEYS);
    }
}
