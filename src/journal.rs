//! The undo journal: every tag write, file move and cover fix, recorded
//! before it happens, listed on the History page and undone from there.
//!
//! A batch is one write, one run of moves or one run of cover fixes. Its
//! changes are rows of `changes`, of kind:
//!
//! - `tag`: a key's old and new values, as JSON arrays;
//! - `move`: a file's old and new path;
//! - `cover`: a `folder.jpg` created, with the SHA-256 of its bytes as new;
//! - `art`: a picture removed from a file. Key is where it was (`block` or
//!   `comment`), new is the SHA-256 of its FLAC PICTURE block, and old is the
//!   block itself, stored only in the batch's first row with that hash.
//!
//! Undo replays them backwards, after checking that every file still holds
//! what the batch left.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use askama::Template;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};

use crate::edit::{self, KeyChange};
use crate::scan::{self, OnDisk};
use crate::{AppError, AppState, Notice, auth, count, covers, db, moves, notice, page, sync};

// ==============================================================================
// Guards shared by every write
// ==============================================================================

/// Held by every write, run and undo, from the check that no file changed to
/// the last file touched, so a second click finds the files changed rather
/// than changing them twice. A scan holds it too, so it never reads files
/// halfway through a run.
static WRITES: Mutex<()> = Mutex::new(());

pub fn writing() -> MutexGuard<'static, ()> {
    WRITES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer to a write asked for while a scan runs.
pub fn scan_running() -> Response {
    notice(
        StatusCode::CONFLICT,
        "A scan is running",
        vec!["Try again once the scan ends.".to_owned()],
    )
}

/// The answer to a write asked for while a mirror sync runs, which reads
/// the files a write would change or move.
pub fn sync_running() -> Response {
    notice(
        StatusCode::CONFLICT,
        "A mirror sync is running",
        vec!["Try again once the sync ends.".to_owned()],
    )
}

/// Runs `write` on a blocking thread, holding the write lock, unless a scan
/// or a mirror sync is running. Every handler that changes the library or
/// undoes a batch goes through here, so none can skip these guards.
pub async fn guarded(
    state: &AppState,
    write: impl FnOnce(db::Db, PathBuf) -> anyhow::Result<Response> + Send + 'static,
) -> Result<Response, AppError> {
    if scan::is_running(&state.scan) {
        return Ok(scan_running());
    }
    let (db, library, sync) = (
        state.db.clone(),
        state.library_dir.clone(),
        state.sync.clone(),
    );
    let response = tokio::task::spawn_blocking(move || {
        let _writing = writing();
        // Checked under the lock, which a sync takes to start: neither can
        // begin while the other does.
        if sync::is_running(&sync) {
            return Ok(sync_running());
        }
        write(db, library)
    })
    .await
    .context("join the write thread")??;
    Ok(response)
}

/// The files whose size or modification time on disk is no longer what a
/// page saw. The index may lag the disk: a tagger may have changed a file
/// since the last scan.
pub fn changed_on_disk(library: &Path, files: &[OnDisk]) -> Vec<String> {
    (files.iter())
        .filter(|seen| {
            let now = std::fs::metadata(library.join(&seen.path))
                .map(|metadata| OnDisk::new(String::new(), &metadata));
            !now.is_ok_and(|now| (now.size, now.mtime) == (seen.size, seen.mtime))
        })
        .map(|seen| seen.path.clone())
        .collect()
}

/// Whether a run would touch exactly the files its form `named`, each as the
/// preview saw it and still so on disk.
pub fn as_previewed(library: &Path, named: &[OnDisk], planned: &[&OnDisk]) -> bool {
    let seen: HashMap<&str, &OnDisk> = (named.iter())
        .map(|file| (file.path.as_str(), file))
        .collect();
    planned.len() == seen.len()
        && (planned.iter()).all(|file| {
            (seen.get(file.path.as_str()))
                .is_some_and(|seen| (seen.size, seen.mtime) == (file.size, file.mtime))
        })
        && changed_on_disk(library, named).is_empty()
}

pub fn start_batch(db: &db::Db, summary: &str) -> anyhow::Result<i64> {
    let batch = db::lock(db)
        .query_row(
            "INSERT INTO batches (created_at, summary) VALUES (?1, ?2) RETURNING id",
            params![auth::now() as i64, summary],
            |row| row.get(0),
        )
        .context("start a batch in the journal")?;
    tracing::info!(batch, "{summary}");
    Ok(batch)
}

/// Logs how `batch` ended, `done` of `of` files, and drops it if it recorded
/// nothing, as when its first file failed.
pub fn end_batch(
    db: &db::Db,
    batch: i64,
    done: usize,
    of: usize,
    failure: Option<&str>,
) -> anyhow::Result<()> {
    match failure {
        Some(failure) => tracing::warn!(batch, done, of, "batch stopped: {failure}"),
        None => tracing::info!(batch, done, "batch done"),
    }
    db::lock(db)
        .execute(
            "DELETE FROM batches WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM changes WHERE batch_id = ?1)",
            [batch],
        )
        .context("drop an empty batch")?;
    Ok(())
}

// ==============================================================================
// History
// ==============================================================================

struct Batch {
    id: i64,
    /// Local date and time, as SQLite formats it.
    when: String,
    /// Local time of day, `HH:MM`.
    time: String,
    summary: String,
    undone: bool,
    changes: Changes,
}

impl Batch {
    /// What the batch did, for its icon: "tags", "moves" or "covers".
    fn kind(&self) -> &'static str {
        if !self.changes.tags.is_empty() {
            "tags"
        } else if !self.changes.moves.is_empty() {
            "moves"
        } else {
            "covers"
        }
    }

    fn tag_groups(&self) -> Vec<edit::ChangeGroup> {
        edit::group_changes(
            self.changes
                .tags
                .iter()
                .map(|(path, change)| (path.as_str(), change)),
        )
    }

    fn folder_moves(&self) -> Vec<moves::FolderMove> {
        moves::folder_moves(
            self.changes
                .moves
                .iter()
                .map(|(from, to)| (from.as_str(), to.as_str())),
        )
    }

    fn renames(&self) -> Vec<moves::PathChange> {
        moves::renames(
            self.changes
                .moves
                .iter()
                .map(|(from, to)| (from.as_str(), to.as_str())),
        )
    }

    /// The embedded pictures a cover fix removed, in all its tracks.
    fn pictures(&self) -> usize {
        self.changes.art.iter().map(|(_, pictures)| pictures).sum()
    }
}

/// The batches of one local day, newest first.
struct Day {
    /// "Today", "Yesterday", or as "Sunday 6 December 2026".
    label: String,
    batches: Vec<Batch>,
}

#[derive(Template)]
#[template(path = "history.html")]
struct HistoryPage {
    days: Vec<Day>,
}

/// A day's label from SQLite's `%w %d %m %Y` of it, unless it is today or
/// yesterday.
fn day_label(relative: Option<String>, parts: &str) -> String {
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if let Some(relative) = relative {
        return relative;
    }
    let numbers: Vec<usize> = parts
        .split(' ')
        .filter_map(|part| part.parse().ok())
        .collect();
    match numbers[..] {
        [weekday, day, month, year] if weekday < 7 && (1..=12).contains(&month) => {
            format!("{} {day} {} {year}", WEEKDAYS[weekday], MONTHS[month - 1])
        }
        _ => parts.to_owned(),
    }
}

/// A batch's changes, each list in the order they were made.
#[derive(Default)]
struct Changes {
    /// (path, change)
    tags: Vec<(String, KeyChange)>,
    /// (from, to)
    moves: Vec<(String, String)>,
    /// (path, SHA-256 of the bytes written)
    covers: Vec<(String, String)>,
    /// (path, pictures removed); `covers::undo` reads the pictures themselves.
    art: Vec<(String, usize)>,
}

fn batch_changes(conn: &Connection, batch: i64) -> anyhow::Result<Changes> {
    // Leaves out the picture blocks, which are large: callers only count them.
    let mut statement = conn
        .prepare_cached(
            "SELECT kind, path, key, iif(kind = 'art', NULL, old), new
             FROM changes WHERE batch_id = ?1 ORDER BY seq",
        )
        .context("prepare the change query")?;
    let rows = statement
        .query_map([batch], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .context("query the changes")?;
    let mut changes = Changes::default();
    for row in rows {
        let (kind, path, key, old, new) = row.context("read a change row")?;
        let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
        match kind.as_str() {
            "move" => changes.moves.push((old, new)),
            "cover" => changes.covers.push((path, new)),
            "art" => match changes.art.last_mut() {
                Some((last, pictures)) if *last == path => *pictures += 1,
                _ => changes.art.push((path, 1)),
            },
            _ => {
                let change = KeyChange {
                    key: key.unwrap_or_default(),
                    old: serde_json::from_str(&old).context("decode old values")?,
                    new: serde_json::from_str(&new).context("decode new values")?,
                };
                changes.tags.push((path, change));
            }
        }
    }
    Ok(changes)
}

/// Every batch, newest first, each with its Undo button.
pub async fn history(State(state): State<AppState>) -> Result<Response, AppError> {
    let days = db::run(&state.db, |conn| {
        // shortcut: the last 100 batches only; page through older ones if
        // undoing them ever matters.
        let mut statement = conn
            .prepare(
                "SELECT id, datetime(created_at, 'unixepoch', 'localtime'),
                        strftime('%H:%M', created_at, 'unixepoch', 'localtime'),
                        summary, undone_at IS NOT NULL,
                        CASE date(created_at, 'unixepoch', 'localtime')
                            WHEN date('now', 'localtime') THEN 'Today'
                            WHEN date('now', 'localtime', '-1 day') THEN 'Yesterday'
                        END,
                        strftime('%w %d %m %Y', created_at, 'unixepoch', 'localtime')
                 FROM batches ORDER BY id DESC LIMIT 100",
            )
            .context("prepare the batch query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    (
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ),
                    day_label(row.get(5)?, &row.get::<_, String>(6)?),
                ))
            })
            .context("query the batches")?;
        let mut days: Vec<Day> = Vec::new();
        for row in rows {
            let ((id, when, time, summary, undone), label) = row.context("read a batch row")?;
            let batch = Batch {
                id,
                when,
                time,
                summary,
                undone,
                changes: batch_changes(conn, id)?,
            };
            match days.last_mut() {
                Some(day) if day.label == label => day.batches.push(batch),
                _ => days.push(Day {
                    label,
                    batches: vec![batch],
                }),
            }
        }
        Ok(days)
    })
    .await?;
    Ok(page(HistoryPage { days }))
}

// ==============================================================================
// Undo
// ==============================================================================

/// How an undo went.
pub enum Undone {
    /// Files that no longer hold what the batch left; nothing was undone.
    Conflicts(Vec<String>),
    /// Stopped by a failure after undoing some files.
    Stopped {
        undone: usize,
        of: usize,
        failure: String,
    },
    Done,
}

/// Undoes a batch, if every file it touched still holds what it left.
pub async fn undo(
    State(state): State<AppState>,
    UrlPath(batch): UrlPath<i64>,
) -> Result<Response, AppError> {
    guarded(&state, move |db, library| {
        let found: Option<(String, bool)> = db::lock(&db)
            .query_row(
                "SELECT summary, undone_at IS NOT NULL FROM batches WHERE id = ?1",
                [batch],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("query the batch")?;
        let Some((summary, undone)) = found else {
            return Ok(notice(StatusCode::NOT_FOUND, "No such write", Vec::new()));
        };
        if undone {
            return Ok(notice(StatusCode::OK, "Already undone", vec![summary]));
        }

        // A batch holds one kind of change: tags, moves, or covers and art.
        let changes = batch_changes(&db::lock(&db), batch)?;
        let outcome = if !changes.moves.is_empty() {
            moves::undo(&db, &library, &changes.moves)?
        } else if !changes.covers.is_empty() || !changes.art.is_empty() {
            covers::undo(&db, &library, batch, &changes.covers)?
        } else {
            edit::undo_tags(&db, &library, &changes.tags)?
        };
        let (status, title, lines) = match outcome {
            Undone::Conflicts(conflicts) => {
                let mut lines =
                    vec!["These files changed since, so nothing was undone:".to_owned()];
                tracing::warn!(
                    batch,
                    files = conflicts.len(),
                    "undo refused: files changed since"
                );
                lines.extend(conflicts);
                (StatusCode::CONFLICT, "Files changed", lines)
            }
            Undone::Stopped {
                undone,
                of,
                failure,
            } => {
                tracing::warn!(batch, undone, of, "undo stopped: {failure}");
                let lines = vec![
                    format!("Undid {undone} of {}.", count(of, "file")),
                    failure,
                    "Undo again to finish: files already undone are skipped.".to_owned(),
                ];
                (StatusCode::OK, "Undo stopped", lines)
            }
            Undone::Done => {
                db::lock(&db)
                    .execute(
                        "UPDATE batches SET undone_at = ?1 WHERE id = ?2",
                        params![auth::now() as i64, batch],
                    )
                    .context("mark the batch undone")?;
                tracing::info!(batch, "undone: {summary}");
                (StatusCode::OK, "Undone", vec![summary])
            }
        };
        let links = vec![("/history".to_owned(), "History".to_owned())];
        let notice = Notice {
            title,
            lines,
            undo: None,
            links,
        };
        Ok((status, page(notice)).into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SyncState;
    use crate::test_support::{PASSWORD, request, state};

    #[tokio::test]
    async fn writes_wait_for_a_running_sync() {
        let state = state(PASSWORD);
        *state.sync.lock().expect("fresh lock") = SyncState::Running {
            target: "aac".to_owned(),
            done: 0,
            total: 4,
        };
        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("A mirror sync is running"), "{body}");
    }

    #[test]
    fn days_are_named_in_full_unless_recent() {
        assert_eq!(day_label(None, "0 06 12 2026"), "Sunday 6 December 2026");
        assert_eq!(day_label(Some("Today".to_owned()), "0 06 12 2026"), "Today");
    }
}
