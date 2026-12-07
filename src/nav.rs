//! The sidebar's live marks: a "!" on Problems when the last scan found any,
//! and a running scan's progress.
//!
//! The sidebar asks for each mark with htmx once a page has loaded, so no
//! page handler needs to know about them; without script they do not show.

use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};

use crate::scan::ScanState;
use crate::{AppError, AppState, db, problems};

/// Whether the index had problems, and the connection's change count when
/// that was checked: listing problems reads every album, so it is checked
/// again only once something has written to the index.
pub type ProblemsSeen = std::sync::Arc<Mutex<Option<(i64, bool)>>>;

/// The mark on Problems: "!" if the index has any, else an empty span.
pub async fn problems(State(state): State<AppState>) -> Result<Response, AppError> {
    let seen = state.problems_seen.clone();
    let any = db::run(&state.db, move |conn| {
        // Counts every row the shared connection has written since it opened.
        let changes: i64 = conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .context("count the index's changes")?;
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, any)) = *seen
            && at == changes
        {
            return Ok(any);
        }
        let any = problems::any(conn)?;
        *seen = Some((changes, any));
        Ok(any)
    })
    .await?;
    let html = if any {
        r#"<span class="flag" title="The last scan found problems">!<span class="visually-hidden"> (problems found)</span></span>"#
    } else {
        "<span></span>"
    };
    Ok(Html(html).into_response())
}

/// The mark of a running scan, which asks again every two seconds until
/// the scan ends; nothing when no scan runs.
pub async fn scan(State(state): State<AppState>) -> Response {
    let progress = match &*state.scan.lock().unwrap_or_else(PoisonError::into_inner) {
        ScanState::Running { read, total } => Some(match total {
            Some(total) => format!("{read} of {total}"),
            None => "listing files".to_owned(),
        }),
        _ => None,
    };
    let html = match progress {
        Some(progress) => format!(
            r#"<a class="scan-mark" href="/scan" hx-get="/nav/scan" hx-trigger="every 2s" hx-swap="outerHTML" title="Scanning: {progress}"><span class="spinner" aria-hidden="true"></span>Scanning, {progress}</a>"#
        ),
        None => "<span></span>".to_owned(),
    };
    Html(html).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{PASSWORD, request, state};

    #[tokio::test]
    async fn problems_are_checked_again_once_the_index_changes() {
        let state = state(PASSWORD);
        let (_, body) = request(&state, "GET", "/nav/problems", "").await;
        assert_eq!(body, "<span></span>", "an empty index has no problems");
        // A track with no tags lacks every field the layout needs.
        db::lock(&state.db)
            .execute_batch(
                "INSERT INTO albums VALUES (1, NULL, 'Atuhefuh', NULL);
                 INSERT INTO files (id, path, size, mtime, pictures, album_id)
                 VALUES (1, 'Ose Matoj/01.flac', 0, 0, 0, 1);",
            )
            .expect("fixture matches the schema");
        let (_, body) = request(&state, "GET", "/nav/problems", "").await;
        assert!(body.contains(r#"class="flag""#), "{body}");
    }

    #[tokio::test]
    async fn a_running_scan_shows_until_it_ends() {
        let state = state(PASSWORD);
        let (_, body) = request(&state, "GET", "/nav/scan", "").await;
        assert_eq!(body, "<span></span>");
        *state.scan.lock().expect("fresh lock") = ScanState::Running {
            read: 82,
            total: Some(141),
        };
        let (_, body) = request(&state, "GET", "/nav/scan", "").await;
        assert!(body.contains("Scanning, 82 of 141"), "{body}");
        assert!(
            body.contains(r#"hx-trigger="every 2s""#),
            "polls until done: {body}"
        );
    }
}
