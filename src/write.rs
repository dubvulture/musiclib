//! Tag and picture writes that never leave a library file half-written.
//!
//! TagLib saves a FLAC file in place, and when the new tags outgrow the
//! padding it moves the audio after them: a crash or power cut mid-save would
//! corrupt the file, and the undo journal holds tags and pictures, not audio.
//! So every write goes to a copy beside the file, the copy is checked, and
//! only then does it replace the file, in one `rename`, which a crash cannot
//! leave halfway.
//!
//! The price is a full copy per file written. The replaced file is a new
//! file: its permissions and owner are carried over, but hard links to the
//! old one keep the old tags.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, ensure};
use taglib::{FieldChange, FlacInfo, NewPicture};

/// Applies `changes` to the Vorbis comments of the FLAC file at `path`, as
/// `taglib::write_flac` does, without ever leaving the file half-written.
///
/// # Errors
///
/// When the copy cannot be made, written, checked or put in place. The file
/// at `path` is then unchanged.
pub fn write_tags(path: &Path, changes: &[FieldChange]) -> anyhow::Result<()> {
    let write = |copy: &Path| Ok(taglib::write_flac(copy, changes)?);
    let check = |before: &FlacInfo, after: &FlacInfo| {
        // Only the changed keys changed.
        let mut expected = fields(before);
        for change in changes {
            let key = change.key.to_ascii_uppercase();
            if change.values.is_empty() {
                expected.remove(&key);
            } else {
                expected.insert(key, change.values.clone());
            }
        }
        ensure!(
            fields(after) == expected,
            "the copy's tags are not the ones written"
        );
        ensure!(
            after.pictures.len() == before.pictures.len(),
            "the copy lost or gained pictures"
        );
        Ok(())
    };
    rewrite(path, write, check).with_context(|| format!("write the tags of {}", path.display()))
}

/// Removes every picture embedded in the FLAC file at `path`, as
/// `taglib::remove_pictures` does, without ever leaving it half-written.
///
/// # Errors
///
/// As `write_tags`.
pub fn remove_pictures(path: &Path) -> anyhow::Result<()> {
    let check = |before: &FlacInfo, after: &FlacInfo| {
        ensure!(fields(after) == fields(before), "the copy's tags changed");
        ensure!(after.pictures.is_empty(), "the copy kept pictures");
        Ok(())
    };
    rewrite(path, |copy| Ok(taglib::remove_pictures(copy)?), check)
        .with_context(|| format!("remove the pictures of {}", path.display()))
}

/// Adds `pictures` to the FLAC file at `path`, as `taglib::add_pictures`
/// does, without ever leaving it half-written.
///
/// # Errors
///
/// As `write_tags`.
pub fn add_pictures(path: &Path, pictures: &[NewPicture]) -> anyhow::Result<()> {
    let check = |before: &FlacInfo, after: &FlacInfo| {
        ensure!(fields(after) == fields(before), "the copy's tags changed");
        ensure!(
            after.pictures.len() == before.pictures.len() + pictures.len(),
            "the copy did not gain the pictures"
        );
        Ok(())
    };
    rewrite(
        path,
        |copy| Ok(taglib::add_pictures(copy, pictures)?),
        check,
    )
    .with_context(|| format!("add pictures to {}", path.display()))
}

/// Applies `write` to a copy of the FLAC file at `path`, then puts the copy
/// in place if `check`, given the file's metadata before and the copy's
/// after, finds it right, and its audio is the file's.
fn rewrite(
    path: &Path,
    write: impl FnOnce(&Path) -> anyhow::Result<()>,
    check: impl FnOnce(&FlacInfo, &FlacInfo) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // Hidden, so a scan skips it, and in the same folder, so the rename stays
    // on one file system.
    let mut name = OsString::from(".");
    name.push(path.file_name().context("check the path names a file")?);
    name.push(".writing");
    let copy = path.with_file_name(name);

    let written = write_copy(path, &copy, write, check);
    if written.is_err() {
        // Best effort: a copy left behind is hidden from scans, and the next
        // write to the same file replaces it.
        let _ = fs::remove_file(&copy);
    }
    written
}

fn write_copy(
    path: &Path,
    copy: &Path,
    write: impl FnOnce(&Path) -> anyhow::Result<()>,
    check: impl FnOnce(&FlacInfo, &FlacInfo) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let before = taglib::read_flac(path).context("read the file")?;
    // `fs::copy` carries the permissions over; the owner follows below.
    fs::copy(path, copy).context("copy the file")?;
    write(copy).context("write the copy")?;

    // TagLib is trusted to write what it is given, but this is the master
    // copy: check that only what was asked for changed, and that the audio
    // did not move by a byte.
    let after = taglib::read_flac(copy).context("read the copy back")?;
    check(&before, &after)?;
    ensure!(same_audio(path, copy)?, "the copy's audio differs");

    let original = fs::metadata(path).context("stat the file")?;
    let made = fs::metadata(copy).context("stat the copy")?;
    if (made.uid(), made.gid()) != (original.uid(), original.gid()) {
        std::os::unix::fs::chown(copy, Some(original.uid()), Some(original.gid()))
            .context("give the copy the file's owner")?;
    }

    // The copy's data must be on disk before the rename makes it the file,
    // and the rename itself lasts only once the folder is synced.
    File::open(copy)
        .and_then(|file| file.sync_all())
        .context("sync the copy")?;
    fs::rename(copy, path).context("replace the file with the copy")?;
    let folder = path.parent().context("check the file is in a folder")?;
    File::open(folder)
        .and_then(|folder| folder.sync_all())
        .context("sync the folder")
}

/// The Vorbis comments as key → values, for comparing.
pub(crate) fn fields(info: &FlacInfo) -> BTreeMap<String, Vec<String>> {
    (info.fields.iter())
        .map(|field| (field.key.clone(), field.values.clone()))
        .collect()
}

/// Whether two FLAC files hold the same STREAMINFO and audio frames, byte for
/// byte: all that a tag write must not touch.
fn same_audio(a: &Path, b: &Path) -> anyhow::Result<bool> {
    let (streaminfo_a, mut frames_a) = audio(a)?;
    let (streaminfo_b, mut frames_b) = audio(b)?;
    if streaminfo_a != streaminfo_b {
        return Ok(false);
    }
    // In chunks, as two whole files would hold a lot of a NAS's memory.
    const CHUNK: u64 = 1 << 16;
    let (mut chunk_a, mut chunk_b) = (Vec::new(), Vec::new());
    loop {
        chunk_a.clear();
        chunk_b.clear();
        (frames_a.by_ref().take(CHUNK).read_to_end(&mut chunk_a))
            .with_context(|| format!("read {}", a.display()))?;
        (frames_b.by_ref().take(CHUNK).read_to_end(&mut chunk_b))
            .with_context(|| format!("read {}", b.display()))?;
        if chunk_a != chunk_b {
            return Ok(false);
        }
        if chunk_a.is_empty() {
            return Ok(true);
        }
    }
}

/// The STREAMINFO block of a FLAC file, and the file from its first audio
/// frame on: past the metadata blocks, each a 4-byte header (last-block flag,
/// 7-bit type, 24-bit length) and its data.
// shortcut: a FLAC file wrapped in ID3 tags is refused, as none are known to
// exist; skip an ID3v2 header here if one turns up. A trailing ID3v1 tag is
// compared as audio, so a write that dropped it would be refused too.
fn audio(path: &Path) -> anyhow::Result<(Vec<u8>, BufReader<File>)> {
    let read = || format!("read the FLAC metadata of {}", path.display());
    let mut file = BufReader::new(File::open(path).with_context(read)?);
    let mut magic = [0; 4];
    file.read_exact(&mut magic).with_context(read)?;
    ensure!(
        &magic == b"fLaC",
        "{} does not start as a FLAC file",
        path.display()
    );
    let mut streaminfo = Vec::new();
    loop {
        let mut header = [0; 4];
        file.read_exact(&mut header).with_context(read)?;
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        if header[0] & 0x7f == 0 {
            streaminfo.resize(length as usize, 0);
            file.read_exact(&mut streaminfo).with_context(read)?;
        } else {
            file.seek_relative(length.into()).with_context(read)?;
        }
        if header[0] & 0x80 != 0 {
            return Ok((streaminfo, file));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    /// The test clip the scratch copies come from.
    fn source() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/flac/Igevohatu/1997 - YB Kulapeni/01 - ZesAfe.flac")
    }

    /// A fresh copy of a test clip, under target/ as tests write nowhere else.
    fn scratch_clip(test: &str) -> PathBuf {
        let folder = crate::test_support::scratch("write", test);
        let clip = folder.join("01 - Zesafe.flac");
        fs::copy(source(), &clip).expect("clip is in the checkout: run git lfs pull");
        clip
    }

    fn change(key: &str, values: &[&str]) -> FieldChange {
        FieldChange {
            key: key.to_owned(),
            values: values.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    fn leftovers(clip: &Path) -> Vec<OsString> {
        let folder = fs::read_dir(clip.parent().expect("clip is in a folder"));
        (folder.expect("folder is readable"))
            .map(|entry| entry.expect("entry is readable").file_name())
            .filter(|name| name != "01 - Zesafe.flac")
            .collect()
    }

    #[test]
    fn writes_tags_through_a_copy_that_keeps_audio_and_permissions() {
        let clip = scratch_clip("writes");
        fs::set_permissions(&clip, fs::Permissions::from_mode(0o640)).expect("settable");
        let before = taglib::read_flac(&clip).expect("clip reads");

        // Lyrics far bigger than any padding, so TagLib must move the audio.
        let lyrics = "Zesafe ".repeat(20_000);
        write_tags(
            &clip,
            &[change("TITLE", &["Zesafe"]), change("LYRICS", &[&lyrics])],
        )
        .expect("write succeeds");

        let after = taglib::read_flac(&clip).expect("written clip reads");
        let mut expected = fields(&before);
        expected.insert("TITLE".to_owned(), vec!["Zesafe".to_owned()]);
        expected.insert("LYRICS".to_owned(), vec![lyrics]);
        assert_eq!(fields(&after), expected);
        assert_eq!(after.audio.md5, before.audio.md5);
        assert!(same_audio(&source(), &clip).expect("both read"));
        let mode = fs::metadata(&clip).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(leftovers(&clip), Vec::<OsString>::new());
    }

    #[test]
    fn a_failed_write_leaves_the_file_as_it_was() {
        let clip = scratch_clip("fails");
        let before = fs::read(&clip).expect("clip reads");
        let error = write_tags(
            &clip,
            &[change("TITLE", &["Zesafe"]), change("BAD=KEY", &["x"])],
        )
        .expect_err("an invalid key fails");
        assert!(format!("{error:#}").contains("Invalid key"), "{error:#}");
        assert_eq!(fs::read(&clip).expect("clip reads"), before);
        assert_eq!(leftovers(&clip), Vec::<OsString>::new());
    }

    #[test]
    fn any_changed_audio_byte_is_caught() {
        let clip = scratch_clip("audio");
        let source = source();
        taglib::write_flac(&clip, &[change("TITLE", &["Zesafe"])]).expect("write succeeds");
        assert!(same_audio(&source, &clip).expect("both read"), "tags only");

        let mut bytes = fs::read(&clip).expect("clip reads");
        *bytes.last_mut().expect("clip is not empty") ^= 1;
        fs::write(&clip, bytes).expect("writable");
        assert!(!same_audio(&source, &clip).expect("both read"), "last byte");
    }
}
