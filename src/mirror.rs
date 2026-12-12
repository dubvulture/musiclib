//! Mirror files: encoding a FLAC into a target's format, and the sync tag
//! that records what each mirror file was made from.
//!
//! A mirror file holds its FLAC's canonical fields (see `fields::mp4_items`
//! and `fields::vorbis_items`) and one more item, `MUSICLIB_SYNC`: the FLAC
//! audio, tags and encoder profile it was made from. A sync compares it with the FLAC to tell whether
//! the file must be re-encoded, only retagged, or left alone, without
//! decoding anything.
//!
//! Two formats exist: AAC in MP4 from `fdkaac`, and Opus in Ogg from
//! `opusenc`. TODO: MP3 profiles, which bring an encoder and a tag writer.

use std::fmt;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use taglib::{Audio, FieldChange, Mp4Item};

use crate::fields::{self, Tags};

// ==============================================================================
// Profiles
// ==============================================================================

/// How a target encodes: the settings its manifest holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// The encoder program: `fdkaac` or `opusenc`.
    pub encoder: String,
    /// The encoder's settings, such as `["-m", "5"]`. The input and output
    /// arguments are the app's.
    pub args: Vec<String>,
    /// The mirror files' extension, without the dot: `m4a` for `fdkaac`,
    /// `opus` for `opusenc`.
    pub extension: String,
    /// A volume change before encoding, in whole dB. Loud masters peak near
    /// full scale, and AAC encoding overshoots them: a cut leaves room, so
    /// players that decode in fixed point do not clip. Opus overshoots too. Left out of the hash
    /// when unset, so profiles from before it keep theirs.
    // TODO: fractions of a dB, should a preset ever want them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain: Option<i32>,
}

impl Profile {
    /// A short hash of the settings, which names them in sync tags and in the
    /// manifest's history. Profiles with the same settings share it.
    ///
    /// It hashes every field in order, so adding a field to `Profile` changes
    /// every hash, and with it re-encodes every mirror.
    pub fn hash(&self) -> String {
        short_hash(&serde_json::to_vec(self).expect("a profile serializes"))
    }
}

/// The first 16 hex digits of the SHA-256 of `bytes`: 64 bits, plenty to tell
/// one mirror's profiles or tag sets apart.
fn short_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))[..16].to_owned()
}

// ==============================================================================
// Formats
// ==============================================================================

/// A mirror file's container, which decides how its tags are written. Each
/// tag item is held as an `Mp4Item`, a name and its values; for Opus the
/// name is a Vorbis comment key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Mp4,
    Opus,
}

impl Format {
    /// The format of `profile`'s files.
    ///
    /// # Errors
    ///
    /// When the encoder is not one this app runs, or does not write files
    /// with the profile's extension, as a manifest edited by hand may say.
    pub(crate) fn of(profile: &Profile) -> anyhow::Result<Self> {
        match (profile.encoder.as_str(), profile.extension.as_str()) {
            ("fdkaac", "m4a") => Ok(Self::Mp4),
            ("opusenc", "opus") => Ok(Self::Opus),
            (encoder, extension) => {
                bail!("the encoder {encoder:?} writing .{extension} files is not supported")
            }
        }
    }

    /// The format of the mirror file at `path`, by its extension, or `None`
    /// for a file no profile makes.
    fn of_file(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("m4a") {
            Some(Self::Mp4)
        } else if extension.eq_ignore_ascii_case("opus") {
            Some(Self::Opus)
        } else {
            None
        }
    }

    /// The tag items of a mirror file made from a FLAC with `tags`, the sync
    /// tag aside.
    pub(crate) fn items(self, tags: &Tags) -> Vec<Mp4Item> {
        match self {
            Self::Mp4 => fields::mp4_items(tags),
            Self::Opus => fields::vorbis_items(tags),
        }
    }

    /// The name of the item holding the sync tag.
    fn sync_name(self) -> &'static str {
        match self {
            Self::Mp4 => SYNC_ATOM,
            Self::Opus => SYNC_KEY,
        }
    }

    fn read(self, path: &Path) -> anyhow::Result<Vec<Mp4Item>> {
        match self {
            Self::Mp4 => Ok(taglib::read_mp4(path)?),
            Self::Opus => Ok((taglib::read_opus(path)?.into_iter())
                .map(|field| Mp4Item {
                    name: field.key,
                    values: field.values,
                })
                .collect()),
        }
    }

    fn write(self, path: &Path, items: &[Mp4Item]) -> anyhow::Result<()> {
        match self {
            Self::Mp4 => Ok(taglib::write_mp4(path, items)?),
            Self::Opus => {
                let changes: Vec<FieldChange> = (items.iter())
                    .map(|item| FieldChange {
                        key: item.name.clone(),
                        values: item.values.clone(),
                    })
                    .collect();
                Ok(taglib::write_opus(path, &changes)?)
            }
        }
    }
}

/// Whether the file at `path` is of a kind a profile makes, so a sync looks
/// at it: a target whose settings changed format still holds the old files.
pub fn is_mirror_file(path: &Path) -> bool {
    Format::of_file(path).is_some()
}

// ==============================================================================
// The sync tag
// ==============================================================================

/// The freeform atom holding the sync tag in MP4 files.
const SYNC_ATOM: &str = "----:com.apple.iTunes:MUSICLIB_SYNC";
/// The Vorbis comment key holding it in Opus files.
const SYNC_KEY: &str = "MUSICLIB_SYNC";

/// What a mirror file was made from, as its `MUSICLIB_SYNC` item records it:
/// `v1;audio=<FLAC MD5>;tags=<tags hash>;profile=<profile hash>`.
#[derive(Debug, PartialEq, Eq)]
pub struct SyncTag {
    /// The FLAC's STREAMINFO MD5, in hex: the decoded audio's.
    pub audio: String,
    /// A hash of the mirror tags written, the sync tag aside. It hashes the
    /// written items rather than the FLAC's tags, so a change to the mapping
    /// of fields to atoms retags every mirror file too.
    pub tags: String,
    /// The profile's hash.
    pub profile: String,
}

impl SyncTag {
    // shortcut: a FLAC whose encoder left the MD5 unset has all zeros here,
    // so a change to its audio alone goes unseen; flag such files in the
    // problems view if any turn up.
    pub fn new(audio_md5: &[u8; 16], items: &[Mp4Item], profile: &Profile) -> Self {
        let items: Vec<(&str, &[String])> = (items.iter())
            .map(|item| (item.name.as_str(), item.values.as_slice()))
            .collect();
        Self {
            audio: audio_md5.iter().map(|byte| format!("{byte:02x}")).collect(),
            tags: short_hash(&serde_json::to_vec(&items).expect("items serialize")),
            profile: profile.hash(),
        }
    }

    /// The tag in `value`, or `None` if it is not one this app writes. A sync
    /// re-encodes such files, as it cannot tell what they were made from.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split(';');
        (parts.next()? == "v1").then_some(())?;
        let mut field = |key: &str| {
            let value = parts.next()?.strip_prefix(key)?.strip_prefix('=')?;
            (!value.is_empty()).then(|| value.to_owned())
        };
        let tag = Self {
            audio: field("audio")?,
            tags: field("tags")?,
            profile: field("profile")?,
        };
        parts.next().is_none().then_some(tag)
    }
}

impl fmt::Display for SyncTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "v1;audio={};tags={};profile={}",
            self.audio, self.tags, self.profile
        )
    }
}

// ==============================================================================
// Encoding
// ==============================================================================

/// Encodes the FLAC at `source` into a mirror file at `output` with
/// `profile`, tagged from the FLAC's own tags, replacing any file there.
///
/// The file is made under a hidden name beside `output` and renamed into
/// place only once encoded, tagged and synced to disk, so a failed encode or
/// a crash leaves the old file, or none, never half a file. A crash can leave
/// the hidden file behind; the next sync of the target removes it.
///
/// # Errors
///
/// When the FLAC cannot be read, any stage of the encode fails (`flac` fails
/// on audio that does not match its MD5), or the file cannot be tagged or put
/// in place. `output` is then as it was.
pub fn encode(source: &Path, profile: &Profile, output: &Path) -> anyhow::Result<()> {
    let format = Format::of(profile)?;
    let flac = taglib::read_flac(source).with_context(|| format!("read {}", source.display()))?;
    let (items, sync) = mirror_items(&flac, format, profile);
    let folder = output.parent().context("check the output is in a folder")?;
    let partial = hidden(output, PARTIAL_ENCODE)?;
    let made = (|| -> anyhow::Result<()> {
        fs::create_dir_all(folder).context("create the output's folder")?;
        run_encoder(source, &flac.audio, profile, format, &partial)?;
        finish(&partial, output, format, &items, &sync)
    })();
    if made.is_err() {
        // Best effort, as in `write::rewrite`.
        let _ = fs::remove_file(&partial);
    }
    made.with_context(|| format!("encode {} to {}", source.display(), output.display()))
}

/// Rewrites the tags of the mirror file at `output` from the FLAC at
/// `source`, through a copy renamed into place, as `encode` does.
///
/// Returns `false`, changing nothing, when the file was not made from the
/// FLAC's current audio with `profile`: the FLAC changed since the sync was
/// planned, and the file needs encoding instead.
///
/// # Errors
///
/// When either file cannot be read, or the copy cannot be tagged or put in
/// place. `output` is then as it was.
pub fn retag(source: &Path, profile: &Profile, output: &Path) -> anyhow::Result<bool> {
    let format = Format::of(profile)?;
    let flac = taglib::read_flac(source).with_context(|| format!("read {}", source.display()))?;
    let (items, sync) = mirror_items(&flac, format, profile);
    let wanted = SyncTag::parse(&sync).expect("a sync tag made here parses");
    let made_from = read_sync(output)?;
    if made_from.is_none_or(|tag| (tag.audio, tag.profile) != (wanted.audio, wanted.profile)) {
        return Ok(false);
    }
    let partial = hidden(output, PARTIAL_RETAG)?;
    // A copy, as TagLib saves in place and may move the audio: a crash
    // mid-save would leave a broken file whose sync tag still reads fine.
    let made = fs::copy(output, &partial)
        .context("copy the mirror file")
        .and_then(|_| finish(&partial, output, format, &items, &sync));
    if made.is_err() {
        let _ = fs::remove_file(&partial);
    }
    made.with_context(|| format!("retag {}", output.display()))?;
    Ok(true)
}

/// The sync tag of the mirror file at `path`, or `None` if it has none this
/// app wrote.
///
/// # Errors
///
/// When the file is not of a kind a profile makes (see `is_mirror_file`), or
/// cannot be read as one.
pub fn read_sync(path: &Path) -> anyhow::Result<Option<SyncTag>> {
    let format = Format::of_file(path).context("check the file is a mirror file")?;
    let items = format
        .read(path)
        .with_context(|| format!("read {}", path.display()))?;
    Ok((items.into_iter())
        .find(|item| item.name == format.sync_name())
        .and_then(|item| SyncTag::parse(&item.values.concat())))
}

/// The suffixes of the hidden files a mirror file is made in, beside it, as
/// `.<name><suffix>`. A crash can leave one behind; a sync removes them.
pub const PARTIAL_ENCODE: &str = ".encoding";
pub const PARTIAL_RETAG: &str = ".retagging";

/// The hidden file beside `output` it is made in.
fn hidden(output: &Path, suffix: &str) -> anyhow::Result<std::path::PathBuf> {
    let mut name = std::ffi::OsString::from(".");
    name.push(
        output
            .file_name()
            .context("check the output names a file")?,
    );
    name.push(suffix);
    Ok(output.with_file_name(name))
}

/// The items a mirror file of `flac` holds: the canonical fields, then the
/// sync tag, which is also returned on its own.
fn mirror_items(
    flac: &taglib::FlacInfo,
    format: Format,
    profile: &Profile,
) -> (Vec<Mp4Item>, String) {
    let mut tags = Tags::default();
    for field in &flac.fields {
        for value in &field.values {
            tags.push(&field.key, value.clone());
        }
    }
    let mut items = format.items(&tags);
    let sync = SyncTag::new(&flac.audio.md5, &items, profile).to_string();
    items.push(Mp4Item {
        name: format.sync_name().to_owned(),
        values: vec![sync.clone()],
    });
    (items, sync)
}

/// Tags the file at `partial`, checks the sync tag reads back, and renames it
/// to `output` once it is on disk.
fn finish(
    partial: &Path,
    output: &Path,
    format: Format,
    items: &[Mp4Item],
    sync: &str,
) -> anyhow::Result<()> {
    format.write(partial, items).context("tag the file")?;
    let written = format.read(partial).context("read the file back")?;
    ensure!(
        (written.iter()).any(|item| item.name == format.sync_name() && item.values == [sync]),
        "the file lost its sync tag"
    );
    // The file's data must be on disk before the rename makes it the output,
    // and the rename itself lasts only once the folder is synced.
    File::open(partial)
        .and_then(|file| file.sync_all())
        .context("sync the file")?;
    fs::rename(partial, output).context("put the file in place")?;
    let folder = output.parent().context("check the output is in a folder")?;
    File::open(folder)
        .and_then(|folder| folder.sync_all())
        .context("sync the folder")
}

/// Decodes `source` with `flac`, through `sox` when its audio is more than
/// the encoder takes, into `profile`'s encoder, which writes `output` in
/// `format`, the profile's.
fn run_encoder(
    source: &Path,
    audio: &Audio,
    profile: &Profile,
    format: Format,
    output: &Path,
) -> anyhow::Result<()> {
    let piped = |command: &mut Command, name: &'static str| {
        let child = (command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn())
        .with_context(|| format!("start {name}"))?;
        anyhow::Ok((name, child))
    };

    // `flac` checks the decoded audio against the STREAMINFO MD5 and fails on
    // a mismatch, so a damaged FLAC fails the encode instead of making a
    // damaged mirror file.
    let mut stages: Vec<(&str, Child)> = vec![piped(
        Command::new("flac")
            .args(["--decode", "--stdout", "--silent", "--"])
            .arg(source),
        "flac",
    )?];

    // `libfdk-aac` takes only 16-bit samples, and higher rates spend its bits
    // on what no one hears: deeper sources are dithered to 16 bits, faster
    // ones resampled to 48 kHz. The profile's gain is applied first, on the
    // full-resolution audio; `sox` dithers the result to 16 bits. Opus takes
    // deeper samples, but gets the same 16 bits: their noise is far below
    // the codec's. It codes only at 48 kHz, so every other rate is resampled
    // here, by the resampler the encoder comparison used, rather than by
    // `opusenc`'s own.
    let resample = match format {
        Format::Mp4 => audio.sample_rate > 48_000,
        Format::Opus => audio.sample_rate != 48_000,
    };
    if audio.bits > 16 || resample || profile.gain.is_some() {
        let mut sox = Command::new("sox");
        sox.args(["-t", "wav", "-", "-t", "wav", "-b", "16", "-"]);
        if let Some(gain) = profile.gain {
            sox.args(["gain".to_owned(), gain.to_string()]);
        }
        if resample {
            sox.args(["rate", "-v", "48k"]);
        }
        let input = take_stdout(&mut stages)?;
        stages.push(piped(sox.stdin(input), "sox")?);
    }

    // `--ignorelength`, as a WAV stream from a pipe carries no true length.
    let input = take_stdout(&mut stages)?;
    let mut encoder = Command::new(&profile.encoder);
    encoder.args(&profile.args);
    match format {
        Format::Mp4 => encoder
            .args(["--silent", "--ignorelength", "-o"])
            .arg(output)
            .arg("-"),
        Format::Opus => encoder.args(["--quiet", "--ignorelength", "-"]).arg(output),
    };
    stages.push(piped(
        encoder.stdin(input),
        if format == Format::Mp4 {
            "fdkaac"
        } else {
            "opusenc"
        },
    )?);

    // Wait for the last stage first: it ends when its input does, so the
    // others have finished writing by then.
    // shortcut: each stage's error output is read only once it has exited, so
    // a stage writing more than a pipe holds (64 KiB) would stall the encode.
    // These tools write a line or two on failure; read stderr from threads if
    // one ever writes more.
    let mut failures = Vec::new();
    for (name, child) in stages.into_iter().rev() {
        let output = child
            .wait_with_output()
            .with_context(|| format!("wait for {name}"))?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            failures.push(format!(
                "{name} failed ({}): {}",
                output.status,
                message.trim()
            ));
        }
    }
    // The earliest stage's failure is the cause; the later ones follow from it.
    failures.reverse();
    ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

/// The last stage's output, to feed the next one.
fn take_stdout(stages: &mut [(&str, Child)]) -> anyhow::Result<Stdio> {
    let (_, child) = stages.last_mut().context("check a stage runs")?;
    Ok(child.stdout.take().context("take a stage's output")?.into())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A test clip: 16-bit, 44.1 kHz.
    fn source() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/flac/Igevohatu/1997 - YB Kulapeni/01 - ZesAfe.flac")
    }

    fn profile() -> Profile {
        Profile {
            encoder: "fdkaac".to_owned(),
            args: ["-m", "5", "-w", "20000", "-G", "2"]
                .map(str::to_owned)
                .to_vec(),
            extension: "m4a".to_owned(),
            gain: None,
        }
    }

    fn items(path: &Path) -> Vec<(String, Vec<String>)> {
        let items = taglib::read_mp4(path).expect("mirror file reads");
        items
            .into_iter()
            .map(|item| (item.name, item.values))
            .collect()
    }

    /// The audio stream's sample rate, as ffprobe reads it.
    fn sample_rate(path: &Path) -> String {
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=sample_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .expect("ffprobe runs: install ffmpeg");
        String::from_utf8(probe.stdout)
            .expect("ffprobe prints text")
            .trim()
            .to_owned()
    }

    fn files(folder: &Path) -> Vec<String> {
        let entries = fs::read_dir(folder).expect("folder is readable");
        let mut names: Vec<String> = (entries.map(|entry| entry.expect("entry is readable")))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_profile_hash_is_stable() {
        // A changed hash re-encodes every mirror file made with the profile.
        assert_eq!(profile().hash(), "fd0cd866144e3fdd");
    }

    #[test]
    fn sync_tags_round_trip_and_reject_what_this_app_does_not_write() {
        let tag = SyncTag {
            audio: "00ff".to_owned(),
            tags: "1234".to_owned(),
            profile: "abcd".to_owned(),
        };
        assert_eq!(tag.to_string(), "v1;audio=00ff;tags=1234;profile=abcd");
        assert_eq!(SyncTag::parse(&tag.to_string()), Some(tag));
        for other in [
            "v2;audio=00ff;tags=1234;profile=abcd",
            "v1;audio=00ff;tags=1234",
            "v1;audio=00ff;tags=;profile=abcd",
            "v1;tags=1234;audio=00ff;profile=abcd",
            "v1;audio=00ff;tags=1234;profile=abcd;extra=1",
            "",
        ] {
            assert_eq!(SyncTag::parse(other), None, "{other}");
        }
    }

    #[test]
    fn encodes_a_mirror_file_with_the_flac_tags_and_a_sync_tag() {
        let folder = crate::test_support::scratch("mirror", "encodes");
        let output = folder.join("Igevohatu/01 - Zesafe.m4a");
        encode(&source(), &profile(), &output).expect("encode succeeds");

        let flac = taglib::read_flac(&source()).expect("clip reads");
        let title = (flac.fields.iter())
            .find(|field| field.key == "TITLE")
            .map(|field| field.values.clone());
        let written = items(&output);
        assert_eq!(
            written
                .iter()
                .find(|(name, _)| name == "©nam")
                .map(|(_, values)| values.clone()),
            title
        );
        let sync = (written.iter())
            .find(|(name, _)| name == SYNC_ATOM)
            .map(|(_, values)| values.join(""))
            .expect("the file has a sync tag");
        let sync = SyncTag::parse(&sync).expect("the sync tag parses");
        assert_eq!(sync.profile, profile().hash());
        let md5: String = flac
            .audio
            .md5
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(sync.audio, md5);
        // The encoder's own items stay: the gapless info among them.
        assert!(
            written
                .iter()
                .any(|(name, _)| name == "----:com.apple.iTunes:iTunSMPB")
        );
        assert_eq!(sample_rate(&output), "44100");
        assert_eq!(files(&folder.join("Igevohatu")), ["01 - Zesafe.m4a"]);
    }

    fn opus_profile() -> Profile {
        Profile {
            encoder: "opusenc".to_owned(),
            args: ["--bitrate", "160"].map(str::to_owned).to_vec(),
            extension: "opus".to_owned(),
            gain: Some(-1),
        }
    }

    #[test]
    fn encodes_and_retags_an_opus_mirror_file() {
        let folder = crate::test_support::scratch("mirror", "opus");
        let output = folder.join("01 - Zesafe.opus");
        encode(&source(), &opus_profile(), &output).expect("encode succeeds: install opus-tools");

        let flac = taglib::read_flac(&source()).expect("clip reads");
        let title = (flac.fields.iter()).find(|field| field.key == "TITLE");
        let written = taglib::read_opus(&output).expect("mirror file reads");
        let value = |key: &str| {
            (written.iter())
                .find(|field| field.key == key)
                .map(|field| field.values.clone())
        };
        assert_eq!(value("TITLE"), title.map(|field| field.values.clone()));
        assert!(value("ENCODER").is_some(), "the encoder's own fields stay");
        let sync = read_sync(&output)
            .expect("reads")
            .expect("the file has a sync tag");
        assert_eq!(sync.profile, opus_profile().hash());
        // Opus codes at 48 kHz; the clip is 44.1 kHz.
        assert_eq!(sample_rate(&output), "48000");

        assert!(retag(&source(), &opus_profile(), &output).expect("retag succeeds"));
        assert!(
            !retag(&source(), &profile(), &output).expect("retag runs"),
            "a file made with other settings needs encoding"
        );
        assert_eq!(files(&folder), ["01 - Zesafe.opus"]);
    }

    #[test]
    fn an_encoder_and_extension_that_do_not_match_are_refused() {
        let profile = Profile {
            extension: "opus".to_owned(),
            ..profile()
        };
        let error = Format::of(&profile).expect_err("refused");
        assert!(format!("{error:#}").contains("not supported"), "{error:#}");
    }

    #[test]
    fn hi_res_sources_are_dithered_and_resampled_to_48_khz() {
        let folder = crate::test_support::scratch("mirror", "hi-res");
        let hi_res = folder.join("hi-res.flac");
        let made = Command::new("sox")
            .arg(source())
            .args(["-b", "24"])
            .arg(&hi_res)
            .args(["rate", "96k"])
            .status()
            .expect("sox runs: install sox");
        assert!(made.success());

        let output = folder.join("hi-res.m4a");
        encode(&hi_res, &profile(), &output).expect("encode succeeds");
        assert_eq!(sample_rate(&output), "48000");
    }

    #[test]
    fn a_damaged_flac_fails_and_leaves_the_old_file() {
        let folder = crate::test_support::scratch("mirror", "damaged");
        let clip = fs::read(source()).expect("clip reads");
        // The last byte is the last audio frame's checksum. Byte 30 is in the
        // STREAMINFO MD5 (after `fLaC`, a block header and 18 bytes of it), so
        // every frame decodes but the audio does not match it.
        for (test, at) in [("frame", clip.len() - 1), ("md5", 30)] {
            let damaged = folder.join(format!("{test}.flac"));
            let mut bytes = clip.clone();
            bytes[at] ^= 0xff;
            fs::write(&damaged, bytes).expect("scratch is writable");
            let output = folder.join(format!("{test}.m4a"));
            fs::write(&output, "the old file").expect("scratch is writable");

            let error = encode(&damaged, &profile(), &output).expect_err("a damaged FLAC fails");
            assert!(
                format!("{error:#}").contains("flac failed"),
                "{test}: {error:#}"
            );
            let old = fs::read_to_string(&output).expect("the old file is there");
            assert_eq!(old, "the old file", "{test}");
        }
        assert_eq!(
            files(&folder),
            ["frame.flac", "frame.m4a", "md5.flac", "md5.m4a"]
        );
    }

    /// The loudest sample of the audio in `path`, in dB below full scale,
    /// as `ffmpeg`'s volumedetect reports it.
    fn peak(path: &Path) -> f64 {
        let output = Command::new("ffmpeg")
            .args(["-hide_banner", "-nostats", "-i"])
            .arg(path)
            .args(["-af", "volumedetect", "-f", "null", "-"])
            .output()
            .expect("ffmpeg runs");
        let log = String::from_utf8_lossy(&output.stderr);
        let line = (log.lines())
            .find_map(|line| line.split("max_volume: ").nth(1))
            .unwrap_or_else(|| panic!("no max_volume in {log}"));
        line.trim_end_matches(" dB")
            .parse()
            .expect("a number of dB")
    }

    #[test]
    fn a_gain_turns_the_mirror_down() {
        // A loud tone: the test clip is too quiet for the cut to show above
        // the dither and the encoder's noise.
        let folder = crate::test_support::scratch("mirror", "gain");
        let loud = folder.join("loud.flac");
        let made = Command::new("sox")
            .args(["-n", "-r", "44100", "-b", "16", "-c", "2"])
            .arg(&loud)
            .args(["synth", "2", "sine", "1000", "gain", "-3"])
            .status()
            .expect("sox runs: install sox");
        assert!(made.success());
        let (plain, cut) = (folder.join("plain.m4a"), folder.join("cut.m4a"));
        encode(&loud, &profile(), &plain).expect("encodes");
        let quieter = Profile {
            gain: Some(-6),
            ..profile()
        };
        encode(&loud, &quieter, &cut).expect("encodes");
        let drop = peak(&plain) - peak(&cut);
        assert!((5.5..6.5).contains(&drop), "the peak fell by {drop} dB");
        assert_ne!(profile().hash(), quieter.hash());
    }

    #[test]
    fn an_unknown_encoder_is_refused() {
        let folder = crate::test_support::scratch("mirror", "unknown");
        let profile = Profile {
            encoder: "lame".to_owned(),
            ..profile()
        };
        let error = encode(&source(), &profile, &folder.join("out.mp3")).expect_err("refused");
        assert!(format!("{error:#}").contains("not supported"), "{error:#}");
        assert_eq!(files(&folder), Vec::<String>::new());
    }
}
