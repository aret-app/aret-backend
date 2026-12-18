# Local gateway: Caddy with the rate-limit module (github.com/mholt/caddy-ratelimit, Apache-2.0, by
# Caddy's author). Its last tag (v0.1.0) is from 2024, so a reviewed commit is pinned instead.
FROM caddy:2.11-builder AS builder
# shortcut: two of Caddy's libraries forced to their fixed versions (the security audit, aret-infra);
# drop the two --replace when a Caddy 2.11 release ships them
RUN xcaddy build --with github.com/mholt/caddy-ratelimit@5625512f24f6 \
    --replace golang.org/x/net=golang.org/x/net@v0.64.0 \
    --replace github.com/klauspost/compress=github.com/klauspost/compress@v1.20.2

FROM caddy:2.11-alpine
# Alpine's security fixes released since the base image was built (the security audit, aret-infra)
RUN apk upgrade --no-cache
COPY --from=builder /usr/bin/caddy /usr/bin/caddy
