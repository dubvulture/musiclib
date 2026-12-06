#!/bin/sh
# Starts the app as PUID:PGID, the owner of the music folders, so the files
# it writes keep their owner. The container starts as root only to get here.
set -eu

PUID=${PUID:-1000}
PGID=${PGID:-1000}

# Docker creates a missing ./data folder as root on the first run. The
# music folders are left as they are, as linuxserver.io images leave theirs:
# their owner is set on the host, and changing it here would override that.
chown "$PUID:$PGID" /data

exec setpriv --reuid="$PUID" --regid="$PGID" --clear-groups -- /usr/local/bin/musiclib "$@"
