# Local gateway: Caddy with the rate-limit module (github.com/mholt/caddy-ratelimit, Apache-2.0, by
# Caddy's author). Its last tag (v0.1.0) is from 2024, so a reviewed commit is pinned instead.
FROM caddy:2.11-builder AS builder
RUN xcaddy build --with github.com/mholt/caddy-ratelimit@5625512f24f6

FROM caddy:2.11-alpine
COPY --from=builder /usr/bin/caddy /usr/bin/caddy
