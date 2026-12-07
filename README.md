# musiclib

A web app for a FLAC library: fix tags, file names and covers
from the browser, and keep AAC mirrors of the library in sync.

- Every change to the library is previewed first and can be undone.
- Writes go to a copy, checked to hold the same audio, then swapped in.
- Folder layout from the tags:
  `Album Artist/Year - Album/[Disc N/]NN - Title.flac`.
- Mirrors encode only new or changed audio; tag edits and moves are
  retagged and moved. FDK AAC, gapless.

**Caveats:** one admin, home network only (plain HTTP, no login
throttling). FLAC libraries, AAC mirrors. amd64. Early: version 0.1.

## Usage

Open `http://<host>:8080` and log in.

1. **Rescan** indexes the library. Nothing else scans.
2. **Problems** lists what needs fixing.
3. **Edit tags**: select tracks on an album, change, preview, write.
4. **Move to layout** and **Fix covers** fix paths and `folder.jpg`.
5. **History** undoes any batch.
6. **Mirrors**: create a mirror from a preset, then **Sync…**.

## Install

On an amd64 PC, build the image and push it to GitHub's registry, which
keeps it private:

```sh
docker login ghcr.io -u <account>   # classic token with write:packages
docker build --platform linux/amd64 -t ghcr.io/<account>/musiclib .
docker push ghcr.io/<account>/musiclib
```

On the NAS, put [`compose.yaml`](compose.yaml) in a folder with `.env`
(from [`.env.example`](.env.example)). Set the image account, music
folders, `PUID`/`PGID` and `TZ` in `compose.yaml`, and create the
mirrors folder. Then, to start and after each push:

```sh
docker login ghcr.io -u <account>   # once; classic token with read:packages
docker compose pull && docker compose up -d
```

| Variable | Default | |
|---|---|---|
| `ADMIN_PASSWORD` | | login password |
| `SECRET_KEY` | | 32+ characters: `openssl rand -hex 32` |
| `LIBRARY_DIR` | `/library` | FLAC library, read-write |
| `MIRRORS_DIR` | `/mirrors` | one folder per mirror |
| `DATA_DIR` | `/data` | index and undo history |
| `WORKERS` | cores − 1 | encodes at once |
| `PUID`, `PGID` | `1000` | Docker: user the app runs as |
| `TZ` | UTC | time zone of the History page |

Without Docker, it needs TagLib 2.0+ development files, `pkg-config` and
a C++ compiler, plus `flac`, `sox` and `fdkaac` for mirrors. Run it from
the repository, which holds `static/`:

```sh
cargo build --release && mkdir -p data
ADMIN_PASSWORD=… SECRET_KEY=… LIBRARY_DIR=~/Music/flac \
  MIRRORS_DIR=~/Music/mirrors DATA_DIR=data target/release/musiclib
```

## License

MIT: see [LICENSE](LICENSE). The Geist fonts in `static/fonts` are under
the SIL Open Font License. To contribute, see
[CONTRIBUTING.md](CONTRIBUTING.md).
