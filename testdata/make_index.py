#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# dependencies = ["mutagen"]
# ///
"""Fill a temporary ./data/index.db from ./testdata/flac (docs/PLAN.md section 6).

Dev only, and only until the Rust scanner lands at step 5: it lets the browser
(step 3) run before the TagLib wrapper exists. It follows schema.sql and the
album grouping rule of docs/PLAN.md 4.10. The DB is recreated from scratch on every
run, undo journal included.

    UV_CACHE_DIR=.scratch/uv UV_PYTHON_PREFERENCE=only-system uv run testdata/make_index.py
"""

import json
import re
import sqlite3
from pathlib import Path

from mutagen.flac import FLAC

PROJECT = Path(__file__).resolve().parent.parent
LIBRARY = PROJECT / "testdata" / "flac"
MANIFEST = PROJECT / "testdata" / "manifest.json"
DB = PROJECT / "data" / "index.db"


def first(tags: list[tuple[str, str]], key: str) -> str | None:
    """First value of a Vorbis key. Keys match case-insensitively, as the spec says."""
    key = key.lower()
    return next((v for k, v in tags if k.lower() == key), None)


def year(tags: list[tuple[str, str]]) -> str | None:
    """Year of ORIGINALDATE, else of DATE (docs/PLAN.md 4.8).

    Takes the leading four digits, so malformed values such as '2017\\r2017'
    still give a year; the problems view reports them separately.
    """
    for key in ("ORIGINALDATE", "DATE"):
        if (value := first(tags, key)) and (match := re.match(r"\d{4}", value)):
            return match.group()
    return None


def main() -> None:
    DB.parent.mkdir(exist_ok=True)
    for suffix in ("", "-wal", "-shm"):
        Path(f"{DB}{suffix}").unlink(missing_ok=True)
    db = sqlite3.connect(DB)
    db.executescript((PROJECT / "schema.sql").read_text(encoding="utf-8"))

    # ==========================================================================
    # Files and tags, grouping albums on the way
    # ==========================================================================

    # Albums: albumartist (else artist) + album. The key uses the first value of
    # each tag; the album's year comes from its first track that has one.
    albums: dict[tuple[str | None, str | None], dict] = {}
    with db:
        for path in sorted(LIBRARY.rglob("*.flac")):
            flac = FLAC(path)
            # Upper-case keys, as TagLib reads them and the scanner will store them.
            tags = [(k.upper(), v) for k, v in flac.tags or []]
            key = (first(tags, "ALBUMARTIST") or first(tags, "ARTIST"), first(tags, "ALBUM"))
            album = albums.setdefault(key, {"id": len(albums) + 1, "year": None})
            album["year"] = album["year"] or year(tags)

            info, stat = flac.info, path.stat()
            cursor = db.execute(
                "INSERT INTO files (path, size, mtime, audio_md5, sample_rate, bits,"
                " channels, duration_ms, pictures, album_id) VALUES (?,?,?,?,?,?,?,?,?,?)",
                (path.relative_to(LIBRARY).as_posix(), stat.st_size, stat.st_mtime_ns,
                 info.md5_signature.to_bytes(16, "big"), info.sample_rate,
                 info.bits_per_sample, info.channels, round(info.length * 1000),
                 len(flac.pictures), album["id"]),
            )
            db.executemany(
                "INSERT INTO tags (file_id, key, pos, value) VALUES (?,?,?,?)",
                [(cursor.lastrowid, k, pos, v) for pos, (k, v) in enumerate(tags)],
            )

        db.executemany(
            "INSERT INTO albums (id, albumartist, album, year) VALUES (?,?,?,?)",
            [(a["id"], artist, title, a["year"]) for (artist, title), a in albums.items()],
        )
        db.executemany(
            "INSERT INTO dirs (path, has_folder_jpg) VALUES (?,?)",
            [(d.relative_to(LIBRARY).as_posix(), (d / "folder.jpg").is_file())
             for d in sorted(LIBRARY.rglob("*")) if d.is_dir()],
        )

    # ==========================================================================
    # Self-check against the test-data manifest
    # ==========================================================================

    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    expected = {(m["path"], pos, k.upper(), v)
                for m in manifest for pos, (k, v) in enumerate(m["tags"])}
    actual = set(db.execute(
        "SELECT f.path, t.pos, t.key, t.value FROM tags t JOIN files f ON f.id = t.file_id"))
    assert actual == expected, "index tags differ from testdata/manifest.json"

    counts = {t: db.execute(f"SELECT count(*) FROM {t}").fetchone()[0]
              for t in ("files", "tags", "albums", "dirs")}
    print(", ".join(f"{n} {t}" for t, n in counts.items()), "->", DB)
    for artist, title, year_, n in db.execute(
            "SELECT a.albumartist, a.album, a.year, count(*) FROM albums a"
            " JOIN files f ON f.album_id = a.id GROUP BY a.id ORDER BY 1, 3"):
        print(f"  {artist} / {year_} - {title} ({n} tracks)")


if __name__ == "__main__":
    main()
