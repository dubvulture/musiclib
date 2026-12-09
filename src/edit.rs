//! The tag editor: edits the tags of some tracks of one album at once, as
//! Mp3tag does, and undoes those edits.
//!
//! The album page sends the paths of the ticked tracks. The form shows each
//! field once for all of them: its values, one per line, when every track
//! agrees, else an empty box whose hint names the tracks' values. A box left
//! empty changes nothing; only a field's bin removes it. A preview lists
//! every change per file; only then are the files written,
//! each change recorded in the undo journal first. The history page undoes a
//! whole edit.
//!
//! Writes name files, never an album, whose id changes with every scan. The
//! form carries each file's size and modification time as it saw them: a
//! file changed since, by another tagger or a rescan, stops the write.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Context;
use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::{OptionalExtension, params};
use taglib::FieldChange;

use crate::fields::{self, CanonicalField, Tags};
use crate::scan::{self, OnDisk};
use crate::{AppError, AppState, Notice, count, db, journal, layout, notice, page, write};

// ==============================================================================
// The selected tracks, and the form's rows
// ==============================================================================

/// What the form shows where the selected tracks disagree. Left as it is, it
/// changes nothing.
/// Keys the editor marks for removal up front, with why: left by other
/// formats, they mean nothing in a FLAC file. The mark can be undone.
const LEFTOVERS: &[(&str, &str)] = &[(
    "ITUNSMPB",
    "iTunes gapless data for an AAC encode: unused in FLAC",
)];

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
    /// The values, one per line, when every track agrees; else empty.
    text: String,
    /// No selected track has a value.
    empty: bool,
    /// The tracks disagree: the box starts empty, with this hint naming
    /// their values.
    differs: Option<String>,
    /// The layout needs it: it can be changed, not removed.
    locked: bool,
    /// Why the form starts with it marked for removal, for a leftover key.
    leftover: Option<&'static str>,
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
            differs: None,
            locked: false,
            leftover: None,
        };
        let mut texts: Vec<String> = (tracks.iter())
            .map(|track| row.values(track).join("; "))
            .collect();
        // Numbers in their order (1, 2, 10), then the rest alphabetically.
        texts.sort_by_key(|text| (text.parse::<u64>().map_err(|_| ()), text.clone()));
        texts.dedup();
        match &texts[..] {
            [_] => row.text = row.values(&tracks[0]).join("\n"),
            _ => row.differs = Some(differs(&texts)),
        }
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

    /// The input's id: the key, with what an id cannot hold replaced.
    fn id(&self) -> String {
        let key: String = (self.key.chars())
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        format!("tag-{key}")
    }

    /// Height of the input box: the text's lines, within reason.
    fn lines(&self) -> usize {
        self.text.lines().count().clamp(1, 8)
    }
}

/// The hint of a box whose tracks disagree: how many values, and the first
/// few. A track without the field counts as "none".
fn differs(texts: &[String]) -> String {
    const SHOWN: usize = 3;
    const LONGEST: usize = 30;
    let shown: Vec<String> = (texts.iter())
        .take(SHOWN)
        .map(|text| match text.chars().count() {
            0 => "none".to_owned(),
            n if n > LONGEST => format!("{}…", text.chars().take(LONGEST).collect::<String>()),
            _ => text.clone(),
        })
        .collect();
    let more = if texts.len() > SHOWN { ", …" } else { "" };
    format!(
        "Different on each track, {} values: {}{more}",
        texts.len(),
        shown.join(", ")
    )
}

/// Every canonical field, then every extra key that any of `tracks` holds.
fn rows(tracks: &[Track]) -> Vec<Row> {
    let tags: Vec<&Tags> = tracks.iter().map(|track| &track.tags).collect();
    let needed = layout::needed_fields(&tags);
    let fields = (fields::FIELDS.iter()).map(|field| Row {
        locked: needed.contains(&field.name),
        ..Row::new(tracks, field.key, field.label, Some(field))
    });
    let mut extras: Vec<&str> = (tracks.iter())
        .flat_map(|track| track.tags.keys())
        .filter(|key| fields::field_for_key(key).is_none())
        .collect();
    extras.sort_unstable();
    extras.dedup();
    let extras = extras.into_iter().map(|key| Row {
        leftover: (LEFTOVERS.iter())
            .find(|(leftover, _)| *leftover == key)
            .map(|(_, why)| *why),
        ..Row::new(tracks, key, key, None)
    });
    fields.chain(extras).collect()
}

// ==============================================================================
// From the submitted form to each file's changes
// ==============================================================================

/// A submitted form: the files it was built for, each with the size and
/// modification time it saw, and the text of each input.
pub(crate) struct Submission {
    pub files: Vec<OnDisk>,
    texts: HashMap<String, String>,
    /// The keys whose bin was ticked.
    removed: HashSet<String>,
}

impl Submission {
    /// `None` for a form this app did not make.
    pub fn parse(form: Vec<(String, String)>) -> Option<Self> {
        let mut files: Vec<OnDisk> = Vec::new();
        let mut texts = HashMap::new();
        let mut removed = HashSet::new();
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
            } else if name == "remove" {
                removed.insert(value);
            }
        }
        (!files.is_empty()).then_some(Self {
            files,
            texts,
            removed,
        })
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
    /// Removed by its bin; `values` is then empty.
    removed: bool,
    values: Vec<String>,
}

/// The rows the form changed, with their new values: a ticked bin removes
/// its key, whatever its box holds; a box left empty, or emptied, changes
/// nothing; any other text that differs replaces the values.
fn edits<'a>(rows: &'a [Row], submission: &Submission) -> Vec<Edit<'a>> {
    // Browsers send a textarea's line breaks as CRLF and show a lone CR as
    // one, so both texts compare with every line break as LF.
    let lf = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
    (rows.iter())
        .filter_map(|row| {
            if submission.removed.contains(&row.key) {
                return (!row.empty).then(|| Edit {
                    row,
                    text: String::new(),
                    removed: true,
                    values: Vec::new(),
                });
            }
            let text = lf(submission.texts.get(&row.key)?);
            if text.trim().is_empty() || text == lf(&row.text) {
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
            Some(Edit {
                row,
                text,
                removed: false,
                values,
            })
        })
        .collect()
}

/// One key a write changes in one file.
pub(crate) struct KeyChange {
    pub key: String,
    pub old: Vec<String>,
    pub new: Vec<String>,
}

impl KeyChange {
    pub fn old_text(&self) -> String {
        shown(&self.old)
    }

    pub fn new_text(&self) -> String {
        shown(&self.new)
    }
}

fn one_line(text: &str) -> String {
    text.replace("\r\n", "\n").replace(['\r', '\n'], "; ")
}

fn shown(values: &[String]) -> String {
    match values {
        [] => "(none)".to_owned(),
        _ => values.join("\n"),
    }
}

/// Tracks that get the same values under one key: how a preview shows an
/// edit of many tracks, as one change rather than one per file.
pub(crate) struct ChangeGroup {
    pub key: String,
    pub new: Vec<String>,
    /// Each track's path and the values it had.
    pub tracks: Vec<(String, Vec<String>)>,
}

impl ChangeGroup {
    pub fn kind(&self) -> &'static str {
        if self.new.is_empty() {
            "Removed"
        } else if self.tracks.iter().all(|(_, old)| old.is_empty()) {
            "Added"
        } else {
            "Changed"
        }
    }

    /// The values the tracks had, when they all had the same.
    pub fn old_text(&self) -> Option<String> {
        let first = &self.tracks.first()?.1;
        (self.tracks.iter())
            .all(|(_, old)| old == first)
            .then(|| shown(first))
    }

    pub fn new_text(&self) -> String {
        shown(&self.new)
    }

    /// The old values on one line, as the history lists them. A value may
    /// hold a line break of its own, CR included.
    pub fn old_line(&self) -> Option<String> {
        self.old_text().map(|text| one_line(&text))
    }

    pub fn new_line(&self) -> String {
        one_line(&self.new_text())
    }
}

/// `changes`, (path, change) in file order, grouped by key and new values,
/// in the order each group first appears.
pub(crate) fn group_changes<'a>(
    changes: impl IntoIterator<Item = (&'a str, &'a KeyChange)>,
) -> Vec<ChangeGroup> {
    let mut groups: Vec<ChangeGroup> = Vec::new();
    for (path, change) in changes {
        let track = (path.to_owned(), change.old.clone());
        match (groups.iter_mut()).find(|group| group.key == change.key && group.new == change.new) {
            Some(group) => group.tracks.push(track),
            None => groups.push(ChangeGroup {
                key: change.key.clone(),
                new: change.new.clone(),
                tracks: vec![track],
            }),
        }
    }
    groups
}

/// One file's part of an edit.
pub(crate) struct FilePlan {
    pub path: String,
    pub changes: Vec<KeyChange>,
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
    /// The keys to remove, sent again with the write.
    removed: Vec<String>,
    groups: Vec<ChangeGroup>,
    /// How many files the write changes.
    changed: usize,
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
        // A needed field shows even when empty, so its absence is seen.
        match (row.field, row.empty && !row.locked) {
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

/// Refuses an edit that removes a field the layout needs; `None` if the
/// edit keeps them all.
fn removes_needed(edits: &[Edit]) -> Option<Response> {
    let labels: Vec<&str> = (edits.iter())
        .filter(|edit| edit.row.locked && edit.removed)
        .map(|edit| edit.row.label.as_str())
        .collect();
    (!labels.is_empty()).then(|| {
        let line = format!(
            "The folder layout needs {}: change it rather than remove it.",
            labels.join(", ")
        );
        notice(StatusCode::BAD_REQUEST, "Needed by the layout", vec![line])
    })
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
        let edits = edits(&rows, &submission);
        if let Some(refusal) = removes_needed(&edits) {
            return Ok(refusal);
        }
        let plans = plan(&tracks, &edits);
        let (removals, changes): (Vec<&Edit>, Vec<&Edit>) =
            edits.iter().partition(|edit| edit.removed);
        let texts = (changes.iter())
            .map(|edit| (edit.row.key.clone(), edit.text.clone()))
            .collect();
        let removed = removals.iter().map(|edit| edit.row.key.clone()).collect();
        let groups = group_changes(
            plans
                .iter()
                .flat_map(|plan| (plan.changes.iter()).map(|change| (plan.path.as_str(), change))),
        );
        Ok(page(PreviewPage {
            files: submission.files,
            texts,
            removed,
            groups,
            changed: plans.len(),
        }))
    })
    .await?;
    Ok(response)
}

/// Writes what the preview showed, if no file changed since the editor
/// opened.
pub async fn write(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let Some(submission) = Submission::parse(form) else {
        return Ok(bad_form());
    };
    journal::guarded(&state, move |db, library| {
        let tracks = match tracks_for(&db::lock(&db), &submission)? {
            Ok(tracks) => tracks,
            Err(response) => return Ok(response),
        };
        let changed = journal::changed_on_disk(&library, &submission.files);
        if !changed.is_empty() {
            return Ok(changed_since(changed));
        }

        let rows = rows(&tracks);
        let edits = edits(&rows, &submission);
        if let Some(refusal) = removes_needed(&edits) {
            return Ok(refusal);
        }
        let plans = plan(&tracks, &edits);
        if plans.is_empty() {
            let lines = vec!["Every track already has these values.".to_owned()];
            return Ok(notice(StatusCode::OK, "Nothing to write", lines));
        }
        let folder =
            (plans[0].path.rsplit_once('/')).map_or("the library root", |(folder, _)| folder);
        let summary = format!("Edit tags: {} in {folder}", count(plans.len(), "file"));
        let (batch, written, failure) = write_batch(&db, &library, &summary, &plans)?;

        // Back to the album, which a scan may have renumbered.
        let album_id: Option<i64> = db::lock(&db)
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
}

/// Writes each file's changes, journal first, and stops at the first file
/// that fails. Returns the batch, how many files were written, and why the
/// write stopped.
pub(crate) fn write_batch(
    db: &db::Db,
    library: &Path,
    summary: &str,
    plans: &[FilePlan],
) -> anyhow::Result<(i64, usize, Option<String>)> {
    let batch = journal::start_batch(db, summary)?;
    let mut seq = 0_i64;
    let mut written = Vec::new();
    let mut failure = None;
    for plan in plans {
        // Journal first, so a crash after the write still leaves its undo. If
        // the crash came before the write, undo finds the old values in place
        // and skips the file.
        let first = seq;
        {
            let mut conn = db::lock(db);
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
            db::lock(db)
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
    journal::end_batch(db, batch, written.len(), plans.len(), failure.as_deref())?;
    reindex(db, library, &written)?;
    Ok((batch, written.len(), failure))
}

/// Brings the index in line with files just written, then regroups the
/// albums, which a changed album or album artist moves tracks between.
pub(crate) fn reindex(db: &db::Db, library: &Path, paths: &[&str]) -> anyhow::Result<()> {
    let mut read = Vec::new();
    for path in paths {
        let full = library.join(path);
        let metadata = std::fs::metadata(&full).with_context(|| format!("stat {path}"))?;
        let info = taglib::read_flac(&full).with_context(|| format!("read {path}"))?;
        read.push((OnDisk::new((*path).to_owned(), &metadata), info));
    }
    let mut conn = db::lock(db);
    let tx = conn.transaction().context("begin the reindex")?;
    for (file, info) in &read {
        scan::index_file(&tx, file, info)?;
    }
    scan::rebuild_albums(&tx)?;
    tx.commit().context("commit the reindex")
}

// ==============================================================================
// Undo
// ==============================================================================

/// Puts back the values a tag write replaced, if every file still holds what
/// the write left. A file that already holds the old values, from an undo
/// that stopped halfway, is left as it is.
pub(crate) fn undo_tags(
    db: &db::Db,
    library: &Path,
    changes: &[(String, KeyChange)],
) -> anyhow::Result<journal::Undone> {
    // Check every file before writing any. Files are read from disk, not the
    // index: a tagger may have changed one since the last scan.
    let mut by_file: BTreeMap<&str, Vec<&KeyChange>> = BTreeMap::new();
    for (path, change) in changes {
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
                let held = shown(held).replace('\n', " / ");
                conflicts.push(format!("{path}: {} is now {held}", change.key));
            }
        }
        if !file_reverts.is_empty() {
            reverts.push((*path, file_reverts));
        }
    }
    if !conflicts.is_empty() {
        return Ok(journal::Undone::Conflicts(conflicts));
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
    reindex(db, library, &undone)?;
    Ok(match failure {
        Some(failure) => journal::Undone::Stopped {
            undone: undone.len(),
            of: reverts.len(),
            failure,
        },
        None => journal::Undone::Done,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::test_support::{PASSWORD, SECRET, empty_index, encode, request, scratch};

    fn track(path: &str, pairs: &[(&str, &str)]) -> Track {
        let tags = Tags::from_pairs(pairs);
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

    /// A submission of `pairs` (key, box text) with the bins of `removed`
    /// ticked.
    fn submitted(pairs: &[(&str, &str)], removed: &[&str]) -> Submission {
        Submission {
            files: Vec::new(),
            texts: (pairs.iter())
                .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
                .collect(),
            removed: removed.iter().map(|key| (*key).to_owned()).collect(),
        }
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
    fn a_remove_box_removes_its_key_unless_the_layout_needs_it() {
        let tracks = [track(
            "1.flac",
            &[
                ("ALBUMARTIST", "Igevohatu"),
                ("ALBUM", "YB Kulapeni"),
                ("DATE", "1997"),
                ("TITLE", "Zesafe"),
                ("TRACKNUMBER", "1"),
                ("COMMENT", "Rip"),
                ("iTunSMPB", " 00000000 00000840 000001C0"),
            ],
        )];
        let rows = rows(&tracks);
        let row = |key: &str| rows.iter().find(|row| row.key == key).expect("row exists");
        assert!(row("ALBUMARTIST").locked && !row("COMMENT").locked);
        assert!(row("ITUNSMPB").leftover.is_some() && row("COMMENT").leftover.is_none());

        let form = |pairs: &[(&str, &str)]| {
            let mut form = vec![("file".to_owned(), "0 0 1.flac".to_owned())];
            form.extend(
                pairs
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string())),
            );
            Submission::parse(form).expect("form parses")
        };
        // A ticked box removes its key, whatever its text says.
        let submission = form(&[("tag:COMMENT", "Rip"), ("remove", "COMMENT")]);
        let comment = edits(&rows, &submission);
        assert!(
            matches!(&comment[..], [edit] if edit.row.key == "COMMENT" && edit.values.is_empty())
        );
        assert!(removes_needed(&comment).is_none());
        // A needed field may change, but not go.
        let removed = form(&[("remove", "ALBUMARTIST")]);
        assert!(removes_needed(&edits(&rows, &removed)).is_some());
        let renamed = form(&[("tag:ALBUMARTIST", "Igevohatu & Friends")]);
        assert!(removes_needed(&edits(&rows, &renamed)).is_none());
        // Clearing a box changes nothing: only the bin removes.
        assert!(
            edits(
                &rows,
                &form(&[("tag:COMMENT", ""), ("tag:ALBUMARTIST", " ")])
            )
            .is_empty()
        );
    }

    #[test]
    fn changes_group_by_key_and_new_values() {
        let change = |key: &str, old: &[&str], new: &[&str]| KeyChange {
            key: key.to_owned(),
            old: old.iter().map(|v| v.to_string()).collect(),
            new: new.iter().map(|v| v.to_string()).collect(),
        };
        let changes = [
            (
                "1.flac",
                change("GENRE", &["Eurodance"], &["Electronic", "Ambient"]),
            ),
            ("1.flac", change("ITUNSMPB", &["a"], &[])),
            (
                "2.flac",
                change("GENRE", &["Eurodance"], &["Electronic", "Ambient"]),
            ),
            ("2.flac", change("ITUNSMPB", &["b"], &[])),
            ("2.flac", change("LABEL", &[], &["Warp"])),
        ];
        let groups = group_changes(changes.iter().map(|(path, change)| (*path, change)));
        let summary: Vec<_> = (groups.iter())
            .map(|group| {
                (
                    group.key.as_str(),
                    group.kind(),
                    group.tracks.len(),
                    group.old_text(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("GENRE", "Changed", 2, Some("Eurodance".to_owned())),
                ("ITUNSMPB", "Removed", 2, None),
                ("LABEL", "Added", 1, Some("(none)".to_owned())),
            ]
        );
    }

    #[test]
    fn hints_put_numbers_in_order_and_cut_long_values() {
        let numbers = [
            track("1.flac", &[("TRACKNUMBER", "10")]),
            track("2.flac", &[("TRACKNUMBER", "2")]),
            track("3.flac", &[("TRACKNUMBER", "1")]),
            track("4.flac", &[]),
        ];
        let rows = rows(&numbers);
        let hint = |key: &str| {
            rows.iter()
                .find(|row| row.key == key)
                .and_then(|row| row.differs.clone())
        };
        assert_eq!(
            hint("TRACKNUMBER").as_deref(),
            Some("Different on each track, 4 values: 1, 2, 10, …")
        );
        let long = "x".repeat(40);
        let tracks = [
            track("1.flac", &[("ITUNSMPB", &long)]),
            track("2.flac", &[]),
        ];
        let hint = rows_hint(&tracks, "ITUNSMPB");
        assert_eq!(
            hint,
            format!(
                "Different on each track, 2 values: none, {}…",
                "x".repeat(30)
            )
        );
    }

    fn rows_hint(tracks: &[Track], key: &str) -> String {
        (rows(tracks).into_iter())
            .find(|row| row.key == key)
            .and_then(|row| row.differs)
            .expect("the tracks differ")
    }

    #[test]
    fn rows_show_shared_values_and_hint_at_the_rest() {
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
            (row.text.as_str(), row.empty, row.differs.as_deref())
        };
        // BAND is read as the album artist, so both tracks agree.
        assert_eq!(text("ALBUMARTIST"), ("Igevohatu", false, None));
        let titles = "Different on each track, 2 values: Libeb, Zesafe";
        assert_eq!(text("TITLE"), ("", false, Some(titles)));
        let encoders = "Different on each track, 2 values: none, x";
        assert_eq!(text("ENCODER"), ("", false, Some(encoders)));
        assert_eq!(text("GENRE"), ("", true, None));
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
        let submitted = submitted(
            &[
                ("ALBUMARTIST", "Igevohatu"),
                ("TITLE", ""),
                ("DATE", "1997\r\n\r\n1997-05-21"),
                ("LYRICS", "Line one\r\nLine two"),
                ("ENCODER", "x"),
                ("GENRE", ""),
            ],
            &["ENCODER"],
        );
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
        assert!(edits(&rows, &submitted(&[("DATE", "2017\r\n2017")], &[])).is_empty());
    }

    // ==========================================================================
    // Through the routes, on copies of two clips
    // ==========================================================================

    fn album_of(path: &Path) -> Vec<String> {
        let info = taglib::read_flac(path).expect("clip reads");
        let album = info.fields.into_iter().find(|field| field.key == "ALBUM");
        album.map(|field| field.values).unwrap_or_default()
    }

    #[tokio::test]
    async fn edits_are_previewed_written_and_undone() {
        // Copies of two clips, under target/ as tests write nowhere else.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let library = scratch("edit", "edits_are_previewed_written_and_undone");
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

        let state = AppState::new(SECRET, PASSWORD, empty_index(), library.clone());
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
        assert!(body.contains("Different on each track, 2 values"), "{body}");
        assert!(body.contains("\nYB Kulapeni</textarea>"), "{body}");

        // The preview lists the change in both files and writes nothing.
        let mut form: Vec<String> = (files.iter())
            .map(|file| format!("file={}", encode(file)))
            .collect();
        form.push(format!("tag:ALBUM={}", encode("YB Kulapeni (Remastered)")));
        form.push("tag:TITLE=".to_owned());
        let form = form.join("&");
        let (status, body) = request(&state, "POST", "/edit/preview", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.matches("YB Kulapeni (Remastered)").count(),
            2,
            "one change for both files, and the form: {body}"
        );
        assert!(body.contains("All 2 tracks"), "{body}");
        assert!(body.contains("Write 2 files"), "{body}");
        assert_eq!(album_of(&paths[0]), ["YB Kulapeni"]);
        // A ticked bin shows as a removal, and its write form removes the key.
        let removing = format!("{form}&remove=ITUNSMPB");
        let (_, body) = request(&state, "POST", "/edit/preview", &removing).await;
        assert!(
            body.contains(r#"<span class="chip removed">Removed</span>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<input type="hidden" name="remove" value="ITUNSMPB">"#),
            "{body}"
        );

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

        // Undo refuses while a file holds something other than what the write left...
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
        assert!(
            body.contains(r#"<span class="chip">Undone</span>"#),
            "{body}"
        );
    }
}
