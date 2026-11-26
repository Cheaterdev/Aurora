//! The theme a page is drawn in. It is settled before the handler runs, so the
//! server writes `data-theme` on the `html` element and nothing flashes on
//! load: a signed-in person's stored choice, else the `aurora_theme` cookie,
//! else `auto`.

use std::future::Future;

use aurora_store::preferences::Theme;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

/// Read for pages shown without a sign-in.
const COOKIE: &str = "aurora_theme";

tokio::task_local! {
    static THEME: Theme;
}

/// The theme of the page being built.
pub(super) fn current() -> Theme {
    THEME.try_with(|theme| *theme).unwrap_or_default()
}

/// Runs `page` with `theme` as [`current`]. An inner call replaces an outer one.
pub(super) async fn with<F: Future>(theme: Theme, page: F) -> F::Output {
    THEME.scope(theme, page).await
}

fn from_cookie(headers: &HeaderMap) -> Theme {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE)
        .and_then(|(_, value)| Theme::parse(value))
        .unwrap_or_default()
}

/// Remembers the choice in this browser, so it still applies after signing
/// out. It holds nothing secret and no script reads it.
pub(super) fn cookie(theme: Theme) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{COOKIE}={}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly",
        theme.as_str()
    ))
    .ok()
}

/// The outermost layer of the pages: the cookie's theme until a sign-in says
/// otherwise.
pub(super) async fn cookie_layer(request: Request, next: Next) -> Response {
    let theme = from_cookie(request.headers());
    with(theme, next.run(request)).await
}

/// What the browser should draw its own controls and scrollbars in.
pub(super) fn color_scheme(theme: Theme) -> &'static str {
    match theme {
        Theme::Auto => "light dark",
        Theme::Light => "light",
        Theme::Dark | Theme::Aurora => "dark",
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
    fn the_cookie_names_a_theme_or_is_ignored() {
        assert_eq!(from_cookie(&HeaderMap::new()), Theme::Auto);
        for theme in Theme::ALL {
            let text = format!("other=1; aurora_theme={}; x=y", theme.as_str());
            assert_eq!(from_cookie(&headers(&text)), theme);
        }
        for bad in [
            "aurora_theme=neon",
            "aurora_theme=",
            "aurora_theme=\"><script>",
            "xaurora_theme=dark",
        ] {
            assert_eq!(from_cookie(&headers(bad)), Theme::Auto, "{bad}");
        }
    }
}
