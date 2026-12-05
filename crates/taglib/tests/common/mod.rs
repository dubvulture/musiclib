//! Helpers for the tests that modify copies of the test clips.

// Each test file compiles this module on its own and uses only part of it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub fn testdata() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata")
}

/// The test-data manifest. Fails rather than skips without test data.
pub fn manifest() -> Vec<Value> {
    let manifest = std::fs::read_to_string(testdata().join("manifest.json"))
        .expect("testdata/manifest.json is in the checkout");
    serde_json::from_str(&manifest).expect("manifest.json is a JSON array")
}

/// Relative paths of every test clip.
pub fn clips() -> Vec<String> {
    manifest()
        .iter()
        .map(|clip| {
            clip["path"]
                .as_str()
                .expect("manifest paths are strings")
                .to_owned()
        })
        .collect()
}

/// A fresh copy of a clip in a folder of its own per test, as tests run in parallel.
pub fn copy_clip(test: &str, index: usize, clip: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).expect("temporary folder is writable");
    let copy = folder.join(format!("{index}.flac"));
    std::fs::copy(testdata().join("flac").join(clip), &copy).expect("clip is readable");
    copy
}

pub fn fields(path: &Path) -> BTreeMap<String, Vec<String>> {
    let info = taglib::read_flac(path).expect("file is readable");
    info.fields
        .into_iter()
        .map(|field| (field.key, field.values))
        .collect()
}

/// Every picture's metadata and bytes, to compare a file before and after a change.
pub fn pictures(path: &Path) -> Vec<(String, Vec<u8>)> {
    let info = taglib::read_flac(path).expect("file is readable");
    (info.pictures.iter().enumerate())
        .map(|(index, picture)| {
            let bytes = taglib::picture_data(path, index).expect("listed picture is readable");
            (format!("{picture:?}"), bytes)
        })
        .collect()
}

// FLAC metadata block types.
pub const PADDING: u8 = 1;
pub const VORBIS_COMMENT: u8 = 4;
pub const PICTURE: u8 = 6;

/// Splits a FLAC file into its metadata blocks, as (type, body) in file order
/// and leaving out the `skipped` types, and the audio frames after them.
///
/// Layout: "fLaC", then blocks, each with a 4-byte header: a last-block flag
/// and 7-bit type in the first byte, then a 24-bit big-endian body length.
fn parts<'a>(bytes: &'a [u8], skipped: &[u8]) -> (Vec<(u8, &'a [u8])>, &'a [u8]) {
    assert_eq!(&bytes[..4], b"fLaC", "file starts with the FLAC marker");
    let mut blocks = Vec::new();
    let mut at = 4;
    loop {
        let header = &bytes[at..at + 4];
        let kind = header[0] & 0x7f;
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        if !skipped.contains(&kind) {
            blocks.push((kind, &bytes[at + 4..at + 4 + length]));
        }
        at += 4 + length;
        if header[0] & 0x80 != 0 {
            return (blocks, &bytes[at..]);
        }
    }
}

/// Describes how `after` differs from `before` in anything but the `skipped`
/// metadata block types, or returns `None` if nothing else changed.
pub fn damage(before: &[u8], after: &[u8], skipped: &[u8]) -> Option<String> {
    let (blocks_before, audio_before) = parts(before, skipped);
    let (blocks_after, audio_after) = parts(after, skipped);
    if blocks_before != blocks_after {
        let kinds = |blocks: &[(u8, &[u8])]| blocks.iter().map(|b| b.0).collect::<Vec<_>>();
        return Some(format!(
            "metadata blocks differ: types {:?} became {:?}",
            kinds(&blocks_before),
            kinds(&blocks_after)
        ));
    }
    (audio_before != audio_after).then(|| "audio frames differ".to_owned())
}
