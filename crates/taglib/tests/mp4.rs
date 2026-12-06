//! The MP4 half of the wrapper, on files `fdkaac` encodes from a generated
//! tone, as the mirrors' files come from it. Python's `mutagen` reads each
//! result back as an independent check, and `ffmpeg` checks that the audio
//! still decodes the same.
//!
//! Needs `fdkaac`, `ffmpeg` and `python3` with `mutagen` installed, but no
//! test data.

use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use taglib::{Mp4Item, read_mp4, write_mp4};

fn item(name: &str, values: &[&str]) -> Mp4Item {
    Mp4Item {
        name: name.to_owned(),
        values: values.iter().map(|&v| v.to_owned()).collect(),
    }
}

/// A fresh encode of one second of a 440 Hz tone, in a folder of its own per
/// test.
fn encode(test: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("mp4")
        .join(test);
    std::fs::create_dir_all(&folder).expect("temporary folder is writable");
    let output = folder.join("tone.m4a");

    // Raw PCM in fdkaac's default raw format: 16-bit little-endian, stereo,
    // 44.1 kHz.
    let rate = 44_100;
    let mut pcm = Vec::new();
    for n in 0..rate {
        let sample = ((f64::from(n) * 440.0 * TAU / f64::from(rate)).sin() * 8000.0) as i16;
        pcm.extend(sample.to_le_bytes().repeat(2));
    }
    let mut encoder = Command::new("fdkaac")
        .args(["-S", "-R", "-m", "5", "-o"])
        .arg(&output)
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .expect("fdkaac is installed");
    (encoder.stdin.take().expect("stdin is piped"))
        .write_all(&pcm)
        .expect("fdkaac reads the tone");
    assert!(
        encoder.wait().expect("fdkaac ran").success(),
        "tone encodes"
    );
    output
}

fn items(path: &Path) -> BTreeMap<String, Vec<String>> {
    (read_mp4(path).expect("file is readable"))
        .into_iter()
        .map(|item| (item.name, item.values))
        .collect()
}

/// Every item as `mutagen` reads it, in `read_mp4`'s text form.
fn mutagen(path: &Path) -> BTreeMap<String, Vec<String>> {
    const SCRIPT: &str = r#"
import json, sys
from mutagen.mp4 import MP4

def text(value):
    if isinstance(value, tuple):  # trkn, disk
        return f"{value[0]}/{value[1]}"
    if isinstance(value, bool):  # cpil
        return "1" if value else "0"
    if isinstance(value, bytes):  # freeform
        return value.decode()
    return str(value)

tags = MP4(sys.argv[1]).tags
print(json.dumps({
    name: [text(value) for value in (values if isinstance(values, list) else [values])]
    for name, values in tags.items()
}))
"#;
    let output = Command::new("python3")
        .args(["-c", SCRIPT])
        .arg(path)
        .output()
        .expect("python3 is installed");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "mutagen reads the file: {errors}");
    serde_json::from_slice(&output.stdout).expect("script prints a JSON object")
}

/// MD5 of the decoded audio.
fn audio(path: &Path) -> String {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a", "-f", "md5", "-"])
        .output()
        .expect("ffmpeg is installed");
    assert!(output.status.success(), "ffmpeg decodes the file");
    String::from_utf8(output.stdout).expect("MD5 is ASCII")
}

#[test]
fn items_round_trip_and_the_encoder_items_stay() {
    let path = encode("round_trip");
    let before = items(&path);
    // fdkaac's own items: the encoder, and the delay and padding gapless playback needs.
    assert!(before.contains_key("©too"), "{before:?}");
    assert!(
        before.contains_key("----:com.apple.iTunes:iTunSMPB"),
        "{before:?}"
    );
    let audio_before = audio(&path);

    let changes = [
        // Non-ASCII on purpose: a Latin-1 conversion anywhere would garble it.
        item("©nam", &["Tone — 東京"]),
        item("©ART", &["The Testers"]),
        item("trkn", &["1/12"]),
        item("disk", &["1/1"]),
        item("cpil", &["0"]),
        item(
            "----:com.apple.iTunes:MusicBrainz Artist Id",
            &[
                "00000000-0000-4000-8000-000000000001",
                "00000000-0000-4000-8000-000000000002",
            ],
        ),
        item(
            "----:com.apple.iTunes:MUSICLIB_SYNC",
            &["v1;audio=0;tags=0;profile=0"],
        ),
    ];
    write_mp4(&path, &changes).expect("write succeeds");

    let mut expected = before;
    for change in changes {
        expected.insert(change.name, change.values);
    }
    assert_eq!(items(&path), expected);
    assert_eq!(mutagen(&path), expected);
    assert_eq!(audio(&path), audio_before);
}

#[test]
fn an_item_without_values_is_removed() {
    let path = encode("remove");
    write_mp4(&path, &[item("©nam", &["Tone"]), item("trkn", &["1/12"])]).expect("write succeeds");
    let mut expected = items(&path);

    write_mp4(&path, &[item("©nam", &[]), item("trkn", &[])]).expect("removal succeeds");
    expected.remove("©nam");
    expected.remove("trkn");
    assert_eq!(items(&path), expected);
    assert_eq!(mutagen(&path), expected);
}

#[test]
fn an_invalid_change_writes_nothing() {
    let path = encode("invalid");
    let bytes = std::fs::read(&path).expect("file is readable");
    let invalid = [
        item("nam", &["three characters"]),
        item("©name", &["five characters"]),
        item("東京東京", &["not Latin-1"]),
        item("----", &["freeform without mean and name"]),
        item("----:com.apple.iTunes", &["freeform without name"]),
        item("----:com.apple.iTunes:A:B", &["colon in the name"]),
        item("trkn", &["1"]),
        item("trkn", &["1/12", "2/12"]),
        item("trkn", &["-1/12"]),
        item("trkn", &["1/12 "]),
        item("disk", &["1/40000"]),
        item("cpil", &["yes"]),
        item("cpil", &["1", "0"]),
    ];
    for change in invalid {
        let name = change.name.clone();
        // A valid change first: it must not be written either.
        let result = write_mp4(&path, &[item("©nam", &["Tone"]), change]);
        assert!(result.is_err(), "{name} is refused");
        assert_eq!(
            std::fs::read(&path).expect("file is readable"),
            bytes,
            "{name}"
        );
    }
}
