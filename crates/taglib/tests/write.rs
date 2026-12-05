//! Fidelity checks 2 and 3: `write_flac` changes only the fields it is given.
//! Every other field, every metadata block except the comments and padding,
//! and the audio stay byte-for-byte the same, whether TagLib rewrites the
//! tags in place or has to move the audio to make room.
//!
//! Tests work on copies in cargo's temporary folder, never on the clips.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use taglib::{FieldChange, read_flac, write_flac};

// =============================================================================
// Helpers
// =============================================================================

/// Relative paths of every test clip. Fails rather than skips without test data.
fn clips() -> Vec<String> {
    let manifest = std::fs::read_to_string(testdata().join("manifest.json"))
        .expect("testdata/manifest.json is in the checkout");
    let manifest: Vec<Value> =
        serde_json::from_str(&manifest).expect("manifest.json is a JSON array");
    manifest
        .iter()
        .map(|clip| {
            clip["path"]
                .as_str()
                .expect("manifest paths are strings")
                .to_owned()
        })
        .collect()
}

fn testdata() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata")
}

/// A fresh copy of a clip in a folder of its own per test, as tests run in parallel.
fn copy_clip(test: &str, index: usize, clip: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).expect("temporary folder is writable");
    let copy = folder.join(format!("{index}.flac"));
    std::fs::copy(testdata().join("flac").join(clip), &copy).expect("clip is readable");
    copy
}

fn change(key: &str, values: &[&str]) -> FieldChange {
    FieldChange {
        key: key.to_owned(),
        values: values.iter().map(|&v| v.to_owned()).collect(),
    }
}

fn fields(path: &Path) -> BTreeMap<String, Vec<String>> {
    let info = read_flac(path).expect("written file is readable");
    info.fields
        .into_iter()
        .map(|field| (field.key, field.values))
        .collect()
}

// Metadata block types that a tag write may legitimately change.
const PADDING: u8 = 1;
const VORBIS_COMMENT: u8 = 4;

/// Splits a FLAC file into the metadata blocks a tag write must not touch,
/// as (type, body) in file order, and the audio frames after the metadata.
///
/// Layout: "fLaC", then blocks, each with a 4-byte header: a last-block flag
/// and 7-bit type in the first byte, then a 24-bit big-endian body length.
fn untouchable_parts(bytes: &[u8]) -> (Vec<(u8, &[u8])>, &[u8]) {
    assert_eq!(&bytes[..4], b"fLaC", "file starts with the FLAC marker");
    let mut blocks = Vec::new();
    let mut at = 4;
    loop {
        let header = &bytes[at..at + 4];
        let kind = header[0] & 0x7f;
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        let body = &bytes[at + 4..at + 4 + length];
        if kind != PADDING && kind != VORBIS_COMMENT {
            blocks.push((kind, body));
        }
        at += 4 + length;
        if header[0] & 0x80 != 0 {
            return (blocks, &bytes[at..]);
        }
    }
}

/// Describes how `after` differs from `before` outside the comments and
/// padding, or returns `None` if nothing else changed.
fn damage(before: &[u8], after: &[u8]) -> Option<String> {
    let (blocks_before, audio_before) = untouchable_parts(before);
    let (blocks_after, audio_after) = untouchable_parts(after);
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

// =============================================================================
// Checks 2 and 3
// =============================================================================

#[test]
fn changing_one_field_leaves_everything_else_alone() {
    // Non-ASCII on purpose: a Latin-1 conversion anywhere would garble it.
    let title = "Retitled — 東京";
    let mut problems = Vec::new();
    for (index, clip) in clips().iter().enumerate() {
        let path = copy_clip("one_field", index, clip);
        let bytes_before = std::fs::read(&path).expect("copy is readable");
        let mut expected = fields(&path);
        expected.insert("TITLE".to_owned(), vec![title.to_owned()]);

        if let Err(err) = write_flac(&path, &[change("TITLE", &[title])]) {
            problems.push(format!("{clip}: {err}"));
            continue;
        }
        let actual = fields(&path);
        if actual != expected {
            problems.push(format!(
                "{clip}: fields\n  want {expected:?}\n  got  {actual:?}"
            ));
        }
        let bytes_after = std::fs::read(&path).expect("written file is readable");
        if let Some(damage) = damage(&bytes_before, &bytes_after) {
            problems.push(format!("{clip}: {damage}"));
        }
    }
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn outgrowing_the_padding_moves_the_audio_intact() {
    // A clip with an embedded picture, so the picture block is moved too.
    let manifest = std::fs::read_to_string(testdata().join("manifest.json"))
        .expect("testdata/manifest.json is in the checkout");
    let manifest: Vec<Value> = serde_json::from_str(&manifest).expect("manifest is JSON");
    let clip = manifest
        .iter()
        .find(|clip| clip["pictures"].as_array().is_some_and(|p| !p.is_empty()))
        .and_then(|clip| clip["path"].as_str())
        .expect("test data has a clip with a picture");
    let path = copy_clip("outgrow", 0, clip);
    let before = std::fs::read(&path).expect("copy is readable");

    let lyrics = "la ".repeat(100_000);
    write_flac(&path, &[change("LYRICS", &[&lyrics])]).expect("write succeeds");

    let after = std::fs::read(&path).expect("written file is readable");
    assert!(
        after.len() > before.len() + 200_000,
        "the file grew past its padding"
    );
    assert_eq!(damage(&before, &after), None);
    assert_eq!(fields(&path)["LYRICS"], [lyrics]);
}

// =============================================================================
// Values, keys and errors
// =============================================================================

#[test]
fn values_keep_their_order_and_no_values_removes_the_key() {
    let path = copy_clip("values", 0, &clips()[0]);

    write_flac(&path, &[change("ARTIST", &["Zed", "Abe"])]).expect("write succeeds");
    assert_eq!(
        fields(&path)["ARTIST"],
        ["Zed", "Abe"],
        "values keep the given order"
    );

    // Keys are case-insensitive: TagLib stores them upper-cased.
    write_flac(&path, &[change("artist", &["Cid"])]).expect("write succeeds");
    assert_eq!(
        fields(&path)["ARTIST"],
        ["Cid"],
        "new values replace all old ones"
    );

    write_flac(&path, &[change("artist", &[])]).expect("write succeeds");
    assert!(
        !fields(&path).contains_key("ARTIST"),
        "no values removes the key"
    );
}

#[test]
fn rejected_changes_leave_the_file_untouched() {
    let rejected: [(&str, Vec<FieldChange>); 5] = [
        ("key with '='", vec![change("BAD=KEY", &["x"])]),
        ("empty key", vec![change("", &["x"])]),
        ("non-ASCII key", vec![change("TÍTULO", &["x"])]),
        // TagLib would silently drop an empty value.
        ("empty value", vec![change("COMMENT", &["ok", ""])]),
        // A valid change first: a rejected batch must not half-apply.
        (
            "valid then invalid",
            vec![change("TITLE", &["new"]), change("BAD=KEY", &["x"])],
        ),
    ];
    let clip = &clips()[0];
    for (index, (case, changes)) in rejected.iter().enumerate() {
        let path = copy_clip("rejected", index, clip);
        let before = std::fs::read(&path).expect("copy is readable");
        assert!(write_flac(&path, changes).is_err(), "{case}: rejected");
        assert_eq!(
            std::fs::read(&path).expect("file is readable"),
            before,
            "{case}: untouched"
        );
    }
}

#[test]
fn unreadable_files_are_errors() {
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no such file.flac");
    assert!(write_flac(&missing, &[change("TITLE", &["x"])]).is_err());
    let not_flac = Path::new(env!("CARGO_TARGET_TMPDIR")).join("not a flac.flac");
    std::fs::write(&not_flac, "plain text").expect("temporary folder is writable");
    assert!(write_flac(&not_flac, &[change("TITLE", &["x"])]).is_err());
}
