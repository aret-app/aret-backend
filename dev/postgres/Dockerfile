# PostgreSQL 18 + PostGIS 3, for every CPU architecture (Apple Silicon, ARM servers, x86).
# The official postgis/postgis image is amd64-only; the official postgres image is multi-arch and
# already has the PostgreSQL project's package repository (PGDG) configured, which ships PostGIS.
FROM postgres:18-trixie

# Debian's security fixes released since the base image was built (the security audit, aret-infra)
RUN apt-get update \
 && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends postgresql-18-postgis-3 postgresql-18-postgis-3-scripts \
 && rm -rf /var/lib/apt/lists/*

# The entrypoint drops root with gosu (`gosu postgres …`), a Go program built with an old Go and
# flagged for its standard library by the security audit. util-linux's setpriv does the same job:
# the binary is deleted (not overwritten, or scanners still see it) and a script takes its name,
# earlier on the PATH.
RUN rm /usr/local/bin/gosu \
 && printf '#!/bin/sh\nuser="$1"; shift\nexec setpriv --reuid="$user" --regid="$user" --init-groups -- "$@"\n' \
      > /usr/local/sbin/gosu \
 && chmod 755 /usr/local/sbin/gosu
