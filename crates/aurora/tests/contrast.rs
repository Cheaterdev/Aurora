//! Contrast of the colour tokens in `assets/app.css`, for every theme (light,
//! dark from the system or chosen, aurora, graphite) with every accent colour.
//! The values are parsed from the stylesheet, so a token change that drops a
//! pair below its threshold fails here.

use std::collections::HashMap;

use aurora_store::preferences::{Accent, Theme};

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
    ("text", "raised", 4.5),
    ("text", "popover", 4.5),
    ("text", "chip-bg", 4.5),
    ("text", "mark", 4.5),
    ("muted", "bg", 4.5),
    ("muted", "surface", 4.5),
    ("muted", "surface-alt", 4.5),
    ("muted", "raised", 4.5),
    ("muted", "popover", 4.5),
    ("muted", "chip-bg", 4.5),
    ("accent", "surface", 4.5),
    ("accent", "bg", 4.5),
    ("accent", "surface-alt", 4.5),
    ("accent", "raised", 4.5),
    ("accent", "popover", 4.5),
    ("accent", "chip-bg", 4.5),
    ("accent-text", "accent", 4.5),
    ("danger", "surface", 4.5),
    ("danger", "raised", 4.5),
    ("danger", "danger-bg", 4.5),
    ("success", "surface", 4.5),
    ("success", "bg", 4.5),
    ("focus", "surface", 3.0),
    ("focus", "bg", 3.0),
    ("focus", "raised", 3.0),
    ("control-border", "surface", 3.0),
    ("control-border", "bg", 3.0),
];

/// The tokens of the first rule after `from` whose selector list holds
/// `selector`.
fn rule_after(from: &str, selector: &str) -> HashMap<String, String> {
    let at = CSS.find(from).expect("section present");
    let at = at + CSS[at..].find(selector).expect("selector present");
    tokens(block_after(&CSS[at..], "{"))
}

fn light() -> HashMap<String, String> {
    tokens(block_after(CSS, ":root {"))
}

fn system_dark() -> HashMap<String, String> {
    rule_after(
        "@media (prefers-color-scheme: dark)",
        ":root:not([data-theme=\"light\"])",
    )
}

fn chosen_dark() -> HashMap<String, String> {
    rule_after(":root[data-theme=\"dark\"],", ":root[data-theme=\"dark\"],")
}

fn accent_rule(accent: Accent) -> HashMap<String, String> {
    let selector = format!(":root[data-accent=\"{}\"] {{", accent.as_str());
    tokens(block_after(CSS, &selector))
}

/// What a page can look like: the theme, and whether the system is dark.
fn looks() -> Vec<(Theme, bool)> {
    Theme::ALL
        .into_iter()
        .flat_map(|theme| [(theme, false), (theme, true)])
        .collect()
}

/// The tokens a page ends up with, the rules applied in the order the cascade
/// gives them and `var()` references followed.
fn page_tokens(theme: Theme, system_is_dark: bool, accent: Accent) -> HashMap<String, String> {
    let mut merged = light();
    merged.extend(accent_rule(accent));
    if system_is_dark && theme != Theme::Light {
        merged.extend(system_dark());
    }
    if matches!(theme, Theme::Dark | Theme::Aurora | Theme::Graphite) {
        merged.extend(chosen_dark());
    }
    match theme {
        Theme::Graphite => merged.extend(rule_after(
            "/* Graphite:",
            ":root[data-theme=\"graphite\"] {",
        )),
        Theme::Aurora => merged.extend(rule_after(
            "/* ---- aurora theme ---- */",
            ":root[data-theme=\"aurora\"] {",
        )),
        _ => {}
    }
    merged
        .keys()
        .map(|name| (name.clone(), follow(&merged, name)))
        .collect()
}

fn follow(tokens: &HashMap<String, String>, name: &str) -> String {
    let value = &tokens[name];
    match value
        .strip_prefix("var(--")
        .and_then(|v| v.strip_suffix(')'))
    {
        Some(other) => follow(tokens, other),
        None => value.clone(),
    }
}

fn failures(name: &str, tokens: &HashMap<String, String>) -> Vec<String> {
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
    failures
}

#[test]
fn every_theme_and_accent_pair_meets_contrast() {
    let mut failed = Vec::new();
    for (theme, dark) in looks() {
        for accent in Accent::ALL {
            let name = format!(
                "{} ({} system) with {}",
                theme.as_str(),
                if dark { "dark" } else { "light" },
                accent.as_str()
            );
            failed.extend(failures(&name, &page_tokens(theme, dark, accent)));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn the_themes_have_their_colours_and_each_accent_its_own() {
    let expected = [
        (Theme::Light, ["#ece9e3", "#f7f5f1", "#ffffff", "#18171a"]),
        (Theme::Dark, ["#0a0a0b", "#111113", "#141416", "#f2f2f3"]),
        (Theme::Aurora, ["#0a0a0b", "#111113", "#141416", "#f2f2f3"]),
        (
            Theme::Graphite,
            ["#18191c", "#202125", "#232428", "#ededef"],
        ),
    ];
    for (theme, colours) in expected {
        // A chosen theme does not follow the system.
        for system_is_dark in [false, true] {
            let got = page_tokens(theme, system_is_dark, Accent::Iris);
            let got = ["bg", "surface", "popover", "text"].map(|name| got[name].clone());
            assert_eq!(got, colours, "{}", theme.as_str());
        }
    }
    let bright = [
        "#8f80ff", "#ff6a3d", "#c8f04e", "#4da6ff", "#ff5c8e", "#e4e1da",
    ];
    for (accent, colour) in Accent::ALL.into_iter().zip(bright) {
        assert_eq!(page_tokens(Theme::Dark, false, accent)["accent"], colour);
        let swatch = format!(
            ".accent-dot[data-swatch=\"{}\"] {{ background: {colour}; }}",
            accent.as_str()
        );
        assert!(CSS.contains(&swatch), "{swatch}");
    }
}

#[test]
fn the_chosen_dark_theme_has_the_values_of_the_system_one() {
    assert_eq!(chosen_dark(), system_dark());
    let graph_system = rule_after(
        "/* Dependency graph",
        ":root:not([data-theme=\"light\"]) .graph-page",
    );
    let graph_chosen = rule_after(
        ":root[data-theme=\"dark\"] .graph-page",
        ":root[data-theme=\"dark\"] .graph-page",
    );
    assert!(!graph_system.is_empty());
    assert_eq!(graph_chosen, graph_system);
}

/// The value `property` has in the rule for exactly `selector`.
fn declared(selector: &str, property: &str) -> String {
    let marker = format!("\n{selector} {{");
    let prefix = format!("{property}:");
    block_after(CSS, &marker)
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("{selector} declares {property}"))
        .trim()
        .trim_end_matches(';')
        .to_string()
}

/// The badge has a fill of its own, which must give way on the selected row:
/// its words take the row's colour, chosen to be read on the accent only.
#[test]
fn the_badge_on_the_selected_suggestion_meets_contrast() {
    let row = ".mention-list li[aria-selected=\"true\"]";
    let badge = format!("{row} .badge");
    let words = match declared(&badge, "color").as_str() {
        "inherit" => declared(row, "color"),
        own => own.to_string(),
    };
    let fill = match declared(&badge, "background").as_str() {
        "transparent" => declared(row, "background"),
        own => own.to_string(),
    };
    let token = |value: &str| {
        value
            .strip_prefix("var(--")
            .and_then(|v| v.strip_suffix(')'))
            .expect("a colour token")
            .to_string()
    };
    let (words, fill) = (token(&words), token(&fill));
    for (theme, dark) in looks() {
        for accent in Accent::ALL {
            let page = page_tokens(theme, dark, accent);
            let got = ratio(&page[&words], &page[&fill]);
            assert!(
                got >= 4.5,
                "{} ({} system) with {}: {words} on {fill} is {got:.2}",
                theme.as_str(),
                if dark { "dark" } else { "light" },
                accent.as_str()
            );
        }
    }
}

/// `share` of the first colour in the second, channel by channel, as
/// `color-mix(in srgb, ..)` and painting with transparency do.
fn mix(first: &str, second: &str, share: f64) -> String {
    let (a, b) = (rgb(first), rgb(second));
    let channels: String = (0..3)
        .map(|i| {
            let value = b[i] + (a[i] - b[i]) * share;
            format!("{:02x}", (value * 255.0).round() as u8)
        })
        .collect();
    format!("#{channels}")
}

fn share(tokens: &HashMap<String, String>, name: &str) -> f64 {
    let percent = tokens[name].strip_suffix('%').expect("a percentage");
    percent.parse::<f64>().expect("a number") / 100.0
}

/// The page glows with the accent behind its top left, and the glass sidebar
/// shows that through itself. Words, control edges and focus rings must stay
/// readable from the strongest point of the glow to the plain page.
#[test]
fn words_stay_readable_over_the_glow_and_through_the_glass_sidebar() {
    // The rules draw what is computed here.
    for rule in [
        "radial-gradient(closest-side, color-mix(in srgb, var(--accent-bright) var(--glow-share), var(--glow-base)), transparent)",
        "background: color-mix(in srgb, var(--surface) var(--glass-share), transparent);",
    ] {
        assert!(CSS.contains(rule), "{rule}");
    }

    let mut failed = Vec::new();
    for (theme, dark) in looks() {
        for accent in Accent::ALL {
            let page = page_tokens(theme, dark, accent);
            let peak = mix(
                &page["accent-bright"],
                &page["glow-base"],
                share(&page, "glow-share"),
            );
            // A glow nobody can see would pass everything below.
            assert_ne!(peak, page["bg"]);
            for step in 0..=20 {
                let behind = mix(&peak, &page["bg"], f64::from(step) / 20.0);
                let glass = mix(&page["surface"], &behind, share(&page, "glass-share"));
                // What is drawn straight on the page, and in the sidebar.
                for (place, background, words) in [
                    (
                        "the glow",
                        &behind,
                        &["text", "muted", "accent", "danger", "success"][..],
                    ),
                    ("the glass", &glass, &["text", "muted", "accent"][..]),
                ] {
                    let edges = ["control-border", "focus"].map(|name| (name, 3.0));
                    let words = words.iter().map(|name| (*name, 4.5));
                    for (name, minimum) in words.chain(edges) {
                        let got = ratio(&page[name], background);
                        if got < minimum {
                            failed.push(format!(
                                "{} ({} system) with {}: {name} on {place} {background} is {got:.2}",
                                theme.as_str(),
                                if dark { "dark" } else { "light" },
                                accent.as_str()
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The words in the dependency graph's boxes sit on the state colours.
#[test]
fn graph_words_meet_contrast_on_every_state_colour() {
    let graph_light = rule_after("/* Dependency graph", ".graph-page {");
    let graph_dark = rule_after(
        ":root[data-theme=\"dark\"] .graph-page",
        ":root[data-theme=\"dark\"] .graph-page",
    );
    for theme in [Theme::Light, Theme::Dark, Theme::Aurora, Theme::Graphite] {
        let page = page_tokens(theme, false, Accent::Iris);
        let graph = if theme == Theme::Light {
            &graph_light
        } else {
            &graph_dark
        };
        for fill in ["g-todo", "g-started", "g-done", "g-canceled"] {
            for word in ["text", "muted"] {
                let got = ratio(&page[word], &graph[fill]);
                assert!(
                    got >= 4.5,
                    "{}: {word} on {fill} is {got:.2}",
                    theme.as_str()
                );
            }
        }
    }
}

/// The accent colours edge bars, rings and borders (3:1), over every surface
/// they can meet, at both ends of each step of the gradient and in between. No
/// text sits on the gradient.
#[test]
fn the_aurora_accent_stands_out_along_the_whole_gradient() {
    let tokens = page_tokens(Theme::Aurora, false, Accent::Iris);
    let colour = |name: &str| rgb(&tokens[name]);
    for (from, to) in [("aurora-1", "aurora-2"), ("aurora-2", "aurora-3")] {
        for step in 0..=20 {
            let at = f64::from(step) / 20.0;
            let (a, b) = (colour(from), colour(to));
            let mixed: String = (0..3)
                .map(|i| {
                    format!(
                        "{:02x}",
                        ((a[i] + (b[i] - a[i]) * at) * 255.0).round() as u8
                    )
                })
                .collect();
            for background in ["bg", "surface", "surface-alt", "raised"] {
                let got = ratio(&mixed, &tokens[background]);
                assert!(
                    got >= 3.0,
                    "{from} to {to} at {at} (#{mixed}) on {background} is {got:.2}"
                );
            }
        }
    }
}
