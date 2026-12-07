//! The sidebar's live marks: a "!" on Problems when the last scan found any,
//! circling arrows on Mirrors when one needs a sync, and a running scan's
//! progress.
//!
//! The sidebar asks for each mark with htmx once a page has loaded, so no
//! page handler needs to know about them; without script they do not show.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};

use crate::scan::ScanState;
use crate::{AppError, AppState, db, problems, sync, targets};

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

/// Whether a mirror needed a sync, and what that answer was computed from:
/// the index's change count, how many syncs had ended, and each mirror
/// folder with the time its settings were last written. Planning reads
/// every mirror folder, so it runs again only once one of those moved.
pub type MirrorsSeen = std::sync::Arc<Mutex<Option<((i64, u64, Vec<String>), bool)>>>;

/// Each folder in `mirrors` with its settings file's modification time,
/// which a new, adopted or saved mirror changes.
fn manifests(mirrors: &std::path::Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(mirrors)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| {
            let written = std::fs::metadata(entry.path().join(targets::MANIFEST))
                .and_then(|metadata| metadata.modified())
                .ok();
            format!("{:?} {written:?}", entry.file_name())
        })
        .collect();
    found.sort();
    found
}

/// The mark on Mirrors: circling arrows if a mirror needs a sync, else an
/// empty span. None while a sync runs, which the sync page shows.
pub async fn mirrors(State(state): State<AppState>) -> Result<Response, AppError> {
    if sync::is_running(&state.sync) {
        return Ok(Html("<span></span>").into_response());
    }
    let seen = state.mirrors_seen.clone();
    let syncs = state.syncs_finished.load(Ordering::Relaxed);
    let (db, library, mirrors) = (
        state.db.clone(),
        state.library_dir.clone(),
        state.mirrors_dir.clone(),
    );
    let any = tokio::task::spawn_blocking(move || {
        let changes: i64 = db::lock(&db)
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .context("count the index's changes")?;
        let key = (changes, syncs, manifests(&mirrors));
        if let Some((at, any)) = &*seen.lock().unwrap_or_else(PoisonError::into_inner)
            && *at == key
        {
            return anyhow::Ok(*any);
        }
        let any = targets::any_to_sync(&db, &library, &mirrors)?;
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some((key, any));
        Ok(any)
    })
    .await
    .context("join the mirrors thread")??;
    let html = if any {
        r#"<span class="flag" title="A mirror needs a sync"><svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M20 11a8 8 0 0 0-14.3-4.3L4 9M4 4v5h5M4 13a8 8 0 0 0 14.3 4.3L20 15M20 20v-5h-5"/></svg><span class="visually-hidden"> (a mirror needs a sync)</span></span>"#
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
