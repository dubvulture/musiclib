//! Mirror targets: each a folder in the mirrors folder, with a manifest,
//! `.musiclib.toml`, naming it and holding its encoder settings.
//!
//! The manifest lives with the files it describes, so a mirrors folder
//! carried to another install, or restored from a backup, keeps its settings.
//! A folder without one is "unmanaged": it may hold a mirror whose manifest
//! was lost, and adopting it means choosing its settings again. Its files are
//! kept where their sync tags match those settings.
//!
//! Settings are chosen from presets: ones the PEAQ and ViSQOL comparisons
//! tested (see docs/PLAN.md, 4.5). A
//! manifest edited by hand to other settings keeps them until a preset is
//! chosen. TODO: a page to add and edit presets.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};

use crate::mirror::Profile;
use crate::{AppError, AppState, Notice, count, db, page, sync};

/// The manifest's file name, in each target's folder.
pub const MANIFEST: &str = ".musiclib.toml";

// ==============================================================================
// Presets
// ==============================================================================

/// A named set of encoder settings offered on the targets page.
pub struct Preset {
    /// The form value naming it.
    pub id: &'static str,
    pub label: &'static str,
    encoder: &'static str,
    args: &'static [&'static str],
    extension: &'static str,
}

impl Preset {
    pub fn profile(&self) -> Profile {
        Profile {
            encoder: self.encoder.to_owned(),
            args: self.args.iter().map(|&arg| arg.to_owned()).collect(),
            extension: self.extension.to_owned(),
            gain: Some(HEADROOM_DB),
        }
    }
}

/// The cut every preset makes before encoding, against clipping: see
/// `Profile::gain`. 1 dB covers the overshoot of most loud masters.
pub const HEADROOM_DB: i32 = -1;

/// The presets, the default first. The AAC ones keep the full 20 kHz band,
/// which `fdkaac` cuts lower unless told, and write gapless info both ways
/// (see docs/PLAN.md, 4.5). The Opus ones are VBR, `opusenc`'s default, at
/// its default complexity, 10; Ogg Opus is gapless by design. They are
/// smaller for the same scores, but not every player reads Opus.
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "aac-vbr5",
        label: "AAC, VBR 5 (~210 kbps)",
        encoder: "fdkaac",
        args: &["-m", "5", "-w", "20000", "-G", "2"],
        extension: "m4a",
    },
    Preset {
        id: "aac-cbr256",
        label: "AAC, 256 kbps",
        encoder: "fdkaac",
        args: &["-b", "256", "-w", "20000", "-G", "2"],
        extension: "m4a",
    },
    Preset {
        id: "aac-cbr320",
        label: "AAC, 320 kbps",
        encoder: "fdkaac",
        args: &["-b", "320", "-w", "20000", "-G", "2"],
        extension: "m4a",
    },
    Preset {
        id: "opus-160",
        label: "Opus, VBR ~160 kbps",
        encoder: "opusenc",
        args: &["--bitrate", "160"],
        extension: "opus",
    },
    Preset {
        id: "opus-192",
        label: "Opus, VBR ~192 kbps",
        encoder: "opusenc",
        args: &["--bitrate", "192"],
        extension: "opus",
    },
];

fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

// ==============================================================================
// Manifests
// ==============================================================================

/// A target's manifest.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Always 1, the only version so far.
    pub version: u32,
    /// The name shown in the app.
    pub name: String,
    /// The settings new files are encoded with.
    pub profile: Profile,
    /// Earlier settings, by profile hash, so every sync tag in the folder
    /// names readable settings. A sync prunes those no file uses any more.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub history: BTreeMap<String, Profile>,
}

impl Manifest {
    pub(crate) fn new(name: String, profile: Profile) -> Self {
        Self {
            version: 1,
            name,
            profile,
            history: BTreeMap::new(),
        }
    }

    /// Makes `profile` the settings for new files, keeping the old ones in
    /// the history until no file uses them.
    pub(crate) fn set_profile(&mut self, profile: Profile) {
        if profile == self.profile {
            return;
        }
        let old = std::mem::replace(&mut self.profile, profile);
        self.history.insert(old.hash(), old);
        // Settings chosen again are current, no longer history.
        self.history.remove(&self.profile.hash());
    }
}

pub(crate) fn read_manifest(folder: &Path) -> anyhow::Result<Manifest> {
    let text = fs::read_to_string(folder.join(MANIFEST)).context("read the manifest")?;
    let manifest: Manifest = toml::from_str(&text).context("parse the manifest")?;
    ensure!(
        manifest.version == 1,
        "the manifest is version {}, which this app does not know",
        manifest.version
    );
    // Targets made before presets had a gain get it, so their next sync
    // re-encodes every file with the headroom. The old settings go to the
    // history, as for any change; the manifest on disk follows at its next
    // write, and until then each read upgrades it the same way.
    let mut manifest = manifest;
    if manifest.profile.gain.is_none() {
        let upgraded = Profile {
            gain: Some(HEADROOM_DB),
            ..manifest.profile.clone()
        };
        manifest.set_profile(upgraded);
    }
    Ok(manifest)
}

/// Writes the manifest of the target in `folder` under a hidden name, then
/// renames it into place, so a crash leaves the old manifest or the new one.
pub(crate) fn write_manifest(folder: &Path, manifest: &Manifest) -> anyhow::Result<()> {
    let text = toml::to_string(manifest).context("serialize the manifest")?;
    let partial = folder.join(format!("{MANIFEST}.writing"));
    let written = fs::write(&partial, text)
        .and_then(|()| File::open(&partial)?.sync_all())
        .and_then(|()| fs::rename(&partial, folder.join(MANIFEST)))
        .and_then(|()| File::open(folder)?.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written.with_context(|| format!("write the manifest in {}", folder.display()))
}

// ==============================================================================
// Discovery
// ==============================================================================

/// A folder in the mirrors folder, by what its manifest says.
#[derive(Debug, PartialEq)]
pub enum Folder {
    Target {
        folder: String,
        manifest: Manifest,
    },
    Unmanaged {
        folder: String,
    },
    /// A manifest that cannot be read: shown, never synced or overwritten.
    Broken {
        folder: String,
        error: String,
    },
}

/// Every folder in `mirrors`, by name. Files and NAS or OS litter (hidden
/// folders, Synology's `@eaDir`) are left out, as is a folder whose name is
/// not UTF-8, which the forms could not name.
pub fn discover(mirrors: &Path) -> anyhow::Result<Vec<Folder>> {
    let entries = fs::read_dir(mirrors).with_context(|| format!("list {}", mirrors.display()))?;
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", mirrors.display()))?;
        let kind = entry.file_type().context("stat a folder entry")?;
        let Ok(folder) = entry.file_name().into_string() else {
            continue;
        };
        if !kind.is_dir() || crate::scan::is_litter(folder.as_ref()) {
            continue;
        }
        let path = entry.path();
        folders.push(if !path.join(MANIFEST).exists() {
            Folder::Unmanaged { folder }
        } else {
            match read_manifest(&path) {
                Ok(manifest) => Folder::Target { folder, manifest },
                Err(error) => Folder::Broken {
                    folder,
                    error: format!("{error:#}"),
                },
            }
        });
    }
    let name = |folder: &Folder| match folder {
        Folder::Target { folder, .. }
        | Folder::Unmanaged { folder }
        | Folder::Broken { folder, .. } => folder.clone(),
    };
    folders.sort_by_key(name);
    Ok(folders)
}

/// Checks that `folder` can name a new folder in the mirrors folder: one path
/// segment, which discovery would not take for litter.
pub(crate) fn check_folder_name(folder: &str) -> anyhow::Result<()> {
    ensure!(!folder.is_empty(), "the folder name is empty");
    ensure!(
        !folder.contains(['/', '\0']),
        "the folder name holds a / or a NUL"
    );
    ensure!(
        !crate::scan::is_litter(folder.as_ref()),
        "the folder name starts with . or @, which marks hidden folders"
    );
    Ok(())
}

// ==============================================================================
// The targets page
// ==============================================================================

#[derive(Template)]
#[template(path = "targets.html")]
struct TargetsPage {
    mirrors: String,
    /// Why the mirrors folder could not be listed, if it could not.
    error: Option<String>,
    folders: Vec<Folder>,
    /// Each target's status, by folder.
    statuses: HashMap<String, Status>,
    presets: &'static [Preset],
}

impl TargetsPage {
    /// How many folders are of `kind`: "target", "unmanaged" or "broken".
    fn count(&self, kind: &str) -> usize {
        (self.folders.iter())
            .filter(|folder| match folder {
                Folder::Target { .. } => kind == "target",
                Folder::Unmanaged { .. } => kind == "unmanaged",
                Folder::Broken { .. } => kind == "broken",
            })
            .count()
    }

    /// Whether the target in `folder` needs no sync.
    fn in_sync(&self, folder: &str) -> bool {
        self.statuses
            .get(folder)
            .is_some_and(|status| status.in_sync)
    }

    /// The preset `profile` is, if any.
    fn preset_of(&self, profile: &Profile) -> Option<&'static str> {
        PRESETS
            .iter()
            .find(|preset| preset.profile() == *profile)
            .map(|preset| preset.id)
    }
}

/// What a sync of a target would do now, as its page shows it.
struct Status {
    in_sync: bool,
    text: String,
}

/// Whether any target needs a sync, or its status is unknown: the sidebar's
/// mark on Mirrors.
pub(crate) fn any_to_sync(db: &db::Db, library: &Path, mirrors: &Path) -> anyhow::Result<bool> {
    Ok(discover(mirrors)?.iter().any(|entry| match entry {
        Folder::Target { folder, manifest } => {
            !status(db, library, &mirrors.join(folder), &manifest.profile).in_sync
        }
        _ => false,
    }))
}

/// The status of the target in `target`, from the plan its sync would run.
///
/// shortcut: plans every target on each visit, reading its whole folder;
/// keep the last plan per target if the page gets slow on the NAS.
fn status(db: &db::Db, library: &Path, target: &Path, profile: &Profile) -> Status {
    let plan = match sync::plan(db, library, target, profile) {
        Ok(plan) => plan,
        Err(error) => {
            return Status {
                in_sync: false,
                text: format!("Status unknown: {error:#}"),
            };
        }
    };
    if plan.is_done() && plan.orphans.is_empty() {
        return Status {
            in_sync: true,
            text: format!("In sync · {}", count(plan.in_sync, "file")),
        };
    }
    let parts: Vec<String> = [
        (plan.encode.len(), "to encode"),
        (plan.retag.len(), "to retag"),
        (plan.moves.len(), "to move"),
        (plan.covers.len(), "folder.jpg to copy"),
        (plan.leftovers.len(), "left by an interrupted sync"),
        (plan.orphans.len(), "with no FLAC"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    Status {
        in_sync: false,
        text: parts.join(", "),
    }
}

pub async fn view(State(state): State<AppState>) -> Result<Response, AppError> {
    let (db, library, mirrors) = (
        state.db.clone(),
        state.library_dir.clone(),
        state.mirrors_dir.clone(),
    );
    let listed = tokio::task::spawn_blocking(move || {
        let folders = discover(&mirrors)?;
        let statuses = (folders.iter())
            .filter_map(|entry| match entry {
                Folder::Target { folder, manifest } => {
                    let status = status(&db, &library, &mirrors.join(folder), &manifest.profile);
                    Some((folder.clone(), status))
                }
                _ => None,
            })
            .collect();
        anyhow::Ok((folders, statuses))
    })
    .await?;
    let (folders, statuses, error) = match listed {
        Ok((folders, statuses)) => (folders, statuses, None),
        Err(error) => (Vec::new(), HashMap::new(), Some(format!("{error:#}"))),
    };
    Ok(page(TargetsPage {
        mirrors: state.mirrors_dir.display().to_string(),
        error,
        folders,
        statuses,
        presets: PRESETS,
    }))
}

#[derive(Deserialize)]
pub struct TargetForm {
    folder: String,
    name: String,
    /// A preset's id, or empty to keep a hand-edited profile.
    preset: String,
}

/// Creates a target in a new folder.
pub async fn create(
    State(state): State<AppState>,
    Form(form): Form<TargetForm>,
) -> Result<Response, AppError> {
    save(state, form, true).await
}

/// Adopts an unmanaged folder, or changes a target's name or settings.
pub async fn update(
    State(state): State<AppState>,
    Form(form): Form<TargetForm>,
) -> Result<Response, AppError> {
    save(state, form, false).await
}

async fn save(state: AppState, form: TargetForm, new: bool) -> Result<Response, AppError> {
    let mirrors = state.mirrors_dir.clone();
    let saved = tokio::task::spawn_blocking(move || save_target(&mirrors, form, new)).await?;
    Ok(match saved {
        Ok(()) => Redirect::to("/targets").into_response(),
        Err(error) => {
            let notice = Notice {
                title: "Not saved",
                lines: vec![format!("{error:#}")],
                undo: None,
                links: vec![("/targets".to_owned(), "Mirrors".to_owned())],
            };
            (StatusCode::BAD_REQUEST, page(notice)).into_response()
        }
    })
}

fn save_target(mirrors: &Path, form: TargetForm, new: bool) -> anyhow::Result<()> {
    let folder = form.folder.trim();
    let name = form.name.trim();
    ensure!(!name.is_empty(), "the name is empty");
    let chosen = match form.preset.as_str() {
        "" => None,
        id => Some(preset(id).with_context(|| format!("no preset is called {id:?}"))?),
    };
    check_folder_name(folder)?;
    let path: PathBuf = mirrors.join(folder);

    if new {
        let chosen = chosen.context("choose the settings")?;
        ensure!(
            mirrors.is_dir(),
            "the mirrors folder {} is missing",
            mirrors.display()
        );
        // `create_dir` fails on an existing folder: a new target never takes
        // over files already there.
        fs::create_dir(&path).with_context(|| format!("create the folder {folder}"))?;
        return write_manifest(&path, &Manifest::new(name.to_owned(), chosen.profile()));
    }

    ensure!(
        path.is_dir(),
        "there is no folder {folder} in the mirrors folder"
    );
    let manifest = if path.join(MANIFEST).exists() {
        // A manifest that does not read is not overwritten: it may hold a
        // history the files still need.
        let mut manifest = read_manifest(&path).with_context(|| format!("read {folder}"))?;
        manifest.name = name.to_owned();
        if let Some(chosen) = chosen {
            manifest.set_profile(chosen.profile());
        }
        manifest
    } else {
        let Some(chosen) = chosen else {
            bail!("choose the settings");
        };
        Manifest::new(name.to_owned(), chosen.profile())
    };
    write_manifest(&path, &manifest)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;
    use crate::test_support::{PASSWORD, encode, request, scratch, state};

    fn manifest(name: &str, preset: usize) -> Manifest {
        Manifest::new(name.to_owned(), PRESETS[preset].profile())
    }

    #[test]
    fn a_manifest_without_gain_gains_the_headroom() {
        let folder = scratch("targets", "headroom");
        let old = Profile {
            gain: None,
            ..PRESETS[0].profile()
        };
        let text =
            toml::to_string(&Manifest::new("Phone".to_owned(), old.clone())).expect("serializes");
        assert!(!text.contains("gain"), "{text}");
        fs::write(folder.join(MANIFEST), text).expect("writable");

        let manifest = read_manifest(&folder).expect("readable");
        assert_eq!(manifest.profile, PRESETS[0].profile());
        assert_eq!(manifest.profile.gain, Some(HEADROOM_DB));
        // The old settings stay readable, under the hash their files name.
        assert_eq!(manifest.history.get(&old.hash()), Some(&old));
    }

    #[test]
    fn manifests_round_trip_through_toml() {
        let folder = scratch("targets", "round-trip");
        let mut written = manifest("AAC for phone", 0);
        written.set_profile(PRESETS[1].profile());
        write_manifest(&folder, &written).expect("write succeeds");
        assert_eq!(read_manifest(&folder).expect("read succeeds"), written);
        let text = fs::read_to_string(folder.join(MANIFEST)).expect("manifest reads");
        assert!(
            text.starts_with("version = 1\nname = \"AAC for phone\"\n"),
            "{text}"
        );
        assert!(
            text.contains(&format!("[history.{}]", PRESETS[0].profile().hash())),
            "{text}"
        );
    }

    #[test]
    fn a_changed_profile_goes_to_the_history_until_chosen_again() {
        let mut manifest = manifest("Phone", 0);
        manifest.set_profile(PRESETS[0].profile());
        assert!(
            manifest.history.is_empty(),
            "the same settings change nothing"
        );

        manifest.set_profile(PRESETS[1].profile());
        manifest.set_profile(PRESETS[2].profile());
        let hashes: Vec<String> = [0, 1].map(|i| PRESETS[i].profile().hash()).into();
        let mut expected = hashes.clone();
        expected.sort();
        assert_eq!(
            manifest.history.keys().cloned().collect::<Vec<_>>(),
            expected
        );

        manifest.set_profile(PRESETS[0].profile());
        assert_eq!(manifest.profile, PRESETS[0].profile());
        let history: Vec<_> = manifest.history.keys().cloned().collect();
        let mut expected = vec![hashes[1].clone(), PRESETS[2].profile().hash()];
        expected.sort();
        assert_eq!(history, expected);
    }

    #[test]
    fn discovery_sorts_folders_by_their_manifest() {
        let mirrors = scratch("targets", "discover");
        for folder in ["phone", "old", "broken", "@eaDir", ".hidden"] {
            fs::create_dir(mirrors.join(folder)).expect("scratch is writable");
        }
        fs::write(mirrors.join("notes.txt"), "a file").expect("scratch is writable");
        write_manifest(&mirrors.join("phone"), &manifest("Phone", 0)).expect("write succeeds");
        fs::write(mirrors.join("broken").join(MANIFEST), "version = ").expect("writable");

        let folders = discover(&mirrors).expect("mirrors list");
        assert_eq!(folders.len(), 3, "{folders:?}");
        assert!(matches!(&folders[0], Folder::Broken { folder, .. } if folder == "broken"));
        assert_eq!(
            folders[1],
            Folder::Unmanaged {
                folder: "old".to_owned()
            }
        );
        assert_eq!(
            folders[2],
            Folder::Target {
                folder: "phone".to_owned(),
                manifest: manifest("Phone", 0)
            }
        );
    }

    #[test]
    fn folder_names_are_one_visible_segment() {
        for good in ["aac", "AAC for phone", "è"] {
            assert!(check_folder_name(good).is_ok(), "{good}");
        }
        for bad in ["", "a/b", "..", ".aac", "@eaDir", "a\0b"] {
            assert!(check_folder_name(bad).is_err(), "{bad:?}");
        }
    }

    fn form(folder: &str, name: &str, preset: &str) -> String {
        format!(
            "folder={}&name={}&preset={}",
            encode(folder),
            encode(name),
            encode(preset)
        )
    }

    #[tokio::test]
    async fn targets_are_created_adopted_and_edited_from_the_page() {
        let mut state = state(PASSWORD);
        state.mirrors_dir = scratch("targets", "page");
        let mirrors = state.mirrors_dir.clone();
        fs::create_dir(mirrors.join("old")).expect("scratch is writable");

        let (status, page) = request(&state, "GET", "/targets", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("old"), "the unmanaged folder is listed");

        // Created in a new folder.
        let (status, _) = request(
            &state,
            "POST",
            "/targets/new",
            &form("aac", "Phone", "aac-vbr5"),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            read_manifest(&mirrors.join("aac")).expect("reads"),
            manifest("Phone", 0)
        );

        // Never over an existing folder, managed or not.
        for folder in ["aac", "old"] {
            let (status, page) = request(
                &state,
                "POST",
                "/targets/new",
                &form(folder, "X", "aac-vbr5"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{folder}");
            assert!(page.contains("create the folder"), "{page}");
        }

        // Adopted, then edited: renamed and given other settings.
        let (status, _) = request(
            &state,
            "POST",
            "/targets/save",
            &form("old", "Car", "aac-cbr320"),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            read_manifest(&mirrors.join("old")).expect("reads"),
            manifest("Car", 2)
        );
        let (status, _) = request(
            &state,
            "POST",
            "/targets/save",
            &form("aac", "Phone 2", "aac-cbr256"),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let mut expected = manifest("Phone 2", 0);
        expected.set_profile(PRESETS[1].profile());
        assert_eq!(
            read_manifest(&mirrors.join("aac")).expect("reads"),
            expected
        );

        // A hand-edited profile is kept when no preset is chosen.
        let mut custom = manifest("Custom", 0);
        custom.profile.args = vec!["-m".to_owned(), "4".to_owned()];
        write_manifest(&mirrors.join("aac"), &custom).expect("write succeeds");
        let (status, _) = request(
            &state,
            "POST",
            "/targets/save",
            &form("aac", "Custom 2", ""),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        custom.name = "Custom 2".to_owned();
        assert_eq!(read_manifest(&mirrors.join("aac")).expect("reads"), custom);

        // Refused: no such folder, no settings for an adoption, a path.
        fs::create_dir(mirrors.join("new")).expect("scratch is writable");
        for (body, why) in [
            (form("missing", "X", "aac-vbr5"), "there is no folder"),
            (form("new", "X", ""), "choose the settings"),
            (form("../x", "X", "aac-vbr5"), "holds a /"),
            (form("aac", " ", "aac-vbr5"), "the name is empty"),
            (form("aac", "X", "mp3"), "no preset"),
        ] {
            let (status, page) = request(&state, "POST", "/targets/save", &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(page.contains(why), "{body}: {page}");
        }
        assert!(!mirrors.join("new").join(MANIFEST).exists());
    }
}
