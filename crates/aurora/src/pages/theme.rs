//! How a page is drawn: theme, accent and glass sidebar. They are settled
//! before the handler runs, so the server writes them as attributes of the
//! `html` element and nothing flashes on load: a signed-in person's stored
//! choice, else this browser's cookies, else the defaults.

use std::future::Future;

use aurora_store::preferences::{Accent, Appearance, Theme};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

/// The cookies are read for pages shown without a sign-in.
const THEME_COOKIE: &str = "aurora_theme";
const ACCENT_COOKIE: &str = "aurora_accent";
const GLASS_COOKIE: &str = "aurora_glass";

tokio::task_local! {
    static APPEARANCE: Appearance;
}

/// The appearance of the page being built.
pub(super) fn current() -> Appearance {
    APPEARANCE.try_with(|chosen| *chosen).unwrap_or_default()
}

/// Runs `page` with `chosen` as [`current`]. An inner call replaces an outer
/// one.
pub(super) async fn with<F: Future>(chosen: Appearance, page: F) -> F::Output {
    APPEARANCE.scope(chosen, page).await
}

/// The word for the glass setting, in the cookie, the form and the page.
pub(super) fn glass_word(glass: bool) -> &'static str {
    if glass { "on" } else { "off" }
}

pub(super) fn parse_glass(text: &str) -> Option<bool> {
    match text {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

fn cookie_value<'a>(headers: &'a HeaderMap, wanted: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == wanted)
        .map(|(_, value)| value)
}

/// A cookie that is missing or says something unknown leaves its default.
fn from_cookies(headers: &HeaderMap) -> Appearance {
    let default = Appearance::default();
    Appearance {
        theme: cookie_value(headers, THEME_COOKIE)
            .and_then(Theme::parse)
            .unwrap_or(default.theme),
        accent: cookie_value(headers, ACCENT_COOKIE)
            .and_then(Accent::parse)
            .unwrap_or(default.accent),
        glass: cookie_value(headers, GLASS_COOKIE)
            .and_then(parse_glass)
            .unwrap_or(default.glass),
    }
}

/// Remembers the choices in this browser, so they still apply after signing
/// out. They hold nothing secret and no script reads them.
pub(super) fn cookies(chosen: Appearance) -> impl Iterator<Item = HeaderValue> {
    [
        (THEME_COOKIE, chosen.theme.as_str()),
        (ACCENT_COOKIE, chosen.accent.as_str()),
        (GLASS_COOKIE, glass_word(chosen.glass)),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        HeaderValue::from_str(&format!(
            "{name}={value}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly"
        ))
        .ok()
    })
}

/// The outermost layer of the pages: the cookies' choice until a sign-in says
/// otherwise.
pub(super) async fn cookie_layer(request: Request, next: Next) -> Response {
    let chosen = from_cookies(request.headers());
    with(chosen, next.run(request)).await
}

/// What the browser should draw its own controls and scrollbars in.
pub(super) fn color_scheme(theme: Theme) -> &'static str {
    match theme {
        Theme::Auto => "light dark",
        Theme::Light => "light",
        Theme::Dark | Theme::Aurora | Theme::Graphite => "dark",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        headers
    }

    #[test]
    fn each_cookie_names_a_value_or_is_ignored() {
        assert_eq!(from_cookies(&HeaderMap::new()), Appearance::default());
        for theme in Theme::ALL {
            for accent in Accent::ALL {
                for glass in [true, false] {
                    let text = format!(
                        "other=1; aurora_theme={}; aurora_accent={}; aurora_glass={}; x=y",
                        theme.as_str(),
                        accent.as_str(),
                        glass_word(glass)
                    );
                    let expected = Appearance {
                        theme,
                        accent,
                        glass,
                    };
                    assert_eq!(from_cookies(&headers(&text)), expected);
                }
            }
        }
        for bad in [
            "aurora_theme=neon; aurora_accent=neon; aurora_glass=maybe",
            "aurora_theme=; aurora_accent=; aurora_glass=",
            "aurora_theme=\"><script>; aurora_accent=\"><script>",
            "xaurora_theme=dark; xaurora_accent=sky; xaurora_glass=off",
        ] {
            assert_eq!(from_cookies(&headers(bad)), Appearance::default(), "{bad}");
        }
    }
}
