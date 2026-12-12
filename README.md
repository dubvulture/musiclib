> [!NOTE]
> musiclib is written largely with [Claude Code](https://claude.com/claude-code),
> under the author's review, and tested against real FLAC and AAC files.

# musiclib

**Fix a FLAC library's tags, file names and covers from the browser, and
keep AAC or Opus copies of it in sync.**

musiclib runs next to your music, on a home server, and does the chores
a tag editor leaves to you:

- **Preview, then undo.** Every change to the library is shown before it
  is written, and every batch can be undone.
- **No half-written files.** Each write goes to a copy, which must hold
  the same audio as the original before it replaces it.
- **One folder layout, from the tags:**
  `Album Artist/Year - Album/[Disc N/]NN - Title.flac`, with the cover
  in `folder.jpg` rather than embedded in the tracks.
- **Mirrors that keep up.** A mirror is an AAC (FDK AAC) or Opus copy of
  the library, gapless, turned down 1 dB so loud masters do not clip. A sync
  encodes only new or changed audio; tag edits and moves reach the copies
  without encoding again.

> [!WARNING]
> Early: version 0.1. One admin account, home network only: plain HTTP
> and no throttling of failed logins, so never expose it to the internet.
> FLAC libraries and AAC or Opus mirrors only; amd64 images only.

## Usage

Open `http://<host>:8080` and log in.

| Page | What it does |
|---|---|
| **Rescan** | Indexes the library. Nothing else looks for changes on disk. |
| **Problems** | Lists missing fields, album fields that differ across tracks, spelling variants, paths off the layout and missing covers. |
| **Edit tags** | Select tracks of an album, change their tags, preview, write. |
| **Move to layout** | Renames files and folders to the layout. |
| **Clean up tags** | Across the library: moves fields to their canonical keys, fills in track and disc totals, removes the keys you tick. |
| **Fix covers** | Makes each `folder.jpg` from the embedded art, then removes the embedded art. |
| **History** | Undoes any batch. |
| **Mirrors** | Creates a mirror from a preset (AAC VBR 5, 256 or 320 kbps; Opus 160 or 192 kbps), then **Sync…** |

## Install

### Docker

The image is `ghcr.io/dubvulture/musiclib:latest`; each release is also
tagged with its version, such as `0.1.0`.

1. Copy [`compose.example.yaml`](compose.example.yaml) to `compose.yaml`
   and set the music folders, `PUID`/`PGID` and `TZ` in it.
2. Copy [`.env.example`](.env.example) to `.env` and set
   `ADMIN_PASSWORD` and `SECRET_KEY`.
3. Create the mirrors folder, owned by `PUID:PGID`.
4. Start it; run the same to update:

   ```sh
   docker login ghcr.io -u <account>   # once; a classic token with read:packages
   docker compose pull && docker compose up -d
   ```

### From source

Needs TagLib 2.0 or later with its development files, `pkg-config` and a
C++ compiler; mirrors also need `flac`, `sox`, `fdkaac` and `opusenc`
(opus-tools). Run it from
the repository, which holds `static/`:

```sh
cargo build --release && mkdir -p data
ADMIN_PASSWORD=… SECRET_KEY=… LIBRARY_DIR=~/Music/flac \
  MIRRORS_DIR=~/Music/mirrors DATA_DIR=data target/release/musiclib
```

### Settings

| Variable | Default | |
|---|---|---|
| `ADMIN_PASSWORD` | | login password |
| `SECRET_KEY` | | 32+ characters: `openssl rand -hex 32` |
| `LIBRARY_DIR` | `/library` | the FLAC library, read-write |
| `MIRRORS_DIR` | `/mirrors` | one folder per mirror |
| `DATA_DIR` | `/data` | the index and the undo history |
| `WORKERS` | cores − 1 | files a sync encodes at once |
| `PUID`, `PGID` | `1000` | Docker only: the user the app runs as |
| `TZ` | UTC | time zone of the History page |
| `RUST_LOG` | `musiclib=info` | what is logged, such as `warn` for problems only |

## License and contributing

MIT: see [LICENSE](LICENSE). The Geist fonts in `static/fonts` are under
the SIL Open Font License. To contribute, see
[CONTRIBUTING.md](CONTRIBUTING.md).
