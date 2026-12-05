//! Canonical tag fields and the Vorbis comment keys that hold them.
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
//! TODO: add each field's MP4 atom along with the MP4 part of the TagLib wrapper.

use std::collections::HashMap;

/// One canonical field.
pub struct CanonicalField {
    /// Identifier used in code: Picard's internal name for the field, except
    /// `musicbrainz_releasetrackid`, which Picard calls `musicbrainz_trackid`.
    pub name: &'static str,
    /// Name shown in the UI.
    pub label: &'static str,
    /// Key the field is written under.
    pub key: &'static str,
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
    aliases: &'static [&'static str],
) -> CanonicalField {
    CanonicalField {
        name,
        label,
        key,
        aliases,
    }
}

/// Every canonical field, in the order the UI lists them.
pub const FIELDS: &[CanonicalField] = &[
    field("title", "Title", "TITLE", &[]),
    field("artist", "Artist", "ARTIST", &[]),
    field("album", "Album", "ALBUM", &[]),
    // BAND is ID3's name for its TPE2 frame, which players read as the album
    // artist; in the library it always equals ALBUMARTIST when both are set.
    field("albumartist", "Album artist", "ALBUMARTIST", &["BAND"]),
    field("date", "Date", "DATE", &[]),
    field(
        "originaldate",
        "Original date",
        "ORIGINALDATE",
        &["ORIGINAL DATE"],
    ),
    field("tracknumber", "Track", "TRACKNUMBER", &[]),
    // Picard writes both spellings of the totals; this app writes one.
    field("totaltracks", "Tracks", "TRACKTOTAL", &["TOTALTRACKS"]),
    field("discnumber", "Disc", "DISCNUMBER", &[]),
    field(
        "totaldiscs",
        "Discs",
        "DISCTOTAL",
        &["TOTALDISCS", "DISCCOUNT"],
    ),
    field("discsubtitle", "Disc subtitle", "DISCSUBTITLE", &[]),
    field("genre", "Genre", "GENRE", &[]),
    field("composer", "Composer", "COMPOSER", &[]),
    // ORGANIZATION is the Vorbis spec's name for the label. PUBLISHER, from
    // MP4's ©pub atom, holds record labels throughout the library.
    field("label", "Label", "LABEL", &["ORGANIZATION", "PUBLISHER"]),
    field(
        "catalognumber",
        "Catalog number",
        "CATALOGNUMBER",
        &["CATALOG #", "CATALOGUENUMBER", "LABELNO"],
    ),
    // MCN is the Media Catalog Number a CD carries: its barcode.
    field("barcode", "Barcode", "BARCODE", &["UPC", "MCN"]),
    field("isrc", "ISRC", "ISRC", &[]),
    field("lyrics", "Lyrics", "LYRICS", &["UNSYNCEDLYRICS"]),
    field("comment", "Comment", "COMMENT", &[]),
    field("compilation", "Compilation", "COMPILATION", &[]),
    field(
        "releasetype",
        "Release type",
        "RELEASETYPE",
        &["MUSICBRAINZ ALBUM TYPE"],
    ),
    field("artistsort", "Artist sort order", "ARTISTSORT", &[]),
    field(
        "albumartistsort",
        "Album artist sort order",
        "ALBUMARTISTSORT",
        &[],
    ),
    field("albumsort", "Album sort order", "ALBUMSORT", &[]),
    field("titlesort", "Title sort order", "TITLESORT", &[]),
    field("composersort", "Composer sort order", "COMPOSERSORT", &[]),
    // MusicBrainz IDs. The aliases are the spellings Picard uses in MP4 files.
    field(
        "musicbrainz_artistid",
        "MusicBrainz artist ID",
        "MUSICBRAINZ_ARTISTID",
        &["MUSICBRAINZ ARTIST ID"],
    ),
    field(
        "musicbrainz_albumartistid",
        "MusicBrainz album artist ID",
        "MUSICBRAINZ_ALBUMARTISTID",
        &["MUSICBRAINZ ALBUM ARTIST ID"],
    ),
    field(
        "musicbrainz_albumid",
        "MusicBrainz release ID",
        "MUSICBRAINZ_ALBUMID",
        &["MUSICBRAINZ ALBUM ID"],
    ),
    field(
        "musicbrainz_releasegroupid",
        "MusicBrainz release group ID",
        "MUSICBRAINZ_RELEASEGROUPID",
        &["MUSICBRAINZ RELEASE GROUP ID"],
    ),
    // MUSICBRAINZ_TRACKID holds the recording ID, a naming Picard keeps for
    // compatibility; the ID of the track on this release has its own key.
    field(
        "musicbrainz_recordingid",
        "MusicBrainz recording ID",
        "MUSICBRAINZ_TRACKID",
        &["MUSICBRAINZ TRACK ID"],
    ),
    field(
        "musicbrainz_releasetrackid",
        "MusicBrainz track ID",
        "MUSICBRAINZ_RELEASETRACKID",
        &["MUSICBRAINZ RELEASE TRACK ID"],
    ),
    field(
        "musicbrainz_workid",
        "MusicBrainz work ID",
        "MUSICBRAINZ_WORKID",
        &["MUSICBRAINZ WORK ID"],
    ),
    field(
        "musicbrainz_discid",
        "MusicBrainz disc ID",
        "MUSICBRAINZ_DISCID",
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
}
