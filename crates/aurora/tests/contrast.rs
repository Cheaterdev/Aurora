//! Contrast of the colours a page ends up with: the component library's own
//! light and dark sets (`assets/basecoat/basecoat.css`), the colours
//! `assets/app.css` adds (accents, status colours, the search mark, the graph's
//! boxes and the aurora line) and the copy of the dark set the stylesheet uses
//! under the system's setting. The values are parsed from the files, so a change
//! that drops a text pair below 4.5:1 fails here.

use std::sync::LazyLock;

use aurora_store::preferences::Accent;

/// Without the carriage returns a checkout may have put in.
static CSS: LazyLock<String> =
    LazyLock::new(|| include_str!("../assets/app.css").replace('\r', ""));
const LIBRARY: &str = include_str!("../assets/basecoat/basecoat.css");

/// The text of the first block that starts with `marker`, up to its `}`.
fn block<'a>(css: &'a str, marker: &str) -> &'a str {
    let start = css.find(marker).expect("marker present") + marker.len();
    let rest = &css[start..];
    &rest[..rest.find('}').expect("block closes")]
}

/// The value declared for `--name` in `block`.
fn value(block: &str, name: &str) -> String {
    let needle = format!("--{name}:");
    let mut from = 0;
    while let Some(found) = block[from..].find(&needle) {
        let at = from + found;
        let before = block[..at].chars().next_back();
        if before.is_none_or(|c| !(c.is_alphanumeric() || c == '-')) {
            let rest = &block[at + needle.len()..];
            let end = rest.find([';', '}']).unwrap_or(rest.len());
            return rest[..end].trim().to_string();
        }
        from = at + needle.len();
    }
    panic!("--{name} is not declared");
}

fn to_hex(rgb: [f64; 3]) -> String {
    let channels = rgb.map(|c| {
        let c = c.clamp(0.0, 1.0);
        let encoded = if c <= 0.003_130_8 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        format!("{:02x}", (encoded * 255.0).round() as u8)
    });
    format!("#{}", channels.concat())
}

/// `#rrggbb` for a hex colour or an `oklch(L C h)` one (an alpha is ignored).
fn colour(text: &str) -> String {
    if text.starts_with('#') {
        return text.to_string();
    }
    let inner = text
        .strip_prefix("oklch(")
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or_else(|| panic!("a colour: {text}"));
    let inner = inner.split('/').next().expect("parts");
    let numbers: Vec<f64> = inner
        .split_whitespace()
        .map(|n| n.parse().expect("a number"))
        .collect();
    let (l, c, h) = (numbers[0], numbers[1], numbers[2].to_radians());
    let (a, b) = (c * h.cos(), c * h.sin());
    let l_ = (l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m_ = (l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s_ = (l - 0.089_484_177_5 * a - 1.291_485_548 * b).powi(3);
    to_hex([
        4.076_741_662_1 * l_ - 3.307_711_591_3 * m_ + 0.230_969_929_2 * s_,
        -1.268_438_004_6 * l_ + 2.609_757_401_1 * m_ - 0.341_319_396_5 * s_,
        -0.004_196_086_3 * l_ - 0.703_418_614_7 * m_ + 1.707_614_701 * s_,
    ])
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

/// `share` of the first colour in the second, channel by channel.
fn mix(first: &str, second: &str, share: f64) -> String {
    let (a, b) = (rgb(first), rgb(second));
    let channels: String = (0..3)
        .map(|i| {
            format!(
                "{:02x}",
                ((b[i] + (a[i] - b[i]) * share) * 255.0).round() as u8
            )
        })
        .collect();
    format!("#{channels}")
}

/// One of the two sets of the library's colours, as the page has it.
struct Set {
    name: &'static str,
    colours: Vec<(&'static str, String)>,
}

impl Set {
    fn get(&self, name: &str) -> &str {
        &self
            .colours
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap_or_else(|| panic!("{name}"))
            .1
    }
}

const NAMES: [&str; 20] = [
    "background",
    "foreground",
    "card",
    "card-foreground",
    "popover",
    "popover-foreground",
    "primary",
    "primary-foreground",
    "secondary",
    "secondary-foreground",
    "muted",
    "muted-foreground",
    "accent",
    "accent-foreground",
    "destructive",
    "sidebar",
    "sidebar-foreground",
    "sidebar-accent",
    "sidebar-accent-foreground",
    "sidebar-border",
];

fn set(name: &'static str, source: &str) -> Set {
    Set {
        name,
        colours: NAMES
            .iter()
            .filter(|n| **n != "sidebar-border")
            .map(|n| (*n, colour(&value(source, n))))
            .collect(),
    }
}

fn light() -> Set {
    let mut light = set("light", block(LIBRARY, ":root{--radius: .625rem;"));
    // The stylesheet darkens the one grey that is too light on a muted fill.
    let own = value(
        block(&CSS, ":root:where(:not(.dark)) {"),
        "muted-foreground",
    );
    for (name, colour_) in &mut light.colours {
        if *name == "muted-foreground" {
            *colour_ = colour(&own);
        }
    }
    light
}

fn dark() -> Set {
    set("dark", block(LIBRARY, ".dark{"))
}

/// The dark set the stylesheet applies under the system's setting.
fn system_dark() -> Set {
    set("system dark", block(&CSS, ":root[data-theme=\"auto\"] {"))
}

/// (foreground, background): the pairs the pages draw text in.
const TEXT: &[(&str, &str)] = &[
    ("foreground", "background"),
    ("foreground", "muted"),
    ("foreground", "secondary"),
    ("card-foreground", "card"),
    ("popover-foreground", "popover"),
    ("primary-foreground", "primary"),
    ("secondary-foreground", "secondary"),
    ("accent-foreground", "accent"),
    ("muted-foreground", "background"),
    ("muted-foreground", "card"),
    ("muted-foreground", "popover"),
    ("muted-foreground", "muted"),
    ("muted-foreground", "secondary"),
    ("destructive", "background"),
    ("destructive", "card"),
    ("destructive", "popover"),
    ("sidebar-foreground", "sidebar"),
    ("sidebar-accent-foreground", "sidebar-accent"),
];

#[test]
fn the_librarys_light_and_dark_sets_meet_contrast_for_the_pairs_the_pages_use() {
    let mut failed = Vec::new();
    for set in [light(), dark(), system_dark()] {
        for (fg, bg) in TEXT {
            let got = ratio(set.get(fg), set.get(bg));
            if got < 4.5 {
                failed.push(format!(
                    "{}: {fg} {} on {bg} {} is {got:.2}",
                    set.name,
                    set.get(fg),
                    set.get(bg)
                ));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The stylesheet keeps its own copy of the dark set for `auto` under a dark
/// system; it must be the library's.
#[test]
fn the_dark_set_under_the_system_setting_is_the_librarys_own() {
    let library = block(LIBRARY, ".dark{");
    let copy = block(&CSS, ":root[data-theme=\"auto\"] {");
    for name in NAMES {
        assert_eq!(
            value(copy, name),
            value(library, name),
            "--{name} differs from the library's dark set"
        );
    }
    for name in ["border", "input", "ring", "sidebar-primary", "sidebar-ring"] {
        assert_eq!(value(copy, name), value(library, name), "--{name}");
    }
}

#[test]
fn the_default_is_the_librarys_own_neutral_theme() {
    // `pearl` is the default accent and sets nothing.
    assert_eq!(Accent::default(), Accent::Pearl);
    let accents = block(&CSS, ":root:is([data-accent=\"iris\"]");
    assert!(!accents.contains("pearl"));
    assert!(
        !CSS.contains("[data-accent=\"pearl\"] {"),
        "no rule for pearl"
    );
}

fn accent_pair(accent: Accent) -> (String, String) {
    let selector = format!(":root[data-accent=\"{}\"] {{", accent.as_str());
    let rule = block(&CSS, &selector);
    (
        colour(&value(rule, "accent-on-light")),
        colour(&value(rule, "accent-on-dark")),
    )
}

/// An accent is the page's primary colour: text and links on the page, and the
/// ground of what a primary button says.
#[test]
fn every_accent_meets_contrast_in_light_and_dark() {
    let primary = block(&CSS, ":root:is(");
    let primary = &primary[primary.find('{').map_or(0, |i| i + 1)..];
    let on = value(primary, "primary-foreground");
    assert_eq!(on, "light-dark(#ffffff, #111113)");
    let (on_light, on_dark) = ("#ffffff", "#111113");
    let mut failed = Vec::new();
    for accent in Accent::ALL {
        if accent == Accent::Pearl {
            continue;
        }
        let (for_light, for_dark) = accent_pair(accent);
        for (set, shade, on) in [(light(), for_light, on_light), (dark(), for_dark, on_dark)] {
            let got = ratio(on, &shade);
            if got < 4.5 {
                failed.push(format!(
                    "{} {}: on-accent text is {got:.2}",
                    set.name,
                    accent.as_str()
                ));
            }
            for ground in ["background", "card", "popover", "muted", "secondary"] {
                let got = ratio(&shade, set.get(ground));
                if got < 4.5 {
                    failed.push(format!(
                        "{} {}: accent on {ground} is {got:.2}",
                        set.name,
                        accent.as_str()
                    ));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn the_swatches_show_the_accents() {
    for accent in Accent::ALL {
        if accent == Accent::Pearl {
            let swatch =
                ".accent-dot[data-swatch=\"pearl\"] { background: light-dark(#171717, #e5e5e5); }";
            assert!(CSS.contains(swatch), "{swatch}");
            continue;
        }
        let (_, bright) = accent_pair(accent);
        let swatch = format!(
            ".accent-dot[data-swatch=\"{}\"] {{ background: {bright}; }}",
            accent.as_str()
        );
        assert!(CSS.contains(&swatch), "{swatch}");
    }
}

/// The status colours, the search mark and the error background, which the
/// library has no counterpart for.
#[test]
fn status_colours_the_mark_and_error_backgrounds_meet_contrast() {
    let root = block(&CSS, ":root {");
    let pair = |name: &str| {
        let text = value(root, name);
        let inner = text
            .strip_prefix("light-dark(")
            .and_then(|t| t.strip_suffix(')'))
            .unwrap_or_else(|| panic!("{name} is light-dark: {text}"));
        let (l, d) = inner.split_once(',').expect("two values");
        (l.trim().to_string(), d.trim().to_string())
    };
    let mut failed = Vec::new();
    let (success_light, success_dark) = pair("success");
    let (mark_light, mark_dark) = pair("mark");
    for (set, success, mark) in [
        (light(), success_light, mark_light),
        (dark(), success_dark, mark_dark),
    ] {
        for ground in ["background", "card", "popover", "muted", "secondary"] {
            let got = ratio(&success, set.get(ground));
            if got < 4.5 {
                failed.push(format!("{}: success on {ground} is {got:.2}", set.name));
            }
        }
        let got = ratio(set.get("foreground"), &mark);
        if got < 4.5 {
            failed.push(format!("{}: text on the mark is {got:.2}", set.name));
        }
    }
    // Error text is on the page colour, which the pairs above cover.
    assert_eq!(value(root, "danger-bg"), "var(--background)");
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The words in the dependency graph's boxes sit on the state colours.
#[test]
fn graph_words_meet_contrast_on_every_state_colour() {
    let light_boxes = block(
        &CSS,
        "/* Dependency graph. State colours reinforce the word in each box; they are not the only cue. */\n.graph-page {",
    );
    let dark_boxes = block(
        &CSS,
        ":root[data-theme=\"dark\"] .graph-page,\n:root[data-theme=\"aurora\"] .graph-page,\n:root[data-theme=\"graphite\"] .graph-page {",
    );
    for (set, boxes) in [(light(), light_boxes), (dark(), dark_boxes)] {
        for fill in ["g-todo", "g-started", "g-done", "g-canceled"] {
            for word in ["foreground", "muted-foreground"] {
                let got = ratio(set.get(word), &colour(&value(boxes, fill)));
                assert!(got >= 4.5, "{}: {word} on {fill} is {got:.2}", set.name);
            }
        }
    }
    // The system's dark copy has the same boxes.
    let system = block(&CSS, "  :root:not([data-theme=\"light\"]) .graph-page {");
    assert_eq!(
        ["g-todo", "g-started", "g-done", "g-canceled", "g-line"].map(|n| value(system, n)),
        ["g-todo", "g-started", "g-done", "g-canceled", "g-line"].map(|n| value(dark_boxes, n))
    );
}

/// The aurora line edges the top bar (3:1 against the dark page colours), at
/// both ends of each step of the gradient and in between. No text sits on it.
#[test]
fn the_aurora_accent_stands_out_along_the_whole_gradient() {
    let rule = block(&CSS, ":root[data-theme=\"aurora\"] {");
    let dark = dark();
    for (from, to) in [("aurora-1", "aurora-2"), ("aurora-2", "aurora-3")] {
        for step in 0..=20 {
            let at = f64::from(step) / 20.0;
            let mixed = mix(&value(rule, to), &value(rule, from), at);
            for background in ["background", "card", "muted", "secondary"] {
                let got = ratio(&mixed, dark.get(background));
                assert!(
                    got >= 3.0,
                    "{from} to {to} at {at} ({mixed}) on {background} is {got:.2}"
                );
            }
        }
    }
}
