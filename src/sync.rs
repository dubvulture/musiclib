//! Mirror sync: brings a target's folder in line with the library.
//!
//! A plan compares every indexed FLAC with the mirror file at the same path
//! in the target, by that file's sync tag (see `mirror`):
//!
//! | Mirror file at the FLAC's path        | Action                         |
//! |---------------------------------------|--------------------------------|
//! | made from its audio, settings, tags   | none: in sync                  |
//! | made from its audio and settings      | retag                          |
//! | anything else, or no sync tag         | encode                         |
//! | none, but one elsewhere has its audio | move it there (then retag)     |
//! | none                                  | encode                         |
//!
//! A mirror file no FLAC claims is an orphan, kept unless ticked on the plan
//! page. Each folder holding tracks gets a copy of its `folder.jpg`.
//!
//! The plan reads the index, so files changed outside the app since the last
//! scan are planned from their old tags. The run reads every FLAC it encodes
//! or retags afresh, so what it writes is current either way; the next sync,
//! after a rescan, settles the rest.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use anyhow::{Context, bail};
use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use rusqlite::Connection;
use serde::Deserialize;

use crate::fields::Tags;
use crate::mirror::{self, Format, PARTIAL_ENCODE, PARTIAL_RETAG, Profile, SyncTag};
use crate::targets::{self, Manifest};
use crate::{AppError, AppState, db, journal, notice, page, scan};

/// The hidden file a `folder.jpg` is copied in, beside it.
const PARTIAL_COVER: &str = ".folder.jpg.copying";

// ==============================================================================
// The plan
// ==============================================================================

/// A FLAC and its mirror file: paths relative to the library and the target.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub source: String,
    pub output: String,
}

#[derive(Debug, PartialEq)]
pub struct Encode {
    pub job: Job,
    /// Why it is encoded, for the plan page.
    pub why: &'static str,
}

#[derive(Debug, PartialEq)]
pub struct Move {
    /// Where the mirror file is now.
    pub from: String,
    /// Where it goes, and its FLAC.
    pub job: Job,
    /// Whether its tags differ from the FLAC's too.
    pub retag: bool,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub in_sync: usize,
    pub encode: Vec<Encode>,
    pub retag: Vec<Job>,
    pub moves: Vec<Move>,
    /// `folder.jpg` files to copy, from the library to the target.
    pub covers: Vec<Job>,
    /// Mirror files and `folder.jpg` files no FLAC or library folder claims.
    pub orphans: Vec<String>,
    /// Hidden files an interrupted run left, which the next run removes.
    pub leftovers: Vec<String>,
}

impl Plan {
    /// Whether a run would change anything but the orphans.
    pub fn is_done(&self) -> bool {
        self.encode.is_empty()
            && self.retag.is_empty()
            && self.moves.is_empty()
            && self.covers.is_empty()
            && self.leftovers.is_empty()
    }
}

/// An indexed FLAC, as the plan needs it.
struct Track {
    path: String,
    /// Its STREAMINFO MD5: all zeros if unset, as the encoder records.
    audio: [u8; 16],
    tags: Tags,
}

fn tracks(conn: &Connection) -> anyhow::Result<Vec<Track>> {
    let mut query = conn
        .prepare(
            "SELECT f.path, f.audio_md5, t.key, t.value FROM files f
             LEFT JOIN tags t ON t.file_id = f.id ORDER BY f.path, t.pos",
        )
        .context("prepare the track query")?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .context("query the tracks")?;
    let mut tracks: Vec<Track> = Vec::new();
    for row in rows {
        let (path, md5, key, value) = row.context("read a track row")?;
        if tracks.last().is_none_or(|track| track.path != path) {
            tracks.push(Track {
                path,
                audio: (md5.and_then(|md5| md5.try_into().ok())).unwrap_or([0; 16]),
                tags: Tags::default(),
            });
        }
        if let (Some(key), Some(value)) = (key, value) {
            let track = tracks.last_mut().expect("pushed above");
            track.tags.push(&key, value);
        }
    }
    Ok(tracks)
}

/// The mirror file's path for the FLAC at `source`: the same, with the
/// profile's extension.
fn output_path(source: &str, extension: &str) -> String {
    // The scan indexes `.flac` files whatever the extension's case.
    let stem = match source.len().checked_sub(".flac".len()) {
        Some(at) if source.is_char_boundary(at) && source[at..].eq_ignore_ascii_case(".flac") => {
            &source[..at]
        }
        _ => source,
    };
    format!("{stem}.{extension}")
}

/// What the target's folder holds, by path relative to it.
#[derive(Default)]
struct Found {
    /// Mirror files, with their sync tag if they have one this app wrote.
    outputs: BTreeMap<String, Option<SyncTag>>,
    covers: BTreeSet<String>,
    leftovers: Vec<String>,
}

/// Lists the target's mirror files, `folder.jpg` files and leftovers. Other
/// files, NAS litter and symlinks are left alone, as are names that are not
/// UTF-8, which the index could not hold either.
///
/// Mirror files of every format are listed, not only the profile's: those of
/// a format the target no longer uses are orphans, as their sync tags name
/// other settings, so a change of format removes the old files.
fn walk(root: &Path, folder: &Path, found: &mut Found) -> anyhow::Result<()> {
    let entries = fs::read_dir(folder).with_context(|| format!("list {}", folder.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", folder.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        let Some(relative) = (path.strip_prefix(root).ok()).and_then(|path| path.to_str()) else {
            continue;
        };
        let relative = relative.to_owned();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if scan::is_litter(entry.file_name().as_ref()) {
            let partial = [PARTIAL_ENCODE, PARTIAL_RETAG]
                .iter()
                .any(|end| name.ends_with(end))
                || name == PARTIAL_COVER;
            if kind.is_file() && partial {
                found.leftovers.push(relative);
            }
            continue;
        }
        if kind.is_dir() {
            walk(root, &path, found)?;
        } else if kind.is_file() && name == "folder.jpg" {
            found.covers.insert(relative);
        } else if kind.is_file() && mirror::is_mirror_file(&path) {
            // An unreadable file is re-encoded where a FLAC claims it, and an
            // orphan elsewhere.
            let tag = mirror::read_sync(&path).ok().flatten();
            found.outputs.insert(relative, tag);
        }
    }
    Ok(())
}

/// Plans the sync of the target in `target`, with `profile`, from the index.
pub fn plan(db: &db::Db, library: &Path, target: &Path, profile: &Profile) -> anyhow::Result<Plan> {
    let tracks = tracks(&db::lock(db))?;
    let mut found = Found::default();
    walk(target, target, &mut found)?;
    let format = Format::of(profile)?;
    let profile_hash = profile.hash();
    let mut plan = Plan {
        leftovers: found.leftovers,
        ..Plan::default()
    };

    // First the mirror files at their FLAC's path, so that a move never takes
    // a file another FLAC claims where it is.
    let mut claimed = HashSet::new();
    let mut missing = Vec::new();
    for track in &tracks {
        let job = Job {
            source: track.path.clone(),
            output: output_path(&track.path, &profile.extension),
        };
        let wanted = SyncTag::new(&track.audio, &format.items(&track.tags), profile);
        let Some(tag) = found.outputs.get(&job.output) else {
            missing.push((job, wanted));
            continue;
        };
        claimed.insert(job.output.clone());
        let why = match tag {
            None => Some("no sync tag"),
            Some(tag) if tag.audio != wanted.audio => Some("audio changed"),
            Some(tag) if tag.profile != profile_hash => Some("settings changed"),
            Some(_) => None,
        };
        match (why, tag) {
            (Some(why), _) => plan.encode.push(Encode { job, why }),
            (None, Some(tag)) if tag.tags != wanted.tags => plan.retag.push(job),
            _ => plan.in_sync += 1,
        }
    }

    // Then the FLACs whose mirror file is missing: a file elsewhere made from
    // the same audio with the same settings is moved, which is what a FLAC
    // moved or renamed in the library leaves.
    let mut by_audio: HashMap<&str, Vec<(&String, &SyncTag)>> = HashMap::new();
    for (path, tag) in &found.outputs {
        if let Some(tag) = tag
            && !claimed.contains(path)
            && tag.profile == profile_hash
        {
            by_audio
                .entry(tag.audio.as_str())
                .or_default()
                .push((path, tag));
        }
    }
    for (job, wanted) in missing {
        match by_audio.get_mut(wanted.audio.as_str()).and_then(Vec::pop) {
            Some((from, tag)) => {
                claimed.insert(from.clone());
                plan.moves.push(Move {
                    from: from.clone(),
                    retag: tag.tags != wanted.tags,
                    job,
                });
            }
            None => plan.encode.push(Encode { job, why: "new" }),
        }
    }

    // Covers: a copy of each library folder's `folder.jpg`, in the same
    // folder of the target, for every folder holding tracks.
    let folders: BTreeSet<&str> = (tracks.iter())
        .map(|track| track.path.rsplit_once('/').map_or("", |(folder, _)| folder))
        .collect();
    let mut wanted_covers = HashSet::new();
    for folder in folders {
        let cover = if folder.is_empty() {
            "folder.jpg".to_owned()
        } else {
            format!("{folder}/folder.jpg")
        };
        let Ok(source) = fs::metadata(library.join(&cover)) else {
            continue;
        };
        wanted_covers.insert(cover.clone());
        // A copy keeps its source's modification time, so size and time tell
        // a current copy without reading either image.
        let stamp = |metadata: &fs::Metadata| (metadata.len(), metadata.modified().ok());
        let copied = fs::metadata(target.join(&cover)).ok();
        if copied.as_ref().map(stamp) != Some(stamp(&source)) {
            plan.covers.push(Job {
                source: cover.clone(),
                output: cover,
            });
        }
    }

    plan.orphans = (found.outputs.keys())
        .filter(|path| !claimed.contains(*path))
        .chain(
            found
                .covers
                .iter()
                .filter(|path| !wanted_covers.contains(*path)),
        )
        .cloned()
        .collect();
    plan.orphans.sort();
    Ok(plan)
}

// ==============================================================================
// The run
// ==============================================================================

/// What a run did.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub moved: usize,
    pub retagged: usize,
    pub encoded: usize,
    pub covers: usize,
    pub deleted: usize,
    /// Earlier settings dropped from the manifest's history, as no file
    /// uses them any more.
    pub pruned: usize,
    /// Files that failed, as (path in the target, reason).
    pub failures: Vec<(String, String)>,
    pub seconds: f64,
}

#[derive(Clone, Debug, Default)]
pub enum SyncState {
    #[default]
    Idle,
    Running {
        target: String,
        done: usize,
        total: usize,
    },
    Done {
        target: String,
        summary: Summary,
    },
    /// The run stopped before its end.
    Failed {
        target: String,
        error: String,
    },
}

pub type Progress = Arc<Mutex<SyncState>>;

fn lock(progress: &Progress) -> MutexGuard<'_, SyncState> {
    progress.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts one more step of the running sync.
fn step(progress: &Progress) {
    if let SyncState::Running { done, .. } = &mut *lock(progress) {
        *done += 1;
    }
}

/// Syncs the target in `folder`, planning again from scratch, and deletes
/// the orphans in `delete` that are still orphans. Encodes run on `workers`
/// threads; the rest runs one file at a time.
pub fn run(
    db: &db::Db,
    library: &Path,
    mirrors: &Path,
    folder: &str,
    delete: &HashSet<String>,
    workers: usize,
    progress: &Progress,
) -> anyhow::Result<Summary> {
    let started = Instant::now();
    let target = mirrors.join(folder);
    let profile = targets::read_manifest(&target)?.profile;
    let plan = plan(db, library, &target, &profile)?;
    let delete: Vec<&String> = plan
        .orphans
        .iter()
        .filter(|path| delete.contains(*path))
        .collect();
    if let SyncState::Running { total, .. } = &mut *lock(progress) {
        *total = plan.moves.len()
            + plan.retag.len()
            + plan.encode.len()
            + plan.covers.len()
            + delete.len();
    }
    let mut summary = Summary::default();

    for leftover in &plan.leftovers {
        // Best effort: one that stays is listed again next time.
        let _ = fs::remove_file(target.join(leftover));
    }

    // Moves first, so their files are in place for their retags. A move onto
    // a file that appeared since the plan becomes an encode, which replaces
    // that file safely.
    let mut encode: Vec<Job> = plan.encode.into_iter().map(|encode| encode.job).collect();
    let mut retag = plan.retag;
    let mut failures = Vec::new();
    for planned in plan.moves {
        let to = target.join(&planned.job.output);
        if to.exists() {
            encode.push(planned.job);
            continue;
        }
        let moved = (to.parent().map_or(Ok(()), fs::create_dir_all))
            .and_then(|()| fs::rename(target.join(&planned.from), &to));
        match moved {
            Ok(()) => {
                summary.moved += 1;
                if planned.retag {
                    retag.push(planned.job);
                }
            }
            Err(error) => failures.push((planned.from, format!("move: {error}"))),
        }
        step(progress);
    }

    // Retags, through a copy each. One whose FLAC changed since the plan is
    // encoded instead.
    for job in retag {
        match mirror::retag(
            &library.join(&job.source),
            &profile,
            &target.join(&job.output),
        ) {
            Ok(true) => summary.retagged += 1,
            Ok(false) => encode.push(job),
            Err(error) => failures.push((job.output, format!("{error:#}"))),
        }
        step(progress);
    }

    // Encodes, the slow part, on `workers` threads.
    let next = AtomicUsize::new(0);
    let encoded = AtomicUsize::new(0);
    let encode_failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers.clamp(1, encode.len().max(1)) {
            scope.spawn(|| {
                while let Some(job) = encode.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let made = mirror::encode(
                        &library.join(&job.source),
                        &profile,
                        &target.join(&job.output),
                    );
                    match made {
                        Ok(()) => _ = encoded.fetch_add(1, Ordering::Relaxed),
                        Err(error) => (encode_failures.lock())
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((job.output.clone(), format!("{error:#}"))),
                    }
                    step(progress);
                }
            });
        }
    });
    summary.encoded = encoded.into_inner();
    failures.extend(
        encode_failures
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner),
    );

    for job in plan.covers {
        match copy_cover(&library.join(&job.source), &target.join(&job.output)) {
            Ok(()) => summary.covers += 1,
            Err(error) => failures.push((job.output, format!("{error:#}"))),
        }
        step(progress);
    }

    for path in delete {
        match fs::remove_file(target.join(path)) {
            Ok(()) => summary.deleted += 1,
            Err(error) => failures.push((path.clone(), format!("delete: {error}"))),
        }
        step(progress);
    }

    remove_empty_folders(&target, &target);

    // Earlier settings no file uses any more leave the history. The manifest
    // is read again, as its settings may have been changed during the run.
    let mut found = Found::default();
    walk(&target, &target, &mut found)?;
    let used: BTreeSet<String> = (found.outputs.into_values().flatten())
        .map(|tag| tag.profile)
        .collect();
    let mut manifest: Manifest = targets::read_manifest(&target)?;
    let before = manifest.history.len();
    manifest.history.retain(|hash, _| used.contains(hash));
    summary.pruned = before - manifest.history.len();
    if summary.pruned > 0 {
        targets::write_manifest(&target, &manifest)?;
    }

    failures.sort();
    summary.failures = failures;
    summary.seconds = started.elapsed().as_secs_f64();
    Ok(summary)
}

/// Copies a `folder.jpg` through a hidden file renamed into place.
fn copy_cover(source: &Path, output: &Path) -> anyhow::Result<()> {
    let folder = output.parent().context("check the cover is in a folder")?;
    fs::create_dir_all(folder).context("create the cover's folder")?;
    let partial = folder.join(PARTIAL_COVER);
    let copied = fs::copy(source, &partial).and_then(|_| {
        // The source's modification time marks the copy current; see `plan`.
        let file = fs::File::options().write(true).open(&partial)?;
        file.set_modified(fs::metadata(source)?.modified()?)?;
        file.sync_all()?;
        fs::rename(&partial, output)
    });
    if copied.is_err() {
        let _ = fs::remove_file(&partial);
    }
    copied.with_context(|| format!("copy {}", source.display()))
}

/// Removes the folders under `folder` left empty, deepest first. A folder
/// holding anything, NAS litter included, stays.
fn remove_empty_folders(root: &Path, folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_folders(root, &entry.path());
        }
    }
    if folder != root {
        // Fails, harmlessly, unless the folder is empty.
        let _ = fs::remove_dir(folder);
    }
}

// ==============================================================================
// Pages
// ==============================================================================

/// Whether a sync is running.
pub(crate) fn is_running(progress: &Progress) -> bool {
    matches!(*lock(progress), SyncState::Running { .. })
}

#[derive(Deserialize)]
pub struct TargetQuery {
    folder: String,
}

#[derive(Template)]
#[template(path = "sync_plan.html")]
struct PlanPage {
    folder: String,
    name: String,
    profile: String,
    plan: Plan,
}

impl PlanPage {
    /// The bar's segments, as (class, CSS width): the mirror's tracks in
    /// sync, to encode, to retag and to move, the empty ones left out.
    fn segments(&self) -> Vec<(&'static str, String)> {
        let plan = &self.plan;
        let counts = [
            ("in-sync", plan.in_sync),
            ("encode", plan.encode.len()),
            ("retag", plan.retag.len()),
            ("move", plan.moves.len()),
        ];
        let tracks: usize = counts.iter().map(|(_, count)| count).sum();
        (counts.into_iter())
            .filter(|(_, count)| *count > 0)
            .map(|(class, count)| {
                let share = count as f64 * 100.0 / tracks as f64;
                (class, format!("{share:.2}%"))
            })
            .collect()
    }
}

/// The plan page of the target in `folder`, with the run form.
pub async fn preview(
    State(state): State<AppState>,
    Query(query): Query<TargetQuery>,
) -> Result<Response, AppError> {
    if scan::is_running(&state.scan) {
        return Ok(journal::scan_running());
    }
    if matches!(*lock(&state.sync), SyncState::Running { .. }) {
        return Ok(Redirect::to("/sync").into_response());
    }
    let (db, library, mirrors) = (
        state.db.clone(),
        state.library_dir.clone(),
        state.mirrors_dir.clone(),
    );
    let folder = query.folder;
    let planned = tokio::task::spawn_blocking(move || {
        let target = target_folder(&mirrors, &folder)?;
        let manifest = targets::read_manifest(&target)?;
        let plan = plan(&db, &library, &target, &manifest.profile)?;
        anyhow::Ok(PlanPage {
            folder,
            name: manifest.name,
            profile: manifest.profile.hash(),
            plan,
        })
    })
    .await?;
    Ok(match planned {
        Ok(planned) => page(planned),
        Err(error) => notice(
            StatusCode::BAD_REQUEST,
            "Cannot plan the sync",
            vec![format!("{error:#}")],
        ),
    })
}

/// The target folder named `folder`, which must hold a manifest.
fn target_folder(mirrors: &Path, folder: &str) -> anyhow::Result<PathBuf> {
    targets::check_folder_name(folder)?;
    let target = mirrors.join(folder);
    if !target.join(targets::MANIFEST).is_file() {
        bail!("{folder} is not a mirror target");
    }
    Ok(target)
}

/// Starts the sync the plan page's form asks for, unless one is running.
pub async fn start(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    if scan::is_running(&state.scan) {
        return Ok(journal::scan_running());
    }
    let field = |name: &'static str| {
        form.iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let Some(folder) = field("folder").next() else {
        let lines = vec!["Open the sync from the Mirrors page.".to_owned()];
        return Ok(notice(StatusCode::BAD_REQUEST, "Not a sync form", lines));
    };
    if let Err(error) = target_folder(&state.mirrors_dir, &folder) {
        let lines = vec![format!("{error:#}")];
        return Ok(notice(StatusCode::BAD_REQUEST, "Cannot sync", lines));
    }
    let delete: HashSet<String> = field("delete").collect();
    // Marked running under the write lock, which runs check it under, so no
    // tag write, move or cover fix changes files a sync is reading. A write
    // under way is short: the sync waits for it.
    let (sync, target) = (state.sync.clone(), folder.clone());
    let started = tokio::task::spawn_blocking(move || {
        let _writing = journal::writing();
        let mut current = lock(&sync);
        if matches!(*current, SyncState::Running { .. }) {
            return false;
        }
        *current = SyncState::Running {
            target,
            done: 0,
            total: 0,
        };
        true
    })
    .await
    .context("join the starting thread")?;
    if !started {
        return Ok(Redirect::to("/sync").into_response());
    }
    tracing::info!(target = folder, delete = delete.len(), "sync started");
    let progress = state.sync.clone();
    let finished = state.syncs_finished.clone();
    tokio::spawn(async move {
        let job = {
            let progress = progress.clone();
            tokio::task::spawn_blocking(move || {
                run(
                    &state.db,
                    &state.library_dir,
                    &state.mirrors_dir,
                    &folder,
                    &delete,
                    state.workers,
                    &progress,
                )
                .map(|summary| (folder, summary))
            })
        };
        let target = match &*lock(&progress) {
            SyncState::Running { target, .. } => target.clone(),
            _ => String::new(),
        };
        let outcome = match job.await {
            Ok(Ok((target, summary))) => SyncState::Done { target, summary },
            Ok(Err(error)) => SyncState::Failed {
                target,
                error: format!("{error:#}"),
            },
            Err(error) => SyncState::Failed {
                target,
                error: format!("the sync crashed: {error}"),
            },
        };
        match &outcome {
            SyncState::Done { target, summary } => {
                for (path, reason) in &summary.failures {
                    tracing::warn!(target, "sync: {path}: {reason}");
                }
                tracing::info!(
                    target,
                    encoded = summary.encoded,
                    retagged = summary.retagged,
                    moved = summary.moved,
                    covers = summary.covers,
                    deleted = summary.deleted,
                    failed = summary.failures.len(),
                    seconds = summary.seconds,
                    "sync done",
                );
            }
            SyncState::Failed { target, error } => {
                tracing::error!(target, "sync failed: {error}");
            }
            _ => {}
        }
        *lock(&progress) = outcome;
        finished.fetch_add(1, Ordering::Relaxed);
    });
    Ok(Redirect::to("/sync").into_response())
}

#[derive(Template)]
#[template(path = "sync.html")]
struct StatusPage {
    state: SyncState,
}

impl StatusPage {
    fn running(&self) -> bool {
        matches!(self.state, SyncState::Running { .. })
    }
}

/// The running or last sync.
pub async fn status(State(state): State<AppState>) -> Response {
    let current = lock(&state.sync).clone();
    page(StatusPage { state: current })
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;
    use crate::targets::PRESETS;
    use crate::test_support::{
        PASSWORD, copy_tree, empty_index, encode, request, scratch, state, tree,
    };

    const ARTIST: &str = "testdata/flac/Lisobu/Notehon & LIh";
    const FIRST: &str = "2009 - Mozu - Gelo Ofe";
    const SECOND: &str = "2011 - Iha - Dehula";

    #[test]
    fn mirror_files_take_their_flac_path() {
        assert_eq!(output_path("A/01 - Song.flac", "m4a"), "A/01 - Song.m4a");
        assert_eq!(output_path("A/01 - Song.FLAC", "m4a"), "A/01 - Song.m4a");
        assert_eq!(output_path("Città/Perché.flac", "m4a"), "Città/Perché.m4a");
    }

    /// A library of two albums, indexed, and an empty target with VBR 5.
    fn setup(test: &str) -> (db::Db, PathBuf, PathBuf) {
        let root = scratch("sync", test);
        let (library, target) = (root.join("library"), root.join("mirrors/aac"));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(ARTIST);
        for album in [FIRST, SECOND] {
            copy_tree(&source.join(album), &library.join("Artist").join(album));
        }
        let db = empty_index();
        scan::scan(&db, &library, &Default::default())
            .expect("scan succeeds: run git lfs pull first");
        fs::create_dir_all(&target).expect("scratch is writable");
        let manifest = Manifest::new("Phone".to_owned(), PRESETS[0].profile());
        targets::write_manifest(&target, &manifest).expect("manifest writes");
        (db, library, target)
    }

    fn sync(db: &db::Db, library: &Path, target: &Path, delete: &[&str]) -> Summary {
        let delete = delete.iter().map(|path| (*path).to_owned()).collect();
        let (mirrors, folder) = (target.parent().expect("in mirrors"), "aac");
        let summary = run(
            db,
            library,
            mirrors,
            folder,
            &delete,
            2,
            &Progress::default(),
        )
        .expect("sync runs");
        assert_eq!(summary.failures, [], "no file fails");
        summary
    }

    fn plan_of(db: &db::Db, library: &Path, target: &Path) -> Plan {
        let profile = targets::read_manifest(target)
            .expect("manifest reads")
            .profile;
        plan(db, library, target, &profile).expect("plan succeeds")
    }

    fn set_title(library: &Path, path: &str, title: &str) {
        let change = taglib::FieldChange {
            key: "TITLE".to_owned(),
            values: vec![title.to_owned()],
        };
        taglib::write_flac(&library.join(path), &[change]).expect("FLAC writes");
    }

    #[test]
    fn a_sync_encodes_retags_moves_and_cleans_up() {
        let (db, library, target) = setup("cycle");
        let rescan = || scan::scan(&db, &library, &Default::default()).expect("scan succeeds");
        let first = format!("Artist/{FIRST}");

        // First sync: every track encoded, every cover copied.
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.encode.len(), 4);
        assert!(plan.encode.iter().all(|encode| encode.why == "new"));
        assert_eq!(plan.covers.len(), 2);
        let summary = sync(&db, &library, &target, &[]);
        assert_eq!((summary.encoded, summary.covers), (4, 2));
        assert_eq!(
            tree(&target),
            [
                format!("{first}/01 - Mozu.m4a"),
                format!("{first}/02 - Gelo Ofe.m4a"),
                format!("{first}/folder.jpg"),
                format!("Artist/{SECOND}/01 - Iha.m4a"),
                format!("Artist/{SECOND}/02 - Dehula.m4a"),
                format!("Artist/{SECOND}/folder.jpg"),
            ]
        );
        let plan = plan_of(&db, &library, &target);
        assert!(plan.is_done() && plan.orphans.is_empty(), "{plan:?}");
        assert_eq!(plan.in_sync, 4);

        // A tag edit is a retag, which keeps the audio as it was.
        let mirrored = target.join(format!("{first}/01 - Mozu.m4a"));
        let audio = |path: &Path| {
            let bytes = fs::read(path).expect("mirror file reads");
            // The `mdat` atom, from its 32-bit size before its name.
            let at = (bytes.windows(4))
                .position(|window| window == b"mdat")
                .expect("has audio")
                - 4;
            let size = u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as usize;
            bytes[at..at + size].to_vec()
        };
        let before = audio(&mirrored);
        set_title(&library, &format!("{first}/01 - Mozu.flac"), "Renamed");
        rescan();
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.retag.len(), 1, "{plan:?}");
        assert!(plan.encode.is_empty(), "{plan:?}");
        assert_eq!(sync(&db, &library, &target, &[]).retagged, 1);
        let items = taglib::read_mp4(&mirrored).expect("mirror file reads");
        assert!(
            items
                .iter()
                .any(|item| item.name == "©nam" && item.values == ["Renamed"])
        );
        assert_eq!(audio(&mirrored), before, "a retag leaves the audio alone");

        // A moved album moves its mirror files, and its old folder goes.
        fs::rename(library.join(&first), library.join("Artist/Moved")).expect("rename works");
        rescan();
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.moves.len(), 2, "{plan:?}");
        assert!(plan.encode.is_empty(), "{plan:?}");
        assert_eq!(
            plan.orphans,
            [format!("{first}/folder.jpg")],
            "the old cover"
        );
        let summary = sync(&db, &library, &target, &[&format!("{first}/folder.jpg")]);
        assert_eq!((summary.moved, summary.covers, summary.deleted), (2, 1, 1));
        assert!(
            !target.join(&first).exists(),
            "the emptied folder is removed"
        );
        assert!(plan_of(&db, &library, &target).is_done());

        // A FLAC gone leaves an orphan, kept unless ticked. Other files and
        // leftovers of an interrupted run: kept, and removed.
        fs::remove_file(library.join("Artist/Moved/02 - Gelo Ofe.flac")).expect("removes");
        rescan();
        fs::write(target.join("notes.txt"), "mine").expect("writes");
        let leftover = target.join(format!("Artist/{SECOND}/.01 - Iha.m4a.encoding"));
        fs::write(&leftover, "half").expect("writes");
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.orphans, ["Artist/Moved/02 - Gelo Ofe.m4a"]);
        assert_eq!(plan.leftovers.len(), 1);
        assert_eq!(sync(&db, &library, &target, &[]).deleted, 0);
        assert!(target.join("Artist/Moved/02 - Gelo Ofe.m4a").exists());
        assert!(!leftover.exists(), "the leftover is removed");
        let summary = sync(&db, &library, &target, &["Artist/Moved/02 - Gelo Ofe.m4a"]);
        assert_eq!(summary.deleted, 1);
        assert!(target.join("notes.txt").exists(), "other files stay");

        // New settings re-encode everything; the old ones then leave the
        // history, as no file uses them.
        let mut manifest = targets::read_manifest(&target).expect("manifest reads");
        manifest.set_profile(PRESETS[1].profile());
        targets::write_manifest(&target, &manifest).expect("manifest writes");
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.encode.len(), 3, "{plan:?}");
        assert!(
            plan.encode
                .iter()
                .all(|encode| encode.why == "settings changed")
        );
        let summary = sync(&db, &library, &target, &[]);
        assert_eq!((summary.encoded, summary.pruned), (3, 1));
        let manifest = targets::read_manifest(&target).expect("manifest reads");
        assert!(manifest.history.is_empty(), "{manifest:?}");
    }

    #[test]
    fn a_change_of_format_encodes_anew_and_leaves_the_old_files_as_orphans() {
        let (db, library, target) = setup("format");
        assert_eq!(sync(&db, &library, &target, &[]).encoded, 4);
        let opus = (PRESETS.iter())
            .find(|preset| preset.id == "opus-160")
            .expect("an Opus preset");
        let mut manifest = targets::read_manifest(&target).expect("manifest reads");
        manifest.set_profile(opus.profile());
        targets::write_manifest(&target, &manifest).expect("manifest writes");

        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.encode.len(), 4, "{plan:?}");
        assert!(plan.encode.iter().all(|encode| encode.why == "new"));
        assert!(plan.moves.is_empty(), "an AAC file is never moved in");
        let orphans: Vec<&str> = plan.orphans.iter().map(String::as_str).collect();
        assert_eq!(orphans.len(), 4, "{orphans:?}");
        assert!(orphans.iter().all(|path| path.ends_with(".m4a")));

        let summary = sync(&db, &library, &target, &orphans);
        assert_eq!(
            (summary.encoded, summary.deleted, summary.pruned),
            (4, 4, 1)
        );
        let plan = plan_of(&db, &library, &target);
        assert!(plan.is_done(), "{plan:?}");
        let mirrored = target.join(format!("Artist/{FIRST}/01 - Mozu.opus"));
        assert!(mirror::read_sync(&mirrored).expect("reads").is_some());
    }

    #[test]
    fn a_damaged_mirror_file_is_encoded_again() {
        let (db, library, target) = setup("damaged");
        sync(&db, &library, &target, &[]);
        let mirrored = target.join(format!("Artist/{FIRST}/01 - Mozu.m4a"));
        fs::write(&mirrored, "not an MP4").expect("writes");
        let plan = plan_of(&db, &library, &target);
        assert_eq!(plan.encode.len(), 1, "{plan:?}");
        assert_eq!(plan.encode[0].why, "no sync tag");
        assert_eq!(sync(&db, &library, &target, &[]).encoded, 1);
        assert!(mirror::read_sync(&mirrored).expect("reads").is_some());
    }

    #[tokio::test]
    async fn a_sync_is_planned_and_run_from_the_pages() {
        let (db, library, target) = setup("page");
        let mut state = state(PASSWORD);
        (state.db, state.library_dir) = (db, library);
        state.mirrors_dir = target.parent().expect("in mirrors").to_owned();

        for folder in ["..", "missing"] {
            let uri = format!("/targets/sync?folder={}", encode(folder));
            let (status, _) = request(&state, "GET", &uri, "").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{folder}");
        }
        let (status, page) = request(&state, "GET", "/targets/sync?folder=aac", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("4 to encode"), "{page}");
        let (_, page) = request(&state, "GET", "/targets", "").await;
        assert!(page.contains(r#"<span class="chip">4 to encode"#), "{page}");
        let (_, mark) = request(&state, "GET", "/nav/mirrors", "").await;
        assert!(mark.contains("A mirror needs a sync"), "{mark}");

        let (status, _) = request(&state, "POST", "/targets/sync", "folder=aac").await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        while matches!(*lock(&state.sync), SyncState::Running { .. }) {
            tokio::task::yield_now().await;
        }
        let (status, page) = request(&state, "GET", "/sync", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Encoded</dt><dd>4</dd>"), "{page}");
        assert!(
            !page.contains(r#"hx-get="/sync""#),
            "a finished sync stops the polling"
        );
        let (_, page) = request(&state, "GET", "/targets/sync?folder=aac", "").await;
        assert!(page.contains("the mirror is in sync"), "{page}");
        let (_, page) = request(&state, "GET", "/targets", "").await;
        assert!(page.contains("In sync · 4 files"), "{page}");
        let (_, mark) = request(&state, "GET", "/nav/mirrors", "").await;
        assert_eq!(
            mark, "<span></span>",
            "the ended sync is taken into account"
        );
    }
}
