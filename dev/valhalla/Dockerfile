# Valhalla with Ubuntu's security fixes: its image installs packages without them (the security
# audit, aret-infra). Built where it runs, only packages: the production server rebuilds it weekly
# (aret-infra server/refresh-images.sh). The version must match the routing graph's (aret-maps
# config/italy.env): both are upgraded together by hand (#75).
FROM ghcr.io/valhalla/valhalla-scripted:3.9.3
RUN apt-get update \
 && apt-get upgrade -y \
 && rm -rf /var/lib/apt/lists/*
