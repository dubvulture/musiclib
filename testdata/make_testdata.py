#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# dependencies = ["mutagen"]
# ///
"""Build ./testdata: silent, anonymized 5-second FLAC clips modelled on albums
of an AAC library.

Dev only (docs/PLAN.md section 6). The AAC library is only ever read. Each clip
keeps its source's tags, with their keys, order and quirks, but none of its
music or names:
- the audio is silence of the source clip's length, rate and channels, except
  for one sample that differs per clip, so that every audio MD5 differs;
- names and other text become made-up words, word by word (see `Words`);
- identifiers keep their shape, with random characters;
- lyrics and Discogs data become placeholders;
- pictures and folder.jpg become plain-colour images.
So the test data can be committed, and the edge cases the app must handle
survive.

    UV_CACHE_DIR=.scratch/uv UV_PYTHON_PREFERENCE=only-system \\
        uv run testdata/make_testdata.py <AAC library root> testdata-albums.txt

The album list stays out of git, as it names the real albums: a line
`seed <secret>`, then one album folder per line, relative to the library root.
Lines starting with `#` are comments. The seed makes every run pick the same
words, and without it they cannot be traced back. Lose it, and the next run
renames everything the tests name.

Output:
- testdata/flac/<anonymized relative path>.flac, plus folder.jpg files;
- testdata/manifest.json: every (file, key, value) mutagen reads back from the
  FLACs, with picture and STREAMINFO data. It is the oracle of the TagLib
  fidelity gate (docs/PLAN.md 3.1).
"""

import argparse
import base64
import hashlib
import hmac
import json
import os
import random
import re
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from mutagen.flac import FLAC, Picture
from mutagen.mp4 import MP4, MP4Cover

PROJECT = Path(__file__).resolve().parent.parent
OUT = PROJECT / "testdata" / "flac"
MANIFEST = PROJECT / "testdata" / "manifest.json"
CLIP_SECONDS = 5

# ==============================================================================
# MP4 atoms to Vorbis comments
# ==============================================================================

# Standard atoms, named as Picard and foobar2000 write them in FLAC.
ATOM_TO_VORBIS = {
    "©nam": "TITLE", "©ART": "ARTIST", "aART": "ALBUMARTIST", "©alb": "ALBUM",
    "©day": "DATE", "©gen": "GENRE", "©wrt": "COMPOSER", "©cmt": "COMMENT",
    "©lyr": "LYRICS", "©grp": "GROUPING", "©wrk": "WORK",
    "©too": "ENCODER", "©enc": "ENCODEDBY",
    "©pub": "PUBLISHER", "cprt": "COPYRIGHT", "desc": "DESCRIPTION",
    "soar": "ARTISTSORT", "soaa": "ALBUMARTISTSORT", "sonm": "TITLESORT",
    "soal": "ALBUMSORT", "soco": "COMPOSERSORT",
}
FREEFORM = "----:com.apple.iTunes:"


def vorbis_comments(mp4: MP4) -> tuple[list[tuple[str, str]], list[MP4Cover]]:
    """Translate every MP4 tag into (key, value) Vorbis comments, in file order.

    Freeform keys are kept verbatim, case and spelling variants included: they
    are exactly what the problems view has to find. An atom without a mapping
    stops the script, because silently dropping it would make the fidelity gate
    test less than the source data holds.
    """
    comments, covers = [], []
    for atom, values in (mp4.tags or {}).items():
        if atom == "covr":
            covers.extend(values)
        elif atom in ("trkn", "disk"):
            number, total = values[0]
            prefix = "TRACK" if atom == "trkn" else "DISC"
            comments.append((f"{prefix}NUMBER", str(number)))
            # The AAC encoder wrote 0 for "no total"; a FLAC rip would just
            # omit the tag, so the test data does too.
            if total:
                comments.append((f"{prefix}TOTAL", str(total)))
        elif atom == "cpil":
            if values:
                comments.append(("COMPILATION", "1"))
        elif atom == "tmpo":
            comments += [("BPM", str(v)) for v in values]
        elif atom.startswith(FREEFORM):
            key = atom[len(FREEFORM):]
            comments += [(key, bytes(v).decode("utf-8")) for v in values]
        elif atom in ATOM_TO_VORBIS:
            comments += [(ATOM_TO_VORBIS[atom], v) for v in values]
        else:
            sys.exit(f"{mp4.filename}: no Vorbis mapping for MP4 atom {atom!r}")
    return comments, covers


# ==============================================================================
# Anonymizing
# ==============================================================================

class Words:
    """Made-up words for real ones, the same for every occurrence.

    A word, a run of letters, becomes a pronounceable made-up word of the same
    length and capitals; a letter outside ASCII becomes another accented letter.
    Everything else stays: digits, spaces, punctuation. So `DayDream` and
    `Daydream` still differ only in case, `Songs & Demos` keeps its `&`, and a
    title still matches its file name. Different words never share a made-up
    word, nor does a made-up word of three letters or more equal a real one:
    shorter ones would run out of options.

    Words are learned first and assigned in sorted order, so that the result
    depends only on the seed and the set of words, not on the order they come
    in. Words learned in a later call never change earlier ones.
    """

    WORD = re.compile(r"[^\W\d_]+")
    # The app reads `Disc N` folder names.
    KEEP = frozenset({"disc"})
    CONSONANTS = "bcdfghjklmnprstvz"
    VOWELS = "aeiou"
    ACCENTED = "áàâäãåçéèêëíìîïñóòôöõúùûü"

    def __init__(self, seed: bytes) -> None:
        self.seed = seed
        self.fakes: dict[str, str] = {word: word for word in self.KEEP}
        self.used = set(self.KEEP)
        self.real = set(self.KEEP)

    def learn(self, texts) -> None:
        new = {w.lower() for text in texts for w in self.WORD.findall(text)} - self.fakes.keys()
        self.real |= new
        for word in sorted(new):
            assert len(word) == len(word.upper()), f"case changes the length of {word!r}"
            fake = next(
                c for c in self.candidates(word)
                if c not in self.used and (len(c) <= 2 or c not in self.real)
            )
            self.fakes[word] = fake
            self.used.add(fake)

    def candidates(self, word: str):
        rng = random.Random(hmac.digest(self.seed, b"word:" + word.encode(), "sha256"))
        for _ in range(10_000):
            vowel = rng.random() < 0.5
            letters = []
            for real in word:
                if real.isascii() and len(word) <= 2:
                    letters.append(rng.choice("abcdefghijklmnopqrstuvwxyz"))
                elif real.isascii():
                    letters.append(rng.choice(self.VOWELS if vowel else self.CONSONANTS))
                    vowel = not vowel
                else:
                    letters.append(rng.choice(self.ACCENTED))
            yield "".join(letters)
        sys.exit(f"no made-up word left for {word!r}")

    def __call__(self, text: str) -> str:
        def fake(match: re.Match) -> str:
            real = match.group()
            made = self.fakes[real.lower()]
            return "".join(m.upper() if r.isupper() else m for r, m in zip(real, made))

        return self.WORD.sub(fake, text)


class Anonymizer:
    """What each tag value becomes, by key; equal values stay equal."""

    # Facts that name no album: dates, numbers, genres, software, codes.
    KEEP = frozenset({
        "DATE", "ORIGINALDATE", "ORIGINAL DATE", "ORIGINALYEAR", "RELEASE DATE", "YEAR",
        "TRACKNUMBER", "TRACKTOTAL", "TOTALTRACKS", "DISCNUMBER", "DISCTOTAL", "TOTALDISCS",
        "DISCCOUNT", "COMPILATION", "BPM", "GENRE", "ENCODER", "ENCODEDBY",
        "CTDBDISCCONFIDENCE", "CTDBTRACKCONFIDENCE", "MEDIA", "SCRIPT", "LANGUAGE",
        "RELEASECOUNTRY", "RELEASESTATUS", "RELEASETYPE", "MUSICBRAINZ ALBUM STATUS",
        "MUSICBRAINZ ALBUM TYPE", "MUSICBRAINZ ALBUM RELEASE COUNTRY",
    })
    # Identifiers, and iTunSMPB, whose sample counts give away the track length.
    IDENTIFIERS = frozenset({
        "ACOUSTID ID", "ACOUSTID_ID", "ASIN", "BARCODE", "UPC", "MCN", "ISRC",
        "CATALOGNUMBER", "CATALOG #", "CATALOGUENUMBER", "LABELNO", "ITUNSMPB",
    })
    LYRICS = frozenset({"LYRICS", "UNSYNCEDLYRICS"})
    HEX = re.compile(r"[0-9A-Fa-f\- ]+")

    def __init__(self, seed: bytes) -> None:
        self.seed = seed
        self.words = Words(seed)

    def kind(self, key: str) -> str:
        key = key.upper()
        if key in self.KEEP:
            return "keep"
        if key.startswith("DISCOGS_"):
            return "placeholder"
        if key in self.LYRICS:
            return "lyrics"
        if key in self.IDENTIFIERS or (key.startswith("MUSICBRAINZ") and key.endswith("ID")):
            return "identifier"
        return "words"

    def rng(self, purpose: str, value: str) -> random.Random:
        return random.Random(hmac.digest(self.seed, f"{purpose}:{value}".encode(), "sha256"))

    def __call__(self, key: str, value: str) -> str:
        match self.kind(key):
            case "keep":
                return value
            case "words":
                return self.words(value)
            case "placeholder":
                return f"Placeholder {self.rng('placeholder', value).getrandbits(32):08x}"
            case "lyrics":
                tag = f"{self.rng('lyrics', value).getrandbits(32):08x}"
                return "".join(
                    re.sub(r"[^\r\n]+", f"Placeholder lyrics {tag}, line {n}", line)
                    for n, line in enumerate(value.splitlines(keepends=True), 1)
                )
            case "identifier":
                return self.scrambled(value)

    def scrambled(self, value: str) -> str:
        """Random characters in the same shape: digits stay digits, letters
        letters of the same case, hex digits hex digits, the rest as is."""
        rng = self.rng("identifier", value)
        hexish = self.HEX.fullmatch(value) is not None
        out = []
        for c in value:
            if c.isdigit():
                out.append(rng.choice("0123456789"))
            elif hexish and c in "abcdef":
                out.append(rng.choice("abcdef"))
            elif hexish and c in "ABCDEF":
                out.append(rng.choice("ABCDEF"))
            elif c.isascii() and c.islower():
                out.append(rng.choice("abcdefghijklmnopqrstuvwxyz"))
            elif c.isascii() and c.isupper():
                out.append(rng.choice("ABCDEFGHIJKLMNOPQRSTUVWXYZ"))
            else:
                out.append(c)
        return "".join(out)

    def path(self, relative: Path) -> Path:
        """The anonymized path of a library file: every folder and audio file
        name made up; folder.jpg keeps its name, the extension becomes .flac."""
        *folders, name = relative.parts
        if relative.suffix == ".m4a":
            name = self.words(relative.stem) + ".flac"
        return Path(*(self.words(folder) for folder in folders), name)

    def image(self, data: bytes, codec: str) -> bytes:
        """A small plain-colour image standing for `data`: the same for equal
        images, a different colour for different ones."""
        colour = self.rng("image", hashlib.sha256(data).hexdigest()).getrandbits(24)
        return subprocess.run(
            ["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi",
             "-i", f"color=c=0x{colour:06x}:s=16x16", "-frames:v", "1",
             "-c:v", codec, "-fflags", "+bitexact", "-flags", "+bitexact", "-f", "image2pipe", "-"],
            check=True, capture_output=True,
        ).stdout


# ==============================================================================
# One track: silent clip, tag, check
# ==============================================================================

def convert(anon: Anonymizer, source: Path, src: Path, index: int) -> Path:
    dst = OUT / anon.path(src.relative_to(source))
    dst.parent.mkdir(parents=True, exist_ok=True)

    # The first CLIP_SECONDS of the source, decoded only to learn its length,
    # rate and channels: none of its samples is kept.
    probe = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "a:0",
         "-show_entries", "stream=sample_rate,channels", "-of", "csv=p=0", str(src)],
        check=True, capture_output=True, text=True,
    ).stdout.split(",")
    rate, channels = probe[0].strip(), probe[1].strip()
    length = len(subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", str(src), "-t", str(CLIP_SECONDS),
         "-map", "0:a:0", "-ar", rate, "-ac", channels, "-f", "s16le", "-"],
        check=True, capture_output=True,
    ).stdout)
    silence = bytearray(length)
    # One sample tells the clips apart, so each has its own audio MD5.
    silence[0:2] = (index + 1).to_bytes(2, "little")

    # Bitexact, so ffmpeg adds no metadata of its own (not even an ENCODER
    # comment): every tag in the output comes from the mapping above. 16-bit,
    # like a CD rip.
    subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-f", "s16le", "-ar", rate, "-ac", channels,
         "-i", "-", "-c:a", "flac", "-sample_fmt", "s16",
         "-fflags", "+bitexact", "-flags:a", "+bitexact", "-y", str(dst)],
        input=bytes(silence), check=True,
    )

    comments, covers = vorbis_comments(MP4(src))
    comments = [(key, anon(key, value)) for key, value in comments]
    flac = FLAC(dst)
    if flac.tags is None:
        flac.add_tags()
    # VComment is a plain list of (key, value): assigning it keeps key case and
    # order exactly, which mutagen's dict-style API would normalize.
    flac.tags[:] = comments
    flac.clear_pictures()
    for cover in covers:
        png = cover.imageformat == MP4Cover.FORMAT_PNG
        picture = Picture()
        picture.type = 3  # front cover
        picture.mime = "image/png" if png else "image/jpeg"
        picture.data = anon.image(bytes(cover), "png" if png else "mjpeg")
        # shortcut: width/height/depth stay 0 ("unknown"); fill them if the app ever shows them.
        flac.add_picture(picture)
    flac.save()

    # Self-check: the file holds exactly what we meant to write.
    reread = FLAC(dst)
    assert list(reread.tags) == comments, f"{dst}: tags changed on save"
    assert len(reread.pictures) == len(covers), f"{dst}: pictures changed on save"
    assert reread.info.md5_signature, f"{dst}: ffmpeg wrote no STREAMINFO MD5"
    return dst


# Keys that hold art inside the Vorbis comments, the way Ogg files do and some
# FLAC taggers copy. TagLib reads them as pictures, not as fields.
COMMENT_ART = ("METADATA_BLOCK_PICTURE", "COVERART")


def add_comment_art(path: Path) -> None:
    """Embed a clip's cover in its comments too, once per COMMENT_ART key, so
    the fidelity gate covers art outside PICTURE blocks. The AAC library has
    none: its covers all become PICTURE blocks."""
    flac = FLAC(path)
    cover = flac.pictures[0]
    flac.tags.append(("METADATA_BLOCK_PICTURE", base64.b64encode(cover.write()).decode()))
    flac.tags.append(("COVERART", base64.b64encode(cover.data).decode()))
    flac.save()


def describe(path: Path) -> dict:
    """One manifest entry: what mutagen reads back from a finished FLAC.

    Comment art is listed with the pictures, after the PICTURE blocks and in
    comment order, as TagLib lists it. COVERART holds only the image bytes:
    TagLib reports it as type 0 ("other") with MIME type "image/".
    """
    flac = FLAC(path)
    pictures = [(p, False) for p in flac.pictures]
    for key, value in flac.tags:
        if key.upper() == "METADATA_BLOCK_PICTURE":
            pictures.append((Picture(base64.b64decode(value)), True))
        elif key.upper() == "COVERART":
            legacy = Picture()
            legacy.type, legacy.mime, legacy.data = 0, "image/", base64.b64decode(value)
            pictures.append((legacy, True))
    return {
        "path": path.relative_to(OUT).as_posix(),
        "audio_md5": f"{flac.info.md5_signature:032x}",
        "sample_rate": flac.info.sample_rate,
        "bits": flac.info.bits_per_sample,
        "channels": flac.info.channels,
        "tags": [[key, value] for key, value in flac.tags if key.upper() not in COMMENT_ART],
        "pictures": [
            {"type": p.type, "mime": p.mime, "size": len(p.data),
             "sha256": hashlib.sha256(p.data).hexdigest(), "in_comment": in_comment}
            for p, in_comment in pictures
        ],
    }


# ==============================================================================
# Main
# ==============================================================================

def read_album_list(path: Path) -> tuple[bytes, list[str]]:
    seed, albums = None, []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("seed "):
            seed = line.removeprefix("seed ").strip().encode()
        else:
            albums.append(line)
    if not seed:
        sys.exit(f"{path}: no `seed <secret>` line")
    return seed, albums


def main() -> None:
    parser = argparse.ArgumentParser(description="Build FLAC test data from an AAC library.")
    parser.add_argument("source", type=Path, help="root of the AAC library (Artist/YYYY - Album/...)")
    parser.add_argument("albums", type=Path, help="the album list, with the seed")
    args = parser.parse_args()
    source = args.source.expanduser().resolve()
    seed, albums = read_album_list(args.albums)

    sources, covers = [], []
    for album in albums:
        root = source / album
        if not root.is_dir():
            sys.exit(f"missing source album: {root}")
        for f in sorted(root.rglob("*")):
            if f.suffix == ".m4a":
                sources.append(f)
            elif f.name == "folder.jpg":
                covers.append(f)
            elif f.is_file():
                # Copying it would bring real data along.
                sys.exit(f"no anonymized stand-in for {f}")
    sources.sort()

    # Every word first, so that the made-up words do not depend on the order
    # the tracks are converted in.
    anon = Anonymizer(seed)
    anon.words.learn(
        [part for f in sources + covers for part in f.relative_to(source).with_suffix("").parts]
        + [value for src in sources for key, value in vorbis_comments(MP4(src))[0]
           if anon.kind(key) == "words"]
    )

    # Start from scratch so removed albums or renamed sources leave nothing behind.
    if OUT.exists():
        shutil.rmtree(OUT)
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        flacs = list(pool.map(lambda item: convert(anon, source, item[1], item[0]),
                              enumerate(sources)))
    for f in covers:
        dst = OUT / anon.path(f.relative_to(source))
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes(anon.image(f.read_bytes(), "mjpeg"))

    add_comment_art(next(p for p in sorted(flacs) if FLAC(p).pictures))
    manifest = [describe(p) for p in sorted(flacs)]
    MANIFEST.write_text(json.dumps(manifest, ensure_ascii=False, indent=1), encoding="utf-8")
    entries = sum(len(m["tags"]) for m in manifest)
    print(f"{len(flacs)} FLAC clips, {len(covers)} folder.jpg, {entries} tag entries -> {OUT}")


if __name__ == "__main__":
    main()
