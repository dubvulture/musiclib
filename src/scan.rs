//! The library scan: brings the index in line with the FLAC files on disk.
//!
//! Only the Rescan button starts a scan; nothing scans on its own, not even
//! at startup. A scan reads tags only from files whose size or modification
//! time changed since they were indexed, drops files that are gone, then
//! rebuilds the albums and the folder list from the index, which is cheap.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::Context;
use askama::Template;
use axum::extract::State;
use axum::response::{Redirect, Response};
use rusqlite::{Connection, params};

use crate::fields::{self, CanonicalField, Tags};
use crate::{AppError, AppState, db, journal, page};

// ==============================================================================
// Progress, shared between the scan and the scan page
// ==============================================================================

/// Where the scan stands. Kept in memory only: after a restart the scan page
/// shows no scan until the next one.
#[derive(Clone, Default)]
pub enum ScanState {
    #[default]
    Idle,
    /// `total` is the number of files to read, `None` while listing the files.
    Running {
        read: usize,
        total: Option<usize>,
    },
    Done(Summary),
    /// The last scan failed and changed nothing; the error, for the scan page.
    Failed(String),
}

/// What the last scan changed.
#[derive(Clone)]
pub struct Summary {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    /// Files left out of the index, with the reason, as (path, reason).
    pub unreadable: Vec<(String, String)>,
    pub seconds: f64,
}

pub type Progress = Arc<Mutex<ScanState>>;

/// A poisoned lock only means a scan panicked; the state is still valid.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a scan in the background, unless one is already running.
fn start(db: db::Db, library: PathBuf, progress: Progress) {
    {
        let mut state = lock(&progress);
        if matches!(*state, ScanState::Running { .. }) {
            return;
        }
        tracing::info!("scan started");
        *state = ScanState::Running {
            read: 0,
            total: None,
        };
    }
    tokio::spawn(async move {
        // TagLib and SQLite block, so the scan runs on a blocking thread.
        let scan = {
            let progress = progress.clone();
            tokio::task::spawn_blocking(move || scan(&db, &library, &progress))
        };
        let outcome = match scan.await {
            Ok(Ok(summary)) => ScanState::Done(summary),
            Ok(Err(err)) => ScanState::Failed(format!("{err:#}")),
            Err(err) => ScanState::Failed(format!("the scan crashed: {err}")),
        };
        match &outcome {
            ScanState::Done(summary) => tracing::info!(
                added = summary.added,
                changed = summary.changed,
                removed = summary.removed,
                unreadable = summary.unreadable.len(),
                seconds = summary.seconds,
                "scan done",
            ),
            ScanState::Failed(err) => tracing::error!("scan failed: {err}"),
            ScanState::Idle | ScanState::Running { .. } => {}
        }
        *lock(&progress) = outcome;
    });
}

// ==============================================================================
// The scan
// ==============================================================================

/// A FLAC file on disk, as the `files` table records it.
#[derive(Clone)]
pub(crate) struct OnDisk {
    /// Relative to the library root, '/'-separated.
    pub path: String,
    pub size: i64,
    /// Nanoseconds since the Unix epoch.
    pub mtime: i64,
}

impl OnDisk {
    pub fn new(path: String, metadata: &std::fs::Metadata) -> Self {
        let mtime = (metadata.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos() as i64);
        Self {
            path,
            size: metadata.len() as i64,
            mtime,
        }
    }
}

/// Whether a scan is running. Writes are refused until it ends.
pub(crate) fn is_running(progress: &Progress) -> bool {
    matches!(*lock(progress), ScanState::Running { .. })
}

#[derive(Default)]
struct Listing {
    files: Vec<OnDisk>,
    /// Entries the index cannot record, as (path, reason).
    unreadable: Vec<(String, String)>,
}

pub(crate) fn scan(db: &db::Db, library: &Path, progress: &Progress) -> anyhow::Result<Summary> {
    let started = Instant::now();
    // Writes are refused while a scan runs, but one that started just before
    // could change a file after the scan read it, so the scan waits for it.
    let _writing = journal::writing();

    // First, what the index holds now. The lock is released before the slow
    // part, so the library stays browsable while files are read.
    let indexed: HashMap<String, (i64, i64)> = {
        let conn = lock(db);
        let mut files = conn
            .prepare("SELECT path, size, mtime FROM files")
            .context("prepare the indexed files query")?;
        files
            .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
            .context("query the indexed files")?
            .collect::<Result<_, _>>()
            .context("read the indexed files")?
    };

    // Then what the disk holds. An unreadable folder stops the scan rather
    // than making its files look deleted.
    let mut listing = Listing::default();
    list(library, library, &mut listing)?;
    // An empty folder is what an unmounted share looks like, and taking it at
    // its word would empty the index.
    anyhow::ensure!(
        !listing.files.is_empty() || indexed.is_empty(),
        "the library folder holds no FLAC files, though the index lists {}. \
         Is the share mounted? The index was left as it was",
        indexed.len()
    );

    // Read the tags of new and changed files only. Size and modification time
    // catch every edit through this app or another tagger, and comparing them
    // costs nothing next to opening a file.
    // shortcut: reads one file at a time; read on `WORKERS` threads if a full
    // scan of the NAS library is too slow.
    let to_read: Vec<&OnDisk> = (listing.files.iter())
        .filter(|file| indexed.get(&file.path) != Some(&(file.size, file.mtime)))
        .collect();
    let total = Some(to_read.len());
    *lock(progress) = ScanState::Running { read: 0, total };
    let mut unreadable = std::mem::take(&mut listing.unreadable);
    let mut read = Vec::new();
    for (done, file) in to_read.into_iter().enumerate() {
        match taglib::read_flac(&library.join(&file.path)) {
            Ok(info) => read.push((file, info)),
            // Left out of the index, so the next scan tries again. Nearly all
            // TagLib errors mean the file is not a valid FLAC (another format,
            // truncated, or unreadable), and they end in the absolute path the
            // page already shows. So the page says just that, and the log keeps
            // the message.
            Err(err) => {
                tracing::warn!("scan: {}", err.what());
                unreadable.push((file.path.clone(), "not a readable FLAC file".to_owned()));
            }
        }
        *lock(progress) = ScanState::Running {
            read: done + 1,
            total,
        };
    }

    // Finally, every change in one transaction, so a failed scan leaves the
    // index as it was.
    let mut conn = lock(db);
    let tx = conn.transaction().context("begin the scan transaction")?;

    // Files gone from disk, or no longer readable, leave the index; their tags
    // go with them (ON DELETE CASCADE).
    let unreadable_paths: HashSet<&str> =
        unreadable.iter().map(|(path, _)| path.as_str()).collect();
    let on_disk: HashSet<&str> = (listing.files.iter())
        .map(|file| file.path.as_str())
        .filter(|path| !unreadable_paths.contains(path))
        .collect();
    let mut removed = 0;
    for path in indexed.keys() {
        if !on_disk.contains(path.as_str()) {
            tx.execute("DELETE FROM files WHERE path = ?1", [path])
                .with_context(|| format!("remove {path} from the index"))?;
            if !unreadable_paths.contains(path.as_str()) {
                removed += 1;
            }
        }
    }

    // New and changed files.
    let mut added = 0;
    for (file, info) in &read {
        if !indexed.contains_key(&file.path) {
            added += 1;
        }
        index_file(&tx, file, info)?;
    }

    rebuild_albums(&tx)?;
    rebuild_dirs(&tx, library)?;

    tx.commit().context("commit the scan")?;
    Ok(Summary {
        added,
        changed: read.len() - added,
        removed,
        unreadable,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// Records one file read from disk in the index: an upsert keeps a changed
/// file's id, then its tags are replaced. `pos` numbers the values in
/// TagLib's order, which keeps the order of a key's values.
///
/// The albums are left as they were: call `rebuild_albums` after the last file.
pub(crate) fn index_file(
    tx: &Connection,
    file: &OnDisk,
    info: &taglib::FlacInfo,
) -> anyhow::Result<()> {
    let audio = &info.audio;
    let file_id: i64 = tx
        .query_row(
            "INSERT INTO files (path, size, mtime, audio_md5, sample_rate, bits, channels,
                                duration_ms, pictures)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (path) DO UPDATE SET
               size = excluded.size, mtime = excluded.mtime,
               audio_md5 = excluded.audio_md5, sample_rate = excluded.sample_rate,
               bits = excluded.bits, channels = excluded.channels,
               duration_ms = excluded.duration_ms, pictures = excluded.pictures
             RETURNING id",
            params![
                file.path,
                file.size,
                file.mtime,
                &audio.md5[..],
                audio.sample_rate,
                audio.bits,
                audio.channels,
                audio.duration_ms,
                info.pictures.len() as i64,
            ],
            |row| row.get(0),
        )
        .with_context(|| format!("index {}", file.path))?;
    tx.execute("DELETE FROM tags WHERE file_id = ?1", [file_id])
        .with_context(|| format!("clear the old tags of {}", file.path))?;
    let mut insert = tx
        .prepare_cached("INSERT INTO tags (file_id, key, pos, value) VALUES (?1, ?2, ?3, ?4)")
        .context("prepare the tag insert")?;
    let values =
        (info.fields.iter()).flat_map(|field| field.values.iter().map(|v| (&field.key, v)));
    for (pos, (key, value)) in values.enumerate() {
        insert
            .execute(params![file_id, key, pos as i64, value])
            .with_context(|| format!("index the tags of {}", file.path))?;
    }
    Ok(())
}

/// Lists the FLAC files under `dir` into `listing`, with paths relative to
/// `library`.
///
/// Skips NAS or OS litter (see [`is_litter`]), and symlinks, which could
/// loop: those are reported with the unreadable files, so a library built
/// from symlinked folders does not just look incomplete.
fn list(library: &Path, dir: &Path, listing: &mut Listing) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        let path = entry.path();
        let kind = (entry.file_type()).with_context(|| format!("stat {}", path.display()))?;
        let hidden = is_litter(&entry.file_name());
        if kind.is_symlink() && !hidden {
            let relative = path
                .strip_prefix(library)
                .expect("listed under the library");
            let reason = "a symlink, which the scan does not follow".to_owned();
            (listing.unreadable).push((relative.to_string_lossy().into_owned(), reason));
            continue;
        }
        let is_flac = kind.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"));
        if hidden || !(kind.is_dir() || is_flac) {
            continue;
        }

        // The index stores paths as text: a name that is not UTF-8 cannot be
        // recorded, and is reported instead.
        let relative = path
            .strip_prefix(library)
            .expect("listed under the library");
        let Some(relative) = relative.to_str().map(str::to_owned) else {
            let reason = "name is not valid UTF-8".to_owned();
            listing
                .unreadable
                .push((relative.to_string_lossy().into_owned(), reason));
            continue;
        };

        if kind.is_dir() {
            list(library, &path, listing)?;
        } else {
            let metadata = entry
                .metadata()
                .with_context(|| format!("stat {}", path.display()))?;
            listing.files.push(OnDisk::new(relative, &metadata));
        }
    }
    Ok(())
}

/// Whether a folder entry is NAS or OS litter rather than part of the
/// library: a name starting with '.' or '@', such as Synology's `@eaDir` in
/// every folder, or macOS's `.DS_Store`.
pub(crate) fn is_litter(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.starts_with(b".") || name.starts_with(b"@")
}

/// Rebuilds the list of folders that should hold a folder.jpg from the
/// indexed files: each folder with FLAC files in it. A folder holding only
/// folders needs no cover: an artist's, the library root, and the root of a
/// multi-disc album, whose `Disc N` folders each hold their own.
pub(crate) fn rebuild_dirs(tx: &Connection, library: &Path) -> anyhow::Result<()> {
    let mut statement = tx
        .prepare("SELECT path FROM files")
        .context("prepare the file path query")?;
    let paths: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .context("query the file paths")?
        .collect::<Result<_, _>>()
        .context("read the file paths")?;
    let album_dirs: BTreeSet<&str> = (paths.iter())
        .filter_map(|path| Some(path.rsplit_once('/')?.0))
        .collect();

    tx.execute("DELETE FROM dirs", [])
        .context("clear the folder list")?;
    for dir in album_dirs {
        let has_folder_jpg = library.join(dir).join("folder.jpg").is_file();
        tx.execute(
            "INSERT INTO dirs (path, has_folder_jpg) VALUES (?1, ?2)",
            params![dir, has_folder_jpg],
        )
        .with_context(|| format!("index the folder {dir}"))?;
    }
    Ok(())
}

/// What groups tracks into an album: (album artist, album).
type AlbumKey = (Option<String>, Option<String>);

/// Regroups every indexed file into albums by tags: album artist (else
/// artist) plus album, each the first value of the canonical field. An album
/// takes its year from its first track, in path order, that has one.
///
/// Album ids are handed out in path order, so they stay the same across
/// scans unless albums are added or removed before them.
// shortcut: ids can shift when albums come or go, breaking saved album links;
// match albums to their old rows if that starts to matter.
pub(crate) fn rebuild_albums(tx: &Connection) -> anyhow::Result<()> {
    let albumartist = fields::named("albumartist");
    let artist = fields::named("artist");
    let album = fields::named("album");
    let originaldate = fields::named("originaldate");
    let date = fields::named("date");

    // Every value of the keys these fields use, per file, in path order.
    let keys: Vec<&str> = [albumartist, artist, album, originaldate, date]
        .iter()
        .flat_map(|field| field.keys())
        .collect();
    let placeholders = vec!["?"; keys.len()].join(", ");
    let mut rows = tx
        .prepare(&format!(
            "SELECT f.id, t.key, t.value FROM files f
             LEFT JOIN tags t ON t.file_id = f.id AND t.key IN ({placeholders})
             ORDER BY f.path, t.pos"
        ))
        .context("prepare the album key query")?;
    let rows = rows
        .query_map(rusqlite::params_from_iter(&keys), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .context("query the album keys")?;
    let mut files: Vec<(i64, Tags)> = Vec::new();
    for row in rows {
        let (file_id, key, value) = row.context("read the album keys")?;
        if files.last().is_none_or(|(last, _)| *last != file_id) {
            files.push((file_id, Tags::default()));
        }
        if let (Some(key), Some(value)) = (key, value) {
            let (_, tags) = files.last_mut().expect("pushed above");
            tags.push(&key, value);
        }
    }

    // Albums are rebuilt from scratch; files let go of the old ones first, as
    // `album_id` references them.
    tx.execute_batch("UPDATE files SET album_id = NULL; DELETE FROM albums;")
        .context("clear the albums")?;
    let mut albums: HashMap<AlbumKey, (i64, Option<String>)> = HashMap::new();
    let mut album_of_file = Vec::with_capacity(files.len());
    for (file_id, tags) in &files {
        let value = |field: &CanonicalField| tags.first(field);
        let key = (
            value(albumartist)
                .or_else(|| value(artist))
                .map(str::to_owned),
            value(album).map(str::to_owned),
        );
        let next_id = albums.len() as i64 + 1;
        let (album_id, year) = albums.entry(key).or_insert((next_id, None));
        if year.is_none() {
            // ORIGINALDATE, else DATE. Only the leading four digits count, so a
            // malformed date such as "2017\r2017" still gives a year; the
            // problems view reports it separately.
            *year = [originaldate, date].iter().find_map(|field| {
                let digits = value(field)?.get(..4)?;
                digits
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| digits.to_owned())
            });
        }
        album_of_file.push((*file_id, *album_id));
    }
    for ((albumartist, album), (id, year)) in &albums {
        tx.execute(
            "INSERT INTO albums (id, albumartist, album, year) VALUES (?1, ?2, ?3, ?4)",
            params![id, albumartist, album, year],
        )
        .context("insert an album")?;
    }
    // Files join their albums only now, as `album_id` must reference one.
    for (file_id, album_id) in album_of_file {
        tx.execute(
            "UPDATE files SET album_id = ?1 WHERE id = ?2",
            [album_id, file_id],
        )
        .context("assign a file to its album")?;
    }
    Ok(())
}

// ==============================================================================
// Scan page
// ==============================================================================

#[derive(Template)]
#[template(path = "scan.html")]
struct ScanPage {
    /// Files and albums in the index right now.
    files: i64,
    albums: i64,
    state: ScanState,
}

impl ScanPage {
    fn running(&self) -> bool {
        matches!(self.state, ScanState::Running { .. })
    }
}

/// The scan page: the index's size, and the running or last scan. While a
/// scan runs, htmx polls this page for its progress.
pub async fn status(State(state): State<AppState>) -> Result<Response, AppError> {
    let (files, albums) = db::run(&state.db, |conn| {
        conn.query_row(
            "SELECT (SELECT count(*) FROM files), (SELECT count(*) FROM albums)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("count the indexed files and albums")
    })
    .await?;
    let scan = lock(&state.scan).clone();
    Ok(page(ScanPage {
        files,
        albums,
        state: scan,
    }))
}

/// Starts a scan, then shows the scan page. A second click while a scan runs
/// only shows its progress.
pub async fn rescan(State(state): State<AppState>) -> Redirect {
    start(
        state.db.clone(),
        state.library_dir.clone(),
        state.scan.clone(),
    );
    Redirect::to("/scan")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, SystemTime};

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{PASSWORD, empty_index, login_cookie, request, scratch, send, state};

    // The clips are in Git LFS. Without them (no `git lfs pull`) these tests
    // fail rather than skip: a skip would pass unchecked.
    fn testdata() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata")
    }

    fn manifest() -> Vec<Value> {
        let manifest = std::fs::read_to_string(testdata().join("manifest.json"))
            .expect("testdata/manifest.json is in the checkout");
        serde_json::from_str(&manifest).expect("manifest.json is a JSON array")
    }

    fn clip_path(clip: &Value) -> &str {
        clip["path"].as_str().expect("manifest paths are strings")
    }

    fn scan_into(db: &db::Db, library: &Path) -> Summary {
        scan(db, library, &Progress::default()).expect("scan succeeds")
    }

    /// The index holds every clip with the tags, audio info and picture count
    /// mutagen recorded: what `read_flac` returns, stored without loss.
    #[test]
    fn index_holds_what_the_manifest_lists() {
        let db = empty_index();
        let summary = scan_into(&db, &testdata().join("flac"));
        let manifest = manifest();
        assert_eq!(summary.added, manifest.len());
        assert!(summary.unreadable.is_empty(), "{:?}", summary.unreadable);

        let conn = lock(&db);
        let mut problems = Vec::new();
        for clip in &manifest {
            let path = clip_path(clip);
            let (file_id, got): (i64, Value) = conn
                .query_row(
                    "SELECT id, lower(hex(audio_md5)), sample_rate, bits, channels, pictures
                     FROM files WHERE path = ?1",
                    [path],
                    |row| {
                        Ok((
                            row.get(0)?,
                            json!({
                                "audio_md5": row.get::<_, String>(1)?,
                                "sample_rate": row.get::<_, i64>(2)?,
                                "bits": row.get::<_, i64>(3)?,
                                "channels": row.get::<_, i64>(4)?,
                                "pictures": row.get::<_, i64>(5)?,
                            }),
                        ))
                    },
                )
                .unwrap_or_else(|err| panic!("{path} is indexed: {err}"));
            let pictures = clip["pictures"].as_array().expect("pictures are arrays");
            let want = json!({
                "audio_md5": clip["audio_md5"],
                "sample_rate": clip["sample_rate"],
                "bits": clip["bits"],
                "channels": clip["channels"],
                "pictures": pictures.len(),
            });
            if got != want {
                problems.push(format!("{path}: want {want}, got {got}"));
            }

            // Tags grouped by key, values in their stored order, against the
            // manifest's (key, value) pairs grouped the same way.
            let mut got_tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut rows = conn
                .prepare_cached("SELECT key, value FROM tags WHERE file_id = ?1 ORDER BY pos")
                .expect("tag query prepares");
            let rows = rows
                .query_map([file_id], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("tag query runs");
            for row in rows {
                let (key, value) = row.expect("tag row reads");
                got_tags.entry(key).or_default().push(value);
            }
            let mut want_tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for pair in clip["tags"].as_array().expect("tags are arrays") {
                let key = pair[0].as_str().expect("keys are strings").to_uppercase();
                let value = pair[1].as_str().expect("values are strings").to_owned();
                want_tags.entry(key).or_default().push(value);
            }
            if got_tags != want_tags {
                problems.push(format!("{path}: tags differ"));
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    /// The albums, with their ids, as album artist / year / album and track
    /// count. The first snapshot matched the grouping of the Python indexer
    /// this scanner replaces.
    #[test]
    fn albums_group_tracks_by_album_artist_and_album() {
        let db = empty_index();
        scan_into(&db, &testdata().join("flac"));
        let conn = lock(&db);
        let orphans: i64 = conn
            .query_row(
                "SELECT count(*) FROM files WHERE album_id IS NULL",
                [],
                |row| row.get(0),
            )
            .expect("count runs");
        assert_eq!(orphans, 0, "every file belongs to an album");

        let mut albums = conn
            .prepare(
                "SELECT a.id, a.albumartist, a.album, a.year, count(*) FROM albums a
                 JOIN files f ON f.album_id = a.id GROUP BY a.id ORDER BY a.id",
            )
            .expect("album query prepares");
        let albums: Vec<String> = albums
            .query_map([], |row| {
                let text = |index| {
                    row.get::<_, Option<String>>(index)
                        .map(|v| v.unwrap_or("-".into()))
                };
                Ok(format!(
                    "{}: {} / {} / {} ({} tracks)",
                    row.get::<_, i64>(0)?,
                    text(1)?,
                    text(3)?,
                    text(2)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .expect("album query runs")
            .collect::<Result<_, _>>()
            .expect("album rows read");
        insta::assert_snapshot!(albums.join("\n"));
    }

    /// The folders checked for a folder.jpg: those holding tracks, so neither
    /// artist folders nor the album root above disc folders.
    #[test]
    fn dirs_are_album_and_disc_folders() {
        let db = empty_index();
        scan_into(&db, &testdata().join("flac"));
        let conn = lock(&db);
        let mut dirs = conn
            .prepare("SELECT path, has_folder_jpg FROM dirs ORDER BY path")
            .expect("folder query prepares");
        let dirs: Vec<String> = dirs
            .query_map([], |row| {
                let cover = if row.get(1)? { "" } else { " (no folder.jpg)" };
                Ok(format!("{}{cover}", row.get::<_, String>(0)?))
            })
            .expect("folder query runs")
            .collect::<Result<_, _>>()
            .expect("folder rows read");
        insta::assert_snapshot!(dirs.join("\n"));
    }

    #[test]
    fn rescans_read_only_what_changed() {
        // Three clips, plus NAS metadata the scan must skip although it holds
        // `.flac` names. Built under target/, as tests write nothing elsewhere.
        let library = scratch("scan", "rescans");
        let manifest = manifest();
        let clips: Vec<&str> = manifest.iter().take(3).map(clip_path).collect();
        for clip in &clips {
            let copy = library.join(clip);
            std::fs::create_dir_all(copy.parent().expect("clips sit in folders"))
                .expect("test library is writable");
            std::fs::copy(testdata().join("flac").join(clip), &copy).expect("clip is readable");
        }
        std::fs::create_dir_all(library.join("@eaDir/01 - Mozu.flac")).expect("writable");
        std::fs::write(library.join("@eaDir/thumb.flac"), "not audio").expect("writable");
        std::fs::write(library.join(".hidden.flac"), "not audio").expect("writable");

        let db = empty_index();
        let first = scan_into(&db, &library);
        assert_eq!((first.added, first.changed, first.removed), (3, 0, 0));
        // Had they been listed, the fake FLACs under @eaDir and .hidden.flac
        // would show as unreadable.
        assert!(first.unreadable.is_empty(), "{:?}", first.unreadable);

        let second = scan_into(&db, &library);
        assert_eq!((second.added, second.changed, second.removed), (0, 0, 0));

        // One file edited (a new modification time is enough), one deleted,
        // and one that only looks like a FLAC.
        let id_of = |path: &str| -> i64 {
            lock(&db)
                .query_row("SELECT id FROM files WHERE path = ?1", [path], |row| {
                    row.get(0)
                })
                .expect("file is indexed")
        };
        let edited_id = id_of(clips[0]);
        std::fs::File::options()
            .write(true)
            .open(library.join(clips[0]))
            .expect("clip copy is writable")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .expect("modification time is settable");
        std::fs::remove_file(library.join(clips[1])).expect("clip copy is removable");
        std::fs::write(library.join("broken.flac"), "not audio").expect("writable");
        // A symlinked folder is reported, not followed.
        std::os::unix::fs::symlink(library.join("@eaDir"), library.join("Linked"))
            .expect("symlinks are supported");

        let third = scan_into(&db, &library);
        assert_eq!((third.added, third.changed, third.removed), (0, 1, 1));
        let mut unreadable: Vec<&str> = third
            .unreadable
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        unreadable.sort_unstable();
        assert_eq!(unreadable, ["Linked", "broken.flac"]);
        assert_eq!(id_of(clips[0]), edited_id, "an edited file keeps its id");
        let files: i64 = lock(&db)
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .expect("count runs");
        assert_eq!(files, 2);

        // An emptied library, as an unmounted share looks, empties nothing.
        std::fs::remove_dir_all(&library).expect("test library is removable");
        std::fs::create_dir(&library).expect("target/ is writable");
        let Err(error) = scan(&db, &library, &Progress::default()) else {
            panic!("a scan of an empty library succeeded");
        };
        assert!(
            format!("{error:#}").contains("Is the share mounted?"),
            "{error:#}"
        );
        let files: i64 = lock(&db)
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .expect("count runs");
        assert_eq!(files, 2);
    }

    #[tokio::test]
    async fn rescan_runs_in_the_background_and_reports_on_the_scan_page() {
        let state = state(PASSWORD);
        let post = Request::post("/scan")
            .header(header::COOKIE, login_cookie(&state))
            .body(Body::empty())
            .expect("request is well-formed");
        let response = send(&state, post).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/scan");

        // The fixture library has folders but no FLAC files: the scan ends at once.
        while matches!(*lock(&state.scan), ScanState::Running { .. }) {
            tokio::task::yield_now().await;
        }
        let (status, body) = request(&state, "GET", "/scan", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Last scan</h2>"), "{body}");
        assert!(body.contains("<dt>New</dt><dd>0</dd>"), "{body}");
        assert!(
            !body.contains(r#"hx-get="/scan""#),
            "a finished scan stops the polling"
        );
    }
}
