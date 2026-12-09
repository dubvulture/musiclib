//! Cover fixes: a `folder.jpg` in every folder holding tracks, and no art
//! embedded in the tracks.
//!
//! Each album is fixed from what it already holds. A folder without a
//! `folder.jpg` gets the cover embedded in its tracks or, for a `Disc N`
//! folder, a copy of the album root's `folder.jpg`; then the art embedded in
//! the album's tracks is removed. A folder with nothing to copy is left as it
//! is, and stays on the Problems page.
//!
//! As with moves, the preview's form names every track of the albums it
//! fixes, with its size and modification time, and a change since stops the
//! run. Each cover created and each picture removed is journaled first: undo
//! deletes the covers, unless they changed, and embeds the pictures again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use anyhow::Context;
use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use taglib::NewPicture;

use crate::edit::{self, Submission};
use crate::journal::{self, Undone};
use crate::moves::{self, Blocked, name, parent};
use crate::scan::OnDisk;
use crate::{AppError, AppState, Notice, browse, count, db, notice, page, problems, write};

// ==============================================================================
// Planning one album's fixes
// ==============================================================================

/// A `folder.jpg` to create.
struct NewCover {
    /// Relative to the library.
    path: String,
    /// Where the image comes from, for the preview.
    source: String,
    image: Vec<u8>,
}

impl NewCover {
    /// The folder it goes in, for its thumbnail.
    fn folder(&self) -> &str {
        parent(&self.path)
    }
}

/// What fixing one album's covers takes.
struct AlbumFix {
    album_id: i64,
    name: String,
    /// Every track of the album, as the index holds it: the run's form names
    /// these.
    files: Vec<OnDisk>,
    covers: Vec<NewCover>,
    /// The tracks whose embedded art is removed.
    strip: Vec<String>,
}

/// One indexed track.
struct Track {
    file: OnDisk,
    album_id: i64,
    /// Pictures embedded in it, as of the last scan.
    pictures: i64,
}

fn tracks(conn: &Connection) -> anyhow::Result<Vec<Track>> {
    let mut statement = conn
        .prepare(
            "SELECT path, size, mtime, album_id, pictures FROM files
             WHERE album_id IS NOT NULL ORDER BY path",
        )
        .context("prepare the track query")?;
    let rows = statement
        .query_map([], |row| {
            Ok(Track {
                file: OnDisk {
                    path: row.get(0)?,
                    size: row.get(1)?,
                    mtime: row.get(2)?,
                },
                album_id: row.get(3)?,
                pictures: row.get(4)?,
            })
        })
        .context("query the tracks")?;
    rows.collect::<Result<_, _>>().context("read the tracks")
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// The cover embedded in the tracks of `folder` that have art, as JPEG
/// bytes; `None` if none has art. A track's cover is its front cover
/// picture, else its first.
fn embedded_cover(
    library: &Path,
    folder: &str,
    tracks: &[&Track],
) -> Result<Option<Vec<u8>>, String> {
    let mut cover: Option<Vec<u8>> = None;
    for track in tracks.iter().filter(|track| track.pictures > 0) {
        let path = &track.file.path;
        let full = library.join(path);
        let info =
            taglib::read_flac(&full).map_err(|err| format!("{path} is not readable: {err}"))?;
        if info.pictures.is_empty() {
            return Err(format!("{path} changed since the last scan"));
        }
        let index = (info.pictures.iter())
            .position(|picture| picture.kind == 3)
            .unwrap_or(0);
        let image = taglib::picture_data(&full, index)
            .map_err(|err| format!("{path} is not readable: {err}"))?;
        match &cover {
            None => cover = Some(image),
            Some(cover) if *cover == image => {}
            Some(_) => return Err(format!("the tracks in {folder} embed different covers")),
        }
    }
    // A folder.jpg must be a JPEG; converting would need an image library,
    // and the library's embedded art is all JPEG.
    if let Some(cover) = &cover
        && !cover.starts_with(&[0xff, 0xd8, 0xff])
    {
        return Err(format!("the cover embedded in {folder} is not a JPEG"));
    }
    Ok(cover)
}

/// The image a `folder.jpg` in `folder` would get, and where it comes from:
/// the art embedded in its tracks, else, for a disc folder, the album
/// root's `folder.jpg`. `None` when there is neither.
fn cover_for(
    library: &Path,
    folder: &str,
    in_folder: &[&Track],
) -> Result<Option<(String, Vec<u8>)>, String> {
    if let Some(image) = embedded_cover(library, folder, in_folder)? {
        return Ok(Some(("the art embedded in its tracks".to_owned(), image)));
    }
    let root_cover = join(parent(folder), "folder.jpg");
    let from_root = (browse::is_disc_folder(name(folder)) && !parent(folder).is_empty())
        .then(|| fs::read(library.join(&root_cover)).ok())
        .flatten();
    Ok(from_root.map(|image| (root_cover, image)))
}

/// The fixes of one album, or why it cannot be fixed yet. `Ok(None)` when it
/// needs none, or has nothing to fix them with. `owners` maps each folder to
/// the albums with tracks in it.
fn plan(
    library: &Path,
    owners: &HashMap<&str, HashSet<i64>>,
    album_id: i64,
    album_name: &str,
    tracks: &[&Track],
) -> Result<Option<AlbumFix>, String> {
    let mut folders: BTreeMap<&str, Vec<&Track>> = BTreeMap::new();
    for track in tracks {
        folders
            .entry(parent(&track.file.path))
            .or_default()
            .push(track);
    }

    let mut covers = Vec::new();
    for (folder, in_folder) in &folders {
        let path = join(folder, "folder.jpg");
        // The library root is no album's folder.
        if folder.is_empty() || library.join(&path).symlink_metadata().is_ok() {
            continue;
        }
        // Nothing to copy: left for the user.
        let Some((source, image)) = cover_for(library, folder, in_folder)? else {
            continue;
        };
        // Another album's cover may belong there just as well.
        if owners.get(folder).is_some_and(|albums| albums.len() > 1) {
            return Err(format!("{folder} also holds other albums' tracks"));
        }
        covers.push(NewCover {
            path,
            source,
            image,
        });
    }

    // Every track with art sits in a folder that has a folder.jpg, or gets
    // one from that same art in the code above, so removing the art loses
    // no cover. The library root gets no cover, so art there stays.
    let strip: Vec<String> = (tracks.iter())
        .filter(|track| track.pictures > 0 && !parent(&track.file.path).is_empty())
        .map(|track| track.file.path.clone())
        .collect();
    if covers.is_empty() && strip.is_empty() {
        return Ok(None);
    }
    Ok(Some(AlbumFix {
        album_id,
        name: album_name.to_owned(),
        files: tracks.iter().map(|track| track.file.clone()).collect(),
        covers,
        strip,
    }))
}

// ==============================================================================
// Preview
// ==============================================================================

#[derive(Template)]
#[template(path = "covers.html")]
struct CoversPage {
    albums: Vec<AlbumFix>,
    blocked: Vec<Blocked>,
}

/// Every album's fixes, from the index and the disk.
struct Plans {
    /// Each track's album.
    album_of: HashMap<String, i64>,
    names: Vec<(i64, String)>,
    fixes: Vec<AlbumFix>,
    blocked: Vec<Blocked>,
}

fn plan_all(db: &db::Db, library: &Path) -> anyhow::Result<Plans> {
    let (tracks, names) = {
        let conn = db::lock(db);
        (tracks(&conn)?, problems::album_names(&conn)?)
    };
    let mut owners: HashMap<&str, HashSet<i64>> = HashMap::new();
    let mut by_album: HashMap<i64, Vec<&Track>> = HashMap::new();
    for track in &tracks {
        (owners.entry(parent(&track.file.path)).or_default()).insert(track.album_id);
        by_album.entry(track.album_id).or_default().push(track);
    }
    let (mut fixes, mut blocked) = (Vec::new(), Vec::new());
    for (album_id, name) in &names {
        let Some(album_tracks) = by_album.get(album_id) else {
            continue;
        };
        match plan(library, &owners, *album_id, name, album_tracks) {
            Ok(Some(fix)) => fixes.push(fix),
            Ok(None) => {}
            Err(reason) => blocked.push(Blocked {
                album_id: *album_id,
                name: name.clone(),
                reason,
            }),
        }
    }
    let album_of = (tracks.iter())
        .map(|track| (track.file.path.clone(), track.album_id))
        .collect();
    Ok(Plans {
        album_of,
        names,
        fixes,
        blocked,
    })
}

/// Every album's fixes, before any is made.
pub async fn preview(State(state): State<AppState>) -> Result<Response, AppError> {
    let (db, library) = (state.db.clone(), state.library_dir.clone());
    let plans = tokio::task::spawn_blocking(move || plan_all(&db, &library))
        .await
        .context("join the planning thread")??;
    Ok(page(CoversPage {
        albums: plans.fixes,
        blocked: plans.blocked,
    }))
}

#[derive(Deserialize)]
pub struct ImageQuery {
    folder: String,
}

/// The image the preview's `folder` would get as its `folder.jpg`, for the
/// thumbnail beside it. Only a folder the index holds tracks in is read.
pub async fn image(
    State(state): State<AppState>,
    Query(query): Query<ImageQuery>,
) -> Result<Response, AppError> {
    let (db, library) = (state.db.clone(), state.library_dir.clone());
    let found = tokio::task::spawn_blocking(move || {
        let tracks = tracks(&db::lock(&db))?;
        let in_folder: Vec<&Track> = (tracks.iter())
            .filter(|track| parent(&track.file.path) == query.folder)
            .collect();
        if in_folder.is_empty() || query.folder.is_empty() {
            return anyhow::Ok(None);
        }
        // A folder whose cover cannot be planned shows no thumbnail; the
        // preview says why.
        Ok(cover_for(&library, &query.folder, &in_folder)
            .ok()
            .flatten())
    })
    .await
    .context("join the image thread")??;
    Ok(match found {
        Some((_, image)) => ([(header::CONTENT_TYPE, "image/jpeg")], image).into_response(),
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    })
}

// ==============================================================================
// Run
// ==============================================================================

/// One step of a run, journaled before it is made.
enum Step<'a> {
    Create(&'a NewCover),
    Strip(&'a str),
}

/// Makes the fixes the preview showed, if no album changed since.
pub async fn run(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let Some(submission) = Submission::parse(form) else {
        let lines = vec!["Open the cover fixes from the Problems page.".to_owned()];
        return Ok(notice(StatusCode::BAD_REQUEST, "Not a cover form", lines));
    };
    journal::guarded(&state, move |db, library| {
        // The albums the form named, planned again: each must hold exactly
        // the tracks the form named, as the preview saw them.
        let Plans {
            album_of,
            names,
            fixes,
            ..
        } = plan_all(&db, &library)?;
        let ids: HashSet<i64> = (submission.files.iter())
            .filter_map(|file| album_of.get(&file.path).copied())
            .collect();
        let fixes: Vec<AlbumFix> = (fixes.into_iter())
            .filter(|fix| ids.contains(&fix.album_id))
            .collect();
        let planned: Vec<&OnDisk> = fixes.iter().flat_map(|fix| &fix.files).collect();
        if !journal::as_previewed(&library, &submission.files, &planned) {
            let mut lines = vec![
                "These albums changed since the preview, so nothing was fixed. Open the preview again."
                    .to_owned(),
            ];
            lines.extend(
                (names.iter())
                    .filter(|(id, _)| ids.contains(id))
                    .map(|(_, name)| name.clone()),
            );
            return Ok(notice(StatusCode::CONFLICT, "Albums changed", lines));
        }

        // Per album, covers come before art removal, so a run that stops never
        // removes art whose cover was not saved yet.
        let steps: Vec<Step> = (fixes.iter())
            .flat_map(|fix| {
                let creates = fix.covers.iter().map(Step::Create);
                creates.chain(fix.strip.iter().map(|path| Step::Strip(path)))
            })
            .collect();
        let summary = format!("Fix covers in {}", count(fixes.len(), "album"));
        let batch = journal::start_batch(&db, &summary)?;
        let mut seq = 0_i64;
        // Hashes of the pictures the batch has stored so far. A run stops at
        // its first failure, so no later step refers to a picture whose row
        // went with a failed step.
        let mut stored = HashSet::new();
        let mut done = 0;
        let mut stripped = Vec::new();
        let mut failure = None;
        for step in &steps {
            let first = seq;
            let made = match step {
                Step::Create(cover) => create(&db, &library, batch, &mut seq, cover),
                Step::Strip(path) => strip(&db, &library, batch, &mut seq, &mut stored, path),
            };
            if let Err(err) = made {
                db::lock(&db)
                    .execute(
                        "DELETE FROM changes WHERE batch_id = ?1 AND seq >= ?2",
                        params![batch, first],
                    )
                    .context("drop the journal entry of a failed fix")?;
                failure = Some(format!("{err:#}"));
                break;
            }
            if let Step::Strip(path) = step {
                stripped.push(*path);
            }
            done += 1;
        }
        journal::end_batch(&db, batch, done, steps.len(), failure.as_deref())?;
        edit::reindex(&db, &library, &stripped)?;
        moves::refresh(&db, &library)?;

        let mut lines = vec![format!("Fixed {done} of {}.", count(steps.len(), "file"))];
        lines.extend(failure);
        let links = vec![
            ("/problems".to_owned(), "Problems".to_owned()),
            ("/history".to_owned(), "History".to_owned()),
        ];
        let title = if done == steps.len() {
            "Covers fixed"
        } else {
            "Fixes stopped"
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

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Journals, then creates, one cover. It never replaces a file: it is
/// written beside its path, then hard-linked there, which fails if the path
/// is taken, so a crash leaves either no cover or a whole one.
fn create(
    db: &db::Db,
    library: &Path,
    batch: i64,
    seq: &mut i64,
    cover: &NewCover,
) -> anyhow::Result<()> {
    db::lock(db)
        .execute(
            "INSERT INTO changes (batch_id, seq, kind, path, new) VALUES (?1, ?2, 'cover', ?3, ?4)",
            params![batch, *seq, cover.path, sha256(&cover.image)],
        )
        .context("journal a cover")?;
    *seq += 1;

    let target = library.join(&cover.path);
    let temporary = target.with_file_name(".folder.jpg.writing");
    let written = (|| {
        let mut file = File::create(&temporary).context("create the temporary file")?;
        file.write_all(&cover.image)
            .context("write the temporary file")?;
        file.sync_all().context("sync the temporary file")?;
        fs::hard_link(&temporary, &target).context("link the temporary file in place")
    })();
    // Best effort: a temporary file left behind is hidden from scans.
    let _ = fs::remove_file(&temporary);
    written.with_context(|| format!("create {}", cover.path))?;
    let folder = target.parent().context("check the cover is in a folder")?;
    File::open(folder)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("sync {}", parent(&cover.path)))
}

/// Journals every picture embedded in the track at `path`, then removes them.
/// A picture already in the batch, as an album's tracks often share their
/// cover, is journaled by its hash alone; `stored` holds the hashes.
fn strip(
    db: &db::Db,
    library: &Path,
    batch: i64,
    seq: &mut i64,
    stored: &mut HashSet<String>,
    path: &str,
) -> anyhow::Result<()> {
    let full = library.join(path);
    let info = taglib::read_flac(&full).with_context(|| format!("read {path}"))?;
    {
        let mut conn = db::lock(db);
        let tx = conn.transaction().context("begin a journal entry")?;
        for (index, picture) in info.pictures.iter().enumerate() {
            let block = taglib::picture_block(&full, index)
                .with_context(|| format!("read picture {index} of {path}"))?;
            let place = if picture.in_comment {
                "comment"
            } else {
                "block"
            };
            let hash = sha256(&block);
            let block = (!stored.contains(&hash)).then_some(block);
            tx.execute(
                "INSERT INTO changes (batch_id, seq, kind, path, key, old, new)
                 VALUES (?1, ?2, 'art', ?3, ?4, ?5, ?6)",
                params![batch, *seq, path, place, block, hash],
            )
            .context("journal a picture")?;
            *seq += 1;
            stored.insert(hash);
        }
        tx.commit().context("commit a journal entry")?;
    }
    write::remove_pictures(&full)
}

// ==============================================================================
// Undo
// ==============================================================================

/// Embeds the pictures a run removed, then deletes the covers it created, if
/// no track gained pictures and no cover changed since. A track that already
/// holds its pictures again, or a cover already gone, from an undo that
/// stopped halfway, is skipped.
pub(crate) fn undo(
    db: &db::Db,
    library: &Path,
    batch: i64,
    covers: &[(String, String)],
) -> anyhow::Result<Undone> {
    // Each picture's block is in the first row with its hash, which comes
    // before the others in journal order.
    let mut art: Vec<(String, Vec<NewPicture>)> = Vec::new();
    {
        let conn = db::lock(db);
        let mut statement = conn
            .prepare(
                "SELECT path, key, new, old FROM changes
                 WHERE batch_id = ?1 AND kind = 'art' ORDER BY seq",
            )
            .context("prepare the picture query")?;
        let rows = statement
            .query_map([batch], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })
            .context("query the pictures")?;
        let mut blocks: HashMap<String, Vec<u8>> = HashMap::new();
        for row in rows {
            let (path, place, hash, block) = row.context("read a picture row")?;
            if let Some(block) = block {
                blocks.insert(hash.clone(), block);
            }
            let picture = NewPicture {
                block: (blocks.get(&hash).cloned())
                    .with_context(|| format!("find picture {hash} in the journal"))?,
                in_comment: place == "comment",
            };
            match art.last_mut() {
                Some((last, pictures)) if *last == path => pictures.push(picture),
                _ => art.push((path, vec![picture])),
            }
        }
    }

    // Check every file before changing any, on disk rather than in the index.
    let mut conflicts = Vec::new();
    let mut embed = Vec::new();
    for (path, pictures) in &art {
        match taglib::read_flac(&library.join(path)) {
            Ok(info) if info.pictures.is_empty() => embed.push((path.as_str(), pictures)),
            Ok(info) if info.pictures.len() == pictures.len() => {}
            Ok(_) => conflicts.push(format!("{path}: holds other pictures now")),
            Err(err) => conflicts.push(format!("{path}: not readable ({})", err.what())),
        }
    }
    let mut delete = Vec::new();
    for (path, hash) in covers {
        match fs::read(library.join(path)) {
            Ok(bytes) if sha256(&bytes) == *hash => delete.push(path.as_str()),
            Ok(_) => conflicts.push(format!("{path}: changed since")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => conflicts.push(format!("{path}: not readable ({err})")),
        }
    }
    if !conflicts.is_empty() {
        return Ok(Undone::Conflicts(conflicts));
    }

    // Pictures first, so an undo that stops halfway never leaves a track with
    // neither its art nor its cover.
    let mut embedded = Vec::new();
    let mut failure = None;
    for (path, pictures) in &embed {
        if let Err(err) = write::add_pictures(&library.join(path), pictures) {
            failure = Some(format!("{err:#}"));
            break;
        }
        embedded.push(*path);
    }
    let mut deleted = 0;
    if failure.is_none() {
        for path in &delete {
            if let Err(err) = fs::remove_file(library.join(path)) {
                failure = Some(format!("delete {path}: {err}"));
                break;
            }
            deleted += 1;
        }
    }
    edit::reindex(db, library, &embedded)?;
    moves::refresh(db, library)?;
    Ok(match failure {
        Some(failure) => Undone::Stopped {
            undone: embedded.len() + deleted,
            of: embed.len() + delete.len(),
            failure,
        },
        None => Undone::Done,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;

    use super::*;
    use crate::test_support::{
        PASSWORD, SECRET, copy_tree, empty_index, login_cookie, request, run_form, scratch, send,
        tree,
    };

    /// Each track's path and pictures, as (metadata, bytes).
    type Art = Vec<(String, Vec<(String, Vec<u8>)>)>;

    /// Each track's pictures under `folder`.
    fn art(folder: &Path) -> Art {
        let mut tracks: Vec<PathBuf> = (fs::read_dir(folder).expect("folder is readable"))
            .map(|entry| entry.expect("entry is readable").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "flac"))
            .collect();
        tracks.sort();
        (tracks.iter())
            .map(|path| {
                let info = taglib::read_flac(path).expect("track is readable");
                let pictures = (info.pictures.iter().enumerate())
                    .map(|(index, picture)| {
                        let bytes = taglib::picture_data(path, index).expect("picture is readable");
                        (format!("{picture:?}"), bytes)
                    })
                    .collect();
                (path.display().to_string(), pictures)
            })
            .collect()
    }

    #[tokio::test]
    async fn covers_are_previewed_fixed_and_put_back() {
        let library = scratch("covers", "routes").join("library");
        copy_tree(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/flac"),
            &library,
        );
        // A disc folder without a cover, and one at its album root to copy.
        let atuhefuh = library.join("Ose Matoj/1981 - Atuhefuh");
        fs::rename(
            atuhefuh.join("Disc 2/folder.jpg"),
            atuhefuh.join("folder.jpg"),
        )
        .expect("writable");
        let ropije = library.join("Ebehi Hoho/2018 - Ogeb Efo Ropije");
        let (tree_before, art_before) = (tree(&library), art(&ropije));
        assert!(art_before.iter().all(|(_, pictures)| !pictures.is_empty()));

        let state = AppState::new(SECRET, PASSWORD, empty_index(), library.clone());
        crate::scan::scan(&state.db, &library, &Default::default()).expect("scan succeeds");

        let (status, page) = request(&state, "GET", "/covers", "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("Fix 2 albums"), "{page}");
        for line in [
            "Create <code>Ebehi Hoho/2018 - Ogeb Efo Ropije/folder.jpg</code>",
            "from the art embedded in its tracks",
            "Create <code>Ose Matoj/1981 - Atuhefuh/Disc 2/folder.jpg</code>",
            "from Ose Matoj/1981 - Atuhefuh/folder.jpg",
            "Remove the art embedded in 7 tracks",
        ] {
            assert!(page.contains(line), "{line}: {page}");
        }
        let thumb = "/covers/image?folder=Ebehi%20Hoho/2018%20-%20Ogeb%20Efo%20Ropije";
        assert!(page.contains(&format!(r#"src="{thumb}""#)), "{page}");
        // The thumbnail is the image the run writes; a folder the index does
        // not hold gets none.
        let get = |uri: &str| {
            Request::get(uri)
                .header(header::COOKIE, login_cookie(&state))
                .body(Body::empty())
                .expect("request is well-formed")
        };
        let response = send(&state, get(thumb)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let image = (response.into_body().collect().await)
            .expect("body is in memory")
            .to_bytes();
        assert_eq!(&image[..], art_before[1].1[0].1, "the embedded front cover");
        let response = send(&state, get("/covers/image?folder=..%2Fetc")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let form = run_form(&page);

        let (status, body) = request(&state, "POST", "/covers/run", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // 2 covers and 7 tracks.
        assert!(body.contains("Fixed 9 of 9 files."), "{body}");
        let cover = fs::read(ropije.join("folder.jpg")).expect("cover was created");
        assert_eq!(cover, art_before[1].1[0].1, "the embedded front cover");
        assert_eq!(
            fs::read(atuhefuh.join("Disc 2/folder.jpg")).expect("cover was copied"),
            fs::read(atuhefuh.join("folder.jpg")).expect("root cover stays")
        );
        assert!(art(&ropije).iter().all(|(_, pictures)| pictures.is_empty()));
        let left: (i64, i64) = db::lock(&state.db)
            .query_row(
                "SELECT (SELECT sum(pictures) FROM files),
                        (SELECT count(*) FROM dirs WHERE NOT has_folder_jpg)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("count runs");
        assert_eq!(left, (0, 0), "the index follows the fixes");
        let (_, page) = request(&state, "GET", "/covers", "").await;
        assert!(page.contains("<p>Nothing to fix.</p>"), "{page}");

        // The same form again is stale.
        let (status, body) = request(&state, "POST", "/covers/run", &form).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // An album's tracks share their cover: each picture is stored once.
        let (rows, stored): (i64, i64) = db::lock(&state.db)
            .query_row(
                "SELECT count(*), count(old) FROM changes WHERE kind = 'art'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("count runs");
        assert_eq!(rows, 9, "3 pictures in the first track, 1 in each other");
        assert!(stored < rows, "{stored} stored for {rows} pictures");

        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(tree(&library), tree_before);
        assert_eq!(art(&ropije), art_before);
        let (_, page) = request(&state, "GET", "/covers", "").await;
        assert!(
            page.contains("Fix 2 albums"),
            "the index followed the undo: {page}"
        );
    }
}
