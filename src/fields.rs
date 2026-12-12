//! Canonical tag fields, the Vorbis comment keys that hold them, and the MP4
//! atoms that hold them in mirror files.
//!
//! Each field is written under one key: MusicBrainz Picard's spelling, which
//! most players and taggers read. Other spellings found in the library are
//! read as aliases of the same field: iTunes-style freeform names, keys from
//! other taggers, and the alternatives Picard itself reads. Any other key is
//! an "extra": kept and shown as it is, never interpreted.
//!
//! An alias is listed only if it holds the same information as the field's
//! key. Keys close in name but not in meaning stay extras, for example
//! `RELEASE DATE` (a full date where `DATE` is often just the year),
//! `ORIGINALYEAR` (a field of its own in Picard) and `WRITER`.
//!
//! When a file holds a field under more than one of its keys, the written
//! key wins, then the aliases in table order: see `Tags::values`.
//!
//! Mirror files carry the fields as MP4 atoms under Picard's names; see
//! `mp4_items`. Picard has no atom for the original date, so it goes in a
//! freeform atom named after its Vorbis key, the spelling the library's own
//! MP4 files use most. Opus mirror files hold Vorbis comments, like the FLACs,
//! so they carry the fields under their written keys; see `vorbis_items`.

use std::collections::HashMap;

use taglib::Mp4Item;

/// One canonical field.
pub struct CanonicalField {
    /// Identifier used in code: Picard's internal name for the field, except
    /// `musicbrainz_releasetrackid`, which Picard calls `musicbrainz_trackid`.
    pub name: &'static str,
    /// Name shown in the UI.
    pub label: &'static str,
    /// Key the field is written under.
    pub key: &'static str,
    /// MP4 atom the field is written under in mirror files: Picard's name. A
    /// number and its total share one atom, `trkn` or `disk`.
    pub atom: &'static str,
    /// Other keys read as this field. Upper-case, as TagLib returns keys.
    pub aliases: &'static [&'static str],
}

impl CanonicalField {
    /// Every key that holds this field: the written key, then the aliases.
    pub fn keys(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.key).chain(self.aliases.iter().copied())
    }
}

const fn field(
    name: &'static str,
    label: &'static str,
    key: &'static str,
    atom: &'static str,
    aliases: &'static [&'static str],
) -> CanonicalField {
    CanonicalField {
        name,
        label,
        key,
        atom,
        aliases,
    }
}

/// Every canonical field, in the order the UI lists them.
pub const FIELDS: &[CanonicalField] = &[
    field("title", "Title", "TITLE", "©nam", &[]),
    field("artist", "Artist", "ARTIST", "©ART", &[]),
    field("album", "Album", "ALBUM", "©alb", &[]),
    // BAND is ID3's name for its TPE2 frame, which players read as the album
    // artist; in the library it always equals ALBUMARTIST when both are set.
    field(
        "albumartist",
        "Album artist",
        "ALBUMARTIST",
        "aART",
        &["BAND"],
    ),
    field("date", "Date", "DATE", "©day", &[]),
    field(
        "originaldate",
        "Original date",
        "ORIGINALDATE",
        "----:com.apple.iTunes:ORIGINALDATE",
        &["ORIGINAL DATE"],
    ),
    field("tracknumber", "Track", "TRACKNUMBER", "trkn", &[]),
    // Picard writes both spellings of the totals; this app writes one.
    field(
        "totaltracks",
        "Tracks",
        "TRACKTOTAL",
        "trkn",
        &["TOTALTRACKS"],
    ),
    field("discnumber", "Disc", "DISCNUMBER", "disk", &[]),
    field(
        "totaldiscs",
        "Discs",
        "DISCTOTAL",
        "disk",
        &["TOTALDISCS", "DISCCOUNT"],
    ),
    field(
        "discsubtitle",
        "Disc subtitle",
        "DISCSUBTITLE",
        "----:com.apple.iTunes:DISCSUBTITLE",
        &[],
    ),
    field("genre", "Genre", "GENRE", "©gen", &[]),
    field("composer", "Composer", "COMPOSER", "©wrt", &[]),
    // ORGANIZATION is the Vorbis spec's name for the label. PUBLISHER, from
    // MP4's ©pub atom, holds record labels throughout the library.
    field(
        "label",
        "Label",
        "LABEL",
        "----:com.apple.iTunes:LABEL",
        &["ORGANIZATION", "PUBLISHER"],
    ),
    field(
        "catalognumber",
        "Catalog number",
        "CATALOGNUMBER",
        "----:com.apple.iTunes:CATALOGNUMBER",
        &["CATALOG #", "CATALOGUENUMBER", "LABELNO"],
    ),
    // MCN is the Media Catalog Number a CD carries: its barcode.
    field(
        "barcode",
        "Barcode",
        "BARCODE",
        "----:com.apple.iTunes:BARCODE",
        &["UPC", "MCN"],
    ),
    field("isrc", "ISRC", "ISRC", "----:com.apple.iTunes:ISRC", &[]),
    field("lyrics", "Lyrics", "LYRICS", "©lyr", &["UNSYNCEDLYRICS"]),
    field("comment", "Comment", "COMMENT", "©cmt", &[]),
    field("compilation", "Compilation", "COMPILATION", "cpil", &[]),
    field(
        "releasetype",
        "Release type",
        "RELEASETYPE",
        "----:com.apple.iTunes:MusicBrainz Album Type",
        &["MUSICBRAINZ ALBUM TYPE"],
    ),
    field("artistsort", "Artist sort order", "ARTISTSORT", "soar", &[]),
    field(
        "albumartistsort",
        "Album artist sort order",
        "ALBUMARTISTSORT",
        "soaa",
        &[],
    ),
    field("albumsort", "Album sort order", "ALBUMSORT", "soal", &[]),
    field("titlesort", "Title sort order", "TITLESORT", "sonm", &[]),
    field(
        "composersort",
        "Composer sort order",
        "COMPOSERSORT",
        "soco",
        &[],
    ),
    // MusicBrainz IDs. The aliases are the spellings Picard uses in MP4 files.
    field(
        "musicbrainz_artistid",
        "MusicBrainz artist ID",
        "MUSICBRAINZ_ARTISTID",
        "----:com.apple.iTunes:MusicBrainz Artist Id",
        &["MUSICBRAINZ ARTIST ID"],
    ),
    field(
        "musicbrainz_albumartistid",
        "MusicBrainz album artist ID",
        "MUSICBRAINZ_ALBUMARTISTID",
        "----:com.apple.iTunes:MusicBrainz Album Artist Id",
        &["MUSICBRAINZ ALBUM ARTIST ID"],
    ),
    field(
        "musicbrainz_albumid",
        "MusicBrainz release ID",
        "MUSICBRAINZ_ALBUMID",
        "----:com.apple.iTunes:MusicBrainz Album Id",
        &["MUSICBRAINZ ALBUM ID"],
    ),
    field(
        "musicbrainz_releasegroupid",
        "MusicBrainz release group ID",
        "MUSICBRAINZ_RELEASEGROUPID",
        "----:com.apple.iTunes:MusicBrainz Release Group Id",
        &["MUSICBRAINZ RELEASE GROUP ID"],
    ),
    // MUSICBRAINZ_TRACKID holds the recording ID, a naming Picard keeps for
    // compatibility; the ID of the track on this release has its own key.
    field(
        "musicbrainz_recordingid",
        "MusicBrainz recording ID",
        "MUSICBRAINZ_TRACKID",
        "----:com.apple.iTunes:MusicBrainz Track Id",
        &["MUSICBRAINZ TRACK ID"],
    ),
    field(
        "musicbrainz_releasetrackid",
        "MusicBrainz track ID",
        "MUSICBRAINZ_RELEASETRACKID",
        "----:com.apple.iTunes:MusicBrainz Release Track Id",
        &["MUSICBRAINZ RELEASE TRACK ID"],
    ),
    field(
        "musicbrainz_workid",
        "MusicBrainz work ID",
        "MUSICBRAINZ_WORKID",
        "----:com.apple.iTunes:MusicBrainz Work Id",
        &["MUSICBRAINZ WORK ID"],
    ),
    field(
        "musicbrainz_discid",
        "MusicBrainz disc ID",
        "MUSICBRAINZ_DISCID",
        "----:com.apple.iTunes:MusicBrainz Disc Id",
        &[],
    ),
];

/// One file's Vorbis comments, read through the canonical fields.
#[derive(Default)]
pub struct Tags(HashMap<String, Vec<String>>);

impl Tags {
    /// Tags from (key, value) pairs, in order.
    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let mut tags = Self::default();
        for (key, value) in pairs {
            tags.push(key, (*value).to_owned());
        }
        tags
    }

    /// Adds a value under `key`, after the values already there.
    pub fn push(&mut self, key: &str, value: String) {
        self.0
            .entry(key.to_ascii_uppercase())
            .or_default()
            .push(value);
    }

    /// The values of `field`: those under the first of its keys that has any.
    pub fn values(&self, field: &CanonicalField) -> &[String] {
        (field.keys())
            .find_map(|key| self.0.get(key))
            .map_or(&[], Vec::as_slice)
    }

    pub fn first(&self, field: &CanonicalField) -> Option<&str> {
        self.values(field).first().map(String::as_str)
    }

    /// The values under `key` itself, which is upper-case.
    pub fn get(&self, key: &str) -> &[String] {
        self.0.get(key).map_or(&[], Vec::as_slice)
    }

    /// Every key with values, in no particular order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Each key of `field` that has values, with them, in key order: the
    /// first is the one `values` reads.
    pub fn by_key(&self, field: &CanonicalField) -> Vec<(&'static str, &[String])> {
        (field.keys())
            .filter_map(|key| Some((key, self.0.get(key)?.as_slice())))
            .collect()
    }
}

/// The canonical field called `name`.
///
/// # Panics
///
/// If no field has that name: names are fixed in code, never user input.
pub fn named(name: &str) -> &'static CanonicalField {
    FIELDS
        .iter()
        .find(|field| field.name == name)
        .unwrap_or_else(|| panic!("no canonical field is named {name}"))
}

/// The field a Vorbis comment key holds, or `None` for an extra. Keys compare
/// case-insensitively, as the Vorbis spec defines them.
pub fn field_for_key(key: &str) -> Option<&'static CanonicalField> {
    FIELDS
        .iter()
        .find(|field| field.keys().any(|known| known.eq_ignore_ascii_case(key)))
}

// ==============================================================================
// Mirror tags
// ==============================================================================

/// The MP4 items of a mirror file made from a FLAC with `tags`: one per atom
/// of the canonical fields. An unset field's item has no values, so writing
/// the items to an older mirror file removes what the FLAC no longer has.
///
/// Values are written as text, except where the atom has a type of its own:
/// see `taglib::Mp4Item`. A field with several values is joined into one,
/// `A; B`, as many players show only an atom's first value. MusicBrainz IDs
/// stay lists, since only taggers read them, and they read every value.
pub fn mp4_items(tags: &Tags) -> Vec<Mp4Item> {
    let mut items: Vec<Mp4Item> = Vec::new();
    for field in FIELDS {
        // A number and its total make one item, built with the number.
        if items.iter().any(|item| item.name == field.atom) {
            continue;
        }
        let values = (tags.values(field).iter())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let values: Vec<String> = match field.atom {
            "trkn" => number_and_total(tags, field, named("totaltracks")),
            "disk" => number_and_total(tags, field, named("totaldiscs")),
            // Vorbis has no boolean: anything but 1 means no.
            "cpil" => (values.take(1))
                .map(|value| if value == "1" { "1" } else { "0" }.to_owned())
                .collect(),
            _ if field.name.starts_with("musicbrainz_") => values.map(str::to_owned).collect(),
            _ => {
                let joined = values.collect::<Vec<_>>().join("; ");
                if joined.is_empty() {
                    vec![]
                } else {
                    vec![joined]
                }
            }
        };
        items.push(Mp4Item {
            name: field.atom.to_owned(),
            values,
        });
    }
    items
}

/// The Vorbis comments of an Opus mirror file made from a FLAC with `tags`:
/// each canonical field under its written key, so an alias in the FLAC comes
/// out under Picard's spelling. As with `mp4_items`, an unset field has no
/// values, so writing them removes what the FLAC no longer has.
///
/// Values stay as they are, several of them included: Vorbis comments hold
/// lists, and players that read them show every value.
pub fn vorbis_items(tags: &Tags) -> Vec<Mp4Item> {
    (FIELDS.iter())
        .map(|field| Mp4Item {
            name: field.key.to_owned(),
            values: (tags.values(field).iter())
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        })
        .collect()
}

/// The `"number/total"` value of `trkn` or `disk`, the total 0 when unknown,
/// or none when both are. The number may carry the total itself, as in `3/12`.
fn number_and_total(tags: &Tags, number: &CanonicalField, total: &CanonicalField) -> Vec<String> {
    // MP4 stores each as a signed 16-bit integer; anything that does not fit,
    // or does not start with a digit, counts as unknown.
    let leading = |value: &str| {
        let value = value.trim();
        let digits = value.len() - value.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        value[..digits].parse::<i16>().ok()
    };
    let value = tags.first(number).unwrap_or_default();
    let number = leading(value).unwrap_or(0);
    let total = (tags.first(total).and_then(leading))
        .or_else(|| value.split_once('/').and_then(|(_, total)| leading(total)))
        .unwrap_or(0);
    if number == 0 && total == 0 {
        vec![]
    } else {
        vec![format!("{number}/{total}")]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn keys_are_valid_upper_case_and_unique() {
        let mut names = HashSet::new();
        let mut keys = HashSet::new();
        for field in FIELDS {
            assert!(names.insert(field.name), "{} is listed twice", field.name);
            for key in field.keys() {
                // The Vorbis spec: ASCII 0x20 to 0x7D, except '='.
                let valid =
                    !key.is_empty() && key.bytes().all(|b| (0x20..=0x7d).contains(&b) && b != b'=');
                assert!(valid, "{key} is not a valid Vorbis key");
                assert_eq!(key, key.to_ascii_uppercase(), "{key} is upper-case");
                assert!(keys.insert(key), "{key} belongs to two fields");
            }
        }
    }

    #[test]
    fn keys_and_aliases_find_their_field() {
        let name = |key| field_for_key(key).map(|field| field.name);
        assert_eq!(name("ALBUMARTIST"), Some("albumartist"));
        assert_eq!(name("Organization"), Some("label"));
        assert_eq!(name("musicbrainz album id"), Some("musicbrainz_albumid"));
        assert_eq!(name("MUSICBRAINZ_TRACKID"), Some("musicbrainz_recordingid"));
        assert_eq!(name("RELEASE DATE"), None);
        assert_eq!(name("DISCOGS_LABEL"), None);
    }

    #[test]
    fn atoms_are_valid_and_unique_but_for_number_and_total() {
        let mut atoms = HashSet::new();
        for field in FIELDS {
            // TagLib's own check: four Latin-1 characters, or a freeform
            // `----:mean:name`.
            let valid = match field.atom.strip_prefix("----:") {
                Some(rest) => rest.split(':').filter(|part| !part.is_empty()).count() == 2,
                None => {
                    field.atom.chars().count() == 4 && field.atom.chars().all(|c| c <= '\u{ff}')
                }
            };
            assert!(valid, "{} is not a valid atom", field.atom);
            let shared = ["trkn", "disk"].contains(&field.atom);
            assert!(
                atoms.insert(field.atom) || shared,
                "{} belongs to two fields",
                field.atom
            );
        }
    }

    #[test]
    fn mirror_items_follow_the_canonical_fields() {
        let tags = Tags::from_pairs(&[
            ("TITLE", "Zesafe"),
            ("ARTIST", "Igevohatu"),
            ("ARTIST", "Con-Y"),
            ("TRACKNUMBER", "03/12"),
            ("DISCNUMBER", "2"),
            ("TOTALDISCS", "2"),
            ("COMPILATION", "0"),
            ("COMMENT", " "),
            (
                "MUSICBRAINZ ARTIST ID",
                "00000000-0000-4000-8000-000000000001",
            ),
            (
                "MUSICBRAINZ ARTIST ID",
                "00000000-0000-4000-8000-000000000002",
            ),
            ("DISCOGS_LABEL", "Placeholder"),
        ]);
        let items: Vec<(String, Vec<String>)> = (mp4_items(&tags).into_iter())
            .filter(|item| !item.values.is_empty())
            .map(|item| (item.name, item.values))
            .collect();
        let expected = [
            ("©nam", &["Zesafe"][..]),
            ("©ART", &["Igevohatu; Con-Y"]),
            ("trkn", &["3/12"]),
            ("disk", &["2/2"]),
            ("cpil", &["0"]),
            (
                "----:com.apple.iTunes:MusicBrainz Artist Id",
                &[
                    "00000000-0000-4000-8000-000000000001",
                    "00000000-0000-4000-8000-000000000002",
                ],
            ),
        ];
        let expected: Vec<(String, Vec<String>)> = (expected.iter())
            .map(|(name, values)| {
                (
                    name.to_string(),
                    values.iter().map(|v| v.to_string()).collect(),
                )
            })
            .collect();
        assert_eq!(items, expected);

        // Every other atom is there to be removed.
        let all = mp4_items(&tags);
        assert_eq!(all.len(), FIELDS.len() - 2, "trkn and disk each count once");
    }

    #[test]
    fn vorbis_items_use_the_written_keys_and_keep_every_value() {
        let tags = Tags::from_pairs(&[
            ("ARTIST", "Igevohatu"),
            ("ARTIST", "Con-Y"),
            ("TRACKNUMBER", "03"),
            ("TOTALDISCS", "2"),
            ("COMMENT", " "),
            ("DISCOGS_LABEL", "Placeholder"),
        ]);
        let set: Vec<(String, Vec<String>)> = (vorbis_items(&tags).into_iter())
            .filter(|item| !item.values.is_empty())
            .map(|item| (item.name, item.values))
            .collect();
        let owned = |values: &[&str]| values.iter().map(|v| v.to_string()).collect();
        assert_eq!(
            set,
            [
                ("ARTIST".to_owned(), owned(&["Igevohatu", "Con-Y"])),
                ("TRACKNUMBER".to_owned(), owned(&["03"])),
                // An alias comes out under the field's written key.
                (named("totaldiscs").key.to_owned(), owned(&["2"])),
            ]
        );
        // Every other field is there to be removed; extras are not touched.
        assert_eq!(vorbis_items(&tags).len(), FIELDS.len());
    }

    #[test]
    fn numbers_that_mp4_cannot_hold_are_unknown() {
        let pair = |number: &str, total: &str| {
            let tags = Tags::from_pairs(&[("TRACKNUMBER", number), ("TRACKTOTAL", total)]);
            number_and_total(&tags, named("tracknumber"), named("totaltracks"))
        };
        assert_eq!(pair("A1", "12"), ["0/12"]);
        assert_eq!(pair("40000", "x"), Vec::<String>::new());
        assert_eq!(pair("7/9", "10"), ["7/10"], "the total field wins");
    }
}
