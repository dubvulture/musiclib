//! Safe Rust bindings for the parts of TagLib this app uses.
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub use ffi::{Audio, Field, FieldChange, FlacInfo, Mp4Item, NewPicture, Picture};

#[cxx::bridge(namespace = "shim")]
mod ffi {
    /// One Vorbis comment key, upper-cased by TagLib, with its values in file order.
    #[derive(Debug)]
    struct Field {
        key: String,
        values: Vec<String>,
    }

    /// Sets `key` to `values`, replacing its current values; empty `values` removes the key.
    #[derive(Debug)]
    struct FieldChange {
        key: String,
        values: Vec<String>,
    }

    /// Metadata of one embedded picture; `picture_data` returns its bytes.
    #[derive(Debug)]
    struct Picture {
        /// Picture type, as in ID3v2 APIC: 3 is the front cover, 0 "other".
        kind: u32,
        mime: String,
        description: String,
        /// Pixel size as the file declares it; 0 if unknown.
        width: u32,
        height: u32,
        /// Image size in bytes.
        size: usize,
        /// Stored in a Vorbis comment (`METADATA_BLOCK_PICTURE` or `COVERART`)
        /// rather than in a PICTURE block.
        in_comment: bool,
    }

    /// A picture to embed, as [`picture_block`] returns it.
    #[derive(Debug)]
    struct NewPicture {
        /// A FLAC PICTURE block: picture type, MIME type, description, size and bytes.
        block: Vec<u8>,
        /// Goes in a `METADATA_BLOCK_PICTURE` comment rather than a PICTURE block.
        in_comment: bool,
    }

    /// The audio, from STREAMINFO.
    #[derive(Debug)]
    struct Audio {
        /// MD5 of the decoded audio; all zeros if the encoder did not compute it.
        md5: [u8; 16],
        sample_rate: u32,
        bits: u32,
        channels: u32,
        duration_ms: u32,
    }

    #[derive(Debug)]
    struct FlacInfo {
        fields: Vec<Field>,
        pictures: Vec<Picture>,
        audio: Audio,
    }

    /// One MP4 item: its atom name, such as `©ART`, `trkn` or
    /// `----:com.apple.iTunes:MusicBrainz Album Id`, and its values as text.
    /// `trkn` and `disk` hold one value, `"number/total"`, the total 0 when
    /// unknown; `cpil` holds `"1"` or `"0"`.
    #[derive(Debug)]
    struct Mp4Item {
        name: String,
        values: Vec<String>,
    }

    unsafe extern "C++" {
        include!("taglib/src/shim.h");

        fn version() -> String;
        fn read_flac(path: &[u8]) -> Result<FlacInfo>;
        fn write_flac(path: &[u8], changes: &[FieldChange]) -> Result<()>;
        fn picture_data(path: &[u8], index: usize) -> Result<Vec<u8>>;
        fn picture_block(path: &[u8], index: usize) -> Result<Vec<u8>>;
        fn add_pictures(path: &[u8], pictures: &[NewPicture]) -> Result<()>;
        fn remove_pictures(path: &[u8]) -> Result<()>;
        fn read_mp4(path: &[u8]) -> Result<Vec<Mp4Item>>;
        fn write_mp4(path: &[u8], changes: &[Mp4Item]) -> Result<()>;
        fn read_opus(path: &[u8]) -> Result<Vec<Field>>;
        fn write_opus(path: &[u8], changes: &[FieldChange]) -> Result<()>;
    }
}

/// Version of the TagLib library linked at run time, e.g. "2.3.2".
pub fn version() -> String {
    ffi::version()
}

/// Reads the Vorbis comments, picture metadata and STREAMINFO of a FLAC file.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file.
pub fn read_flac(path: &Path) -> Result<FlacInfo, cxx::Exception> {
    ffi::read_flac(path.as_os_str().as_bytes())
}

/// Applies `changes` to the Vorbis comments of a FLAC file.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, if a key
/// is invalid (empty, non-ASCII or containing `=`), if a key or value contains a
/// NUL byte or a value is empty, or if saving fails. Nothing is written unless
/// every change is valid.
pub fn write_flac(path: &Path, changes: &[FieldChange]) -> Result<(), cxx::Exception> {
    ffi::write_flac(path.as_os_str().as_bytes(), changes)
}

/// Bytes of the `index`-th embedded picture, counted as in [`FlacInfo::pictures`].
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, or if the
/// file has no picture at `index`.
pub fn picture_data(path: &Path, index: usize) -> Result<Vec<u8>, cxx::Exception> {
    ffi::picture_data(path.as_os_str().as_bytes(), index)
}

/// The `index`-th embedded picture as a FLAC PICTURE block, counted as in
/// [`FlacInfo::pictures`]: what [`add_pictures`] needs to put it back.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, or if the
/// file has no picture at `index`.
pub fn picture_block(path: &Path, index: usize) -> Result<Vec<u8>, cxx::Exception> {
    ffi::picture_block(path.as_os_str().as_bytes(), index)
}

/// Adds `pictures` to a FLAC file, after the pictures it has.
///
/// A picture that came from a `COVERART` comment goes back as a
/// `METADATA_BLOCK_PICTURE` comment: TagLib writes no other kind.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, if a
/// block is not a FLAC PICTURE block, or if saving fails. Nothing is added
/// unless every block is valid.
pub fn add_pictures(path: &Path, pictures: &[NewPicture]) -> Result<(), cxx::Exception> {
    ffi::add_pictures(path.as_os_str().as_bytes(), pictures)
}

/// Removes every embedded picture from a FLAC file, in PICTURE blocks or in
/// the comments, with the `COVERARTMIME` comment that describes a
/// `COVERART` one. A file without pictures is left untouched.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, or if
/// saving fails.
pub fn remove_pictures(path: &Path) -> Result<(), cxx::Exception> {
    ffi::remove_pictures(path.as_os_str().as_bytes())
}

/// Reads every item of an MP4 file's tag, in atom-name order, numbers and
/// flags as text (see [`Mp4Item`]).
///
/// Pictures (`covr`) and binary items are skipped: the mirrors never hold any.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable MP4 file.
pub fn read_mp4(path: &Path) -> Result<Vec<Mp4Item>, cxx::Exception> {
    ffi::read_mp4(path.as_os_str().as_bytes())
}

/// Sets each item in `changes` to its values, or removes it if it has none.
/// Every other item stays, such as the encoder's gapless info (`iTunSMPB`).
///
/// The atom name picks the type: `trkn` and `disk` take one `"number/total"`
/// value, `cpil` one `"1"` or `"0"`, any other name text values. Other atoms
/// TagLib types as numbers, such as `tmpo`, are not supported: TagLib saves
/// their text as 0.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable MP4 file, if a name
/// is not an atom name TagLib can save, if a `trkn`, `disk` or `cpil` value is
/// malformed, if a name or value contains a NUL byte, or if saving fails.
/// Nothing is written unless every change is valid.
pub fn write_mp4(path: &Path, changes: &[Mp4Item]) -> Result<(), cxx::Exception> {
    ffi::write_mp4(path.as_os_str().as_bytes(), changes)
}

/// Reads the Vorbis comment of an Ogg Opus file: keys upper-cased and sorted
/// by TagLib, values in file order. Pictures are skipped: the mirrors never
/// hold any.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable Opus file.
pub fn read_opus(path: &Path) -> Result<Vec<Field>, cxx::Exception> {
    ffi::read_opus(path.as_os_str().as_bytes())
}

/// Applies `changes` to the Vorbis comment of an Ogg Opus file, as
/// [`write_flac`] does to a FLAC's. Every other field stays, such as the
/// encoder's own `ENCODER`.
///
/// # Errors
///
/// As [`write_flac`]'s, for an Opus file. Nothing is written unless every
/// change is valid.
pub fn write_opus(path: &Path, changes: &[FieldChange]) -> Result<(), cxx::Exception> {
    ffi::write_opus(path.as_os_str().as_bytes(), changes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn links_taglib_2() {
        let version = super::version();
        assert!(version.starts_with("2."), "{version}");
    }
}
