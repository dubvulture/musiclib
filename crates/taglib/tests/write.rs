//! Fidelity checks 2 and 3: `write_flac` changes only the fields it is given.
//! Every other field, every metadata block except the comments and padding,
//! and the audio stay byte-for-byte the same, whether TagLib rewrites the
//! tags in place or has to move the audio to make room. Pictures embedded in
//! the comments keep their images, though TagLib re-encodes `COVERART` as
//! `METADATA_BLOCK_PICTURE`.
//!
//! Tests work on copies in cargo's temporary folder, never on the clips.

mod common;

use std::path::Path;

use common::{PADDING, VORBIS_COMMENT, clips, copy_clip, damage, fields, manifest, pictures};
use taglib::{FieldChange, write_flac};

fn change(key: &str, values: &[&str]) -> FieldChange {
    FieldChange {
        key: key.to_owned(),
        values: values.iter().map(|&v| v.to_owned()).collect(),
    }
}

// A tag write may change the comments and the padding, and nothing else.
const TAG_BLOCKS: &[u8] = &[PADDING, VORBIS_COMMENT];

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
        let pictures_before = pictures(&path);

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
        if pictures(&path) != pictures_before {
            problems.push(format!("{clip}: pictures changed"));
        }
        let bytes_after = std::fs::read(&path).expect("written file is readable");
        if let Some(damage) = damage(&bytes_before, &bytes_after, TAG_BLOCKS) {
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
    let manifest = manifest();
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
    assert_eq!(damage(&before, &after, TAG_BLOCKS), None);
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
