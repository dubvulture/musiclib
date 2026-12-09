//! Library-wide tag cleanup: fixes that the tag editor would need one album
//! at a time, run over every indexed track at once.
//!
//! Four fixes, each ticked on the cleanup page:
//!
//! - **Canonical keys:** a field held under an alias moves to the key the app
//!   writes (`ORGANIZATION` to `LABEL`). A track whose keys for one field hold
//!   different values keeps them all: which is right is for the editor to say.
//! - **Totals:** a missing or `0` track or disc total is set from the track
//!   numbers, when they run 1 to n with no gap, so a partial album never gets
//!   a total it does not have. Such an album whose tracks name no disc is on
//!   disc 1 of 1, which the Problems page asks for too.
//! - **Album artist:** a missing album artist is the artist, when every track
//!   of the album has the same one. Albums whose artists differ, such as
//!   compilations, are left for the editor.
//! - **Remove keys:** keys that are no canonical field, ticked one by one or
//!   by a shared prefix (`DISCOGS_*`). Canonical fields are never removed
//!   here, whatever the form says.
//!
//! As with moves, the preview's form names every file the run changes, with
//! its size and modification time; the run plans again and stops if the plan
//! or any file differs. The run is one tag batch, so History undoes it as it
//! undoes an edit.
//!
//! TODO: saved rules ("always remove `DISCOGS_*`"), applied by every run;
//! for now the keys are ticked each time.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context;
use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::Connection;

use crate::edit::{self, FilePlan, KeyChange, Submission};
use crate::fields::{self, CanonicalField};
use crate::journal;
use crate::scan::OnDisk;
use crate::{AppError, AppState, Notice, count, db, notice, page};

// ==============================================================================
// The library as the fixes see it
// ==============================================================================

/// A track's tags, by upper-case key, each with its values in file order.
type TagMap = BTreeMap<String, Vec<String>>;

struct Track {
    file: OnDisk,
    album_id: Option<i64>,
    tags: TagMap,
}

/// Every indexed track, in path order.
fn load(conn: &Connection) -> anyhow::Result<Vec<Track>> {
    let mut statement = conn
        .prepare(
            "SELECT f.path, f.size, f.mtime, f.album_id, t.key, t.value
             FROM files f LEFT JOIN tags t ON t.file_id = f.id
             ORDER BY f.path, t.pos",
        )
        .context("prepare the track query")?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .context("query the tracks")?;
    // Rows come sorted by path: start a new track at each change.
    let mut tracks: Vec<Track> = Vec::new();
    for row in rows {
        let (path, size, mtime, album_id, key, value) = row.context("read a track row")?;
        if tracks.last().is_none_or(|track| track.file.path != path) {
            tracks.push(Track {
                file: OnDisk { path, size, mtime },
                album_id,
                tags: TagMap::new(),
            });
        }
        if let (Some(key), Some(value), Some(track)) = (key, value, tracks.last_mut()) {
            track
                .tags
                .entry(key.to_ascii_uppercase())
                .or_default()
                .push(value);
        }
    }
    Ok(tracks)
}

/// The values of `field`: those under the first of its keys that has any.
fn values<'a>(tags: &'a TagMap, field: &CanonicalField) -> &'a [String] {
    (field.keys())
        .find_map(|key| tags.get(key))
        .map_or(&[], Vec::as_slice)
}

/// Sets `field` to `new` under its written key, and drops its aliases, which
/// could keep other values the app would no longer read.
fn set(tags: &mut TagMap, field: &CanonicalField, new: Vec<String>) {
    for alias in field.aliases {
        tags.remove(*alias);
    }
    tags.insert(field.key.to_owned(), new);
}

// ==============================================================================
// The fixes
// ==============================================================================

/// What the cleanup form asked for.
#[derive(Default)]
struct Choices {
    keys: bool,
    totals: bool,
    albumartist: bool,
    /// Keys to remove, each a key or a prefix ending in `*`.
    remove: BTreeSet<String>,
}

impl Choices {
    fn parse(form: &[(String, String)]) -> Self {
        let mut choices = Self::default();
        for (name, value) in form {
            match (name.as_str(), value.as_str()) {
                ("fix", "keys") => choices.keys = true,
                ("fix", "totals") => choices.totals = true,
                ("fix", "albumartist") => choices.albumartist = true,
                ("remove", _) => {
                    choices.remove.insert(value.clone());
                }
                _ => {}
            }
        }
        choices
    }

    fn is_empty(&self) -> bool {
        !self.keys && !self.totals && !self.albumartist && self.remove.is_empty()
    }

    /// The choice that removes `key`, if any. Only keys that are no
    /// canonical field can go.
    fn removing(&self, key: &str) -> Option<&str> {
        if fields::field_for_key(key).is_some() {
            return None;
        }
        (self.remove.iter())
            .find(|choice| match choice.strip_suffix('*') {
                Some(prefix) => key.starts_with(prefix),
                None => key == choice.as_str(),
            })
            .map(String::as_str)
    }
}

/// Why a track changes, or why it was left alone: one line of the preview,
/// shared by every track it applies to.
type Reason = String;

/// One track's part of a cleanup.
struct Planned {
    plan: FilePlan,
    /// (reason, detail) per change, the detail being this track's own value.
    reasons: Vec<(Reason, String)>,
}

/// The whole cleanup, before anything is written.
struct Plan {
    tracks: Vec<Planned>,
    /// (reason, path) of each field left alone because its keys disagree.
    skipped: Vec<(Reason, String)>,
}

/// What `choices` change in `tracks`.
fn plan(tracks: &[Track], choices: &Choices) -> Plan {
    let mut new: Vec<TagMap> = tracks.iter().map(|track| track.tags.clone()).collect();
    let mut reasons: Vec<Vec<(Reason, String)>> = vec![Vec::new(); tracks.len()];
    let mut skipped = Vec::new();

    for ((track, tags), reasons) in tracks.iter().zip(&mut new).zip(&mut reasons) {
        // One reason per choice, so a prefix shows as one change listing
        // the keys each track loses.
        let mut gone: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for key in track.tags.keys() {
            if let Some(choice) = choices.removing(key) {
                gone.entry(choice).or_default().push(key.clone());
            }
        }
        for (choice, keys) in gone {
            for key in &keys {
                tags.remove(key);
            }
            let detail = if choice.ends_with('*') {
                keys.join(", ")
            } else {
                String::new()
            };
            reasons.push((format!("{choice} removed"), detail));
        }
        if choices.keys {
            canonical_keys(&track.file.path, tags, reasons, &mut skipped);
        }
    }
    // Totals come after the keys: they read a field under any of its keys.
    if choices.totals {
        totals(tracks, &mut new, &mut reasons);
    }
    if choices.albumartist {
        album_artists(tracks, &mut new, &mut reasons, &mut skipped);
    }

    let tracks = (tracks.iter().zip(new).zip(reasons))
        .filter_map(|((track, new), reasons)| {
            let keys: BTreeSet<&String> = track.tags.keys().chain(new.keys()).collect();
            let changes: Vec<KeyChange> = (keys.into_iter())
                .filter_map(|key| {
                    let old = track.tags.get(key).cloned().unwrap_or_default();
                    let new = new.get(key).cloned().unwrap_or_default();
                    (old != new).then(|| KeyChange {
                        key: key.clone(),
                        old,
                        new,
                    })
                })
                .collect();
            (!changes.is_empty()).then(|| Planned {
                plan: FilePlan {
                    path: track.file.path.clone(),
                    changes,
                },
                reasons,
            })
        })
        .collect();
    Plan { tracks, skipped }
}

/// Moves each field held under an alias to its written key, when every key
/// that holds it agrees.
fn canonical_keys(
    path: &str,
    tags: &mut TagMap,
    reasons: &mut Vec<(Reason, String)>,
    skipped: &mut Vec<(Reason, String)>,
) {
    for field in fields::FIELDS {
        let held: Vec<(&str, Vec<String>)> = (field.keys())
            .filter_map(|key| Some((key, tags.get(key)?.clone())))
            .collect();
        let Some(((read, values), others)) = held.split_first() else {
            continue;
        };
        if *read == field.key && others.is_empty() {
            continue;
        }
        let differing: Vec<&str> = (others.iter())
            .filter(|(_, other)| other != values)
            .map(|(key, _)| *key)
            .collect();
        if !differing.is_empty() {
            for key in differing {
                skipped.push((format!("{key} differs from {read}"), path.to_owned()));
            }
            continue;
        }
        // The written key, if held, is read first; else the first alias
        // becomes it and any other only repeats it.
        for (index, (key, _)) in held.iter().enumerate() {
            if *key == field.key {
                continue;
            }
            let reason = if index == 0 {
                format!("{key} renamed to {}", field.key)
            } else {
                format!("{key} removed: same as {}", field.key)
            };
            reasons.push((reason, values.join("; ")));
        }
        set(tags, field, values.clone());
    }
}

/// Sets missing or `0` totals from the track numbers, album by album.
fn totals(tracks: &[Track], new: &mut [TagMap], reasons: &mut [Vec<(Reason, String)>]) {
    let (number, total) = (fields::named("tracknumber"), fields::named("totaltracks"));
    let (disc, discs) = (fields::named("discnumber"), fields::named("totaldiscs"));
    // A number is its leading digits, as in "3" or "3/12"; a track without a
    // disc number is on disc 1.
    let leading = |values: &[String]| -> Option<u32> {
        let value = values.first()?.trim();
        let digits = value.len() - value.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        value[..digits].parse().ok()
    };
    let unset = |values: &[String]| leading(values).is_none_or(|total| total == 0);

    let mut albums: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        if let Some(album) = track.album_id {
            albums.entry(album).or_default().push(index);
        }
    }
    'albums: for indices in albums.values() {
        // Each disc's tracks, by disc number; any track without a usable
        // number leaves the whole album alone.
        let mut by_disc: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
        for &index in indices {
            let tags = &new[index];
            let Some(track) = leading(values(tags, number)) else {
                continue 'albums;
            };
            // As on the Problems page, a disc number of 0 is none.
            let on = match values(tags, disc) {
                [] => 1,
                held => match leading(held) {
                    Some(0) => 1,
                    Some(on) => on,
                    None => continue 'albums,
                },
            };
            by_disc.entry(on).or_default().push((index, track));
        }
        let complete = |numbers: &mut Vec<u32>| {
            numbers.sort_unstable();
            numbers.iter().copied().eq(1..=numbers.len() as u32)
        };
        let mut every_disc_complete = true;
        for disc_tracks in by_disc.values() {
            let mut numbers: Vec<u32> = disc_tracks.iter().map(|(_, number)| *number).collect();
            if !complete(&mut numbers) {
                every_disc_complete = false;
                continue;
            }
            let n = numbers.len().to_string();
            for &(index, _) in disc_tracks {
                if unset(values(&new[index], total)) {
                    set(&mut new[index], total, vec![n.clone()]);
                    reasons[index].push((
                        format!("{} set from the track numbers", total.key),
                        n.clone(),
                    ));
                }
            }
        }
        let mut disc_numbers: Vec<u32> = by_disc.keys().copied().collect();
        if !every_disc_complete || !complete(&mut disc_numbers) {
            continue;
        }
        // On a one-disc album, a track that names no disc is on disc 1. On
        // a longer one it is too, as the track totals above assumed, but
        // that guess is not written.
        let d = disc_numbers.len().to_string();
        for &index in indices {
            if disc_numbers.len() == 1 && unset(values(&new[index], disc)) {
                set(&mut new[index], disc, vec!["1".to_owned()]);
                reasons[index].push((
                    format!("{} set: an album of one disc", disc.key),
                    "1".to_owned(),
                ));
            }
            if unset(values(&new[index], discs)) {
                set(&mut new[index], discs, vec![d.clone()]);
                reasons[index].push((
                    format!("{} set from the disc numbers", discs.key),
                    d.clone(),
                ));
            }
        }
    }
}

/// Sets each missing album artist to the artist, album by album, when every
/// track of the album has the same artist.
fn album_artists(
    tracks: &[Track],
    new: &mut [TagMap],
    reasons: &mut [Vec<(Reason, String)>],
    skipped: &mut Vec<(Reason, String)>,
) {
    let (albumartist, artist) = (fields::named("albumartist"), fields::named("artist"));
    let missing = |tags: &TagMap| {
        values(tags, albumartist)
            .iter()
            .all(|value| value.trim().is_empty())
    };
    let mut albums: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        if let Some(album) = track.album_id {
            albums.entry(album).or_default().push(index);
        }
    }
    for indices in albums.values() {
        let lacking: Vec<usize> = (indices.iter().copied())
            .filter(|&index| missing(&new[index]))
            .collect();
        let Some(&first) = lacking.first() else {
            continue;
        };
        let artists = values(&new[first], artist).to_vec();
        let same = !artists.is_empty()
            && (indices.iter()).all(|&index| values(&new[index], artist) == artists);
        for index in lacking {
            if same {
                set(&mut new[index], albumartist, artists.clone());
                reasons[index].push((
                    format!("{} set from {}", albumartist.key, artist.key),
                    artists.join("; "),
                ));
            } else {
                skipped.push((
                    format!("{} missing: the album's artists differ", albumartist.key),
                    tracks[index].file.path.clone(),
                ));
            }
        }
    }
}

/// `items`, (reason, detail) pairs, grouped by reason in reason order.
fn by_reason<T>(items: impl IntoIterator<Item = (Reason, T)>) -> Vec<(Reason, Vec<T>)> {
    let mut groups: BTreeMap<Reason, Vec<T>> = BTreeMap::new();
    for (reason, detail) in items {
        groups.entry(reason).or_default().push(detail);
    }
    groups.into_iter().collect()
}

// ==============================================================================
// Pages
// ==============================================================================

/// A key, or a group of keys sharing a prefix, that the form can remove.
struct Removable {
    /// The form's value: the key, or the prefix and `*`.
    value: String,
    /// The keys it covers, when it is a group.
    keys: Vec<String>,
    tracks: usize,
}

#[derive(Template)]
#[template(path = "cleanup.html")]
struct ChoosePage {
    /// How many tracks each fix would change on its own.
    keys: usize,
    totals: usize,
    albumartist: usize,
    removable: Vec<Removable>,
}

/// Every key that is no canonical field, with how many tracks hold it. Three
/// or more keys sharing a prefix up to a `_` or a space form one group.
fn removable(tracks: &[Track]) -> Vec<Removable> {
    let mut holders: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        for key in track.tags.keys() {
            if fields::field_for_key(key).is_none() {
                holders.entry(key).or_default().insert(index);
            }
        }
    }
    let prefix = |key: &str| key.find(['_', ' ']).map(|end| key[..=end].to_owned());
    let mut by_prefix: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for key in holders.keys() {
        if let Some(prefix) = prefix(key) {
            by_prefix.entry(prefix).or_default().push(key);
        }
    }
    let mut removable = Vec::new();
    for (key, tracks) in &holders {
        match prefix(key).filter(|prefix| by_prefix[prefix].len() >= 3) {
            // The group is listed once, at its first key.
            Some(prefix) if by_prefix[&prefix][0] == *key => {
                let keys = &by_prefix[&prefix];
                let tracks: BTreeSet<usize> = (keys.iter())
                    .flat_map(|key| holders[key].iter().copied())
                    .collect();
                removable.push(Removable {
                    value: format!("{prefix}*"),
                    keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                    tracks: tracks.len(),
                });
            }
            Some(_) => {}
            None => removable.push(Removable {
                value: (*key).to_owned(),
                keys: Vec::new(),
                tracks: tracks.len(),
            }),
        }
    }
    removable
}

/// The cleanup form: which fixes to run, with how many tracks each changes.
pub async fn view(State(state): State<AppState>) -> Result<Response, AppError> {
    let response = db::run(&state.db, |conn| {
        let tracks = load(conn)?;
        let only = |choices: Choices| plan(&tracks, &choices).tracks.len();
        Ok(page(ChoosePage {
            keys: only(Choices {
                keys: true,
                ..Choices::default()
            }),
            totals: only(Choices {
                totals: true,
                ..Choices::default()
            }),
            albumartist: only(Choices {
                albumartist: true,
                ..Choices::default()
            }),
            removable: removable(&tracks),
        }))
    })
    .await?;
    Ok(response)
}

#[derive(Template)]
#[template(path = "cleanup_preview.html")]
struct PreviewPage {
    files: Vec<OnDisk>,
    /// The form's choices, sent again with the run.
    choices: Vec<(String, String)>,
    /// Each change, with the tracks it applies to and their value.
    groups: Vec<(Reason, Vec<(String, String)>)>,
    /// Each field left alone, with its tracks.
    skipped: Vec<(Reason, Vec<String>)>,
}

/// What the ticked fixes change, before anything is written.
pub async fn preview(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let choices = Choices::parse(&form);
    if choices.is_empty() {
        let lines = vec!["Tick at least one fix.".to_owned()];
        return Ok(notice(
            StatusCode::BAD_REQUEST,
            "Nothing to clean up",
            lines,
        ));
    }
    let response = db::run(&state.db, move |conn| {
        let tracks = load(conn)?;
        let Plan {
            tracks: planned,
            skipped,
        } = plan(&tracks, &choices);
        let on_disk: BTreeMap<&str, &OnDisk> = (tracks.iter())
            .map(|track| (track.file.path.as_str(), &track.file))
            .collect();
        let files = (planned.iter())
            .map(|planned| on_disk[planned.plan.path.as_str()].clone())
            .collect();
        let groups = by_reason(planned.iter().flat_map(|planned| {
            (planned.reasons.iter()).map(|(reason, detail)| {
                (reason.clone(), (planned.plan.path.clone(), detail.clone()))
            })
        }));
        Ok(page(PreviewPage {
            files,
            choices: (form.into_iter())
                .filter(|(name, _)| name == "fix" || name == "remove")
                .collect(),
            groups,
            skipped: by_reason(skipped),
        }))
    })
    .await?;
    Ok(response)
}

/// Writes what the preview showed, if neither the plan nor any of its files
/// changed since.
pub async fn run(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let choices = Choices::parse(&form);
    let Some(submission) = Submission::parse(form) else {
        let lines = vec!["Open the cleanup from the Problems page.".to_owned()];
        return Ok(notice(StatusCode::BAD_REQUEST, "Not a cleanup form", lines));
    };
    journal::guarded(&state, move |db, library| {
        let tracks = load(&db::lock(&db))?;
        let planned = plan(&tracks, &choices).tracks;
        let paths: BTreeSet<&str> = (planned.iter())
            .map(|planned| planned.plan.path.as_str())
            .collect();
        let files: Vec<&OnDisk> = (tracks.iter())
            .filter(|track| paths.contains(track.file.path.as_str()))
            .map(|track| &track.file)
            .collect();
        if !journal::as_previewed(&library, &submission.files, &files) {
            let lines = vec![
                "Tracks changed since the preview, so nothing was written. Open the preview again."
                    .to_owned(),
            ];
            return Ok(notice(StatusCode::CONFLICT, "Tracks changed", lines));
        }

        let plans: Vec<FilePlan> = planned.into_iter().map(|planned| planned.plan).collect();
        let summary = format!("Clean up tags: {}", count(plans.len(), "file"));
        let (batch, written, failure) = edit::write_batch(&db, &library, &summary, &plans)?;

        let mut lines = vec![format!(
            "Wrote {written} of {}.",
            count(plans.len(), "file")
        )];
        lines.extend(failure);
        let links = vec![
            ("/problems".to_owned(), "Problems".to_owned()),
            ("/history".to_owned(), "History".to_owned()),
        ];
        let title = if written == plans.len() {
            "Cleaned up"
        } else {
            "Cleanup stopped"
        };
        Ok(page(Notice {
            title,
            lines,
            undo: (written > 0).then_some(batch),
            links,
        }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::http::StatusCode;

    use super::*;
    use crate::scan;
    use crate::test_support::{
        PASSWORD, SECRET, copy_tree, empty_index, request, run_form, scratch,
    };

    /// A track of album `album` with `pairs` for tags.
    fn track(path: &str, album: i64, pairs: &[(&str, &str)]) -> Track {
        let mut tags = TagMap::new();
        for (key, value) in pairs {
            tags.entry((*key).to_owned())
                .or_default()
                .push((*value).to_owned());
        }
        Track {
            file: OnDisk {
                path: path.to_owned(),
                size: 0,
                mtime: 0,
            },
            album_id: Some(album),
            tags,
        }
    }

    /// Each changed track's path with its changes, as "KEY: old -> new".
    fn changes(plan: &Plan) -> Vec<(String, Vec<String>)> {
        (plan.tracks.iter())
            .map(|planned| {
                let changes = (planned.plan.changes.iter())
                    .map(|change| {
                        format!(
                            "{}: {} -> {}",
                            change.key,
                            change.old.join("; "),
                            change.new.join("; ")
                        )
                    })
                    .collect();
                (planned.plan.path.clone(), changes)
            })
            .collect()
    }

    #[test]
    fn aliases_move_to_the_written_key_unless_they_disagree() {
        let tracks = [
            track("a", 1, &[("ORGANIZATION", "Warp")]),
            track("b", 1, &[("LABEL", "Warp"), ("ORGANIZATION", "Warp")]),
            track("c", 1, &[("LABEL", "Warp"), ("ORGANIZATION", "Rephlex")]),
            track("d", 1, &[("LABEL", "Warp"), ("TITLE", "Xtal")]),
        ];
        let choices = Choices {
            keys: true,
            ..Choices::default()
        };
        let plan = plan(&tracks, &choices);
        assert_eq!(
            changes(&plan),
            [
                (
                    "a".to_owned(),
                    vec![
                        "LABEL:  -> Warp".to_owned(),
                        "ORGANIZATION: Warp -> ".to_owned()
                    ]
                ),
                ("b".to_owned(), vec!["ORGANIZATION: Warp -> ".to_owned()]),
            ]
        );
        assert_eq!(
            plan.skipped,
            [("ORGANIZATION differs from LABEL".to_owned(), "c".to_owned())]
        );
    }

    #[test]
    fn totals_come_from_complete_track_numbers_only() {
        let tracks = [
            // One complete disc that names none, total 0 then missing: on
            // disc 1 of 1, with both track totals set.
            track("a/1", 1, &[("TRACKNUMBER", "1"), ("TRACKTOTAL", "0")]),
            track("a/2", 1, &[("TRACKNUMBER", "2"), ("DISCNUMBER", "0")]),
            // A gap: left alone.
            track("b/1", 2, &[("TRACKNUMBER", "1")]),
            track("b/3", 2, &[("TRACKNUMBER", "3")]),
            // Two complete discs: both totals, the old spelling dropped.
            track("c/1", 3, &[("TRACKNUMBER", "1"), ("DISCNUMBER", "1")]),
            track(
                "c/2",
                3,
                &[
                    ("TRACKNUMBER", "1"),
                    ("DISCNUMBER", "2"),
                    ("TOTALDISCS", "0"),
                ],
            ),
            // A total already set stays, even if the count says otherwise.
            track("d/1", 4, &[("TRACKNUMBER", "1"), ("TRACKTOTAL", "9")]),
        ];
        let choices = Choices {
            totals: true,
            ..Choices::default()
        };
        let lines = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
        assert_eq!(
            changes(&plan(&tracks, &choices)),
            [
                (
                    "a/1".to_owned(),
                    lines(&[
                        "DISCNUMBER:  -> 1",
                        "DISCTOTAL:  -> 1",
                        "TRACKTOTAL: 0 -> 2"
                    ])
                ),
                (
                    "a/2".to_owned(),
                    lines(&[
                        "DISCNUMBER: 0 -> 1",
                        "DISCTOTAL:  -> 1",
                        "TRACKTOTAL:  -> 2"
                    ])
                ),
                (
                    "c/1".to_owned(),
                    lines(&["DISCTOTAL:  -> 2", "TRACKTOTAL:  -> 1"])
                ),
                (
                    "c/2".to_owned(),
                    lines(&["DISCTOTAL:  -> 2", "TOTALDISCS: 0 -> ", "TRACKTOTAL:  -> 1"])
                ),
                (
                    "d/1".to_owned(),
                    lines(&["DISCNUMBER:  -> 1", "DISCTOTAL:  -> 1"])
                ),
            ]
        );
    }

    #[test]
    fn album_artists_come_from_one_shared_artist() {
        let tracks = [
            track("a/1", 1, &[("ARTIST", "Autechre")]),
            track(
                "a/2",
                1,
                &[("ARTIST", "Autechre"), ("ALBUMARTIST", "Autechre")],
            ),
            // A compilation: left alone, and listed.
            track("b/1", 2, &[("ARTIST", "Plaid")]),
            track("b/2", 2, &[("ARTIST", "Boards of Canada")]),
        ];
        let choices = Choices {
            albumartist: true,
            ..Choices::default()
        };
        let plan = plan(&tracks, &choices);
        assert_eq!(
            changes(&plan),
            [(
                "a/1".to_owned(),
                vec!["ALBUMARTIST:  -> Autechre".to_owned()]
            )]
        );
        let reason = "ALBUMARTIST missing: the album's artists differ".to_owned();
        assert_eq!(
            plan.skipped,
            [
                (reason.clone(), "b/1".to_owned()),
                (reason, "b/2".to_owned())
            ]
        );
    }

    #[test]
    fn removals_never_touch_canonical_fields() {
        let tracks = [track(
            "a",
            1,
            &[
                ("DISCOGS_RATING", "4"),
                ("DISCOGS_VOTES", "12"),
                ("MUSICBRAINZ_ALBUMID", "x"),
                ("LABEL", "Warp"),
                ("ENCODER", "flac"),
            ],
        )];
        let choices = Choices {
            remove: ["DISCOGS_*", "MUSICBRAINZ_*", "LABEL"]
                .map(str::to_owned)
                .into(),
            ..Choices::default()
        };
        assert_eq!(
            changes(&plan(&tracks, &choices)),
            [(
                "a".to_owned(),
                vec![
                    "DISCOGS_RATING: 4 -> ".to_owned(),
                    "DISCOGS_VOTES: 12 -> ".to_owned()
                ]
            )]
        );
    }

    #[test]
    fn three_keys_sharing_a_prefix_form_a_group() {
        let tracks = [
            track(
                "a",
                1,
                &[("DISCOGS_A", "1"), ("DISCOGS_B", "1"), ("CTDBX", "1")],
            ),
            track(
                "b",
                1,
                &[("DISCOGS_C", "1"), ("ACCURATERIP_X", "1"), ("TITLE", "t")],
            ),
        ];
        let listed: Vec<(String, usize, usize)> = (removable(&tracks).into_iter())
            .map(|key| (key.value, key.keys.len(), key.tracks))
            .collect();
        assert_eq!(
            listed,
            [
                ("ACCURATERIP_X".to_owned(), 0, 1),
                ("CTDBX".to_owned(), 0, 1),
                ("DISCOGS_*".to_owned(), 3, 2),
            ]
        );
    }

    /// Distinct keys in the index.
    fn indexed_keys(state: &AppState) -> BTreeSet<String> {
        let conn = db::lock(&state.db);
        let mut statement = conn
            .prepare("SELECT DISTINCT key FROM tags")
            .expect("valid query");
        statement
            .query_map([], |row| row.get(0))
            .expect("query runs")
            .collect::<Result<_, _>>()
            .expect("rows read")
    }

    #[tokio::test]
    async fn the_library_is_previewed_cleaned_up_and_restored() {
        let library = scratch("cleanup", "routes").join("library");
        copy_tree(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/flac"),
            &library,
        );
        let state = AppState::new(SECRET, PASSWORD, empty_index(), library.clone());
        scan::scan(&state.db, &library, &Default::default()).expect("scan succeeds");
        let before = indexed_keys(&state);
        assert!(before.contains("ORGANIZATION") && before.contains("DISCOGS_RATING"));

        let (status, page) = request(&state, "GET", "/cleanup", "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains(r#"value="DISCOGS_*""#), "{page}");

        let choices = "fix=keys&fix=totals&fix=albumartist&remove=DISCOGS_*";
        let (status, page) = request(&state, "POST", "/cleanup/preview", choices).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("ORGANIZATION renamed to LABEL"), "{page}");
        assert!(page.contains("DISCOGS_* removed"), "{page}");
        assert!(page.contains("ALBUMARTIST set from ARTIST"), "{page}");
        let form = format!("{choices}&{}", run_form(&page));

        let (status, body) = request(&state, "POST", "/cleanup/run", &form).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Cleaned up"), "{body}");
        let after = indexed_keys(&state);
        assert!(
            !after.iter().any(|key| key.starts_with("DISCOGS_")),
            "{after:?}"
        );
        assert!(after.contains("LABEL"));

        // A second run of the same preview finds the files changed.
        let (status, _) = request(&state, "POST", "/cleanup/run", &form).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, body) = request(&state, "POST", "/history/1/undo", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(indexed_keys(&state), before);
    }
}
