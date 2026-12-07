//! Read-only library browser: artists, albums, tracks, covers and search.
//!
//! Everything here reads the index; the only file access is serving
//! `folder.jpg`, at paths derived from the index, never from the URL.

use std::path::{Path, PathBuf};

use anyhow::Context;
use askama::Template;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use crate::{AppError, AppState, db, page};

// ==============================================================================
// Shared pieces
// ==============================================================================

/// One album in a grid of cover cards.
struct AlbumCard {
    id: i64,
    /// The album artist as stored, for grouping cards by artist.
    artist: Option<String>,
    title: String,
    /// "1997" on an artist page, "Igevohatu · 1997" in search results.
    subtitle: String,
    has_cover: bool,
}

/// Every album card query selects these columns, in this order.
const ALBUM_CARD_COLUMNS: &str = "SELECT a.id, a.albumartist, a.album, a.year, min(f.path)
     FROM albums a JOIN files f ON f.album_id = a.id";

/// Runs an album card query and checks each album for a cover.
fn album_cards(
    conn: &Connection,
    library: &Path,
    sql: &str,
    params: impl rusqlite::Params,
    with_artist: bool,
) -> anyhow::Result<Vec<AlbumCard>> {
    let mut statement = conn.prepare(sql).context("prepare the album query")?;
    let rows = statement
        .query_map(params, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .context("query albums")?;

    let mut cards = Vec::new();
    for row in rows {
        let (id, artist, album, year, first_track) = row.context("read an album row")?;
        let year = year.unwrap_or_default();
        let subtitle = match (with_artist, year.is_empty()) {
            (true, true) => artist_label(artist.as_deref()).to_owned(),
            (true, false) => format!("{} · {year}", artist_label(artist.as_deref())),
            (false, _) => year,
        };
        cards.push(AlbumCard {
            id,
            artist,
            title: album.unwrap_or_else(|| "Unknown album".to_owned()),
            subtitle,
            has_cover: cover_path(library, &first_track).is_some(),
        });
    }
    Ok(cards)
}

pub fn artist_label(name: Option<&str>) -> &str {
    name.unwrap_or("Unknown artist")
}

/// The cover of the album holding `track` (a path relative to the library).
///
/// That is the `folder.jpg` next to the track, else, for a track in a
/// `Disc N` folder, the one at the album root. Never higher, so an artist
/// folder's image is never taken for an album cover.
fn cover_path(library: &Path, track: &str) -> Option<PathBuf> {
    let track = library.join(track);
    let dir = track.parent()?;
    let in_disc_folder = dir
        .file_name()
        .is_some_and(|name| is_disc_folder(&name.to_string_lossy()));
    let mut candidates = vec![dir.join("folder.jpg")];
    if in_disc_folder && let Some(album_root) = dir.parent() {
        candidates.push(album_root.join("folder.jpg"));
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Whether a folder named `name` holds one disc of a multi-disc album: `Disc N`
/// or `Disc N - Subtitle`, as the path layout names them.
pub fn is_disc_folder(name: &str) -> bool {
    name.starts_with("Disc ")
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

// ==============================================================================
// Home: every artist with their covers, or search results
// ==============================================================================

/// One album artist and their albums, as a heading over a cover grid.
struct ArtistSection {
    name: Option<String>,
    albums: Vec<AlbumCard>,
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    q: String,
    sections: Vec<ArtistSection>,
    albums: Vec<AlbumCard>,
}

impl HomePage {
    fn album_count(&self) -> usize {
        self.sections
            .iter()
            .map(|section| section.albums.len())
            .sum()
    }
}

#[derive(Deserialize)]
pub struct HomeQuery {
    #[serde(default)]
    q: String,
}

/// Every artist with their album covers, or with `?q=` the albums matching
/// the search.
///
/// The search box asks htmx for this same page and keeps only `#results`, so
/// one handler serves both the full page and the as-you-type updates, and the
/// search still works as a plain form without JavaScript.
pub async fn home(
    State(state): State<AppState>,
    Query(query): Query<HomeQuery>,
) -> Result<Response, AppError> {
    let q = query.q.trim().to_owned();
    let library = state.library_dir.clone();
    if q.is_empty() {
        // shortcut: every cover on one page, each a full-size folder.jpg loaded
        // lazily; add thumbnails or paging if the page gets slow.
        let cards = db::run(&state.db, move |conn| {
            let sql = format!(
                "{ALBUM_CARD_COLUMNS}
                 GROUP BY a.id
                 ORDER BY a.albumartist COLLATE NOCASE, a.year, a.album COLLATE NOCASE"
            );
            album_cards(conn, &library, &sql, [], false)
        })
        .await?;

        // The cards arrive sorted by artist: start a new section at each change.
        let mut sections: Vec<ArtistSection> = Vec::new();
        for card in cards {
            match sections.last_mut() {
                Some(section) if section.name == card.artist => section.albums.push(card),
                _ => sections.push(ArtistSection {
                    name: card.artist.clone(),
                    albums: vec![card],
                }),
            }
        }
        return Ok(page(HomePage {
            q,
            sections,
            albums: Vec::new(),
        }));
    }

    let pattern = like_pattern(&db::fold(&q));
    let albums = db::run(&state.db, move |conn| {
        // shortcut: LIKE over the tags table is a full scan, fine for tens of
        // thousands of rows; switch to FTS5 if searching ever feels slow.
        let sql = format!(
            "{ALBUM_CARD_COLUMNS}
             WHERE a.id IN (
                 SELECT f2.album_id FROM files f2 JOIN tags t ON t.file_id = f2.id
                 WHERE upper(t.key) IN ('ARTIST', 'ALBUMARTIST', 'ALBUM', 'TITLE')
                   AND fold(t.value) LIKE ?1 ESCAPE '\\')
             GROUP BY a.id
             ORDER BY a.albumartist COLLATE NOCASE, a.year, a.album COLLATE NOCASE
             LIMIT 200"
        );
        album_cards(conn, &library, &sql, [&pattern], true)
    })
    .await?;
    Ok(page(HomePage {
        q,
        sections: Vec::new(),
        albums,
    }))
}

/// A LIKE pattern matching `text` anywhere, with LIKE's wildcards escaped so
/// that searching for "100%" looks for a literal percent sign.
fn like_pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

// ==============================================================================
// Artist page
// ==============================================================================

#[derive(Template)]
#[template(path = "artist.html")]
struct ArtistPage {
    name: String,
    albums: Vec<AlbumCard>,
}

#[derive(Deserialize)]
pub struct ArtistQuery {
    /// Absent for albums whose tags name no artist at all.
    name: Option<String>,
}

pub async fn artist(
    State(state): State<AppState>,
    Query(query): Query<ArtistQuery>,
) -> Result<Response, AppError> {
    let library = state.library_dir.clone();
    let name = query.name.clone();
    let albums = db::run(&state.db, move |conn| {
        // `IS` rather than `=`, so a missing name matches a NULL album artist.
        let sql = format!(
            "{ALBUM_CARD_COLUMNS}
             WHERE a.albumartist IS ?1
             GROUP BY a.id
             ORDER BY a.year, a.album COLLATE NOCASE"
        );
        album_cards(conn, &library, &sql, [&name], false)
    })
    .await?;

    if albums.is_empty() {
        return Ok(not_found());
    }
    let name = artist_label(query.name.as_deref()).to_owned();
    Ok(page(ArtistPage { name, albums }))
}

// ==============================================================================
// Album page
// ==============================================================================

struct Track {
    path: String,
    disc: String,
    duration_ms: i64,
    number: String,
    title: String,
    artist: String,
    duration: String,
}

#[derive(Template)]
#[template(path = "album.html")]
struct AlbumPage {
    id: i64,
    title: String,
    /// The album artist as stored; `None` links to the "Unknown artist" page.
    artist_name: Option<String>,
    artist: String,
    year: String,
    has_cover: bool,
    multi_disc: bool,
    /// The tracks by disc; one group, unlabelled, for a single disc.
    discs: Vec<Disc>,
    track_count: usize,
    /// The album's total length, as `m:ss`.
    length: String,
}

struct Disc {
    label: String,
    tracks: Vec<Track>,
}

/// SQL for the first value of a Vorbis key of file `f`, case-insensitively.
fn tag(key: &str) -> String {
    format!(
        "(SELECT value FROM tags WHERE file_id = f.id AND upper(key) = '{key}'
          ORDER BY pos LIMIT 1)"
    )
}

pub async fn album(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Response, AppError> {
    let library = state.library_dir.clone();
    let found = db::run(&state.db, move |conn| {
        type AlbumRow = (Option<String>, Option<String>, Option<String>);
        let Some((artist_name, title, year)): Option<AlbumRow> = conn
            .query_row(
                "SELECT albumartist, album, year FROM albums WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .context("query the album")?
        else {
            return Ok(None);
        };

        // Order by the tags, not by file name: the path may not match yet.
        let sql = format!(
            "SELECT f.path, f.duration_ms,
                    {disc} AS disc, {number} AS number, {title}, {artist}
             FROM files f WHERE f.album_id = ?1
             ORDER BY CAST(disc AS INTEGER), CAST(number AS INTEGER), f.path",
            disc = tag("DISCNUMBER"),
            number = tag("TRACKNUMBER"),
            title = tag("TITLE"),
            artist = tag("ARTIST"),
        );
        let mut statement = conn.prepare(&sql).context("prepare the track query")?;
        let rows = statement
            .query_map([id], |row| {
                let path: String = row.get(0)?;
                // A track without a TITLE shows its file name instead.
                let fallback_title = Path::new(&path)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let duration_ms = row.get::<_, Option<i64>>(1)?;
                let track = Track {
                    path: path.clone(),
                    duration_ms: duration_ms.unwrap_or_default(),
                    duration: duration_ms.map(format_duration).unwrap_or_default(),
                    disc: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    number: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    title: row.get::<_, Option<String>>(4)?.unwrap_or(fallback_title),
                    artist: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                };
                Ok((path, track))
            })
            .context("query the tracks")?;

        let mut tracks = Vec::new();
        let mut first_track = None;
        for row in rows {
            let (path, track) = row.context("read a track row")?;
            tracks.push(track);
            first_track.get_or_insert(path);
        }

        let has_cover = first_track.is_some_and(|path| cover_path(&library, &path).is_some());
        let multi_disc = tracks.iter().any(|t| t.disc != tracks[0].disc);
        let track_count = tracks.len();
        let length = format_duration(tracks.iter().map(|t| t.duration_ms).sum());

        // The tracks arrive sorted by disc: start a group at each change.
        let mut discs: Vec<Disc> = Vec::new();
        for track in tracks {
            match discs.last_mut() {
                Some(disc) if disc.tracks[0].disc == track.disc => disc.tracks.push(track),
                _ => discs.push(Disc {
                    label: match track.disc.as_str() {
                        "" => "No disc number".to_owned(),
                        number => format!("Disc {number}"),
                    },
                    tracks: vec![track],
                }),
            }
        }
        Ok(Some(AlbumPage {
            id,
            title: title.unwrap_or_else(|| "Unknown album".to_owned()),
            artist: artist_label(artist_name.as_deref()).to_owned(),
            artist_name,
            year: year.unwrap_or_default(),
            has_cover,
            multi_disc,
            discs,
            track_count,
            length,
        }))
    })
    .await?;

    Ok(found.map_or_else(not_found, page))
}

fn format_duration(ms: i64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

// ==============================================================================
// Cover image
// ==============================================================================

pub async fn cover(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Response, AppError> {
    let first_track = db::run(&state.db, move |conn| {
        conn.query_row(
            "SELECT min(path) FROM files WHERE album_id = ?1",
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
        .context("query the album's first track")
    })
    .await?;

    let Some(path) = first_track.and_then(|track| cover_path(&state.library_dir, &track)) else {
        return Ok(not_found());
    };
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("read {}", path.display()))?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response())
}

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{PASSWORD, request, state};

    /// Three albums: one with a cover, one without, and one multi-disc album
    /// whose cover sits at the album root. File order and tag order disagree on
    /// YB Kulapeni, and one key is lower-case, as real files have them.
    const FIXTURE: &str = "
        INSERT INTO albums VALUES
            (1, 'Igevohatu', 'YB Kulapeni', '1997'),
            (2, 'Con-Y & Ebehi Hoho', 'Iteko ufu Nohavo', '2011'),
            (3, 'Ose Matoj', 'Atuhefuh', '1981');
        INSERT INTO files (id, path, size, mtime, pictures, album_id, duration_ms) VALUES
            (1, 'Igevohatu/1997 - YB Kulapeni/01 - Udakegos Ilebube.flac', 0, 0, 0, 1, 383000),
            (2, 'Igevohatu/1997 - YB Kulapeni/Zesafe.flac', 0, 0, 0, 1, 284000),
            (3, 'Ebehi Hoho/2011 - Iteko ufu Nohavo/01 - Gs Uhehas un ufu Ekuv.flac', 0, 0, 0, 2, 272000),
            (4, 'Ose Matoj/1981 - Atuhefuh/Disc 1/01 - Otohad Asobi Lop.flac', 0, 0, 0, 3, 195000),
            (5, 'Ose Matoj/1981 - Atuhefuh/Disc 2/01 - Ovasekaf.flac', 0, 0, 0, 3, 262000);
        INSERT INTO tags VALUES
            (1, 'TITLE', 0, 'Udakegos Ilebube'), (1, 'tracknumber', 1, '2'), (1, 'ARTIST', 2, 'Igevohatu'),
            (2, 'TITLE', 0, 'Zesafe'), (2, 'TRACKNUMBER', 1, '1'), (2, 'ARTIST', 2, 'Igevohatu'),
            (3, 'TITLE', 0, 'Gs Uhehas un ufu Ekuv'), (3, 'ARTIST', 1, 'Con-Y & Ebehi Hoho'),
            (4, 'TITLE', 0, 'Otohad Asobi Lop'), (4, 'DISCNUMBER', 1, '1'),
            (5, 'TITLE', 0, 'Ovasekaf'), (5, 'DISCNUMBER', 1, '2');
    ";

    fn fixture_state() -> AppState {
        let state = state(PASSWORD);
        state
            .db
            .lock()
            .expect("fresh lock")
            .execute_batch(FIXTURE)
            .expect("fixture matches the schema");
        state
    }

    #[tokio::test]
    async fn home_shows_each_artist_with_their_covers() {
        let (status, body) = request(&fixture_state(), "GET", "/", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Con-Y &#38; Ebehi Hoho") || body.contains("Con-Y &amp; Ebehi Hoho"));
        assert!(
            body.contains("/artist?name=Con-Y%20%26%20Ebehi%20Hoho"),
            "{body}"
        );

        // Sections sorted by artist, each followed by its own albums.
        let position = |text: &str| body.find(text).unwrap_or_else(|| panic!("{text} missing"));
        let order = [
            position(">Con-Y"),
            position("Iteko ufu Nohavo"),
            position(">Igevohatu<"),
            position("YB Kulapeni"),
            position(">Ose Matoj<"),
            position("Atuhefuh"),
        ];
        assert!(order.is_sorted(), "{order:?}");
        // Covers only where a folder.jpg exists.
        assert!(body.contains(r#"src="/albums/1/cover""#));
        assert!(!body.contains(r#"src="/albums/2/cover""#));
    }

    #[tokio::test]
    async fn empty_index_says_so() {
        let (_, body) = request(&state(PASSWORD), "GET", "/", "").await;
        assert!(body.contains("The index is empty"));
        assert!(
            body.contains(r#"<form method="post" action="/scan">"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn search_matches_track_titles() {
        let (status, body) = request(&fixture_state(), "GET", "/?q=udakegos", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("YB Kulapeni"));
        assert!(!body.contains("Iteko ufu Nohavo"));
    }

    #[tokio::test]
    async fn search_ignores_accents_and_case() {
        let state = fixture_state();
        state
            .db
            .lock()
            .expect("fresh lock")
            .execute_batch(
                "UPDATE tags SET value = 'Émile Ovasekaf' WHERE file_id = 5 AND key = 'TITLE';
                 UPDATE tags SET value = 'Björk' WHERE file_id = 1 AND key = 'TITLE';",
            )
            .expect("fixture matches the schema");
        for (q, album) in [
            ("émile", "Atuhefuh"),
            ("%C3%89MILE", "Atuhefuh"),
            ("emile", "Atuhefuh"),
            ("bjork", "YB Kulapeni"),
            ("BJÖRK", "YB Kulapeni"),
        ] {
            let (_, body) = request(&state, "GET", &format!("/?q={q}"), "").await;
            assert!(body.contains(album), "{q}: {body}");
        }
    }

    #[tokio::test]
    async fn search_treats_wildcards_literally() {
        let (_, body) = request(&fixture_state(), "GET", "/?q=%25", "").await;
        assert!(body.contains("No albums match"));
    }

    #[tokio::test]
    async fn artist_page_lists_albums() {
        let state = fixture_state();
        let (status, body) = request(&state, "GET", "/artist?name=Igevohatu", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("YB Kulapeni"));
        let (status, _) = request(&state, "GET", "/artist?name=Nobody", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn album_page_orders_tracks_by_tags() {
        let state = fixture_state();
        let (status, body) = request(&state, "GET", "/albums/1", "").await;
        assert_eq!(status, StatusCode::OK);
        let zesafe = body.find("Zesafe").expect("Zesafe listed");
        let udakegos = body
            .find("Udakegos Ilebube")
            .expect("Udakegos Ilebube listed");
        assert!(zesafe < udakegos, "track 1 comes before track 2");
        assert!(body.contains("6:23"), "duration formatted as m:ss");
        let (status, _) = request(&state, "GET", "/albums/999", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn covers_come_from_the_album_folder() {
        let state = fixture_state();
        let (status, body) = request(&state, "GET", "/albums/1/cover", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.trim(), "yb kulapeni cover");
        // Multi-disc: the tracks sit in Disc N folders, the cover at the root.
        let (status, body) = request(&state, "GET", "/albums/3/cover", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.trim(), "atuhefuh cover");
        let (status, _) = request(&state, "GET", "/albums/2/cover", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern(r"100%_a\b"), r"%100\%\_a\\b%");
    }
}
