# Contributing

[docs/PLAN.md](docs/PLAN.md) is the design: goals, decisions, the steps built so
far, and what is left for later.

## Setup

- Rust, TagLib 2.0 or later with its development files, `pkg-config` and
  a C++ compiler.
- For the tests: `flac`, `sox`, `fdkaac`, `ffmpeg` (for `ffprobe`), and
  Python 3 with `mutagen`.
- Git LFS, which holds the test clips:

  ```sh
  git lfs install --local && git lfs pull
  ```

  The clips in `testdata/` are synthetic: silence with made-up names
  and tags, each album modelled on a real one for the case it covers.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI runs the same on Alpine 3.25, the image's base, as Ubuntu's runners
ship TagLib 1 (`.github/workflows/image.yml`).

Tests write only under `target/`. Without the LFS clips, the tests that
read them fail rather than skip.

## Layout

- `crates/taglib`: TagLib, through a C++ shim and a `cxx` bridge.
- `src/`: the app (axum, askama templates in `templates/`, htmx). Each
  page has its module: `browse`, `scan`, `problems`, `edit`, `moves`,
  `covers`, `journal` (history and undo), `targets` and `sync`
  (mirrors); `mirror` encodes, `fields` maps tags.
- `src/schema.sql`: the index.
- `testdata/`: the synthetic clips (Git LFS), the script that makes them,
  and the fixtures of the browser's tests.
- `docs/PLAN.md`: the design.
- `Dockerfile`, `compose.example.yaml`, `docker/`: the image and its deployment.

## Commits

Conventional commit titles (`feat:`, `fix:`, `docs:`, `build:`, …), and
a body that says why.
