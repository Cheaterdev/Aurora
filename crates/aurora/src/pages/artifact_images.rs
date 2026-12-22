//! The two extra viewers of an image artifact: a comparison of two revisions
//! and the square picture at icon sizes. The side-by-side pictures, the picker
//! and the icons work without script; `assets/artifacts.js` adds the slider and
//! difference modes, which stay hidden until it runs.

use aurora_store::artifacts::{Artifact, Revision};
use maud::{Markup, html};

use super::artifacts_view::{RASTER, content_url};
use super::assets;

const ICON_SIZES: [u32; 6] = [16, 24, 32, 48, 64, 128];

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageView {
    #[default]
    Plain,
    Compare,
    Icons,
}

impl ImageView {
    pub fn from_query(value: Option<&str>) -> Self {
        match value {
            Some("compare") => Self::Compare,
            Some("icons") => Self::Icons,
            _ => Self::Plain,
        }
    }
}

pub fn is_picture(revision: &Revision) -> bool {
    revision.sha256.is_some() && RASTER.contains(&revision.media_type.as_str())
}

/// The revision numbers that can be compared, oldest first. Empty when the
/// shown revision is not a picture or there is nothing to compare it with.
pub fn comparable(artifact: &Artifact, shown: &Revision) -> Vec<i64> {
    let numbers: Vec<i64> = artifact
        .revisions
        .iter()
        .filter(|r| is_picture(r))
        .map(|r| r.number)
        .collect();
    if is_picture(shown) && numbers.len() > 1 {
        numbers
    } else {
        Vec::new()
    }
}

/// The pair to show: the reader's choice where it names a picture, else the
/// newest against the one before it.
fn pair(numbers: &[i64], from: Option<i64>, to: Option<i64>) -> Option<(i64, i64)> {
    let [.., previous, latest] = numbers else {
        return None;
    };
    let pick = |wanted: Option<i64>, or: i64| wanted.filter(|n| numbers.contains(n)).unwrap_or(or);
    Some((pick(from, *previous), pick(to, *latest)))
}

pub struct Comparison<'a> {
    pub key: &'a str,
    pub number: i64,
    pub artifact: &'a Artifact,
    pub shown: i64,
    pub numbers: &'a [i64],
    pub from: Option<i64>,
    pub to: Option<i64>,
}

pub fn compare(c: &Comparison<'_>) -> Markup {
    let Some((from, to)) = pair(c.numbers, c.from, c.to) else {
        return html! {};
    };
    let name = c.artifact.name.as_str();
    let picker = |field: &str, label: &str, chosen: i64| {
        html! {
            label for={ "compare-" (field) } { (label) }
            select.select #{ "compare-" (field) } name=(field) {
                @for n in c.numbers.iter().rev() {
                    option value=(n) selected[*n == chosen] { "Revision " (n) }
                }
            }
        }
    };
    let figure = |side: &str, revision: i64| {
        html! {
            figure.artifact-side data-side=(side) {
                figcaption { "Revision " (revision) }
                div.artifact-image data-size="fit" {
                    img src=(content_url(c.key, c.artifact.id, revision))
                        alt={ (name) ", revision " (revision) };
                }
            }
        }
    };
    html! {
        form.artifact-picker method="get"
            action={ "/p/" (c.key) "/" (c.number) "/artifacts#artifact-view" } {
            input type="hidden" name="artifact" value=(c.artifact.id);
            input type="hidden" name="revision" value=(c.shown);
            input type="hidden" name="view" value="compare";
            (picker("from", "Before", from))
            (picker("to", "After", to))
            button.btn type="submit" data-variant="outline" data-size="sm" { "Compare" }
        }
        div.artifact-compare data-mode="side" {
            fieldset.artifact-modes hidden {
                legend { "Comparison mode" }
                @for (value, label) in [("side", "Side by side"), ("slider", "Slider"), ("difference", "Difference")] {
                    label {
                        input type="radio" name="compare-mode" value=(value) checked[value == "side"];
                        " " (label)
                    }
                }
            }
            div.artifact-sides {
                (figure("from", from))
                (figure("to", to))
            }
            div.artifact-overlay hidden {
                div.artifact-image data-size="fit" {
                    canvas role="img" {}
                }
                div.artifact-divider hidden {
                    label for="compare-position" { "Divider position" }
                    input #compare-position type="range" min="0" max="100" value="50";
                    p.meta { "Left of the divider: revision " (from) ". Right: revision " (to) "." }
                }
                p.meta role="status" {}
            }
        }
        script src=(assets::artifacts_js_url()) defer {}
    }
}

pub fn icons(key: &str, artifact: &Artifact, revision: &Revision) -> Markup {
    let source = content_url(key, artifact.id, revision.number);
    html! {
        div.artifact-icons {
            @for (tone, label) in [("light", "Light background"), ("dark", "Dark background")] {
                figure.artifact-icon-row data-tone=(tone) {
                    figcaption { (label) }
                    ul aria-label={ "Icon sizes on " (tone) } {
                        @for size in ICON_SIZES {
                            li {
                                img src=(source) width=(size) height=(size)
                                    alt={ (artifact.name) " at " (size) " px on " (tone) };
                                span { (size) " px" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pair;

    #[test]
    fn newest_against_previous_unless_the_reader_picks() {
        assert_eq!(pair(&[1, 2, 4], None, None), Some((2, 4)));
        assert_eq!(pair(&[1, 2, 4], Some(1), Some(2)), Some((1, 2)));
        // A number that is not a picture of this artifact is ignored.
        assert_eq!(pair(&[1, 2, 4], Some(3), Some(9)), Some((2, 4)));
        assert_eq!(pair(&[1], None, None), None);
    }
}
