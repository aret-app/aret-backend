# Mailpit with Alpine's security fixes released since its image was built (the security audit,
# aret-infra). Built where it runs, only packages: the production server rebuilds it weekly
# (aret-infra server/refresh-images.sh).
FROM axllent/mailpit:v1.35.1
RUN apk upgrade --no-cache
