# aret-backend
Aret's backend: four Rust services (axum, sqlx, PostgreSQL/PostGIS) and the Docker Compose stack that runs
them with Ory Kratos, NATS JetStream, Valhalla and the Caddy gateway. Design:
[aret-docs/docs/design.md](https://github.com/aret-app/aret-docs/blob/main/docs/design.md). Licence: AGPL-3.0.

```
crates/   aret-common (config, problem+json errors, logging, /health), aret-auth (JWT check),
          aret-events (outbox, JetStream), aret-openapi (the contract), aret-testing (test databases)
services/ identity :8081 (Kratos adapter, account deletion, usernames)   tracks :8082 (recorded hikes)
          places :8083 (search, tours, planning, map tiles)               weather :8084 (radar, forecast, alerts)
dev/      the stack's images and config: gateway (Caddyfile, rate limits), kratos, nats, postgres, valhalla
```
Each service's routes are documented on its handlers and in [`openapi/aret.json`](openapi/aret.json).
A new service holding user data must consume `user.deleted`, answer `purge.completed` and join
`Service::ALL_WITH_USER_DATA`; a new NATS publisher or consumer needs its own user in `dev/nats/nats.conf`.
Rules for contributors and AI agents: Google Rust style, no `unwrap()`, `///` on public items (local
`CLAUDE.md`, `clippy.toml`, `Cargo.toml` lints).

## Checks (CI runs the same; all four required on `main`)
Needs [rustup](https://rustup.rs) (version pinned in `rust-toolchain.toml`) and `brew install cargo-deny`.
```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test          # DB tests use the local stack's Postgres; without it they print "skipped" and pass
cargo deny check
```
After changing an endpoint, regenerate the contract (a test fails when it drifts), then run aret-app's
`tool/update_api.sh`:
```bash
cargo run -p aret-openapi > openapi/aret.json
```

## Local stack
Docker with Compose (e.g. `brew install colima docker docker-compose`, `colima start`).
```bash
scripts/dev-env.sh                  # once, and after pulls that add variables: private .env + JWT keys in dev/secrets/
docker compose up -d                # start (--build after changing Rust code)
docker compose --profile routing up -d   # also Valhalla, for planning (needs the maps)
docker compose ps                   # kratos-migrate and postgres-setup show "exited (0)"
docker compose logs -f kratos       # one service's logs
docker compose down                 # stop; `down -v` also deletes all local data
```
Everything listens on 127.0.0.1 only: gateway **http://127.0.0.1:8080** (`/kratos/*`, `/api/identity|tracks|places|weather/*`),
Mailpit http://127.0.0.1:8025 (every email Kratos sends), Beszel http://127.0.0.1:8090, Postgres `:5432`,
Kratos `:4433`/`:4434`, NATS `:4222`/`:8222`, services `:8081`–`:8084`. The app's web dev server on
`http://127.0.0.1:5600` is the one origin allowed with cookies (use `127.0.0.1`, not `localhost`).

## Maps
places-svc and Valhalla read the files aret-maps publishes as GitHub Releases, from one folder
(`ARET_MAPS_FOLDER` in `.env`, `./dev/maps` by default): `italy.pmtiles`, `routing/` (Valhalla graph),
`routes.pmtiles`, `terrain.pmtiles` and `catalogue/` (routes and places). Download and restart:
```bash
../aret-infra/server/fetch-maps.sh ./dev/maps      # /srv/aret/maps on the server (nightly timer there)
docker compose restart routing places
```
places-svc checks the catalogue at start and every 6 hours, verifies its SHA-256 and swaps it in one
transaction; searches answer 503 until the first load. The trail network is built in the background and
saved in `PLACES_DATA_DIR` once per catalogue. Tiles answer 503 until their file exists.

## Weather
Radar-DPC and the Protezione Civile bulletin are fetched on a schedule for `WEATHER_REGION`. Open-Meteo
forecasts are fetched for the 7 km cells (every place within 5 km of a cell's centre) that hikers' routes
cross, kept 3 hours and refreshed in the background while asked for in the last 48 hours; all are served
from memory and `WEATHER_DATA_DIR`. Open-Meteo calls are capped per day (`WEATHER_FORECAST_DAILY_CALLS`,
at most 10,000), hour (4,500) and minute (500), counted on disk before sending; the background refresh
uses at most 70 % of the day, and each user's requests may fetch at most `WEATHER_USER_DAILY_CELLS` new cells a day (300; cached cells are free). `GET /api/weather/v1/forecast/usage` shows the counters. Run **one** copy
per free Open-Meteo tier. Made-up weather for testing, never in production:
```bash
WEATHER_DEMO=1 docker compose up -d weather   # demo on
docker compose up -d weather                  # back to real data
```

## Configuration (environment variables)
| Variable | Meaning |
|---|---|
| `DATABASE_URL`, `NATS_URL` | Database for identity, tracks and places; NATS for identity and tracks. Compose sets them |
| `ARET_MAPS_DIR` | places: the maps folder (Compose mounts `ARET_MAPS_FOLDER` there); `PLACES_DATA_DIR` keeps the trail network |
| `ROUTING_URL` | places: Valhalla; unset or down → planning answers 503 |
| `WEATHER_REGION`, `WEATHER_DATA_DIR`, `WEATHER_FORECAST_DAILY_CALLS` (9000, hard 24-h cap, at most 10000), `WEATHER_USER_DAILY_CELLS` (300 new cells per user a day), `WEATHER_DEMO`, `RADAR_WMTS`, `OPEN_METEO_URL` | weather: area, storage, Open-Meteo caps, sources |
| `KRATOS_ADMIN_URL`, `ARET_KRATOS_WEBHOOK_SECRET` | identity: Kratos's admin API and the web hook secret |
| `ARET_JWKS_PATH`, `ARET_JWT_ISSUER` | Every service: keys and issuer that verify session JWTs |
| `ARET_PUBLIC_URL` | `.env`: the gateway's public address (Kratos's links, JWT issuer `<it>/kratos/`) |
| `ARET_SIGNUP_OPEN`, `ARET_SMTP_URL`, `ARET_MAIL_FROM` | `.env`: sign-up, and Kratos's mail (Mailpit when unset) |
| `COMPOSE_FILE`, `COMPOSE_PROFILES`, `CLOUDFLARE_TUNNEL_TOKEN`, `BESZEL_KEY`, `BESZEL_TOKEN`, `BESZEL_URL` | `.env`: production files, the tunnel, monitoring |
| `ARET_HTTP_ADDR`, `RUST_LOG`, `ARET_LOG_FORMAT` | Listen address, log level, `json` logs |

Never commit secrets: `.env` is git-ignored; commit only `.env.example`.

## Closed beta and support commands
Sign-up is closed on the server (`ARET_SIGNUP_OPEN=false`) because email isn't set up: the team creates
testers' accounts (username: a Pokémon name). Run in the identity container, with an email, username or id:
```bash
docker compose exec identity /service admin add-tester tester@example.org          # a free Pokémon name
docker compose exec identity /service admin add-tester tester@example.org pikachu  # this one
docker compose exec identity /service admin reset-password pikachu                 # new password, signed out everywhere
docker compose exec identity /service admin status someone@example.com             # account and deletion state
docker compose exec identity /service admin restore someone@example.com            # undo a deletion within 30 days
docker compose exec identity /service admin erase-now someone@example.com          # erase at once (verified email request)
```
`add-tester` prints the username and a 16-character password to send. Before `erase-now` on an emailed
request, check it comes from the account's own address (GDPR Art. 12(6)). To open sign-up: a mailbox, then
`ARET_SMTP_URL=smtps://…`, `ARET_MAIL_FROM=no-reply@<domain>` and `ARET_SIGNUP_OPEN=true` in `.env`, and
`ARET_CLOSED_BETA` off in aret-app's `config/prod.json`.

## Monitoring
Beszel at http://127.0.0.1:8090. Once: create its admin, *Add System* (name `aret`, host
`/beszel_socket/beszel.sock`), copy the key and token into `.env` as `BESZEL_KEY=`/`BESZEL_TOKEN=`, then
`docker compose up -d beszel-agent`.

## Internet access
The `cloudflared` service (profile `tunnel`) dials out, so no port is opened. In Cloudflare Zero Trust:
create a tunnel, put its token in `.env` as `CLOUDFLARE_TUNNEL_TOKEN=`; hostnames `api.<domain>` → HTTP
`gateway:8081` (tunnel-only, trusts `Cf-Connecting-Ip`) and `status.<domain>` → HTTP `beszel:8090`, the
latter behind Cloudflare Access. In `.env`: `COMPOSE_PROFILES=tunnel`, `ARET_PUBLIC_URL=https://api.<domain>`,
`BESZEL_URL=https://status.<domain>`. Close everything at once: `docker compose stop cloudflared`.

## Deploying
CI publishes the four service images to ghcr.io on every merge (and the gateway, Kratos and Beszel when
their `dev/` folders change). The server runs `compose.yaml:compose.prod.yaml`, builds nothing but
Postgres, NATS, Mailpit and Valhalla, and pulls new images every 15 minutes (aret-infra, "Deploys").
Migrations run when a service starts. A single image by hand:
```bash
docker build --build-arg SERVICE=aret-tracks -t aret-tracks .
```
