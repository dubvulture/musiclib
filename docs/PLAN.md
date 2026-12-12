# musiclib — Plan

**Status:** final (2026-12-04). Not started; execution begins only on an explicit go.

## 1. Goal

A self-hosted web app, run on an amd64 NAS via docker compose, that:
1. Indexes a **FLAC reference library** and lets one admin clean up its metadata.
2. Enforces a folder/file layout derived from the tags.
3. Keeps one or more **transcoded mirrors** (AAC via `fdkaac`, or Opus via `opusenc`) in sync with it, at the same relative paths.

Constraints for now:
- `~/Data/Musica` (AAC) is the only data source, and it is **read-only**.
- Nothing is written outside the project directory.
- One artist's files are ignored for now.

## 2. Source data (`~/Data/Musica`)

- **Size:** 86 artists, 241 albums, 2975 `.m4a`, 19 GB.
- **Layout:** `Artist/YYYY - Album/NN - Title.m4a`. Exceptions:
  - `Disc N/` and `Disc N - Subtitle/` subfolders;
  - grouping dirs holding several releases;
  - dir names drifting from tags;
  - 19 albums without `folder.jpg` at album level.
- **Tag problems:**
  - `albumartist` missing on 29% of tracks, `disc` on 30%.
  - Track totals are `0`.
  - About 130 freeform keys with spelling variants across files (`LABEL`/`Label`, two MusicBrainz ID spellings, …).
  - Ripper junk: AccurateRip, CTDB, `DISCOGS_*`.
  - Malformed values (`2017\r2017`).
  - Album fields inconsistent across tracks.
  - Embedded art in 51 files.

## 3. Stack

| Layer | Choice |
|---|---|
| Language | Rust 2024. Cargo workspace: `crates/taglib` + the app crate. |
| Web | `axum` 0.8 + `tokio`; static files via `tower-http`. Blocking work runs in `spawn_blocking`. |
| Tags | TagLib 2 (C++) via our own `cxx` bridge (3.1). |
| DB | SQLite via `rusqlite` (bundled), WAL. |
| Templates | `askama`. |
| Interactivity | `htmx` 4, vendored. No Node. The phone menu is a popover: no script. |
| Styling | One hand-written stylesheet, `static/app.css`; no framework. Geist and Geist Mono, vendored. |
| Auth | Signed cookie (`axum-extra` `SignedCookieJar`), key derived from `SECRET_KEY` + `ADMIN_PASSWORD`. No session store. |
| Jobs | In-memory queue, tokio workers limited by `WORKERS` (default = CPU cores − 1). |
| Transcode | `flac -dc` piped into `fdkaac` or `opusenc`, through `sox` for the 1 dB headroom cut, for sources above 16 bits, and for resampling to 48 kHz (above it for AAC, at any other rate for Opus). |
| UI | English. |
| Repo | Local git, test data in Git LFS. Ignored: `data/`, `target/`, `.scratch/`, `testdata-albums.txt`. |
| Dev only | Python + `mutagen` via `uv`, for test data. Caches go to `.scratch/`. |

Rejected:
- Python and Go: measured 52–76 MB and 39 MB RSS, vs 11 MB for Rust.
- `lofty`: hides freeform tags.
- The TagLib C API: hides some MP4 atoms.
- AAC encoders other than FDK: Apple's ranks best in listening tests but needs macOS or Windows; `ffmpeg`'s own ranks below FDK, and Alpine's `ffmpeg` lacks `libfdk_aac`.
- `ffmpeg` as the FLAC decoder: it does not check the audio MD5, and its WAV output is 16-bit unless told otherwise.

### 3.1 TagLib wrapper

- **Linking:** C++ shim + `cxx` bridge, linked dynamically to the system TagLib via `pkg-config`: 2.2.1 in the image (Alpine 3.25). The tests also pass on 2.0.2 and 2.3.2.
- **FLAC:** all Xiph comment fields (multi-valued); pictures, in PICTURE blocks or in the comments (list, extract, remove); STREAMINFO MD5 (`FLAC::Properties::signature()`).
- **MP4 (step 9, with the mirrors that need it):** item map with exact atom names, freeform included. A write changes only the items it names, so the encoder's gapless info stays: `iTunSMPB` is an item, and TagLib leaves the edit list alone. No picture handling: mirror files are encoded from plain audio and never hold art.
- **Rules:** each call opens, works and closes; no TagLib object crosses threads. Strings are UTF-8. Errors come back as `Result`.
- **Key case (accepted):** TagLib upper-cases Vorbis comment keys when it reads a file and keeps fields in a map sorted by key. So `Label` reads as `LABEL`, and the first write stores every key upper-case, in key order; values are never changed. The Vorbis spec makes keys case-insensitive, so nothing is lost but the original case and field order. Case-only variants (`LABEL`/`Label`) merge into one key; spelling variants stay distinct.
- **Comment art (accepted):** TagLib reads `METADATA_BLOCK_PICTURE` and `COVERART` comments as pictures, not fields, and every save writes them back as `METADATA_BLOCK_PICTURE`. So a write re-encodes `COVERART` (type "other", MIME `image/`) with the same image bytes. It lasts only until the art is extracted and stripped.
- **Licence:** TagLib is LGPL/MPL, linked dynamically, for private use.
- **Fidelity gate:**
  1. Every (file, key, value) that `mutagen` sees in the test data reads back with the same values, in the same order within each key, comparing keys case-insensitively. Comment art reads back as pictures.
  2. Changing one field and saving leaves everything else untouched, pictures included.
  3. The audio MD5 is unchanged.

## 4. Design

1. **Truth lives in files.**
   - **FLAC tags:** the metadata. Per-album flags also live in tags, e.g. `RELEASETYPE=single`.
   - **Each mirror:** its manifest (4.4) and a per-file sync tag (4.6).
   - **SQLite:** only a rebuildable index plus the undo journal (schema: 4.10). Losing `./data` loses only undo.
2. **Undo journal.** Every tag write and file move records its old values/paths, so every batch can be undone.
   - **Writes name files, not albums.** A tag write or file move sends the paths of the files its page showed, never an album id: album ids are renumbered by every scan. Before writing, the server checks that each file still has the size and mtime the page was built from; if one changed, it reports a conflict and writes nothing.
3. **Canonical fields.**
   - title, artist, album, albumartist, date, originaldate, tracknumber/total, discnumber/total, discsubtitle, genre, composer, label, catalognumber, barcode, isrc, MusicBrainz IDs, lyrics, comment, compilation, releasetype, sort fields.
   - Each maps to a Vorbis key and an MP4 atom.
   - Unknown keys are kept and shown as "extra".
   - Mirrors carry the canonical fields only; extras are left out. A field with several values is joined into one MP4 value, `A; B`, as many players show only the first; MusicBrainz IDs stay lists, as only taggers read them.
4. **Targets.**
   - A target is a name + a mirror root + an encoder profile, stored in `<mirror root>/.musiclib.toml`:

     ```toml
     version = 1
     name = "AAC for phone"
     [profile]
     encoder = "fdkaac"
     args = ["-m", "5", "-w", "20000", "-G", "2"]
     extension = "m4a"

     [history."<older profile hash>"]   # older settings still used by some files
     encoder = "fdkaac"
     args = ["-m", "4"]
     extension = "m4a"
     ```

   - The settings UI writes the manifest atomically (temp file + rename). The app finds targets by scanning `/mirrors/*/.musiclib.toml`.
   - The settings page offers presets only: settings the comparisons tested (AAC VBR 5, CBR 256, CBR 320, each with `-w 20000 -G 2`; Opus VBR 160 and 192 kbps). A manifest edited by hand keeps its settings until a preset is chosen.
   - A new target gets a new folder, never an existing one. Its folder name is entered apart from its name: the name can change later, the folder cannot.
   - The mirrors folder comes from `MIRRORS_DIR` (default `/mirrors`); a manifest of an unknown version, or one that does not parse, is listed and left alone.
   - Targets sync independently. A profile change re-encodes that target.
   - **History:** every profile hash in a sync tag (4.6) resolves to readable settings, either `[profile]` or a `[history]` entry. This shows how each file was made, even mid-re-encode. An entry is pruned once no file uses it.
   - **Unmanaged mirrors:** a `/mirrors` folder without a manifest is listed as "unmanaged". Re-adopting it means entering its settings again. Files whose sync tags match are kept, not re-encoded.
5. **Encoder profiles.**
   - A profile = encoder + args + extension + container tag writer.
   - First profile, `fdkaac` VBR 5 with a 20 kHz bandwidth (about 210 kbps):

     ```
     flac -dc in.flac | fdkaac -m 5 -w 20000 -G 2 --ignorelength -o out.m4a -
     ```

   - Gapless playback: the encoder adds silence before and after the audio (about 50 ms in all). `-G 2` records it both as `iTunSMPB`, which Apple's and Android's players read, and as an MP4 edit list, which `ffmpeg`-based players and browsers read, so every player trims it.
   - `flac` checks the audio MD5 while decoding and exits non-zero on a mismatch: the encode fails and its output is deleted.
   - Headroom: every preset turns the audio down 1 dB in `sox` before encoding (`gain -1`), as loud masters overshoot full scale once encoded and clip in players that decode in fixed point. It is the profile's `gain`; a manifest from before it is upgraded when read, so its next sync re-encodes every file.
   - Hi-res sources: above 48 kHz or 16 bits, `sox` sits in between. It resamples to 48 kHz (`rate -v 48k`, only above 48 kHz) and dithers to 16 bits, the only sample size `libfdk-aac` takes:

     ```
     flac -dc in.flac | sox -t wav - -t wav -b 16 - rate -v 48k | fdkaac -m 5 -w 20000 -G 2 --ignorelength -o out.m4a -
     ```

   - Opus: `opusenc --bitrate 160` or `192` (VBR, complexity 10), fed 48 kHz by `sox`, as Opus codes at no other rate. Ogg Opus is gapless by design: its header holds the encoder delay, and the last page's position the length.

     ```
     flac -dc in.flac | sox -t wav - -t wav -b 16 - gain -1 rate -v 48k | opusenc --bitrate 160 --quiet --ignorelength - out.opus
     ```

   - Opus files carry the canonical fields as Vorbis comments under their written keys, and the sync tag as `MUSICLIB_SYNC`. A target switched between formats encodes every file anew; the old files are orphans, listed for deletion.
   - Later profiles (MP3) add one profile + one tag writer each.
6. **Sync state.**
   - Each output carries `MUSICLIB_SYNC = v1;audio=<FLAC MD5>;tags=<tags hash>;profile=<profile hash>`.
   - The tags hash covers the tags written to the output, so a change to the field ⇄ atom mapping retags every output too. The profile hash covers encoder, args and extension. Both are the first 64 bits of a SHA-256.
   - A tag this app does not write (another version, missing parts) counts as unknown: the output is re-encoded.

   | Changed | Action |
   |---|---|
   | FLAC audio | re-encode |
   | Profile | re-encode (whole target) |
   | Tags only | retag the output, through a copy renamed into place |
   | FLAC path | move the output: one elsewhere made from the same audio and profile |
   | Output without FLAC | orphan; delete only after confirmation |

   - A sync run is idempotent. After a restart, rerunning it resumes where it stopped.
7. **Covers: `folder.jpg` only.**
   - In each folder holding tracks, in the library and in every mirror: the album folder, or each `Disc N` folder of a multi-disc album. The root of a multi-disc album needs none.
   - Never embedded in outputs.
   - Problems view fixes:
     - A disc folder without `folder.jpg`: copy it from the album root, if that has one.
     - Embedded FLAC art (PICTURE blocks, or base64 `METADATA_BLOCK_PICTURE`/`COVERART` comments): extract it to `folder.jpg` if missing, then strip it.
8. **Path layout** (FLAC library; mirrors follow):

   ```
   {albumartist}/{year} - {album}/[Disc {discnumber}[ - {discsubtitle}]/]{tracknumber:02} - {title}.flac
   ```

   - `{year}` = the year of `originaldate`, else of `date`.
   - The disc level appears only when `disctotal > 1`; the subtitle is added when `DISCSUBTITLE` is set.
   - Singles (`RELEASETYPE=single`) keep their path; only their tags are fixed. EPs follow the layout.
   - Illegal characters: `:` → `;`, `/` → `-`, drop `\ ? * " < > |`, trim a trailing dot or space.
   - Safety:
     - Preview → confirm → run, with undo.
     - Albums with missing or inconsistent required fields are blocked until fixed.
     - Collisions are checked before any move.
     - Non-audio files move with the album; empty dirs are removed.
9. **Auth.**
   - `ADMIN_PASSWORD` and `SECRET_KEY` come from `.env`.
   - Every route except `/login` requires the signed cookie.
   - The cookie is signed with a key derived from `SECRET_KEY` + `ADMIN_PASSWORD`, so changing the password logs out every device. The signed value carries its own expiry: 30 days. Flags: `HttpOnly`, `SameSite=Strict`.
   - No server-side revocation: logout clears only the current browser's cookie.
   - No HTTPS in the app: LAN only, or behind the NAS reverse proxy.
10. **Database schema** (`/data/index.db`).

    ```sql
    -- Index: rebuildable by a rescan
    CREATE TABLE files (                  -- FLAC files only
      id          INTEGER PRIMARY KEY,
      path        TEXT NOT NULL UNIQUE,   -- relative to /library
      size        INTEGER NOT NULL,       -- size + mtime: re-read tags only if changed
      mtime       INTEGER NOT NULL,       -- nanoseconds since the Unix epoch
      audio_md5   BLOB,                   -- STREAMINFO MD5, feeds MUSICLIB_SYNC
      sample_rate INTEGER, bits INTEGER, channels INTEGER, duration_ms INTEGER,
      pictures    INTEGER NOT NULL,       -- embedded pictures, in PICTURE blocks or comments
      album_id    INTEGER REFERENCES albums(id)
    );
    CREATE TABLE tags (                   -- Vorbis comments: one row per value, key upper-cased by TagLib
      file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
      key     TEXT NOT NULL,
      pos     INTEGER NOT NULL,           -- position in TagLib's field list (keeps multi-value order)
      value   TEXT NOT NULL,
      PRIMARY KEY (file_id, key, pos)
    );
    CREATE TABLE albums (                 -- grouped by tags, recomputed on scan
      id INTEGER PRIMARY KEY,
      albumartist TEXT, album TEXT, year TEXT
    );
    CREATE TABLE dirs (                   -- album and disc folders, for "missing folder.jpg"
      path TEXT PRIMARY KEY,
      has_folder_jpg INTEGER NOT NULL
    );

    -- Undo journal: exists nowhere else
    CREATE TABLE batches (
      id         INTEGER PRIMARY KEY,
      created_at INTEGER NOT NULL,
      summary    TEXT NOT NULL,           -- "Edit tags: 12 files", "Rename album X"
      undone_at  INTEGER
    );
    CREATE TABLE changes (
      batch_id INTEGER NOT NULL REFERENCES batches(id),
      seq      INTEGER NOT NULL,          -- undo replays in reverse order
      kind     TEXT NOT NULL,             -- 'tag' | 'move'
      path     TEXT NOT NULL,
      key      TEXT,                      -- tag: key; old/new = JSON value arrays
      old      TEXT,                      -- move: old/new = paths
      new      TEXT,
      PRIMARY KEY (batch_id, seq)
    );
    ```

    - **Tags as rows:** unknown keys, multi-values and key spelling variants (`MUSICBRAINZ ALBUM ID`/`MUSICBRAINZ_ALBUMID`) stay as TagLib reads them, keys upper-cased (3.1). About 42k rows for the whole library, so search is a plain `LIKE`.
    - **Pictures are not tags:** FLAC PICTURE blocks are binary and separate from the Vorbis comment, and TagLib reads comment art as pictures too (3.1). The index keeps only their count.
    - **Safe undo:** before reverting a change, undo checks that the file still holds `new`. If it doesn't, undo reports a conflict instead of overwriting.
    - **Schema changes:** index tables are dropped and rebuilt by a rescan. Journal tables are migrated. The version lives in `PRAGMA user_version`.
    - **No mirror tables:** a sync plan reads each output's `MUSICLIB_SYNC` tag. If that is too slow on the NAS, add an `outputs` cache table.
    - **Album grouping:** `albumartist` (else `artist`) + `album`. Tracks without `albumartist` (29%) still show in the problems view.

## 5. Work order

Each step ends with its tests passing.

1. **Scaffold.**
   - `git init`, Cargo workspace, `.gitignore`, vendored `htmx`.
   - `src/schema.sql` (4.10).
   - Generate the test data (section 6).
2. **Login + page layout:** signed-cookie login (4.9), base template, htmx wiring.
3. **Browser:** artists → albums → tracks, `folder.jpg` art, search/filter.
4. **TagLib wrapper, FLAC part + field mapping** (Vorbis ⇄ canonical). The fidelity gate must pass. **Review stop.**
5. **Scanner:** incremental by size/mtime. Albums are grouped by tags (4.10), not by directory.
6. **Problems view.** It lists:
   - missing albumartist, disc or track totals;
   - album fields that differ across tracks;
   - malformed dates;
   - key spelling variants;
   - missing `folder.jpg`;
   - embedded art;
   - path ≠ layout.
7. **Tag editor**, Mp3tag-style: multi-select; a field the tracks disagree on starts empty, its values as a hint. An empty box changes nothing; a field's bin removes it. Diff preview → write → undo. Writes name files (4.2).
   - The fields the path layout reads (4.8) can be changed, not removed. Keys other formats leave, useless in FLAC (`ITUNSMPB`), start marked for removal.
8. **Path enforcement:** rename plan → preview → run → undo. Runs name files (4.2). **Review stop.**
9. **Targets:**
   - TagLib wrapper, MP4 part, and the canonical ⇄ MP4 atom mapping, tested on the transcoder's own `.m4a` output.
   - Manifest (with `[history]`) + discovery + unmanaged listing + settings UI.
   - Encoder settings, chosen by PEAQ (advanced model, GstPEAQ) on 13 lossless tracks: classical from Musopen (public domain), rock and electronic from Creative Commons albums on archive.org. Kept in `.scratch/`, never committed.
     - VBR 5 scores near transparent on rock and electronic (worst ODG −0.08) and slightly below on solo piano (−0.25), at about 210 kbps on average. CBR 256 is transparent everywhere (worst −0.03) at 258 kbps; CBR 192 trails VBR 5 on dense material.
     - `fdkaac` low-passes CBR at 17 kHz and VBR 5 at 19.3 kHz unless given `-w`. PEAQ's advanced model does not measure bandwidth, so the cut-off is set by hand.
     - `ffmpeg`'s own AAC at 256 kbps scores below FDK on rock and electronic (−0.14 mean), which the metric can tell apart there; above 192 kbps it cannot rank FDK settings on classical.
     - Opus (libopus VBR) scored by PEAQ and by ViSQOL v3 (audio mode, 30 s from the middle of each track, both sides resampled to 48 kHz). ViSQOL's ceiling is 4.73. PEAQ is known to undervalue Opus.

       | Setting | kbps | PEAQ ODG (mean / worst) | ViSQOL (mean / worst) |
       |---|---|---|---|
       | AAC VBR 4 | 141 | −0.44 / −0.65 | 4.47 / 3.95 |
       | Opus 128 | 130 | −0.37 / −0.59 | 4.66 / 4.56 |
       | Opus 160 | 162 | −0.20 / −0.34 | 4.70 / 4.59 |
       | AAC VBR 5 | 208 | −0.07 / −0.25 | 4.68 / 4.53 |
       | Opus 192 | 194 | −0.08 / −0.17 | 4.70 / 4.60 |

     - Opus 160 and 192 became presets. Opus 192 matches VBR 5 by both metrics at 7% fewer bits; Opus 160 matches it by ViSQOL at 22% fewer, and trails it by PEAQ.
   - fdkaac profile and `MUSICLIB_SYNC`.
   - Sync plan ("X encode, Y retag, Z move, W orphans") → confirm → run, with htmx-polled progress.
     - Planned from the index, so a rescan comes first if files changed outside the app. The run reads each FLAC it encodes or retags afresh.
     - Orphans are listed with a checkbox each; only ticked ones are deleted. Other files in a mirror are left alone.
     - Each library `folder.jpg` is copied with its modification time, so size and time tell a current copy.
     - Encodes run on `WORKERS` threads (default: cores − 1). Hidden files an interrupted run left are removed, and so are folders left empty.
10. **Docker image + compose**, smoke-tested against `./testdata`. README. **Review stop.**
11. **UI overhaul**, from mockups on a design canvas: a sidebar (a drawer on phones), one stylesheet, and pages reworked where they were hard to read: problems by kind, previews grouped by change, paths with the change marked, results as counts.

**Later:**
- Cleanup: saved rules that every run applies, and cleaning values (spaces, duplicates, `2017\r2017`).
- MP3 profiles.
- A page to add and edit encoder presets.
- Removing a target from the targets page. Until then, deleting its `.musiclib.toml` stops syncing it, and the folder shows as unmanaged.
- MusicBrainz lookup.

**Out of scope:**
- Playback.
- Multiple users.
- Filesystem watching and automatic scans, startup included. Only the Rescan button scans; an empty index shows a Rescan prompt.

## 6. Test data

`testdata/make_testdata.py` (dev only) builds `./testdata/flac/` from albums of an AAC library, reading the sources only. For each track:
1. A 5 s clip of silence, with the length, rate and channels of the source's first 5 s. One sample differs per clip, so every audio MD5 differs.
2. `mutagen` copies every MP4 tag to Vorbis comments, freeform keys as-is. A track or disc total of `0` is omitted, as a FLAC rip would. `covr` becomes a FLAC PICTURE block. An unmapped atom stops the script.
3. Names and other text become made-up words, word by word, keeping case, digits and punctuation, in tags and paths alike. Identifiers keep their shape with random characters. Lyrics and Discogs data become placeholders. Pictures and `folder.jpg` become plain-colour images.
4. A JSON manifest of every (file, key, value) is written. It is the fidelity-gate oracle.

So the test data holds no music and no real names, and is committed, through Git LFS. The album list and the seed of the made-up words stay in `testdata-albums.txt`, which is never committed: it names the real albums.

Albums, each modelled on a real one for the case it covers:
- multi-disc;
- disc subtitles;
- a grouping dir holding several releases;
- Various Artists;
- dir artist ≠ album artist;
- malformed date;
- `DISCOGS_*` junk;
- embedded art, no `folder.jpg`, MusicBrainz IDs;
- unicode, inconsistent genre;
- a clean baseline.

## 7. Deployment

Multi-stage Dockerfile, `linux/amd64`:
- **Base:** Alpine 3.25, a stable release with current packages, in a small image. Alpine fixes its community repository, which holds TagLib, `fdkaac` and `sox`, for six months only, so the image moves to each new release. Its C library is musl, whose allocator is slower than glibc's; a scan of a large library has not been timed on it.
- **Builder:** `alpine:3.25` + `build-base`, `pkgconf`, `taglib-dev`, `zlib-dev` and Alpine's `cargo`.
- **Runtime:** `alpine:3.25` + `taglib`, `fdkaac`, `opus-tools`, `flac`, `sox`, `tzdata` and `setpriv`. Its `sox` is the original 14.4.2; the development machine has the `sox_ng` fork.
- **Entrypoint:** a shell script that starts as root, hands `/data` to `PUID`/`PGID` (default 1000), as Docker creates it as root when missing, then drops to them via `setpriv` and execs the app. Neither the contents of `/data` nor the music folders change owner, as linuxserver.io images leave theirs: the NAS sets it, so the mirrors folder must exist before the first start.
- **Time zone:** `TZ`, with `tzdata` in the image, as linuxserver.io images do; the history shows times in it. Without `TZ`, UTC.
- **Distribution:** GitHub Actions tests each push, then builds the image and pushes it to the repository's GHCR package (`latest` for `main`, the version for a `v*` tag); the NAS pulls it. The NAS needs only `compose.yaml`, `.env` and `data/`, and never compiles.
- **Hardening:** every capability dropped but `CHOWN`, `SETUID` and `SETGID`, which the entrypoint needs; `no-new-privileges`; a read-only root with `/tmp` in memory.
- **Network:** LAN only, plain HTTP on port 8080. Access from outside would need HTTPS (the Synology reverse proxy), a `Secure` cookie and login throttling first.
- **CPU:** encodes run at normal priority; `WORKERS` is the only control.

```yaml
services:
  musiclib:
    image: ghcr.io/<account>/musiclib:latest
    platform: linux/amd64
    init: true
    ports: ["8080:8080"]                   # LAN only
    env_file: .env                         # ADMIN_PASSWORD, SECRET_KEY
    environment:
      PUID: 1000                           # owner of the music folders
      PGID: 1000
      TZ: Europe/Rome
      WORKERS: 3
    volumes:
      - /volume1/music/flac:/library       # FLAC reference, read-write
      - /volume1/music/mirrors:/mirrors    # one folder per target, each with .musiclib.toml
      - ./data:/data                       # index.db: index + undo journal
    cap_drop: [ALL]
    cap_add: [CHOWN, SETUID, SETGID]
    security_opt: ["no-new-privileges:true"]
    read_only: true
    tmpfs: [/tmp]
    stop_grace_period: 1m
    restart: unless-stopped
```
