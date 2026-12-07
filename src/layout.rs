//! The path layout: where each FLAC file belongs, derived from its tags.
//!
//! ```text
//! {albumartist}/{year} - {album}/[Disc {discnumber}[ - {discsubtitle}]/]{tracknumber:02} - {title}.flac
//! ```
//!
//! - `{year}` is the year of the original date, else of the date.
//! - The disc folder appears only when the album has more than one disc.
//!   An album without a disc total has one, unless a track names another.
//! - Singles keep their paths; only their tags are fixed.
//! - Characters that do not belong in a file name are replaced or dropped,
//!   so every tag value stays one path segment.
//!
//! An album gets paths only when the fields the layout uses are present (the
//! disc total aside), well-formed and, for album fields, the same on every
//! track: a path built from a guess would scatter the album.
//!
//! The problems view reports the files that are elsewhere; the moves page
//! puts them in place.

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;

use crate::fields::{self, CanonicalField, Tags};

/// The path of each track of one album, relative to the library, in the
/// order given; `None` for a single, which keeps its paths.
///
/// # Errors
///
/// Why the album has no paths yet, as a sentence fragment: a missing or
/// malformed value, an album field that differs across tracks, or two tracks
/// that would share a path.
pub fn album_paths(tracks: &[&Tags]) -> Result<Option<Vec<String>>, String> {
    let field = fields::named;
    let is_single = tracks.iter().any(|tags| {
        (tags.values(field("releasetype")).iter()).any(|kind| kind.eq_ignore_ascii_case("single"))
    });
    if is_single {
        return Ok(None);
    }

    // The album's folders, from fields every track must agree on.
    let albumartist = same(tracks, "ALBUMARTIST", |tags| {
        required(tags, field("albumartist")).map(str::to_owned)
    })?;
    let album = same(tracks, "ALBUM", |tags| {
        required(tags, field("album")).map(str::to_owned)
    })?;
    let year = same(tracks, "the year", year)?;
    let discs = same(tracks, "DISCTOTAL", |tags| {
        match nonzero(tags, field("totaldiscs")) {
            "" => Ok(None),
            _ => number(tags, field("totaldiscs")).map(Some),
        }
    })?;
    // Many rips have no disc total. Without one, a track on a disc other than
    // 1 leaves the number of discs, and so the disc folders, unknown.
    let discs = match discs {
        Some(discs) => discs,
        None if (tracks.iter())
            .all(|tags| matches!(nonzero(tags, field("discnumber")), "" | "1")) =>
        {
            1
        }
        None => return Err("no DISCTOTAL, and not every track is on disc 1".to_owned()),
    };
    let album_folder = format!(
        "{}/{}",
        segment(&albumartist)?,
        segment(&format!("{year} - {album}"))?
    );

    // Then each track's own path. A disc's subtitle names its folder, so it
    // must be the same on all of the disc's tracks.
    let mut disc_folders: HashMap<u32, String> = HashMap::new();
    let mut taken = HashSet::new();
    let mut paths = Vec::new();
    for tags in tracks {
        let mut path = album_folder.clone();
        if discs > 1 {
            let disc = number(tags, field("discnumber"))?;
            let folder = match tags.first(field("discsubtitle")) {
                Some(subtitle) if !subtitle.trim().is_empty() => {
                    segment(&format!("Disc {disc} - {subtitle}"))?
                }
                _ => format!("Disc {disc}"),
            };
            if let Some(other) = disc_folders.insert(disc, folder.clone())
                && other != folder
            {
                return Err(format!("DISCSUBTITLE differs on disc {disc}"));
            }
            path = format!("{path}/{folder}");
        }
        let track = number(tags, field("tracknumber"))?;
        let title = required(tags, field("title"))?;
        path = format!("{path}/{}.flac", segment(&format!("{track:02} - {title}"))?);
        if !taken.insert(path.clone()) {
            return Err(format!("two tracks would both be {path}"));
        }
        paths.push(path);
    }
    Ok(Some(paths))
}

/// The fields the layout reads from `tracks`, by canonical name: an edit
/// may change them but not remove them, or the album could not be placed.
///
/// The date the year comes from (the original date when a track has one),
/// and the disc number and total only when the album spans discs. Singles
/// keep their paths, so they need none.
pub fn needed_fields(tracks: &[&Tags]) -> Vec<&'static str> {
    let field = fields::named;
    let is_single = tracks.iter().any(|tags| {
        (tags.values(field("releasetype")).iter()).any(|kind| kind.eq_ignore_ascii_case("single"))
    });
    if is_single {
        return Vec::new();
    }
    let mut needed = vec!["albumartist", "album", "title", "tracknumber"];
    let has_original = tracks
        .iter()
        .any(|tags| tags.first(field("originaldate")).is_some());
    needed.push(if has_original { "originaldate" } else { "date" });
    let many_discs = tracks.iter().any(|tags| {
        !matches!(nonzero(tags, field("discnumber")), "" | "1")
            || !matches!(nonzero(tags, field("totaldiscs")), "" | "1")
    });
    if many_discs {
        needed.extend(["discnumber", "totaldiscs"]);
    }
    needed
}

/// What `get` finds on every track, which must be the same on all of them.
fn same<T: PartialEq>(
    tracks: &[&Tags],
    what: &str,
    get: impl Fn(&Tags) -> Result<T, String>,
) -> Result<T, String> {
    let mut found: Option<T> = None;
    for tags in tracks {
        let value = get(tags)?;
        match &found {
            Some(first) if *first != value => return Err(format!("{what} differs across tracks")),
            Some(_) => {}
            None => found = Some(value),
        }
    }
    found.ok_or_else(|| "the album has no tracks".to_owned())
}

/// The first value of `field`, which must not be blank.
fn required<'a>(tags: &'a Tags, field: &CanonicalField) -> Result<&'a str, String> {
    (tags.first(field))
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("no {}", field.key))
}

/// The value of `field` without blanks and leading zeros: empty when unset
/// or 0, which some rippers write for an unknown disc number or total.
fn nonzero<'a>(tags: &'a Tags, field: &CanonicalField) -> &'a str {
    (tags.first(field).unwrap_or_default().trim()).trim_start_matches('0')
}

/// The leading number of `field`, as in `3` or `3/12`, which must not be 0.
fn number(tags: &Tags, field: &CanonicalField) -> Result<u32, String> {
    let value = required(tags, field)?;
    let digits = value.len() - value.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    (value[..digits].parse().ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| format!("{} {value:?} is not a number", field.key))
}

/// The year of the original date, else of the date.
fn year(tags: &Tags) -> Result<String, String> {
    let date_fields = [fields::named("originaldate"), fields::named("date")];
    let (field, date) = (date_fields.into_iter())
        .find_map(|field| tags.first(field).map(|date| (field, date)))
        .ok_or_else(|| "no DATE or ORIGINALDATE".to_owned())?;
    if !is_valid_date(date) {
        return Err(format!("{} {date:?} is not a date", field.key));
    }
    Ok(date[..4].to_owned())
}

/// Whether `value` is a date as taggers write it: `YYYY`, `YYYY-MM` or
/// `YYYY-MM-DD`, with a month and day in range.
pub fn is_valid_date(value: &str) -> bool {
    let number = |part: &str, digits: usize, range: RangeInclusive<u32>| {
        part.len() == digits
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && part.parse().is_ok_and(|number| range.contains(&number))
    };
    match value.split('-').collect::<Vec<_>>()[..] {
        [year] => number(year, 4, 0..=9999),
        [year, month] => number(year, 4, 0..=9999) && number(month, 2, 1..=12),
        [year, month, day] => {
            number(year, 4, 0..=9999) && number(month, 2, 1..=12) && number(day, 2, 1..=31)
        }
        _ => false,
    }
}

/// `name` as one path segment: `:` becomes `;` and `/` becomes `-`; `\ ? * "
/// < > |` and control characters are dropped, and so are trailing dots and
/// spaces, which Windows and SMB shares cannot hold. That also turns `.` and
/// `..` into nothing, so no tag value can climb out of its folder.
fn segment(name: &str) -> Result<String, String> {
    let mut safe: String = (name.chars())
        .filter_map(|c| match c {
            ':' => Some(';'),
            '/' => Some('-'),
            '\\' | '?' | '*' | '"' | '<' | '>' | '|' => None,
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    safe.truncate(safe.trim_end_matches(['.', ' ']).len());
    if safe.is_empty() {
        return Err(format!("{name:?} leaves nothing for a file name"));
    }
    Ok(safe)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A track of a one-disc album, with `extra` added or replacing values.
    fn track(number: &str, title: &str, extra: &[(&str, &str)]) -> Tags {
        let mut pairs = vec![
            ("ALBUMARTIST", "Igevohatu"),
            ("ALBUM", "YB Kulapeni"),
            ("DATE", "1997-05-21"),
            ("DISCTOTAL", "1"),
            ("TRACKNUMBER", number),
            ("TITLE", title),
        ];
        pairs.retain(|(key, _)| !extra.iter().any(|(extra_key, _)| extra_key == key));
        pairs.extend_from_slice(extra);
        Tags::from_pairs(&pairs)
    }

    fn paths(tracks: &[Tags]) -> Result<Option<Vec<String>>, String> {
        album_paths(&tracks.iter().collect::<Vec<_>>())
    }

    #[test]
    fn needed_fields_follow_the_date_and_the_discs() {
        let needed = |pairs: &[&[(&str, &str)]]| {
            let tags: Vec<Tags> = pairs.iter().map(|pairs| Tags::from_pairs(pairs)).collect();
            needed_fields(&tags.iter().collect::<Vec<_>>())
        };
        let base = ["albumartist", "album", "title", "tracknumber"];
        assert_eq!(
            needed(&[&[("DATE", "1997")]]),
            [&base[..], &["date"]].concat()
        );
        assert_eq!(
            needed(&[&[("DATE", "1997"), ("ORIGINALDATE", "1981")]]),
            [&base[..], &["originaldate"]].concat()
        );
        assert_eq!(
            needed(&[&[("DISCNUMBER", "1"), ("DISCTOTAL", "2")]]),
            [&base[..], &["date", "discnumber", "totaldiscs"]].concat()
        );
        assert_eq!(
            needed(&[&[("DISCNUMBER", "1"), ("DISCTOTAL", "1")]]).len(),
            5
        );
        assert!(needed(&[&[("RELEASETYPE", "Single")]]).is_empty());
    }

    #[test]
    fn one_disc_albums_have_no_disc_folder() {
        let tracks = [
            track("1", "Zesafe", &[]),
            track("2/12", "Udakegos Ilebube", &[]),
        ];
        assert_eq!(
            paths(&tracks),
            Ok(Some(vec![
                "Igevohatu/1997 - YB Kulapeni/01 - Zesafe.flac".to_owned(),
                "Igevohatu/1997 - YB Kulapeni/02 - Udakegos Ilebube.flac".to_owned(),
            ]))
        );
    }

    #[test]
    fn several_discs_get_a_folder_each_with_their_subtitle() {
        let album = [
            ("ALBUMARTIST", "Edu Ori Lizav Gisiron"),
            ("ALBUM", "Asecepo Sozojazi"),
            ("DATE", "2006"),
            ("DISCTOTAL", "2"),
        ];
        let disc = |number, subtitle, track, title| {
            let mut pairs = album.to_vec();
            pairs.extend([
                ("DISCNUMBER", number),
                ("DISCSUBTITLE", subtitle),
                ("TRACKNUMBER", track),
                ("TITLE", title),
            ]);
            Tags::from_pairs(&pairs)
        };
        let tracks = [
            disc("1", "Getakeb", "1", "Bozo Erahubihuj"),
            disc("2", "Mabi", "1", "Etumicititu Fizib"),
        ];
        assert_eq!(
            paths(&tracks),
            Ok(Some(vec![
                "Edu Ori Lizav Gisiron/2006 - Asecepo Sozojazi/Disc 1 - Getakeb/01 - Bozo Erahubihuj.flac".to_owned(),
                "Edu Ori Lizav Gisiron/2006 - Asecepo Sozojazi/Disc 2 - Mabi/01 - Etumicititu Fizib.flac".to_owned(),
            ]))
        );
    }

    #[test]
    fn the_original_date_gives_the_year() {
        let tracks = [track("1", "Zesafe", &[("ORIGINALDATE", "1996")])];
        assert_eq!(
            paths(&tracks),
            Ok(Some(vec![
                "Igevohatu/1996 - YB Kulapeni/01 - Zesafe.flac".to_owned()
            ]))
        );
    }

    #[test]
    fn singles_keep_their_paths() {
        let tracks = [track("1", "Mozu", &[("RELEASETYPE", "single")])];
        assert_eq!(paths(&tracks), Ok(None));
    }

    #[test]
    fn values_stay_one_path_segment() {
        let tracks = [track(
            "1",
            "Who?: Part 1/2...",
            &[("ALBUMARTIST", "AC/DC"), ("ALBUM", "Back \"in\" Black ")],
        )];
        assert_eq!(
            paths(&tracks),
            Ok(Some(vec![
                "AC-DC/1997 - Back in Black/01 - Who; Part 1-2.flac".to_owned()
            ]))
        );
        let tracks = [track("1", "Zesafe", &[("ALBUMARTIST", "..")])];
        assert_eq!(
            paths(&tracks),
            Err(r#"".." leaves nothing for a file name"#.to_owned())
        );
    }

    #[test]
    fn albums_with_unusable_tags_get_no_paths() {
        let cases: [(&[Tags], &str); 6] = [
            (&[track("1", "", &[])], "no TITLE"),
            (
                &[track("A1", "Zesafe", &[])],
                r#"TRACKNUMBER "A1" is not a number"#,
            ),
            (
                &[track("1", "Zesafe", &[("DATE", "2017\r2017")])],
                r#"DATE "2017\r2017" is not a date"#,
            ),
            (
                &[
                    track("1", "Zesafe", &[]),
                    track("2", "Libeb", &[("ALBUM", "UHACARI")]),
                ],
                "ALBUM differs across tracks",
            ),
            (
                &[track("1", "Zesafe", &[]), track("1", "Zesafe", &[])],
                "two tracks would both be Igevohatu/1997 - YB Kulapeni/01 - Zesafe.flac",
            ),
            (
                &[track("1", "Zesafe", &[("DISCTOTAL", "two")])],
                r#"DISCTOTAL "two" is not a number"#,
            ),
        ];
        for (tracks, reason) in cases {
            assert_eq!(paths(tracks), Err(reason.to_owned()));
        }
    }

    #[test]
    fn albums_without_a_disc_total_have_one_disc_unless_a_track_names_another() {
        let track_without_total = |extra: &[(&str, &str)]| {
            let mut pairs = vec![
                ("ALBUMARTIST", "Igevohatu"),
                ("ALBUM", "YB Kulapeni"),
                ("DATE", "1997"),
                ("TRACKNUMBER", "1"),
                ("TITLE", "Zesafe"),
            ];
            pairs.extend_from_slice(extra);
            Tags::from_pairs(&pairs)
        };
        let one_disc = Ok(Some(vec![
            "Igevohatu/1997 - YB Kulapeni/01 - Zesafe.flac".to_owned(),
        ]));
        for extra in [
            &[][..],
            &[("DISCNUMBER", "1")],
            &[("DISCTOTAL", "0"), ("DISCNUMBER", "01")],
        ] {
            assert_eq!(paths(&[track_without_total(extra)]), one_disc, "{extra:?}");
        }
        for disc in ["2", "1/2"] {
            assert_eq!(
                paths(&[track_without_total(&[("DISCNUMBER", disc)])]),
                Err("no DISCTOTAL, and not every track is on disc 1".to_owned()),
                "{disc:?}"
            );
        }
    }

    #[test]
    fn dates_are_years_months_or_days() {
        for valid in ["2017", "2017-03", "2017-03-09"] {
            assert!(is_valid_date(valid), "{valid:?}");
        }
        for malformed in [
            "",
            "17",
            "2017\r2017",
            " 2017",
            "2017-3",
            "2017-13",
            "2017-03-9",
            "2017-03-32",
            "2017/03/09",
            "2017-03-09T07:00:00Z",
            "２０１７",
        ] {
            assert!(!is_valid_date(malformed), "{malformed:?}");
        }
    }
}
