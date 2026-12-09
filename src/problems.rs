//! The problems view: what in the library needs fixing, by kind of problem.
//!
//! Everything here reads the index, so it is as current as the last scan.
//! Each section lists the albums, or folders, with one kind of problem, each
//! linked to its album page. This view only reports; the cover and layout
//! sections link to the pages that fix them.

use std::collections::BTreeMap;

use anyhow::Context;
use askama::Template;
use axum::extract::{Query, State};
use axum::response::Response;
use rusqlite::{Connection, Row, params_from_iter};
use serde::Deserialize;

use crate::fields::{self, CanonicalField, Tags};
use crate::{AppError, AppState, browse, db, layout, page};

// ==============================================================================
// The page
// ==============================================================================

/// One thing with a problem: an album, or a folder.
struct Entry {
    /// The album page to link to.
    album_id: Option<i64>,
    /// "Artist – Album (year)", or a folder's path.
    name: String,
    /// What is wrong, when the section title does not say it all.
    details: Vec<String>,
}

/// One kind of problem.
struct Section {
    /// Names the kind in the page's address: `/problems?kind=covers`.
    slug: &'static str,
    title: &'static str,
    /// What the entries are, in the singular: "album" or "folder".
    noun: &'static str,
    /// Shown above the entries, when the title needs a qualifier.
    note: Option<&'static str>,
    /// A button that fixes the section's problems: (href, label).
    action: Option<(&'static str, &'static str)>,
    entries: Vec<Entry>,
}

/// Every kind in a list, and the entries of the one picked.
#[derive(Template)]
#[template(path = "problems.html")]
struct ProblemsPage {
    sections: Vec<Section>,
    /// The index of the kind shown.
    current: usize,
}

impl ProblemsPage {
    fn current(&self) -> &Section {
        &self.sections[self.current]
    }
}

#[derive(Deserialize)]
pub struct ProblemsQuery {
    kind: Option<String>,
}

/// The kind named by `?kind=`, else the first kind with problems.
pub async fn view(
    State(state): State<AppState>,
    Query(query): Query<ProblemsQuery>,
) -> Result<Response, AppError> {
    let sections = db::run(&state.db, sections).await?;
    let named = (query.kind.as_deref())
        .and_then(|kind| sections.iter().position(|section| section.slug == kind));
    let current = named
        .or_else(|| {
            sections
                .iter()
                .position(|section| !section.entries.is_empty())
        })
        .unwrap_or(0);
    Ok(page(ProblemsPage { sections, current }))
}

/// Whether any section has entries: the sidebar's "!" on Problems.
pub(crate) fn any(conn: &Connection) -> anyhow::Result<bool> {
    Ok(sections(conn)?
        .iter()
        .any(|section| !section.entries.is_empty()))
}

/// Every section, in page order: tag problems, then file problems, then the
/// layout, which needs the tags fixed first.
fn sections(conn: &Connection) -> anyhow::Result<Vec<Section>> {
    let albums = albums(conn)?;
    let section = |slug, title, noun, entries| Section {
        slug,
        title,
        noun,
        note: None,
        action: None,
        entries,
    };
    Ok(vec![
        section(
            "missing",
            "Missing fields",
            "album",
            missing_fields(&albums),
        ),
        section(
            "differing",
            "Album fields that differ across tracks",
            "album",
            differing_fields(&albums),
        ),
        section("dates", "Malformed dates", "album", malformed_dates(conn)?),
        Section {
            action: Some(("/cleanup", "Clean up")),
            ..section(
                "spelling",
                "Key spelling variants",
                "album",
                key_variants(&albums),
            )
        },
        Section {
            action: Some(("/covers", "Fix covers")),
            ..section(
                "covers",
                "Missing folder.jpg",
                "folder",
                missing_covers(conn)?,
            )
        },
        Section {
            action: Some(("/covers", "Fix covers")),
            ..section("art", "Embedded art", "album", embedded_art(conn)?)
        },
        Section {
            note: Some("Singles keep their paths, so they are not listed."),
            action: Some(("/moves", "Move all to layout")),
            ..section(
                "paths",
                "Paths that differ from the layout",
                "album",
                misplaced(&albums),
            )
        },
    ])
}

// ==============================================================================
// Shared pieces of the album queries
// ==============================================================================

/// Every per-album query selects these columns first, from `albums a`...
const ALBUM_COLUMNS: &str = "a.id, a.albumartist, a.album, a.year";
/// ...and lists albums as the home page does.
const ALBUM_ORDER: &str = "a.albumartist COLLATE NOCASE, a.year, a.album COLLATE NOCASE, a.id";

/// Every album's id and display name, in page order.
pub(crate) fn album_names(conn: &Connection) -> anyhow::Result<Vec<(i64, String)>> {
    let sql = format!("SELECT {ALBUM_COLUMNS} FROM albums a ORDER BY {ALBUM_ORDER}");
    let mut statement = conn.prepare(&sql).context("prepare the album query")?;
    let rows = statement.query_map([], album).context("query the albums")?;
    rows.collect::<Result<_, _>>().context("read an album row")
}

/// The album id and display name from a row starting with `ALBUM_COLUMNS`.
fn album(row: &Row) -> rusqlite::Result<(i64, String)> {
    let artist: Option<String> = row.get(1)?;
    let album: Option<String> = row.get(2)?;
    let year: Option<String> = row.get(3)?;
    let mut name = format!(
        "{} – {}",
        browse::artist_label(artist.as_deref()),
        album.as_deref().unwrap_or("Unknown album"),
    );
    if let Some(year) = year {
        name.push_str(&format!(" ({year})"));
    }
    Ok((row.get(0)?, name))
}

/// One entry per album from (album id, name, detail) rows sorted by album.
fn per_album(rows: Vec<(i64, String, String)>) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for (id, name, detail) in rows {
        match entries.last_mut() {
            Some(entry) if entry.album_id == Some(id) => entry.details.push(detail),
            _ => entries.push(Entry {
                album_id: Some(id),
                name,
                details: vec![detail],
            }),
        }
    }
    entries
}

// ==============================================================================
// Checks that compare the tracks of each album
// ==============================================================================

/// One album with its tracks' tags.
pub(crate) struct Album {
    pub id: i64,
    pub name: String,
    /// Each track's path and tags, in path order.
    pub tracks: Vec<(String, Tags)>,
}

impl Album {
    pub fn tags(&self) -> Vec<&Tags> {
        self.tracks.iter().map(|(_, tags)| tags).collect()
    }
}

/// Every album with the canonical fields of its tracks. Extras are left out,
/// as no check reads them.
pub(crate) fn albums(conn: &Connection) -> anyhow::Result<Vec<Album>> {
    let keys: Vec<&str> = (fields::FIELDS.iter())
        .flat_map(|field| field.keys())
        .collect();
    let sql = format!(
        "SELECT {ALBUM_COLUMNS}, f.path, t.key, t.value
         FROM albums a JOIN files f ON f.album_id = a.id
         LEFT JOIN tags t ON t.file_id = f.id AND upper(t.key) IN ({})
         ORDER BY {ALBUM_ORDER}, f.path, t.pos",
        vec!["?"; keys.len()].join(", "),
    );
    let mut statement = conn.prepare(&sql).context("prepare the track query")?;
    let rows = statement
        .query_map(params_from_iter(&keys), |row| {
            let (id, name) = album(row)?;
            Ok((id, name, row.get(4)?, row.get(5)?, row.get(6)?))
        })
        .context("query the tracks")?;

    // Rows come sorted by album, then track: start a new one at each change.
    let mut albums: Vec<Album> = Vec::new();
    for row in rows {
        let (id, name, path, key, value): (i64, String, String, Option<String>, Option<String>) =
            row.context("read a track row")?;
        if albums.last().is_none_or(|album| album.id != id) {
            albums.push(Album {
                id,
                name,
                tracks: Vec::new(),
            });
        }
        let album = albums.last_mut().expect("pushed above");
        if album.tracks.last().is_none_or(|(last, _)| *last != path) {
            album.tracks.push((path, Tags::default()));
        }
        if let (Some(key), Some(value)) = (key, value) {
            let (_, tags) = album.tracks.last_mut().expect("pushed above");
            tags.push(&key, value);
        }
    }
    Ok(albums)
}

/// Fields every track needs, for the path layout and for players to sort and
/// group the album. A number or total of 0, as some rippers write, counts as
/// missing.
fn missing_fields(albums: &[Album]) -> Vec<Entry> {
    // Each line is one requirement, met by any of its fields.
    const REQUIRED: &[&[&str]] = &[
        &["albumartist"],
        &["album"],
        &["date", "originaldate"],
        &["title"],
        &["tracknumber"],
        &["totaltracks"],
        &["discnumber"],
        &["totaldiscs"],
    ];
    const NUMBERS: &[&str] = &["tracknumber", "totaltracks", "discnumber", "totaldiscs"];
    let missing = |tags: &Tags, name: &str| {
        let value = tags.first(fields::named(name)).unwrap_or_default().trim();
        value.is_empty() || (NUMBERS.contains(&name) && value.trim_start_matches('0').is_empty())
    };

    let mut rows = Vec::new();
    for album in albums {
        for names in REQUIRED {
            let count = (album.tracks.iter())
                .filter(|(_, tags)| names.iter().all(|name| missing(tags, name)))
                .count();
            if count > 0 {
                let keys: Vec<&str> = names.iter().map(|name| fields::named(name).key).collect();
                let or_zero = if NUMBERS.contains(&names[0]) {
                    " or 0"
                } else {
                    ""
                };
                let all = crate::count(album.tracks.len(), "track");
                let detail = format!("{} missing{or_zero} in {count} of {all}", keys.join(" or "));
                rows.push((album.id, album.name.clone(), detail));
            }
        }
    }
    per_album(rows)
}

/// Fields that describe the release, so should be the same on every track.
/// Genre, artist and the like may rightly vary per track, so are not compared.
const ALBUM_FIELDS: &[&str] = &[
    "albumartist",
    "album",
    "date",
    "originaldate",
    "totaldiscs",
    "label",
    "catalognumber",
    "barcode",
    "compilation",
    "releasetype",
    "albumartistsort",
    "albumsort",
    "musicbrainz_albumartistid",
    "musicbrainz_albumid",
    "musicbrainz_releasegroupid",
];

/// Fields that describe one disc, so should be the same across its tracks.
const DISC_FIELDS: &[&str] = &["totaltracks", "discsubtitle"];

fn differing_fields(albums: &[Album]) -> Vec<Entry> {
    let mut rows = Vec::new();
    for album in albums {
        let tags = album.tags();
        let mut details: Vec<String> = (ALBUM_FIELDS.iter())
            .filter_map(|name| difference(&tags, fields::named(name), ""))
            .collect();

        // Disc fields compare within each disc, by disc number as written.
        let mut discs: Vec<(Option<&str>, Vec<&Tags>)> = Vec::new();
        for track in &tags {
            let disc = track.first(fields::named("discnumber"));
            match discs.iter_mut().find(|(number, _)| *number == disc) {
                Some((_, tracks)) => tracks.push(track),
                None => discs.push((disc, vec![track])),
            }
        }
        for (disc, tracks) in &discs {
            let scope = match discs.len() {
                1 => String::new(),
                _ => format!(" on disc {}", disc.unwrap_or("(none)")),
            };
            details.extend(
                (DISC_FIELDS.iter())
                    .filter_map(|name| difference(tracks, fields::named(name), &scope)),
            );
        }
        rows.extend(
            details
                .into_iter()
                .map(|detail| (album.id, album.name.clone(), detail)),
        );
    }
    per_album(rows)
}

/// How `field` differs across `tracks`, as in `LABEL differs: "Warp" in 10
/// tracks, none in 2 tracks`; `None` when all tracks agree.
fn difference(tracks: &[&Tags], field: &CanonicalField, scope: &str) -> Option<String> {
    let mut variants: Vec<(&[String], usize)> = Vec::new();
    for tags in tracks {
        let values = tags.values(field);
        match variants.iter_mut().find(|(seen, _)| *seen == values) {
            Some((_, count)) => *count += 1,
            None => variants.push((values, 1)),
        }
    }
    if variants.len() < 2 {
        return None;
    }
    let variants: Vec<String> = (variants.iter())
        .map(|(values, count)| {
            let shown = match values {
                [] => "none".to_owned(),
                _ => (values.iter().map(|value| format!("{value:?}")))
                    .collect::<Vec<_>>()
                    .join(" + "),
            };
            format!("{shown} in {}", crate::count(*count, "track"))
        })
        .collect();
    Some(format!(
        "{}{scope} differs: {}",
        field.key,
        variants.join(", ")
    ))
}

/// Albums whose files are not where the layout puts them, and albums that
/// cannot have a layout yet, with the reason.
fn misplaced(albums: &[Album]) -> Vec<Entry> {
    let mut rows = Vec::new();
    for album in albums {
        let detail = match layout::album_paths(&album.tags()) {
            Ok(None) => continue,
            Err(reason) => format!("no layout yet: {reason}"),
            Ok(Some(expected)) => {
                let elsewhere: Vec<(&String, &String)> = (album.tracks.iter())
                    .map(|(path, _)| path)
                    .zip(&expected)
                    .filter(|(path, expected)| path != expected)
                    .collect();
                let Some((path, expected)) = elsewhere.first() else {
                    continue;
                };
                let all = crate::count(album.tracks.len(), "track");
                format!(
                    "{} of {all} elsewhere, e.g. {path} should be {expected}",
                    elsewhere.len()
                )
            }
        };
        rows.push((album.id, album.name.clone(), detail));
    }
    per_album(rows)
}

// ==============================================================================
// Checks that read the index directly
// ==============================================================================

/// Date values that are not `YYYY`, `YYYY-MM` or `YYYY-MM-DD`, such as
/// `2017\r2017`, which the path layout cannot take a year from.
///
/// Only the keys of the date and original date fields are checked: other
/// date-like keys, such as `RELEASE DATE`, are extras and shown as they are.
fn malformed_dates(conn: &Connection) -> anyhow::Result<Vec<Entry>> {
    let keys: Vec<&str> = [fields::named("date"), fields::named("originaldate")]
        .iter()
        .flat_map(|field| field.keys())
        .collect();
    let sql = format!(
        "SELECT {ALBUM_COLUMNS}, t.key, t.value, count(DISTINCT f.id)
         FROM tags t JOIN files f ON f.id = t.file_id JOIN albums a ON a.id = f.album_id
         WHERE upper(t.key) IN ({})
         GROUP BY a.id, t.key, t.value
         ORDER BY {ALBUM_ORDER}, t.key, t.value",
        vec!["?"; keys.len()].join(", "),
    );
    let mut statement = conn.prepare(&sql).context("prepare the date query")?;
    let rows = statement
        .query_map(params_from_iter(&keys), |row| {
            let (id, name) = album(row)?;
            Ok((id, name, row.get(4)?, row.get(5)?, row.get(6)?))
        })
        .context("query the dates")?;

    let mut malformed = Vec::new();
    for row in rows {
        let (id, name, key, value, files): (i64, String, String, String, u32) =
            row.context("read a date row")?;
        if !layout::is_valid_date(&value) {
            // `{:?}` quotes the value and shows control characters, such as
            // the `\r` that splits `2017\r2017`, instead of hiding them.
            let detail = format!(
                "{key} {value:?} in {}",
                crate::count(files as usize, "track")
            );
            malformed.push((id, name, detail));
        }
    }
    Ok(per_album(malformed))
}

/// Fields held under an alias, such as `BAND` for `ALBUMARTIST`: the app
/// reads them, but other players may not. A file can also hold one field
/// under two keys with different values; the app reads the first key's and
/// ignores the other's, so those are listed too.
fn key_variants(albums: &[Album]) -> Vec<Entry> {
    let mut rows = Vec::new();
    for album in albums {
        // Tracks per (alias, written key), and per (ignored key, key read).
        let mut aliases: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut ignored: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for (_, tags) in &album.tracks {
            for field in fields::FIELDS {
                let held = tags.by_key(field);
                for (key, _) in &held {
                    if *key != field.key {
                        *aliases.entry((key, field.key)).or_default() += 1;
                    }
                }
                if let Some(((read, values), others)) = held.split_first() {
                    for (key, _) in others.iter().filter(|(_, other)| other != values) {
                        *ignored.entry((key, read)).or_default() += 1;
                    }
                }
            }
        }
        let details = (aliases.into_iter())
            .map(|((alias, key), count)| {
                format!(
                    "{alias} instead of {key} in {}",
                    crate::count(count, "track")
                )
            })
            .chain((ignored.into_iter()).map(|((key, read), count)| {
                format!(
                    "{key} differs from {read} in {}",
                    crate::count(count, "track")
                )
            }));
        rows.extend(details.map(|detail| (album.id, album.name.clone(), detail)));
    }
    per_album(rows)
}

/// Album and disc folders without a `folder.jpg`; the scan lists which
/// folders should have one.
fn missing_covers(conn: &Connection) -> anyhow::Result<Vec<Entry>> {
    // A folder links to the album of any track under it. `substr` rather than
    // LIKE, whose wildcards could appear in folder names.
    let mut statement = conn
        .prepare(
            "SELECT d.path,
                    (SELECT f.album_id FROM files f
                     WHERE substr(f.path, 1, length(d.path) + 1) = d.path || '/' LIMIT 1)
             FROM dirs d WHERE NOT d.has_folder_jpg ORDER BY d.path",
        )
        .context("prepare the folder query")?;
    let rows = statement
        .query_map([], |row| {
            Ok(Entry {
                album_id: row.get(1)?,
                name: row.get(0)?,
                details: Vec::new(),
            })
        })
        .context("query the folders")?;
    rows.collect::<Result<_, _>>().context("read a folder row")
}

/// Albums with pictures embedded in their files: covers belong in
/// `folder.jpg` only.
fn embedded_art(conn: &Connection) -> anyhow::Result<Vec<Entry>> {
    let sql = format!(
        "SELECT {ALBUM_COLUMNS}, count(*), (SELECT count(*) FROM files WHERE album_id = a.id)
         FROM files f JOIN albums a ON a.id = f.album_id
         WHERE f.pictures > 0
         GROUP BY a.id
         ORDER BY {ALBUM_ORDER}"
    );
    let mut statement = conn.prepare(&sql).context("prepare the art query")?;
    let rows = statement
        .query_map([], |row| {
            let (id, name) = album(row)?;
            let (with_art, all): (u32, u32) = (row.get(4)?, row.get(5)?);
            Ok((
                id,
                name,
                format!("{with_art} of {}", crate::count(all as usize, "track")),
            ))
        })
        .context("query the embedded art")?;
    let rows = rows.collect::<Result<_, _>>().context("read an art row")?;
    Ok(per_album(rows))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;
    use crate::test_support::{PASSWORD, empty_index, request, state};

    /// One album with each per-album problem, and one multi-disc album with
    /// clean tags but no `folder.jpg` in its disc folder.
    const FIXTURE: &str = "
        INSERT INTO albums VALUES
            (1, 'Omafi Zijapi', 'Ulup Hoke Linipoha', '2017'),
            (2, 'Ose Matoj', 'Atuhefuh', '1981');
        INSERT INTO files (id, path, size, mtime, pictures, album_id) VALUES
            (1, 'Omafi Zijapi/2017 - Ulup Hoke Linipoha/01 - Ocel Amate aze Jit Nuf.flac', 0, 0, 0, 1),
            (2, 'Omafi Zijapi/2017 - Ulup Hoke Linipoha/02 - Usak Overe Ilofu.flac', 0, 0, 2, 1),
            (3, 'Ose Matoj/1981 - Atuhefuh/Disc 1/01 - Otohad Asobi Lop.flac', 0, 0, 0, 2);
        INSERT INTO tags VALUES
            (1, 'DATE', 0, '2017' || char(13) || '2017'), (1, 'BAND', 1, 'Omafi Zijapi'),
            (2, 'DATE', 0, '2017' || char(13) || '2017'), (2, 'BAND', 1, 'Omafi Zijapi'),
            (2, 'TOTALTRACKS', 2, '12'),
            (2, 'CATALOGNUMBER', 3, 'WARPCD302'), (2, 'LABELNO', 4, 'WARP302'),
            (3, 'DATE', 0, '1981'), (3, 'ORIGINALDATE', 1, '1981-11-13'),
            (3, 'ALBUMARTIST', 2, 'Ose Matoj'), (3, 'RELEASE DATE', 3, 'November 1981');
        INSERT INTO dirs VALUES
            ('Omafi Zijapi/2017 - Ulup Hoke Linipoha', 1),
            ('Ose Matoj/1981 - Atuhefuh/Disc 1', 0);
    ";

    fn fixture() -> db::Db {
        let db = empty_index();
        db.lock()
            .expect("fresh lock")
            .execute_batch(FIXTURE)
            .expect("fixture matches the schema");
        db
    }

    /// Entries as "name (album id): details", for comparing whole sections.
    fn lines(entries: Vec<Entry>) -> Vec<String> {
        (entries.into_iter())
            .map(|entry| {
                let id = entry.album_id.map_or("-".to_owned(), |id| id.to_string());
                format!("{} ({id}): {}", entry.name, entry.details.join("; "))
            })
            .collect()
    }

    #[test]
    fn each_check_finds_its_problem_and_nothing_else() {
        let db = fixture();
        let conn = db.lock().expect("fresh lock");
        let zijapi = "Omafi Zijapi – Ulup Hoke Linipoha (2017) (1)";
        assert_eq!(
            lines(malformed_dates(&conn).expect("query runs")),
            [format!(r#"{zijapi}: DATE "2017\r2017" in 2 tracks"#)]
        );
        assert_eq!(
            lines(key_variants(&albums(&conn).expect("query runs"))),
            [format!(
                "{zijapi}: BAND instead of ALBUMARTIST in 2 tracks; \
                 LABELNO instead of CATALOGNUMBER in 1 track; \
                 TOTALTRACKS instead of TRACKTOTAL in 1 track; \
                 LABELNO differs from CATALOGNUMBER in 1 track"
            )]
        );
        assert_eq!(
            lines(missing_covers(&conn).expect("query runs")),
            ["Ose Matoj/1981 - Atuhefuh/Disc 1 (2): "]
        );
        assert_eq!(
            lines(embedded_art(&conn).expect("query runs")),
            [format!("{zijapi}: 1 of 2 tracks")]
        );
    }

    /// An album of `tracks`, each given as Vorbis (key, value) pairs.
    fn album_of(tracks: &[&[(&str, &str)]]) -> Album {
        let tracks = (tracks.iter().enumerate())
            .map(|(index, pairs)| (format!("{index}.flac"), Tags::from_pairs(pairs)))
            .collect();
        Album {
            id: 1,
            name: "Igevohatu – YB Kulapeni (1997)".to_owned(),
            tracks,
        }
    }

    fn details(entries: Vec<Entry>) -> Vec<String> {
        entries
            .into_iter()
            .flat_map(|entry| entry.details)
            .collect()
    }

    #[test]
    fn missing_fields_count_aliases_and_treat_zero_as_missing() {
        let complete: &[(&str, &str)] = &[
            ("ALBUMARTIST", "Igevohatu"),
            ("ALBUM", "YB Kulapeni"),
            ("DATE", "1997"),
            ("TITLE", "Zesafe"),
            ("TRACKNUMBER", "1"),
            ("TRACKTOTAL", "12"),
            ("DISCNUMBER", "1"),
            ("DISCTOTAL", "1"),
        ];
        // The album artist under an alias and only an original date both
        // count; a total of 0 and a missing disc number do not.
        let gappy: &[(&str, &str)] = &[
            ("BAND", "Igevohatu"),
            ("ALBUM", "YB Kulapeni"),
            ("ORIGINALDATE", "1997"),
            ("TITLE", "Udakegos Ilebube"),
            ("TRACKNUMBER", "2"),
            ("TRACKTOTAL", "0"),
            ("DISCTOTAL", "1"),
        ];
        assert_eq!(
            details(missing_fields(&[album_of(&[complete, gappy])])),
            [
                "TRACKTOTAL missing or 0 in 1 of 2 tracks",
                "DISCNUMBER missing or 0 in 1 of 2 tracks",
            ]
        );
        assert!(missing_fields(&[album_of(&[complete])]).is_empty());
    }

    #[test]
    fn album_fields_compare_across_the_album_and_disc_fields_per_disc() {
        let track = |disc: &'static str, total: &'static str, label: Option<&'static str>| {
            let mut pairs = vec![("DISCNUMBER", disc), ("TRACKTOTAL", total)];
            pairs.extend(label.map(|label| ("LABEL", label)));
            pairs
        };
        // Disc 2 has its own track total, as it should; disc 1 disagrees.
        let tracks = [
            track("1", "10", Some("Warp")),
            track("1", "11", Some("Warp")),
            track("2", "8", None),
        ];
        let tracks: Vec<&[(&str, &str)]> = tracks.iter().map(Vec::as_slice).collect();
        assert_eq!(
            details(differing_fields(&[album_of(&tracks)])),
            [
                r#"LABEL differs: "Warp" in 2 tracks, none in 1 track"#,
                r#"TRACKTOTAL on disc 1 differs: "10" in 1 track, "11" in 1 track"#,
            ]
        );
    }

    /// Every section on the generated test data. The first snapshot was
    /// checked by hand against the clips' tags and folders.
    #[test]
    fn problems_in_the_test_data() {
        let db = empty_index();
        let library = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/flac");
        crate::scan::scan(&db, &library, &Default::default())
            .expect("scan succeeds: run git lfs pull first");
        let sections = sections(&db.lock().expect("fresh lock")).expect("checks run");

        let mut text = String::new();
        for section in sections {
            text += &format!("{} ({})\n", section.title, section.entries.len());
            for entry in section.entries {
                text += &format!("  {}\n", entry.name);
                for detail in entry.details {
                    text += &format!("    {detail}\n");
                }
            }
        }
        insta::assert_snapshot!(text);
    }

    #[tokio::test]
    async fn page_shows_every_section() {
        let state = state(PASSWORD);
        state
            .db
            .lock()
            .expect("fresh lock")
            .execute_batch(FIXTURE)
            .expect("fixture matches the schema");
        let (status, body) = request(&state, "GET", "/problems", "").await;
        assert_eq!(status, StatusCode::OK);
        for (slug, title, count) in [
            ("missing", "Missing fields", 2),
            ("differing", "Album fields that differ across tracks", 1),
            ("dates", "Malformed dates", 1),
            ("spelling", "Key spelling variants", 1),
            ("covers", "Missing folder.jpg", 1),
            ("art", "Embedded art", 1),
            ("paths", "Paths that differ from the layout", 2),
        ] {
            let link = format!(r#"href="/problems?kind={slug}""#);
            let entry = format!("{title}<span>{count}</span>");
            assert!(body.contains(&link), "{link} missing from {body}");
            assert!(body.contains(&entry), "{entry} missing from {body}");
        }
        // The first kind with problems shows first; another, when asked for.
        assert!(body.contains("<h2>Missing fields</h2>"), "{body}");
        assert!(body.contains(r#"<a href="/albums/1">"#), "{body}");
        let (_, body) = request(&state, "GET", "/problems?kind=paths", "").await;
        assert!(
            body.contains("<h2>Paths that differ from the layout</h2>"),
            "{body}"
        );
        assert!(body.contains("Move all to layout"), "{body}");
    }
}
