//! What is left of the automations page: rules are workflows now, so its
//! address leads to the Workflows page, which shows the rules' firing log.

use aurora_store::StoreError;
use aurora_store::automations::{self, Firing};
use axum::extract::{Path, RawQuery};
use axum::response::Redirect;

/// Firings shown on one page of the log.
const LOG_PAGE: i64 = 50;

/// One page of the firing log, newest first, and the id to pass as `before`
/// for the next older one.
pub(super) fn log_page(
    conn: &aurora_store::rusqlite::Connection,
    key: &str,
    before: Option<i64>,
) -> Result<(Vec<Firing>, Option<i64>), StoreError> {
    let mut firings = automations::list_firings(conn, key, None, before, Some(LOG_PAGE + 1))?;
    let older = if i64::try_from(firings.len()).unwrap_or(0) > LOG_PAGE {
        firings.truncate(usize::try_from(LOG_PAGE).unwrap_or(50));
        firings.last().map(|f| f.id)
    } else {
        None
    };
    Ok((firings, older))
}

/// A bookmarked page of the log (`before`) stays that page.
pub(super) async fn page(Path(key): Path<String>, RawQuery(query): RawQuery) -> Redirect {
    let before = query.and_then(|q| {
        q.split('&')
            .find_map(|part| part.strip_prefix("before=")?.parse::<i64>().ok())
    });
    // The path arrives decoded.
    let key: String = key.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    Redirect::to(&match before {
        Some(before) => format!("/p/{key}/workflows?before={before}#rule-log"),
        None => format!("/p/{key}/workflows"),
    })
}
