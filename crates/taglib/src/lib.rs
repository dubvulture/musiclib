//! Safe Rust bindings for the parts of TagLib this app uses.
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub use ffi::{Audio, Field, FieldChange, FlacInfo, NewPicture, Picture};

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

    unsafe extern "C++" {
        include!("taglib/src/shim.h");

        fn version() -> String;
        fn read_flac(path: &[u8]) -> Result<FlacInfo>;
        fn write_flac(path: &[u8], changes: &[FieldChange]) -> Result<()>;
        fn picture_data(path: &[u8], index: usize) -> Result<Vec<u8>>;
        fn picture_block(path: &[u8], index: usize) -> Result<Vec<u8>>;
        fn add_pictures(path: &[u8], pictures: &[NewPicture]) -> Result<()>;
        fn remove_pictures(path: &[u8]) -> Result<()>;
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
/// the comments. A file without pictures is left untouched.
///
/// # Errors
///
/// Fails if `path` contains a NUL byte or is not a readable FLAC file, or if
/// saving fails.
pub fn remove_pictures(path: &Path) -> Result<(), cxx::Exception> {
    ffi::remove_pictures(path.as_os_str().as_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn links_taglib_2() {
        let version = super::version();
        assert!(version.starts_with("2."), "{version}");
    }
}
