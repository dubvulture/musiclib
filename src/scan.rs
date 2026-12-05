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

use crate::fields::{self, CanonicalField};
use crate::{AppError, AppState, browse, db, page};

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
        if let ScanState::Failed(err) = &outcome {
            eprintln!("error: scan: {err}");
        }
        *lock(&progress) = outcome;
    });
}

// ==============================================================================
// The scan
// ==============================================================================

/// A FLAC file on disk, as the `files` table records it.
struct OnDisk {
    /// Relative to the library root, '/'-separated.
    path: String,
    size: i64,
    /// Nanoseconds since the Unix epoch.
    mtime: i64,
}

#[derive(Default)]
struct Listing {
    files: Vec<OnDisk>,
    /// Entries the index cannot record, as (path, reason).
    unreadable: Vec<(String, String)>,
}

fn scan(db: &db::Db, library: &Path, progress: &Progress) -> anyhow::Result<Summary> {
    let started = Instant::now();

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

    // The folders that should hold a folder.jpg: each folder with FLAC files
    // in it, and the album root above a `Disc N` folder. A folder holding only
    // folders, such as an artist's, needs no cover, nor does the library root.
    let mut album_dirs = BTreeSet::new();
    for file in &listing.files {
        let Some((dir, _)) = file.path.rsplit_once('/') else {
            continue;
        };
        album_dirs.insert(dir);
        if let Some((album_root, name)) = dir.rsplit_once('/')
            && browse::is_disc_folder(name)
        {
            album_dirs.insert(album_root);
        }
    }
    let dirs: Vec<(&str, bool)> = (album_dirs.into_iter())
        .map(|dir| (dir, library.join(dir).join("folder.jpg").is_file()))
        .collect();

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
            // Left out of the index, so the next scan tries again. TagLib's
            // messages end in the file's absolute path, which the page already
            // shows, and nearly all mean the file is not a valid FLAC (another
            // format, truncated, or not readable), so the page says that and
            // the log keeps the message.
            Err(err) => {
                eprintln!("warning: scan: {}", err.what());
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

    // New and changed files: an upsert keeps a changed file's id, then its
    // tags are replaced. `pos` numbers the values in TagLib's order, which
    // keeps the order of a key's values.
    let mut added = 0;
    for (file, info) in &read {
        if !indexed.contains_key(&file.path) {
            added += 1;
        }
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
    }

    rebuild_albums(&tx)?;

    tx.execute("DELETE FROM dirs", [])
        .context("clear the folder list")?;
    for (path, has_folder_jpg) in &dirs {
        tx.execute(
            "INSERT INTO dirs (path, has_folder_jpg) VALUES (?1, ?2)",
            params![path, has_folder_jpg],
        )
        .with_context(|| format!("index the folder {path}"))?;
    }

    tx.commit().context("commit the scan")?;
    Ok(Summary {
        added,
        changed: read.len() - added,
        removed,
        unreadable,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// Lists the FLAC files under `dir` into `listing`, with paths relative to
/// `library`.
///
/// Skips symlinks, which could loop, and names starting with '.' or '@': the
/// NAS's own metadata folders, such as Synology's `@eaDir` in every folder.
fn list(library: &Path, dir: &Path, listing: &mut Listing) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        let path = entry.path();
        let kind = (entry.file_type()).with_context(|| format!("stat {}", path.display()))?;
        let hidden = entry.file_name().as_encoded_bytes().starts_with(b".")
            || entry.file_name().as_encoded_bytes().starts_with(b"@");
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
            let mtime = (metadata.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_nanos() as i64);
            listing.files.push(OnDisk {
                path: relative,
                size: metadata.len() as i64,
                mtime,
            });
        }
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
fn rebuild_albums(tx: &Connection) -> anyhow::Result<()> {
    let albumartist = fields::named("albumartist");
    let artist = fields::named("artist");
    let album = fields::named("album");
    let originaldate = fields::named("originaldate");
    let date = fields::named("date");

    // The first value of every key these fields use, per file, in path order.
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
    let mut files: Vec<(i64, HashMap<String, String>)> = Vec::new();
    for row in rows {
        let (file_id, key, value) = row.context("read the album keys")?;
        if files.last().is_none_or(|(last, _)| *last != file_id) {
            files.push((file_id, HashMap::new()));
        }
        if let (Some(key), Some(value)) = (key, value) {
            let (_, first) = files.last_mut().expect("pushed above");
            first.entry(key).or_insert(value);
        }
    }

    // Albums are rebuilt from scratch; files let go of the old ones first, as
    // `album_id` references them.
    tx.execute_batch("UPDATE files SET album_id = NULL; DELETE FROM albums;")
        .context("clear the albums")?;
    let mut albums: HashMap<AlbumKey, (i64, Option<String>)> = HashMap::new();
    let mut album_of_file = Vec::with_capacity(files.len());
    for (file_id, first) in &files {
        let value =
            |field: &CanonicalField| field.first_value(|key| first.get(key).map(String::as_str));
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
    // Only now that the albums exist, as `album_id` must reference one.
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

