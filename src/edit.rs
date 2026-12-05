//! The tag editor: edits the tags of some tracks of one album at once, as
//! Mp3tag does, and undoes those edits.
//!
//! The album page sends the paths of the ticked tracks. The form shows each
//! field once for all of them: its values, one per line, when every track
//! agrees, else `<multiple>`, which changes nothing unless replaced. A
//! preview lists every change per file; only then are the files written,
//! each change recorded in the undo journal first. The history page undoes a
//! whole edit.
//!
//! Writes name files, never an album, whose id changes with every scan. The
//! form carries each file's size and modification time as it saw them: a
//! file changed since, by another tagger or a rescan, stops the write.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use askama::Template;
use axum::Form;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::{OptionalExtension, params};
use taglib::FieldChange;

use crate::fields::{self, CanonicalField, Tags};
use crate::scan::{self, OnDisk};
use crate::{AppError, AppState, auth, db, page, write};

// ==============================================================================
// The selected tracks, and the form's rows
// ==============================================================================

/// What the form shows where the selected tracks disagree. Left as it is, it
/// changes nothing.
const MULTIPLE: &str = "<multiple>";

/// One selected file, as the index holds it.
struct Track {
    file: OnDisk,
    album_id: Option<i64>,
    tags: Tags,
}

/// The tracks at `paths`, as the index holds them; `None` if it lacks one.
fn load(conn: &rusqlite::Connection, paths: &[String]) -> anyhow::Result<Option<Vec<Track>>> {
    let mut file_query = conn
        .prepare_cached("SELECT id, size, mtime, album_id FROM files WHERE path = ?1")
        .context("prepare the file query")?;
    let mut tag_query = conn
        .prepare_cached("SELECT key, value FROM tags WHERE file_id = ?1 ORDER BY pos")
        .context("prepare the tag query")?;
    let mut tracks = Vec::new();
    for path in paths {
        let found = file_query
            .query_row([path], |row| {
                Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()
            .context("query a file")?;
        let Some((id, size, mtime, album_id)) = found else {
            return Ok(None);
        };
        let mut tags = Tags::default();
        let rows = tag_query
            .query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))
            .context("query a file's tags")?;
        for row in rows {
            let (key, value) = row.context("read a tag row")?;
            tags.push(&key, value);
        }
        let file = OnDisk {
            path: path.clone(),
            size,
            mtime,
        };
        tracks.push(Track {
            file,
            album_id,
            tags,
        });
    }
    Ok(Some(tracks))
}

/// One input of the form: a canonical field, or an extra key.
struct Row {
    /// The input's name: a field's written key, or the extra key itself.
    key: String,
    /// A field's label, or the extra key.
    label: String,
    field: Option<&'static CanonicalField>,
    /// The values, one per line, when every track agrees; else `MULTIPLE`.
    text: String,
    /// No selected track has a value.
    empty: bool,
}

impl Row {
    fn new(
        tracks: &[Track],
        key: &str,
        label: &str,
        field: Option<&'static CanonicalField>,
    ) -> Self {
        let mut row = Row {
            key: key.to_owned(),
            label: label.to_owned(),
            field,
            text: String::new(),
            empty: true,
        };
        let mut texts: Vec<String> = (tracks.iter())
            .map(|track| row.values(track).join("\n"))
            .collect();
        texts.dedup();
        row.text = match &texts[..] {
            [text] => text.clone(),
            _ => MULTIPLE.to_owned(),
        };
        row.empty = tracks.iter().all(|track| row.values(track).is_empty());
        row
    }

    /// A track's values for this row: a field's as the app reads them,
    /// through its aliases, or an extra's under its own key.
    fn values<'a>(&self, track: &'a Track) -> &'a [String] {
        match self.field {
            Some(field) => track.tags.values(field),
            None => track.tags.get(&self.key),
        }
    }

    /// Lyrics and comments are one value that may span lines; every other
    /// row takes one value per line.
    fn one_value(&self) -> bool {
        (self.field).is_some_and(|field| matches!(field.name, "lyrics" | "comment"))
    }

    /// Height of the input box: the text's lines, within reason.
    fn lines(&self) -> usize {
        self.text.lines().count().clamp(1, 8)
    }
}

/// Every canonical field, then every extra key that any of `tracks` holds.
fn rows(tracks: &[Track]) -> Vec<Row> {
    let fields =
        (fields::FIELDS.iter()).map(|field| Row::new(tracks, field.key, field.label, Some(field)));
    let mut extras: Vec<&str> = (tracks.iter())
        .flat_map(|track| track.tags.keys())
        .filter(|key| fields::field_for_key(key).is_none())
        .collect();
    extras.sort_unstable();
    extras.dedup();
    let extras = extras
        .into_iter()
        .map(|key| Row::new(tracks, key, key, None));
    fields.chain(extras).collect()
}

// ==============================================================================
// From the submitted form to each file's changes
// ==============================================================================

/// A submitted form: the files it was built for, each with the size and
/// modification time it saw, and the text of each input.
struct Submission {
    files: Vec<OnDisk>,
    texts: HashMap<String, String>,
}

impl Submission {
    /// `None` for a form this app did not make.
    fn parse(form: Vec<(String, String)>) -> Option<Self> {
        let mut files: Vec<OnDisk> = Vec::new();
        let mut texts = HashMap::new();
        for (name, value) in form {
            if name == "file" {
                // "size mtime path", as `edit.html` writes it.
                let mut parts = value.splitn(3, ' ');
                let size = parts.next()?.parse().ok()?;
                let mtime = parts.next()?.parse().ok()?;
                let path = parts.next()?.to_owned();
                if !files.iter().any(|file| file.path == path) {
                    files.push(OnDisk { path, size, mtime });
                }
            } else if let Some(key) = name.strip_prefix("tag:") {
                texts.insert(key.to_owned(), value);
            }
        }
        (!files.is_empty()).then_some(Self { files, texts })
    }

    fn paths(&self) -> Vec<String> {
        self.files.iter().map(|file| file.path.clone()).collect()
    }
}

/// One row the form changed.
struct Edit<'a> {
    row: &'a Row,
    /// As submitted, with LF line breaks: sent again with the write.
    text: String,
    values: Vec<String>,
}

/// The rows whose text the form changed, with their new values.
fn edits<'a>(rows: &'a [Row], texts: &HashMap<String, String>) -> Vec<Edit<'a>> {
    // Browsers send a textarea's line breaks as CRLF and show a lone CR as
    // one, so both texts compare with every line break as LF.
    let lf = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
    (rows.iter())
        .filter_map(|row| {
            let text = lf(texts.get(&row.key)?);
            if text == lf(&row.text) {
                return None;
            }
            // Blank lines are dropped: TagLib cannot write an empty value.
            let values = if row.one_value() {
                (!text.trim().is_empty())
                    .then(|| text.clone())
                    .into_iter()
                    .collect()
            } else {
                (text.lines())
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_owned)
                    .collect()
            };
            Some(Edit { row, text, values })
        })
        .collect()
}

/// One key a write changes in one file.
struct KeyChange {
    key: String,
    old: Vec<String>,
    new: Vec<String>,
}

impl KeyChange {
    fn old_text(&self) -> String {
        shown(&self.old)
    }

    fn new_text(&self) -> String {
        shown(&self.new)
    }
}

fn shown(values: &[String]) -> String {
    match values {
        [] => "(none)".to_owned(),
        _ => values.join("\n"),
    }
}

/// One file's part of an edit.
struct FilePlan {
    path: String,
    changes: Vec<KeyChange>,
}

/// What `edits` change in each track, leaving out tracks they would not
/// change.
fn plan(tracks: &[Track], edits: &[Edit]) -> Vec<FilePlan> {
    let mut plans = Vec::new();
    for track in tracks {
        let mut changes = Vec::new();
        for edit in edits {
            // A changed field goes under its written key only. The aliases the
            // track holds it under go, as they could keep other values that
            // the app would no longer read.
            let aliases = edit.row.field.map_or(&[][..], |field| field.aliases);
            let keys = std::iter::once((edit.row.key.as_str(), &edit.values[..]))
                .chain(aliases.iter().map(|alias| (*alias, &[][..])));
            for (key, new) in keys {
                let old = track.tags.get(key);
                if old != new {
                    changes.push(KeyChange {
                        key: key.to_owned(),
                        old: old.to_vec(),
                        new: new.to_vec(),
                    });
                }
            }
        }
        if !changes.is_empty() {
            plans.push(FilePlan {
                path: track.file.path.clone(),
                changes,
            });
        }
    }
    plans
}

// ==============================================================================
// Pages
// ==============================================================================

#[derive(Template)]
#[template(path = "edit.html")]
struct EditPage {
    album: String,
    album_id: Option<i64>,
    files: Vec<OnDisk>,
    /// Canonical fields with a value in some track.
    fields: Vec<Row>,
    extras: Vec<Row>,
    empty_fields: Vec<Row>,
}

#[derive(Template)]
#[template(path = "edit_preview.html")]
struct PreviewPage {
    files: Vec<OnDisk>,
    /// Each changed input's key and text, sent again with the write.
    texts: Vec<(String, String)>,
    plans: Vec<FilePlan>,
}

/// A message, with an Undo button when it reports a write.
#[derive(Template)]
#[template(path = "notice.html")]
struct Notice {
    title: &'static str,
    lines: Vec<String>,
    /// A batch to offer to undo.
    undo: Option<i64>,
    /// (href, text) of each link under the message.
    links: Vec<(String, String)>,
}

fn notice(status: StatusCode, title: &'static str, lines: Vec<String>) -> Response {
    let links = vec![("/".to_owned(), "Artists".to_owned())];
    let notice = Notice {
        title,
        lines,
        undo: None,
        links,
    };
    (status, page(notice)).into_response()
}

fn bad_form() -> Response {
    notice(
        StatusCode::BAD_REQUEST,
        "Not an edit form",
        vec!["Open the editor from an album page.".to_owned()],
    )
}

fn not_indexed() -> Response {
    notice(
        StatusCode::CONFLICT,
        "Files not in the index",
        vec!["Some of these files are not in the index. Rescan, then edit again.".to_owned()],
    )
}

fn scan_running() -> Response {
    notice(
        StatusCode::CONFLICT,
        "A scan is running",
        vec!["Write again once the scan ends.".to_owned()],
    )
}

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

// ==============================================================================
// Handlers: form, preview, write
// ==============================================================================

/// The editor for the tracks the album page ticked, sent as `file` paths.
pub async fn form(
    State(state): State<AppState>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let mut paths: Vec<String> = (query.into_iter())
        .filter(|(name, _)| name == "file")
        .map(|(_, path)| path)
        .collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        let lines = vec!["Tick at least one track on the album page.".to_owned()];
        return Ok(notice(StatusCode::BAD_REQUEST, "No tracks", lines));
    }
    let Some(tracks) = db::run(&state.db, move |conn| load(conn, &paths)).await? else {
        return Ok(not_indexed());
    };

    let album = (tracks[0].tags.first(fields::named("album")))
        .unwrap_or("Unknown album")
        .to_owned();
    let album_id = tracks[0].album_id;
    let mut fields = Vec::new();
    let mut extras = Vec::new();
    let mut empty_fields = Vec::new();
    for row in rows(&tracks) {
        match (row.field, row.empty) {
            (None, _) => extras.push(row),
            (Some(_), false) => fields.push(row),
            (Some(_), true) => empty_fields.push(row),
        }
    }
    let files = tracks.into_iter().map(|track| track.file).collect();
    Ok(page(EditPage {
        album,
        album_id,
        files,
        fields,
        extras,
        empty_fields,
    }))
}

/// The tracks a form was built for, or why the form no longer applies: a
/// file the index lacks, or whose entry changed since the form was built.
fn tracks_for(
    conn: &rusqlite::Connection,
    submission: &Submission,
) -> anyhow::Result<Result<Vec<Track>, Response>> {
    let Some(tracks) = load(conn, &submission.paths())? else {
        return Ok(Err(not_indexed()));
    };
    let changed: Vec<String> = (tracks.iter().zip(&submission.files))
        .filter(|(track, seen)| (track.file.size, track.file.mtime) != (seen.size, seen.mtime))
        .map(|(track, _)| track.file.path.clone())
        .collect();
    if !changed.is_empty() {
        return Ok(Err(changed_since(changed)));
    }
    Ok(Ok(tracks))
}

fn changed_since(paths: Vec<String>) -> Response {
    let mut lines = vec!["These files changed since the editor opened, so nothing was written. Open the editor again.".to_owned()];
    lines.extend(paths);
    notice(StatusCode::CONFLICT, "Files changed", lines)
}

/// Every change the form makes, per file, before anything is written.
pub async fn preview(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let Some(submission) = Submission::parse(form) else {
        return Ok(bad_form());
    };
    let response = db::run(&state.db, move |conn| {
        let tracks = match tracks_for(conn, &submission)? {
            Ok(tracks) => tracks,
            Err(response) => return Ok(response),
        };
        let rows = rows(&tracks);
        let edits = edits(&rows, &submission.texts);
        let plans = plan(&tracks, &edits);
        let texts = (edits.iter())
            .map(|edit| (edit.row.key.clone(), edit.text.clone()))
            .collect();
        Ok(page(PreviewPage {
            files: submission.files,
            texts,
            plans,
        }))
    })
    .await?;
    Ok(response)
}

/// Held for each write and undo, from the check that no file changed to the
/// last write: a second click on Write then finds the files changed, rather
/// than writing them twice.
static WRITES: Mutex<()> = Mutex::new(());

/// Writes what the preview showed, if no file changed since the editor
/// opened.
pub async fn write(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let Some(submission) = Submission::parse(form) else {
        return Ok(bad_form());
    };
    // shortcut: a scan started during a write is not stopped, and could index
    // a file as it was before the write until the next scan.
    if scan::is_running(&state.scan) {
        return Ok(scan_running());
    }
    let (db, library) = (state.db.clone(), state.library_dir.clone());
    let response = tokio::task::spawn_blocking(move || -> anyhow::Result<Response> {
        let _writing = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let tracks = match tracks_for(&lock(&db), &submission)? {
            Ok(tracks) => tracks,
            Err(response) => return Ok(response),
        };
        // The index may lag the disk: a tagger may have changed a file
        // since the last scan.
        let changed: Vec<String> = (submission.files.iter())
            .filter(|seen| {
                let now = std::fs::metadata(library.join(&seen.path))
                    .map(|metadata| OnDisk::new(String::new(), &metadata));
                !now.is_ok_and(|now| (now.size, now.mtime) == (seen.size, seen.mtime))
            })
            .map(|seen| seen.path.clone())
            .collect();
        if !changed.is_empty() {
            return Ok(changed_since(changed));
        }

        let rows = rows(&tracks);
        let plans = plan(&tracks, &edits(&rows, &submission.texts));
        if plans.is_empty() {
            let lines = vec!["Every track already has these values.".to_owned()];
            return Ok(notice(StatusCode::OK, "Nothing to write", lines));
        }
        let folder =
            (plans[0].path.rsplit_once('/')).map_or("the library root", |(folder, _)| folder);
        let summary = format!("Edit tags: {} in {folder}", count(plans.len(), "file"));
        let (batch, written, failure) = write_batch(&db, &library, &summary, &plans)?;

        // Back to the album, which a scan may have renumbered.
        let album_id: Option<i64> = lock(&db)
            .query_row(
                "SELECT album_id FROM files WHERE path = ?1",
                [&plans[0].path],
                |row| row.get(0),
            )
            .optional()
            .context("find the album again")?
            .flatten();
        let mut lines = vec![format!(
            "Wrote {} of {}.",
            written,
            count(plans.len(), "file")
        )];
        lines.extend(failure);
        let mut links = Vec::new();
        if let Some(id) = album_id {
            links.push((format!("/albums/{id}"), "Back to the album".to_owned()));
        }
        links.push(("/history".to_owned(), "History".to_owned()));
        let title = if written == plans.len() {
            "Written"
        } else {
            "Write stopped"
        };
        let notice = Notice {
            title,
            lines,
            undo: (written > 0).then_some(batch),
            links,
        };
        Ok(page(notice))
    })
    .await
    .context("join the write thread")??;
    Ok(response)
}

/// The shared connection, locked: for the few statements between file
/// writes, which run without the lock so the library stays browsable.
fn lock(db: &db::Db) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes each file's changes, journal first, and stops at the first file
/// that fails. Returns the batch, how many files were written, and why the
/// write stopped.
fn write_batch(
    db: &db::Db,
    library: &Path,
    summary: &str,
    plans: &[FilePlan],
) -> anyhow::Result<(i64, usize, Option<String>)> {
    let batch: i64 = lock(db)
        .query_row(
            "INSERT INTO batches (created_at, summary) VALUES (?1, ?2) RETURNING id",
            params![auth::now() as i64, summary],
            |row| row.get(0),
        )
        .context("start a batch in the journal")?;
    let mut seq = 0_i64;
    let mut written = Vec::new();
    let mut failure = None;
    for plan in plans {
        // The journal first: a crash after the write still leaves its undo,
        // and undo finds a change a crash kept from being written.
        let first = seq;
        {
            let mut conn = lock(db);
            let tx = conn.transaction().context("begin a journal entry")?;
            for change in &plan.changes {
                tx.execute(
                    "INSERT INTO changes (batch_id, seq, kind, path, key, old, new)
                     VALUES (?1, ?2, 'tag', ?3, ?4, ?5, ?6)",
                    params![
                        batch,
                        seq,
                        plan.path,
                        change.key,
                        serde_json::to_string(&change.old).context("encode old values")?,
                        serde_json::to_string(&change.new).context("encode new values")?,
                    ],
                )
                .context("journal a change")?;
                seq += 1;
            }
            tx.commit().context("commit a journal entry")?;
        }
        let changes: Vec<FieldChange> = (plan.changes.iter())
            .map(|change| FieldChange {
                key: change.key.clone(),
                values: change.new.clone(),
            })
            .collect();
        if let Err(err) = write::write_tags(&library.join(&plan.path), &changes) {
            lock(db)
                .execute(
                    "DELETE FROM changes WHERE batch_id = ?1 AND seq >= ?2",
                    params![batch, first],
                )
                .context("drop the journal entry of a failed write")?;
            failure = Some(format!("{err:#}"));
            break;
        }
        written.push(plan.path.as_str());
    }
    if written.is_empty() {
        lock(db)
            .execute("DELETE FROM batches WHERE id = ?1", [batch])
            .context("drop an empty batch")?;
    }
    reindex(db, library, &written)?;
    Ok((batch, written.len(), failure))
}

/// Brings the index in line with files just written, then regroups the
/// albums, which a changed album or album artist moves tracks between.
fn reindex(db: &db::Db, library: &Path, paths: &[&str]) -> anyhow::Result<()> {
    let mut read = Vec::new();
    for path in paths {
        let full = library.join(path);
        let metadata = std::fs::metadata(&full).with_context(|| format!("stat {path}"))?;
        let info = taglib::read_flac(&full).with_context(|| format!("read {path}"))?;
        read.push((OnDisk::new((*path).to_owned(), &metadata), info));
    }
    let mut conn = lock(db);
    let tx = conn.transaction().context("begin the reindex")?;
    for (file, info) in &read {
        scan::index_file(&tx, file, info)?;
    }
    scan::rebuild_albums(&tx)?;
    tx.commit().context("commit the reindex")
}

// ==============================================================================
// History and undo
// ==============================================================================

struct Batch {
    id: i64,
    /// Local time, as SQLite formats it.
    when: String,
    summary: String,
    undone: bool,
    changes: Vec<(String, KeyChange)>,
}

#[derive(Template)]
#[template(path = "history.html")]
struct HistoryPage {
    batches: Vec<Batch>,
}

/// A batch's changes as (path, change), in the order they were made.
fn batch_changes(
    conn: &rusqlite::Connection,
    batch: i64,
) -> anyhow::Result<Vec<(String, KeyChange)>> {
    let mut statement = conn
        .prepare_cached(
            "SELECT path, key, old, new FROM changes
             WHERE batch_id = ?1 AND kind = 'tag' ORDER BY seq",
        )
        .context("prepare the change query")?;
    let rows = statement
        .query_map([batch], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .context("query the changes")?;
    let mut changes = Vec::new();
    for row in rows {
        let (path, key, old, new) = row.context("read a change row")?;
        let change = KeyChange {
            key,
            old: serde_json::from_str(&old).context("decode old values")?,
            new: serde_json::from_str(&new).context("decode new values")?,
        };
        changes.push((path, change));
    }
    Ok(changes)
}

/// Every write, newest first, each with its Undo button.
pub async fn history(State(state): State<AppState>) -> Result<Response, AppError> {
    let batches = db::run(&state.db, |conn| {
        // shortcut: the last 100 writes only; page through older ones if
        // undoing them ever matters.
        let mut statement = conn
            .prepare(
                "SELECT id, datetime(created_at, 'unixepoch', 'localtime'), summary,
                        undone_at IS NOT NULL
                 FROM batches ORDER BY id DESC LIMIT 100",
            )
            .context("prepare the batch query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .context("query the batches")?;
        let mut batches = Vec::new();
        for row in rows {
            let (id, when, summary, undone) = row.context("read a batch row")?;
            let changes = batch_changes(conn, id)?;
            batches.push(Batch {
                id,
                when,
                summary,
                undone,
                changes,
            });
        }
        Ok(batches)
    })
    .await?;
    Ok(page(HistoryPage { batches }))
}

/// Puts back the values a batch replaced, if every file still holds what the
/// batch wrote. A file that already holds the old values, from an undo that
/// stopped halfway, is left as it is.
pub async fn undo(
    State(state): State<AppState>,
    UrlPath(batch): UrlPath<i64>,
) -> Result<Response, AppError> {
    if scan::is_running(&state.scan) {
        return Ok(scan_running());
    }
    let (db, library) = (state.db.clone(), state.library_dir.clone());
    let response = tokio::task::spawn_blocking(move || -> anyhow::Result<Response> {
        let _writing = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let found: Option<(String, bool)> = lock(&db)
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

        // Check every file before writing any. Files are read from disk, not
        // the index: a tagger may have changed one since the last scan.
        let mut by_file: BTreeMap<String, Vec<KeyChange>> = BTreeMap::new();
        for (path, change) in batch_changes(&lock(&db), batch)? {
            by_file.entry(path).or_default().push(change);
        }
        let mut reverts = Vec::new();
        let mut conflicts = Vec::new();
        for (path, changes) in &by_file {
            let info = match taglib::read_flac(&library.join(path)) {
                Ok(info) => info,
                Err(err) => {
                    conflicts.push(format!("{path}: not readable ({})", err.what()));
                    continue;
                }
            };
            let now: HashMap<&str, &[String]> = (info.fields.iter())
                .map(|field| (field.key.as_str(), &field.values[..]))
                .collect();
            let mut file_reverts = Vec::new();
            for change in changes {
                let held = now.get(change.key.as_str()).copied().unwrap_or_default();
                if held == change.new {
                    file_reverts.push(FieldChange {
                        key: change.key.clone(),
                        values: change.old.clone(),
                    });
                } else if held != change.old {
                    conflicts.push(format!(
                        "{path}: {} is now {}",
                        change.key,
                        shown(held).replace('\n', " / ")
                    ));
                }
            }
            if !file_reverts.is_empty() {
                reverts.push((path.as_str(), file_reverts));
            }
        }
        if !conflicts.is_empty() {
            let mut lines =
                vec!["These files changed since the write, so nothing was undone:".to_owned()];
            lines.extend(conflicts);
            return Ok(notice(StatusCode::CONFLICT, "Files changed", lines));
        }

        let mut undone = Vec::new();
        let mut failure = None;
        for (path, file_reverts) in &reverts {
            if let Err(err) = write::write_tags(&library.join(path), file_reverts) {
                failure = Some(format!("{err:#}"));
                break;
            }
            undone.push(*path);
        }
        reindex(&db, &library, &undone)?;
        let links = vec![("/history".to_owned(), "History".to_owned())];
        if let Some(failure) = failure {
            let lines = vec![
                format!(
                    "Undid {} of {}.",
                    undone.len(),
                    count(reverts.len(), "file")
                ),
                failure,
                "Undo again to finish: files already undone are skipped.".to_owned(),
            ];
            return Ok(page(Notice {
                title: "Undo stopped",
                lines,
                undo: None,
                links,
            }));
        }
        lock(&db)
            .execute(
                "UPDATE batches SET undone_at = ?1 WHERE id = ?2",
                params![auth::now() as i64, batch],
            )
            .context("mark the batch undone")?;
        Ok(page(Notice {
            title: "Undone",
            lines: vec![summary],
            undo: None,
            links,
        }))
    })
    .await
    .context("join the undo thread")??;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;
    use rusqlite::Connection;

    use super::*;
    use crate::test_support::{PASSWORD, SECRET, login_cookie, send};

    fn track(path: &str, pairs: &[(&str, &str)]) -> Track {
        let mut tags = Tags::default();
        for (key, value) in pairs {
            tags.push(key, (*value).to_owned());
        }
        let file = OnDisk {
            path: path.to_owned(),
            size: 0,
            mtime: 0,
        };
        Track {
            file,
            album_id: None,
            tags,
        }
    }

    fn texts(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        (pairs.iter())
            .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
            .collect()
    }

    /// Each plan as "path KEY: old -> new" lines, values joined by " / ".
    fn changes(plans: &[FilePlan]) -> Vec<String> {
        let mut lines = Vec::new();
        for plan in plans {
            for change in &plan.changes {
                lines.push(format!(
                    "{} {}: {} -> {}",
                    plan.path,
                    change.key,
                    change.old.join(" / "),
                    change.new.join(" / ")
                ));
            }
        }
        lines
    }

    #[test]
    fn rows_show_shared_values_and_mark_the_rest_multiple() {
        let tracks = [
            track(
                "1.flac",
                &[("BAND", "Igevohatu"), ("TITLE", "Zesafe"), ("ENCODER", "x")],
            ),
            track(
                "2.flac",
                &[("ALBUMARTIST", "Igevohatu"), ("TITLE", "Libeb")],
            ),
        ];
        let rows = rows(&tracks);
        let text = |key: &str| {
            let row = rows.iter().find(|row| row.key == key).expect("row exists");
            (row.text.as_str(), row.empty)
        };
        // BAND is read as the album artist, so both tracks agree.
        assert_eq!(text("ALBUMARTIST"), ("Igevohatu", false));
        assert_eq!(text("TITLE"), (MULTIPLE, false));
        assert_eq!(text("ENCODER"), (MULTIPLE, false));
        assert_eq!(text("GENRE"), ("", true));
        assert!(
            rows.iter().all(|row| row.key != "BAND"),
            "aliases have no row"
        );
    }

    #[test]
    fn changed_rows_write_their_own_key_and_drop_its_aliases() {
        let tracks = [
            track(
                "1.flac",
                &[
                    ("BAND", "igevohatu"),
                    ("TITLE", "Zesafe"),
                    ("DATE", "1997"),
                    ("ENCODER", "x"),
                ],
            ),
            track(
                "2.flac",
                &[
                    ("ALBUMARTIST", "Igevohatu"),
                    ("TITLE", "Libeb"),
                    ("DATE", "1997"),
                ],
            ),
        ];
        let rows = rows(&tracks);
        let submitted = texts(&[
            ("ALBUMARTIST", "Igevohatu"),
            ("TITLE", MULTIPLE),
            ("DATE", "1997\r\n\r\n1997-05-21"),
            ("LYRICS", "Line one\r\nLine two"),
            ("ENCODER", ""),
            ("GENRE", ""),
        ]);
        let edits = edits(&rows, &submitted);
        assert_eq!(
            changes(&plan(&tracks, &edits)),
            [
                "1.flac ALBUMARTIST:  -> Igevohatu",
                "1.flac BAND: igevohatu -> ",
                "1.flac DATE: 1997 -> 1997 / 1997-05-21",
                "1.flac LYRICS:  -> Line one\nLine two",
                "1.flac ENCODER: x -> ",
                "2.flac DATE: 1997 -> 1997 / 1997-05-21",
                "2.flac LYRICS:  -> Line one\nLine two",
            ]
        );
    }

    #[test]
    fn a_value_holding_a_carriage_return_survives_the_round_trip() {
        // The browser shows the CR as a line break and sends it back as CRLF.
        let tracks = [track("1.flac", &[("DATE", "2017\r2017")])];
        let rows = rows(&tracks);
        assert!(edits(&rows, &texts(&[("DATE", "2017\r\n2017")])).is_empty());
    }

    // ==========================================================================
    // Through the routes, on copies of two clips
    // ==========================================================================

    /// Percent-encodes a form or query value.
    fn encode(text: &str) -> String {
        (text.bytes())
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect()
    }

    async fn request(
        state: &AppState,
        method: &str,
        uri: &str,
        form: &str,
    ) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, login_cookie(state))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .expect("request is well-formed");
        let response = send(state, request).await;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body is in memory");
        (
            status,
            String::from_utf8_lossy(&body.to_bytes()).into_owned(),
        )
    }

    fn album_of(path: &Path) -> Vec<String> {
        let info = taglib::read_flac(path).expect("clip reads");
        let album = info.fields.into_iter().find(|field| field.key == "ALBUM");
        album.map(|field| field.values).unwrap_or_default()
    }

    #[tokio::test]
    async fn edits_are_previewed_written_and_undone() {
        // Copies of two clips, under target/ as tests write nowhere else.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let library = root.join("target/tmp/edit");
        if library.exists() {
            std::fs::remove_dir_all(&library).expect("old test library is removable");
        }
        let album = "Igevohatu/1997 - YB Kulapeni";
        std::fs::create_dir_all(library.join(album)).expect("target/ is writable");
        let clips = ["01 - ZesAfe.flac", "02 - Udakegos Ilebube.flac"];
        for clip in clips {
            let source = root.join("testdata/flac").join(album).join(clip);
            std::fs::copy(source, library.join(album).join(clip))
                .expect("clip is in the checkout: run git lfs pull");
        }
        let paths = clips.map(|clip| library.join(album).join(clip));
        let originals = paths
            .each_ref()
            .map(|path| taglib::read_flac(path).expect("clip reads"));

        let db = db::init(Connection::open_in_memory().expect("in-memory DB opens"))
            .expect("schema applies to an empty DB");
        let state = AppState::new(SECRET, PASSWORD, db, library.clone());
        scan::scan(&state.db, &library, &Default::default()).expect("scan succeeds");
        let files: Vec<String> = {
            let conn = state.db.lock().expect("fresh lock");
            let mut statement = conn
                .prepare("SELECT size || ' ' || mtime || ' ' || path FROM files ORDER BY path")
                .expect("query is valid");
            let rows = statement
                .query_map([], |row| row.get(0))
                .expect("query runs");
            rows.collect::<Result<_, _>>().expect("rows read")
        };

        // The editor: the titles differ, the album is shared.
        let query: Vec<String> = (files.iter())
            .map(|file| format!("file={}", encode(file.splitn(3, ' ').nth(2).expect("path"))))
            .collect();
        let (status, body) =
            request(&state, "GET", &format!("/edit?{}", query.join("&")), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("&#60;multiple&#62;</textarea>"), "{body}");
        assert!(body.contains("\nYB Kulapeni</textarea>"), "{body}");

        // The preview lists the change in both files and writes nothing.
        let mut form: Vec<String> = (files.iter())
            .map(|file| format!("file={}", encode(file)))
            .collect();
        form.push(format!("tag:ALBUM={}", encode("YB Kulapeni (Remastered)")));
        form.push(format!("tag:TITLE={}", encode(MULTIPLE)));
        let form = form.join("&");
        let (status, body) = request(&state, "POST", "/edit/preview", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.matches("YB Kulapeni (Remastered)").count(),
            3,
            "two rows and the form: {body}"
        );
        assert!(body.contains("Write 2 files"), "{body}");
        assert_eq!(album_of(&paths[0]), ["YB Kulapeni"]);

        // The write changes both files, the journal and the index.
        let (status, body) = request(&state, "POST", "/edit/write", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Wrote 2 of 2 files."), "{body}");
        for path in &paths {
            assert_eq!(album_of(path), ["YB Kulapeni (Remastered)"]);
        }
        let (journaled, indexed): (i64, i64) = state
            .db
            .lock()
            .expect("fresh lock")
            .query_row(
                "SELECT (SELECT count(*) FROM changes),
                        (SELECT count(*) FROM albums WHERE album = 'YB Kulapeni (Remastered)')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("counts run");
        assert_eq!((journaled, indexed), (2, 1));

        // The same form again is stale: the files changed since it was built.
        let (status, body) = request(&state, "POST", "/edit/write", &form).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Undo refuses while a file holds something else than the write left...
        let tamper = |album: &str| {
            let change = FieldChange {
                key: "ALBUM".to_owned(),
                values: vec![album.to_owned()],
            };
            taglib::write_flac(&paths[1], &[change]).expect("clip copy is writable");
        };
        tamper("Kid A");
        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("ALBUM is now Kid A"), "{body}");
        assert_eq!(album_of(&paths[0]), ["YB Kulapeni (Remastered)"]);

        // ...then puts back every tag as it was.
        tamper("YB Kulapeni (Remastered)");
        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for (path, original) in paths.iter().zip(&originals) {
            let now = taglib::read_flac(path).expect("clip reads");
            assert_eq!(write::fields(&now), write::fields(original));
        }
        let (status, body) = request(&state, "GET", "/history", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("Edit tags: 2 files in Igevohatu/1997 - YB Kulapeni"),
            "{body}"
        );
        assert!(body.contains("<small>Undone</small>"), "{body}");
    }
}
