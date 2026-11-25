//! Contrast of the colour tokens in `assets/app.css`, light and dark. The
//! values are parsed from the stylesheet, so a token change that drops a pair
//! below its threshold fails here.

use std::collections::HashMap;

const CSS: &str = include_str!("../assets/app.css");

fn block_after<'a>(css: &'a str, marker: &str) -> &'a str {
    let start = css.find(marker).expect("marker present") + marker.len();
    let rest = &css[start..];
    let end = rest.find('}').expect("block closes");
    &rest[..end]
}

fn tokens(block: &str) -> HashMap<String, String> {
    block
        .lines()
        .filter_map(|line| {
            let line = line.trim().strip_prefix("--")?;
            let (name, value) = line.split_once(':')?;
            Some((
                name.trim().to_string(),
                value.trim().trim_end_matches(';').to_string(),
            ))
        })
        .collect()
}

fn rgb(hex: &str) -> [f64; 3] {
    let hex = hex.trim_start_matches('#');
    assert_eq!(hex.len(), 6, "colour {hex}");
    let channel =
        |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).expect("hex")) / 255.0;
    [channel(0), channel(2), channel(4)]
}

fn luminance(hex: &str) -> f64 {
    let [r, g, b] = rgb(hex).map(|c| {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn ratio(a: &str, b: &str) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// (foreground, background, minimum ratio)
const PAIRS: &[(&str, &str, f64)] = &[
    ("text", "bg", 4.5),
    ("text", "surface", 4.5),
    ("text", "surface-alt", 4.5),
    ("text", "chip-bg", 4.5),
    ("text", "mark", 4.5),
    ("muted", "bg", 4.5),
    ("muted", "surface", 4.5),
    ("muted", "surface-alt", 4.5),
    ("accent", "surface", 4.5),
    ("accent", "bg", 4.5),
    ("accent-text", "accent", 4.5),
    ("danger", "surface", 4.5),
    ("danger", "danger-bg", 4.5),
    ("success", "surface", 4.5),
    ("success", "bg", 4.5),
    ("focus", "surface", 3.0),
    ("focus", "bg", 3.0),
    ("control-border", "surface", 3.0),
    ("control-border", "bg", 3.0),
];

fn check(name: &str, tokens: &HashMap<String, String>) {
    let mut failures = Vec::new();
    for (fg, bg, minimum) in PAIRS {
        let (Some(f), Some(b)) = (tokens.get(*fg), tokens.get(*bg)) else {
            failures.push(format!("{name}: token {fg} or {bg} is missing"));
            continue;
        };
        let got = ratio(f, b);
        if got < *minimum {
            failures.push(format!(
                "{name}: {fg} {f} on {bg} {b} is {got:.2}, needs {minimum}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn light_tokens_meet_contrast() {
    check("light", &tokens(block_after(CSS, ":root {")));
}

#[test]
fn dark_tokens_meet_contrast() {
    let mut merged = tokens(block_after(CSS, ":root {"));
    let media = CSS
        .find("@media (prefers-color-scheme: dark)")
        .expect("dark block present");
    merged.extend(tokens(block_after(&CSS[media..], ":root {")));
    check("dark", &merged);
}
