//! Embedded pictures, in PICTURE blocks or in the Vorbis comments:
//! `picture_data` returns exactly the bytes mutagen recorded,
//! `remove_pictures` removes the pictures and nothing else, and
//! `add_pictures` puts back what `picture_block` read.

mod common;

use std::path::Path;

use common::{
    PADDING, PICTURE, VORBIS_COMMENT, clips, copy_clip, damage, fields, manifest, pictures,
    testdata,
};
use sha2::{Digest, Sha256};
use taglib::{NewPicture, add_pictures, picture_block, picture_data, read_flac, remove_pictures};

#[test]
fn every_picture_matches_the_manifest() {
    let mut problems = Vec::new();
    let mut checked = 0;
    for clip in manifest() {
        let relative = clip["path"].as_str().expect("manifest paths are strings");
        let path = testdata().join("flac").join(relative);
        let pictures = clip["pictures"]
            .as_array()
            .expect("manifest pictures are arrays");
        for (index, picture) in pictures.iter().enumerate() {
            match picture_data(&path, index) {
                Ok(bytes) => {
                    let hash: String = Sha256::digest(&bytes)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    if hash != picture["sha256"].as_str().expect("hashes are strings") {
                        problems.push(format!("{relative}: picture {index} differs"));
                    }
                    checked += 1;
                }
                Err(err) => problems.push(format!("{relative}: picture {index}: {err}")),
            }
        }
        if picture_data(&path, pictures.len()).is_ok() {
            problems.push(format!(
                "{relative}: index {} past the last picture",
                pictures.len()
            ));
        }
    }
    assert!(checked > 0, "test data has pictures");
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn removing_pictures_keeps_everything_else() {
    // The comment block's bytes may change, as TagLib rewrites it on save;
    // its contents are compared as fields instead.
    let may_change = [PADDING, VORBIS_COMMENT, PICTURE];
    let mut problems = Vec::new();
    // Every clip, so files without pictures are covered too.
    for (index, clip) in clips().iter().enumerate() {
        let path = copy_clip("remove_pictures", index, clip);
        let before = std::fs::read(&path).expect("copy is readable");
        let fields_before = fields(&path);
        let had_pictures = !read_flac(&path)
            .expect("copy is readable")
            .pictures
            .is_empty();
        let modified = |path: &Path| {
            let metadata = std::fs::metadata(path).expect("copy exists");
            metadata
                .modified()
                .expect("the file system records modification times")
        };
        let modified_before = modified(&path);

        if let Err(err) = remove_pictures(&path) {
            problems.push(format!("{clip}: {err}"));
            continue;
        }
        let pictures_left = read_flac(&path).expect("file is readable").pictures.len();
        if pictures_left != 0 {
            problems.push(format!("{clip}: {pictures_left} pictures left"));
        }
        if fields(&path) != fields_before {
            problems.push(format!("{clip}: fields changed"));
        }
        // Without pictures, saving would only rewrite the file for nothing.
        if !had_pictures && modified(&path) != modified_before {
            problems.push(format!("{clip}: rewritten without pictures to remove"));
        }
        let after = std::fs::read(&path).expect("file is readable");
        if let Some(damage) = damage(&before, &after, &may_change) {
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
fn removed_pictures_come_back_from_their_blocks() {
    let mut checked = 0;
    for (index, clip) in clips().iter().enumerate() {
        let path = copy_clip("add_pictures", index, clip);
        let info = read_flac(&path).expect("copy is readable");
        if info.pictures.is_empty() {
            continue;
        }
        let (pictures_before, fields_before) = (pictures(&path), fields(&path));
        let blocks: Vec<NewPicture> = (info.pictures.iter().enumerate())
            .map(|(index, picture)| NewPicture {
                block: picture_block(&path, index).expect("listed picture is readable"),
                in_comment: picture.in_comment,
            })
            .collect();

        remove_pictures(&path).expect("pictures are removable");
        add_pictures(&path, &blocks).expect("blocks are valid");
        assert_eq!(pictures(&path), pictures_before, "{clip}");
        assert_eq!(fields(&path), fields_before, "{clip}");
        checked += 1;
    }
    assert!(checked > 0, "test data has pictures");
}

#[test]
fn a_bad_block_adds_nothing() {
    let clip = &clips()[0];
    let path = copy_clip("bad_block", 0, clip);
    let before = std::fs::read(&path).expect("copy is readable");
    let bad = NewPicture {
        block: b"not a picture".to_vec(),
        in_comment: false,
    };
    assert!(add_pictures(&path, &[bad]).is_err());
    assert_eq!(std::fs::read(&path).expect("copy is readable"), before);
}

#[test]
fn unreadable_files_are_errors() {
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no such file.flac");
    let not_flac = Path::new(env!("CARGO_TARGET_TMPDIR")).join("not a flac either.flac");
    std::fs::write(&not_flac, "plain text").expect("temporary folder is writable");
    for path in [&missing, &not_flac] {
        assert!(picture_data(path, 0).is_err(), "{}", path.display());
        assert!(picture_block(path, 0).is_err(), "{}", path.display());
        assert!(add_pictures(path, &[]).is_err(), "{}", path.display());
        assert!(remove_pictures(path).is_err(), "{}", path.display());
    }
}

#[test]
fn a_coverart_comment_reads_as_a_picture() {
    // Old rippers stored the cover as base64 in a COVERART comment, with no
    // PICTURE block. Built here from a clip and the first test cover, as no
    // clip stores one.
    let clip = &clips()[0];
    let path = copy_clip("coverart", 0, clip);
    remove_pictures(&path).expect("pictures are removable");
    let cover = (clips().iter())
        .map(|clip| testdata().join("flac").join(clip))
        .find_map(|path| picture_data(&path, 0).ok())
        .expect("test data has pictures");
    let image = Path::new(env!("CARGO_TARGET_TMPDIR")).join("coverart/cover.jpg");
    std::fs::write(&image, &cover).expect("temporary folder is writable");
    let encoded = std::process::Command::new("base64")
        .args(["-w0"])
        .arg(&image)
        .output()
        .expect("base64 runs");
    let tag = format!(
        "COVERART={}",
        String::from_utf8(encoded.stdout).expect("base64 is ASCII")
    );
    let status = std::process::Command::new("metaflac")
        .arg(format!("--set-tag={tag}"))
        .arg("--set-tag=COVERARTMIME=image/jpeg")
        .arg(&path)
        .status()
        .expect("metaflac runs");
    assert!(status.success());

    let info = read_flac(&path).expect("copy is readable");
    assert_eq!(info.pictures.len(), 1, "{:?}", info.pictures);
    assert!(info.pictures[0].in_comment);
    assert_eq!(picture_data(&path, 0).expect("picture is readable"), cover);

    remove_pictures(&path).expect("pictures are removable");
    assert!(
        read_flac(&path)
            .expect("copy is readable")
            .pictures
            .is_empty()
    );
    let left = fields(&path);
    assert!(
        !left.contains_key("COVERART") && !left.contains_key("COVERARTMIME"),
        "{left:?}"
    );
}
