//! Fidelity check 1: `read_flac` sees every test clip exactly as mutagen, an
//! independent FLAC reader, recorded it in `testdata/manifest.json`.
//!
//! Tag keys compare case-insensitively, because TagLib upper-cases them; the
//! values of each key must match in file order. Audio info and each picture's
//! type, MIME type, size and place (PICTURE block or comment) must match
//! exactly. The manifest lists art embedded in the comments as pictures, not
//! as tags, since that is how TagLib reads it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{Value, json};

#[test]
fn reads_every_clip_as_mutagen_does() {
    // The clips are in Git LFS. Without them (no `git lfs pull`) this test
    // fails rather than skips: a skip would pass without checking anything.
    let testdata = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata");
    let manifest = std::fs::read_to_string(testdata.join("manifest.json"))
        .expect("testdata/manifest.json is in the checkout");
    let manifest: Vec<Value> =
        serde_json::from_str(&manifest).expect("manifest.json is a JSON array");

    // Collect every difference before failing, so one run shows them all.
    let mut mismatches = Vec::new();
    let mut values_checked = 0;
    for clip in &manifest {
        let path = clip["path"].as_str().expect("manifest paths are strings");
        let info = match taglib::read_flac(&testdata.join("flac").join(path)) {
            Ok(info) => info,
            Err(err) => {
                mismatches.push(format!("{path}: {err}"));
                continue;
            }
        };

        // Tags: group the manifest's (key, value) pairs, which are in file
        // order, by upper-cased key: the shape TagLib returns them in.
        let mut want: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for pair in clip["tags"].as_array().expect("manifest tags are arrays") {
            let key = pair[0].as_str().expect("tag keys are strings");
            let value = pair[1].as_str().expect("tag values are strings");
            want.entry(key.to_uppercase())
                .or_default()
                .push(value.to_owned());
            values_checked += 1;
        }
        let got: BTreeMap<String, Vec<String>> = info
            .fields
            .into_iter()
            .map(|field| (field.key, field.values))
            .collect();
        for key in want.keys().chain(got.keys()).collect::<BTreeSet<_>>() {
            if want.get(key) != got.get(key) {
                mismatches.push(format!(
                    "{path}: {key}: want {:?}, got {:?}",
                    want.get(key),
                    got.get(key)
                ));
            }
        }

        // Audio and pictures, compared as JSON in the manifest's own shape.
        // The manifest's picture sha256 is left out: `read_flac` does not
        // read image bytes.
        let md5: String = info
            .audio
            .md5
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let got_properties = json!({
            "audio_md5": md5,
            "sample_rate": info.audio.sample_rate,
            "bits": info.audio.bits,
            "channels": info.audio.channels,
            "pictures": info.pictures.iter()
                .map(|picture| json!({
                    "type": picture.kind,
                    "mime": picture.mime,
                    "size": picture.size,
                    "in_comment": picture.in_comment,
                }))
                .collect::<Vec<_>>(),
        });
        let want_properties = json!({
            "audio_md5": clip["audio_md5"],
            "sample_rate": clip["sample_rate"],
            "bits": clip["bits"],
            "channels": clip["channels"],
            "pictures": clip["pictures"].as_array().expect("manifest pictures are arrays").iter()
                .map(|picture| json!({
                    "type": picture["type"],
                    "mime": picture["mime"],
                    "size": picture["size"],
                    "in_comment": picture["in_comment"],
                }))
                .collect::<Vec<_>>(),
        });
        if got_properties != want_properties {
            mismatches.push(format!(
                "{path}: want {want_properties}, got {got_properties}"
            ));
        }
    }

    assert!(values_checked > 0, "manifest.json lists no tags");
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
