# syntax=docker/dockerfile:1

# Alpine, for a stable release with current packages in a small image.
# Builder and runtime must use the same release, as the app links the TagLib
# the runtime ships.
# shortcut: TagLib, fdkaac and sox are in community, which Alpine fixes for
# six months only (3.25 until 2027-05-01); move both stages, and the cache
# ids below, to each new release, about every six months.

FROM alpine:3.25 AS builder
# Alpine's own Rust, the release's version. zlib-dev, as taglib.pc links -lz.
RUN apk add --no-cache build-base pkgconf taglib-dev zlib-dev cargo
WORKDIR /src
COPY . .
# The caches keep downloaded crates and built dependencies across builds.
# Their ids name the release: a target folder kept from another base image
# could hand back a binary linked against another C library.
RUN --mount=type=cache,id=alpine-3.25-registry,target=/root/.cargo/registry \
    --mount=type=cache,id=alpine-3.25-target,target=/src/target \
    cargo build --release --locked \
    && cp target/release/musiclib /usr/local/bin/

FROM alpine:3.25
# setpriv drops the entrypoint from root to PUID/PGID. fdkaac and opusenc
# (opus-tools) encode the mirrors; flac decodes each source and checks it
# against its MD5; sox applies the headroom, resamples and dithers to 16
# bits. tzdata lets `TZ` set the time zone the history shows times in;
# without `TZ` it is UTC.
RUN apk add --no-cache taglib fdkaac opus-tools flac sox tzdata setpriv
# The app serves static/ from its working folder; templates are compiled in.
WORKDIR /app
COPY static static
COPY --from=builder /usr/local/bin/musiclib /usr/local/bin/
COPY docker/entrypoint.sh /usr/local/bin/entrypoint
EXPOSE 8080
ENTRYPOINT ["entrypoint"]
