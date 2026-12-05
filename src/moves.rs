//! Path enforcement: moves each album's files to where the layout puts them.
//!
//! The preview lists every rename, album by album, and the albums that cannot
//! move yet, with the reason. Running it renames files, never copies them:
//! inside one library a rename is instant and atomic, so a crash leaves each
//! file either where it was or where it goes. Each rename is journaled first,
//! like a tag write, and the History page undoes a whole run.
//!
//! The other files of an album's folders (cover, scans, rip logs) move with
//! it, unless a folder also holds another album's files. Folders a run leaves
//! empty are removed, NAS litter included (`@eaDir`, `.DS_Store`), which the
//! NAS recreates.
//!
//! Like tag writes, a run names files, never albums: the preview's form
//! carries each moving FLAC file with its size and modification time, and a
//! file changed since, or an album whose moves are no longer the same, stops
//! the run.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::Context;
use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::{Connection, params};
use serde::Deserialize;

use crate::edit::Submission;
use crate::journal::{self, Undone};
use crate::problems::{self, Album};
use crate::scan::{self, OnDisk};
use crate::{AppError, AppState, Notice, browse, count, db, layout, notice, page};

// ==============================================================================
// Planning one album's moves
// ==============================================================================

/// One rename, as paths relative to the library.
struct Move {
    from: String,
    to: String,
}

/// What moving one album takes.
struct AlbumMoves {
    album_id: i64,
    name: String,
    /// The album's FLAC files that move, as the index holds them: the run's
    /// form names these.
    files: Vec<OnDisk>,
    /// Every rename, the FLAC files first, in an order where none lands on a
    /// path that another has yet to free.
    moves: Vec<Move>,
}

/// An album that cannot move yet, and why.
struct Blocked {
    album_id: i64,
    name: String,
    reason: String,
}

/// Every indexed file: path → (album id, size, mtime).
type Indexed = HashMap<String, (Option<i64>, i64, i64)>;

fn indexed(conn: &Connection) -> anyhow::Result<Indexed> {
    let mut statement = conn
        .prepare("SELECT path, album_id, size, mtime FROM files")
        .context("prepare the file query")?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
        })
        .context("query the files")?;
    rows.collect::<Result<_, _>>().context("read the files")
}

/// The folder holding `path`; "" for the library root.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// The last part of `path`: a file or folder name.
fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Whether `path` is `folder` itself or lies under it.
fn within(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path == folder
        || (path.strip_prefix(folder)).is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a folder holds a FLAC file anywhere under it.
fn holds_flac(folder: &Path) -> std::io::Result<bool> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let is_flac = (path.extension()).is_some_and(|ext| ext.eq_ignore_ascii_case("flac"));
        // Symlinks are not followed, as the scan does not follow them.
        if is_flac || (entry.file_type()?.is_dir() && holds_flac(&path)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The renames that put `album` where the layout says, or why it cannot move
/// yet. `Ok(None)` when it has nothing to move: it is in place, or a single.
fn plan(library: &Path, indexed: &Indexed, album: &Album) -> Result<Option<AlbumMoves>, String> {
    let Some(expected) = layout::album_paths(&album.tags())? else {
        return Ok(None);
    };
    let tracks: Vec<(&str, &str)> = (album.tracks.iter())
        .map(|(path, _)| path.as_str())
        .zip(expected.iter().map(String::as_str))
        .collect();
    let mut moves: Vec<Move> = (tracks.iter())
        .filter(|(from, to)| from != to)
        .map(|(from, to)| Move {
            from: (*from).to_owned(),
            to: (*to).to_owned(),
        })
        .collect();
    if moves.is_empty() {
        return Ok(None);
    }
    // "Artist/Year - Album": the layout's first two levels.
    let root = parent(&expected[0]);
    let root = if browse::is_disc_folder(name(root)) {
        parent(root)
    } else {
        root
    };

    // The album's other files follow it: each folder holding its tracks
    // sends them where those tracks go, or to the album root when they
    // split up. The root above `Disc N` folders holds no tracks, but may
    // hold the cover, so it sends its files to the album root too.
    let mut folders: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (from, to) in &tracks {
        folders.entry(parent(from)).or_default().insert(parent(to));
    }
    let disc_roots: Vec<&str> = (folders.keys())
        .filter(|folder| browse::is_disc_folder(name(folder)))
        .map(|folder| parent(folder))
        .collect();
    for disc_root in disc_roots {
        folders.entry(disc_root).or_default().insert(root);
    }
    for (folder, targets) in &folders {
        // A folder that also holds another album's files, such as an
        // artist's folder, keeps its other files, and so does the library
        // root.
        let shared =
            (indexed.iter()).any(|(path, (id, ..))| within(path, folder) && *id != Some(album.id));
        let target = match targets.len() {
            1 => targets.first().expect("one target"),
            _ => &root,
        };
        if folder.is_empty() || shared || target == folder {
            continue;
        }
        let entries = fs::read_dir(library.join(folder))
            .map_err(|err| format!("cannot list {folder}: {err}"))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("cannot list {folder}: {err}"))?;
            if scan::is_litter(&entry.file_name()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                return Err(format!("a name in {folder} is not valid UTF-8"));
            };
            let path = entry.path();
            let is_flac = (path.extension()).is_some_and(|ext| ext.eq_ignore_ascii_case("flac"));
            let from = format!("{folder}/{name}");
            // FLAC files move as tracks or stay as another album's; folders
            // with FLAC files, such as disc folders, are handled on their own;
            // and the album's new folder, if it already sits here, stays put.
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_flac
                || (is_dir
                    && holds_flac(&path).map_err(|err| format!("cannot list {from}: {err}"))?)
                || within(root, &from)
            {
                continue;
            }
            moves.push(Move {
                to: format!("{target}/{name}"),
                from,
            });
        }
    }

    // Checks, before anything moves.
    let sources: HashSet<&str> = moves.iter().map(|m| m.from.as_str()).collect();
    let mut targets = HashSet::new();
    for m in &moves {
        if !targets.insert(m.to.as_str()) {
            return Err(format!("two files would both be {}", m.to));
        }
        if !sources.contains(m.to.as_str()) && library.join(&m.to).symlink_metadata().is_ok() {
            return Err(format!("{} already exists", m.to));
        }
    }
    let taken =
        (indexed.iter()).any(|(path, (id, ..))| within(path, root) && *id != Some(album.id));
    if taken {
        return Err(format!("{root} holds another album's files"));
    }

    let moves = in_order(moves)?;

    let files = (moves.iter())
        .filter_map(|m| {
            let (_, size, mtime) = indexed.get(&m.from)?;
            Some(OnDisk {
                path: m.from.clone(),
                size: *size,
                mtime: *mtime,
            })
        })
        .collect();
    Ok(Some(AlbumMoves {
        album_id: album.id,
        name: album.name.clone(),
        files,
        moves,
    }))
}

/// `moves` in an order where none lands on a path another has yet to free,
/// as when renumbered tracks shift by one.
fn in_order(mut pending: Vec<Move>) -> Result<Vec<Move>, String> {
    let mut ordered = Vec::new();
    while !pending.is_empty() {
        let ready = (pending.iter())
            .position(|m| !pending.iter().any(|other| other.from == m.to))
            .ok_or_else(|| format!("the renames go in a circle, e.g. {}", pending[0].from))?;
        ordered.push(pending.remove(ready));
    }
    Ok(ordered)
}

// ==============================================================================
// Preview
// ==============================================================================

#[derive(Template)]
#[template(path = "moves.html")]
struct MovesPage {
    albums: Vec<AlbumMoves>,
    blocked: Vec<Blocked>,
}

impl MovesPage {
    fn files(&self) -> usize {
        self.albums.iter().map(|album| album.files.len()).sum()
    }
}

#[derive(Deserialize)]
pub struct MovesQuery {
    /// One album; every album if absent.
    album: Option<i64>,
}

/// Every album's moves, from the index and the disk.
struct Plans {
    indexed: Indexed,
    albums: Vec<Album>,
    movable: Vec<AlbumMoves>,
    blocked: Vec<Blocked>,
}

/// The moves of the album `only`, or of every album.
fn plan_all(db: &db::Db, library: &Path, only: Option<i64>) -> anyhow::Result<Plans> {
    let (indexed, mut albums) = {
        let conn = db::lock(db);
        (indexed(&conn)?, problems::albums(&conn)?)
    };
    albums.retain(|album| only.is_none_or(|id| id == album.id));
    let (mut movable, mut blocked) = (Vec::new(), Vec::new());
    for album in &albums {
        match plan(library, &indexed, album) {
            Ok(Some(moves)) => movable.push(moves),
            Ok(None) => {}
            Err(reason) => blocked.push(Blocked {
                album_id: album.id,
                name: album.name.clone(),
                reason,
            }),
        }
    }
    Ok(Plans {
        indexed,
        albums,
        movable,
        blocked,
    })
}

/// The moves of one album, or of every album, before any is made.
pub async fn preview(
    State(state): State<AppState>,
    Query(query): Query<MovesQuery>,
) -> Result<Response, AppError> {
    let (db, library) = (state.db.clone(), state.library_dir.clone());
    let plans = tokio::task::spawn_blocking(move || plan_all(&db, &library, query.album))
        .await
        .context("join the planning thread")??;
    Ok(page(MovesPage {
        albums: plans.movable,
        blocked: plans.blocked,
    }))
}

// ==============================================================================
// Run
// ==============================================================================

/// Makes the moves the preview showed, if no album changed since.
pub async fn run(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let Some(submission) = Submission::parse(form) else {
        let lines = vec!["Open the moves from an album or the Problems page.".to_owned()];
        return Ok(notice(StatusCode::BAD_REQUEST, "Not a moves form", lines));
    };
    journal::guarded(&state, move |db, library| {
        // The albums the form named, planned again: each must move exactly
        // the files the form named, as the preview saw them.
        let Plans {
            indexed,
            albums,
            movable,
            ..
        } = plan_all(&db, &library, None)?;
        let ids: HashSet<i64> = (submission.files.iter())
            .filter_map(|file| indexed.get(&file.path)?.0)
            .collect();
        let plans: Vec<AlbumMoves> = (movable.into_iter())
            .filter(|plan| ids.contains(&plan.album_id))
            .collect();
        let planned: Vec<&OnDisk> = plans.iter().flat_map(|plan| &plan.files).collect();
        if !journal::as_previewed(&library, &submission.files, &planned) {
            let mut lines = vec![
                "These albums changed since the preview, so nothing moved. Open the preview again."
                    .to_owned(),
            ];
            lines.extend(
                (albums.iter())
                    .filter(|album| ids.contains(&album.id))
                    .map(|album| album.name.clone()),
            );
            return Ok(notice(StatusCode::CONFLICT, "Albums changed", lines));
        }

        let moves: Vec<&Move> = plans.iter().flat_map(|plan| &plan.moves).collect();
        let summary = format!(
            "Move to layout: {} in {}",
            count(planned.len(), "file"),
            count(plans.len(), "album")
        );
        let batch = journal::start_batch(&db, &summary)?;
        let (done, failure) = rename_all(&db, &library, batch, &moves)?;
        journal::drop_if_empty(&db, batch)?;
        remove_emptied(&library, moves[..done].iter().map(|m| parent(&m.from)));
        refresh(&db, &library)?;

        let mut lines = vec![format!("Moved {done} of {}.", count(moves.len(), "file"))];
        lines.extend(failure);
        let links = vec![
            ("/problems".to_owned(), "Problems".to_owned()),
            ("/history".to_owned(), "History".to_owned()),
        ];
        let title = if done == moves.len() {
            "Moved"
        } else {
            "Moves stopped"
        };
        Ok(page(Notice {
            title,
            lines,
            undo: (done > 0).then_some(batch),
            links,
        }))
    })
    .await
}

/// Renames each of `moves`, journaled first, and keeps the index's paths in
/// step. Stops at the first rename that fails; returns how many were made,
/// and why it stopped.
fn rename_all(
    db: &db::Db,
    library: &Path,
    batch: i64,
    moves: &[&Move],
) -> anyhow::Result<(usize, Option<String>)> {
    for (seq, m) in moves.iter().enumerate() {
        db::lock(db)
            .execute(
                "INSERT INTO changes (batch_id, seq, kind, path, old, new)
                 VALUES (?1, ?2, 'move', ?3, ?3, ?4)",
                params![batch, seq as i64, m.from, m.to],
            )
            .context("journal a move")?;
        if let Err(err) = rename(library, &m.from, &m.to) {
            db::lock(db)
                .execute(
                    "DELETE FROM changes WHERE batch_id = ?1 AND seq = ?2",
                    params![batch, seq as i64],
                )
                .context("drop the journal entry of a failed move")?;
            return Ok((seq, Some(format!("{err:#}"))));
        }
        db::lock(db)
            .execute(
                "UPDATE files SET path = ?1 WHERE path = ?2",
                [&m.to, &m.from],
            )
            .context("update a moved file's path")?;
    }
    Ok((moves.len(), None))
}

/// Renames `from` to `to`, creating `to`'s folders, never over a file.
fn rename(library: &Path, from: &str, to: &str) -> anyhow::Result<()> {
    let target = library.join(to);
    // shortcut: checked, then renamed; `renameat2(RENAME_NOREPLACE)` would
    // close the gap, which only another program writing there could use.
    anyhow::ensure!(target.symlink_metadata().is_err(), "{to} already exists");
    let folder = target.parent().context("check the target is in a folder")?;
    fs::create_dir_all(folder).with_context(|| format!("create {}", parent(to)))?;
    fs::rename(library.join(from), &target).with_context(|| format!("move {from} to {to}"))
}

/// Removes each of `folders`, then its parents up to the library root, while
/// it holds nothing but NAS litter.
fn remove_emptied<'a>(library: &Path, folders: impl IntoIterator<Item = &'a str>) {
    let mut all = BTreeSet::new();
    for mut folder in folders {
        while !folder.is_empty() {
            all.insert(folder);
            folder = parent(folder);
        }
    }
    // Deepest first, so each folder is checked after its subfolders went.
    let mut all: Vec<&str> = all.into_iter().collect();
    all.sort_by_key(|folder| std::cmp::Reverse(folder.matches('/').count()));
    for folder in all {
        let path = library.join(folder);
        let litter_only = fs::read_dir(&path).is_ok_and(|entries| {
            entries
                .flatten()
                .all(|entry| scan::is_litter(&entry.file_name()))
        });
        if litter_only && let Err(err) = fs::remove_dir_all(&path) {
            eprintln!("warning: remove {folder}: {err}");
        }
    }
}

/// Brings the index's albums and folders in line after moves: album ids
/// follow path order, and the folders needing a cover changed.
fn refresh(db: &db::Db, library: &Path) -> anyhow::Result<()> {
    let mut conn = db::lock(db);
    let tx = conn.transaction().context("begin the index refresh")?;
    scan::rebuild_albums(&tx)?;
    scan::rebuild_dirs(&tx, library)?;
    tx.commit().context("commit the index refresh")
}

// ==============================================================================
// Undo
// ==============================================================================

/// Moves files back, last move first, if every file is still where the run
/// put it. A file already back, from an undo that stopped halfway, is
/// skipped.
pub(crate) fn undo(
    db: &db::Db,
    library: &Path,
    moves: &[(String, String)],
) -> anyhow::Result<Undone> {
    // Check every move before making any, following what earlier undone moves
    // would free and fill, as a run may have chained renames.
    let mut freed: HashSet<&str> = HashSet::new();
    let mut filled: HashSet<&str> = HashSet::new();
    let exists = |path: &str, freed: &HashSet<&str>, filled: &HashSet<&str>| {
        filled.contains(path)
            || (!freed.contains(path) && library.join(path).symlink_metadata().is_ok())
    };
    let mut pending = Vec::new();
    let mut conflicts = Vec::new();
    for (from, to) in moves.iter().rev() {
        match (exists(to, &freed, &filled), exists(from, &freed, &filled)) {
            (true, false) => {
                freed.insert(to);
                filled.remove(to.as_str());
                filled.insert(from);
                freed.remove(from.as_str());
                pending.push((from.as_str(), to.as_str()));
            }
            (false, true) => {}
            (false, false) => conflicts.push(format!("{to}: gone")),
            (true, true) => conflicts.push(format!("{from}: taken by another file")),
        }
    }
    if !conflicts.is_empty() {
        return Ok(Undone::Conflicts(conflicts));
    }

    let mut done = 0;
    let mut failure = None;
    for (from, to) in &pending {
        if let Err(err) = rename(library, to, from) {
            failure = Some(format!("{err:#}"));
            break;
        }
        db::lock(db)
            .execute("UPDATE files SET path = ?1 WHERE path = ?2", [from, to])
            .context("update a moved file's path")?;
        done += 1;
    }
    remove_emptied(library, pending[..done].iter().map(|(_, to)| parent(to)));
    refresh(db, library)?;
    Ok(match failure {
        Some(failure) => Undone::Stopped {
            undone: done,
            of: pending.len(),
            failure,
        },
        None => Undone::Done,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;

    use super::*;
    use crate::test_support::{PASSWORD, SECRET, login_cookie, send};

    fn renames(pairs: &[(&str, &str)]) -> Vec<Move> {
        (pairs.iter())
            .map(|(from, to)| Move {
                from: (*from).to_owned(),
                to: (*to).to_owned(),
            })
            .collect()
    }

    /// A fresh, empty folder under target/, as tests write nowhere else.
    fn scratch(test: &str) -> PathBuf {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp/moves")
            .join(test);
        if folder.exists() {
            fs::remove_dir_all(&folder).expect("old test folder is removable");
        }
        fs::create_dir_all(&folder).expect("target/ is writable");
        folder
    }

    fn empty_index() -> db::Db {
        db::init(Connection::open_in_memory().expect("in-memory DB opens"))
            .expect("schema applies to an empty DB")
    }

    #[test]
    fn renames_wait_for_their_target_to_be_freed() {
        let ordered = in_order(renames(&[("01.flac", "02.flac"), ("02.flac", "03.flac")]))
            .expect("a chain has an order");
        let order: Vec<&str> = ordered.iter().map(|m| m.from.as_str()).collect();
        assert_eq!(order, ["02.flac", "01.flac"]);
        assert!(in_order(renames(&[("a.flac", "b.flac"), ("b.flac", "a.flac")])).is_err());
    }

    #[test]
    fn undo_unwinds_chained_moves() {
        // A run made 02 → 03, then 01 → 02; undo must free 02 first.
        let library = scratch("chain");
        fs::write(library.join("02.flac"), "was 01").expect("writable");
        fs::write(library.join("03.flac"), "was 02").expect("writable");
        let moves = [
            ("02.flac".to_owned(), "03.flac".to_owned()),
            ("01.flac".to_owned(), "02.flac".to_owned()),
        ];
        assert!(matches!(
            undo(&empty_index(), &library, &moves).expect("undo runs"),
            Undone::Done
        ));
        let read = |name: &str| fs::read_to_string(library.join(name)).expect("file is back");
        assert_eq!(
            (read("01.flac"), read("02.flac")),
            ("was 01".to_owned(), "was 02".to_owned())
        );
        assert!(!library.join("03.flac").exists());
    }

    // ==========================================================================
    // Through the routes, on a copy of the test library
    // ==========================================================================

    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("target/ is writable");
        for entry in fs::read_dir(from).expect("test data is readable") {
            let entry = entry.expect("entry is readable");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("type is readable").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).expect("file copies");
            }
        }
    }

    /// Every file under `folder` but NAS litter, as sorted relative paths.
    fn tree(folder: &Path) -> Vec<String> {
        fn walk(root: &Path, folder: &Path, files: &mut Vec<String>) {
            for entry in fs::read_dir(folder).expect("folder is readable") {
                let entry = entry.expect("entry is readable");
                if scan::is_litter(&entry.file_name()) {
                    continue;
                }
                if entry.file_type().expect("type is readable").is_dir() {
                    walk(root, &entry.path(), files);
                } else {
                    let path = entry.path();
                    let relative = path.strip_prefix(root).expect("under the root");
                    files.push(relative.to_string_lossy().into_owned());
                }
            }
        }
        let mut files = Vec::new();
        walk(folder, folder, &mut files);
        files.sort();
        files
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

    /// The run form a preview page holds, as a form body: its `file` inputs,
    /// with the page's character references decoded and the values encoded.
    fn run_form(page: &str) -> String {
        let mut fields = Vec::new();
        for part in page.split(r#"name="file" value=""#).skip(1) {
            let html = &part[..part.find('"').expect("value is quoted")];
            let mut value = String::new();
            let mut rest = html;
            while let Some(at) = rest.find("&#") {
                value.push_str(&rest[..at]);
                let end = rest[at..].find(';').expect("reference ends") + at;
                let code = rest[at + 2..end].parse().expect("decimal reference");
                value.push(char::from_u32(code).expect("valid character"));
                rest = &rest[end + 1..];
            }
            value.push_str(rest);
            let encoded: String = (value.bytes())
                .map(|byte| match byte {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => (byte as char).to_string(),
                    _ => format!("%{byte:02X}"),
                })
                .collect();
            fields.push(format!("file={encoded}"));
        }
        fields.join("&")
    }

    #[tokio::test]
    async fn albums_are_previewed_moved_and_moved_back() {
        let library = scratch("routes").join("library");
        copy_tree(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/flac"),
            &library,
        );
        // A folder of scans moves with its album; NAS litter does not, and
        // goes with the folders the moves empty.
        let nohavo = library.join("Ebehi Hoho/2011 - Iteko ufu Nohavo");
        fs::create_dir_all(nohavo.join("Scans")).expect("writable");
        fs::write(nohavo.join("Scans/back.jpg"), "scan").expect("writable");
        fs::create_dir_all(nohavo.join("@eaDir")).expect("writable");
        fs::write(nohavo.join("@eaDir/thumb.jpg"), "thumb").expect("writable");
        fs::write(library.join("Ebehi Hoho/.DS_Store"), "litter").expect("writable");
        let before = tree(&library);

        let state = AppState::new(SECRET, PASSWORD, empty_index(), library.clone());
        scan::scan(&state.db, &library, &Default::default()).expect("scan succeeds");

        // The preview: six albums move, four wait for their tags.
        let (status, page) = request(&state, "GET", "/moves", "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("Move 6 albums"), "{page}");
        assert!(page.contains("4 albums cannot move yet"), "{page}");
        assert!(
            page.contains("<td>Ebehi Hoho/2011 - Iteko ufu Nohavo/Scans</td>"),
            "{page}"
        );
        let form = run_form(&page);

        let (status, body) = request(&state, "POST", "/moves/run", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // 52 tracks, 5 covers and the folder of scans.
        assert!(body.contains("Moved 58 of 58 files."), "{body}");
        let nohavo = library.join("Con-Y & Ebehi Hoho/2011 - Iteko ufu Nohavo");
        assert!(nohavo.join("folder.jpg").is_file());
        assert!(nohavo.join("Scans/back.jpg").is_file());
        assert!(
            !library.join("Ebehi Hoho").exists(),
            "emptied, litter and all"
        );
        assert!(!library.join("Bino ms Hufahuj").exists());
        assert!(
            library
                .join("Lisobu/Notehon & LIh/2011 - Ijufes Ojof")
                .is_dir(),
            "blocked"
        );
        let (status, page) = request(&state, "GET", "/moves", "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("<p>Nothing to move.</p>"), "{page}");
        let stale: i64 = db::lock(&state.db)
            .query_row(
                "SELECT count(*) FROM files WHERE path LIKE 'Ebehi Hoho/%'",
                [],
                |row| row.get(0),
            )
            .expect("count runs");
        assert_eq!(stale, 0, "the index follows the moves");

        // The same form again is stale.
        let (status, body) = request(&state, "POST", "/moves/run", &form).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let litter = [
            "Ebehi Hoho/.DS_Store",
            "Ebehi Hoho/2011 - Iteko ufu Nohavo/@eaDir/thumb.jpg",
        ];
        let before: Vec<String> = (before.into_iter())
            .filter(|path| !litter.contains(&path.as_str()))
            .collect();
        assert_eq!(tree(&library), before);
        let (status, page) = request(&state, "GET", "/moves", "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(
            page.contains("Move 6 albums"),
            "the index followed the undo: {page}"
        );
    }
}
