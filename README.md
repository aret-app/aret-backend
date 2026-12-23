# aret-backend
Aret backend: Rust microservices (axum, sqlx, PostgreSQL/PostGIS)

One Cargo workspace, one binary and container per service
([ADR-0003](https://github.com/aret-app/aret-docs/blob/main/docs/adr/0003-service-granularity.md)).

```
crates/
  aret-common/   config from env, problem+json errors, logging, /health, graceful shutdown
  aret-auth/     AuthenticatedUser extractor (Kratos verification: #3)
  aret-events/   event types, transactional outbox, NATS JetStream publisher
  aret-testing/  throwaway test databases (dev-dependency only)
services/
  identity/      aret-identity  — adapter for Ory Kratos, user events (port 8081)
  places/        aret-places    — place and route search, OSM catalogue (port 8083)
  tracks/        aret-tracks    — recorded tracks, PostGIS          (port 8082)
  weather/       aret-weather   — rain radar, rain along a route   (port 8084)
```

## Requirements
- [rustup](https://rustup.rs). The Rust version is pinned in `rust-toolchain.toml` and installed automatically.
- `cargo-deny` (`brew install cargo-deny`) for license and security checks
- Docker (e.g. Colima) only to build container images

## Everyday commands
```bash
cargo build                                  # compile everything
cargo test                                   # run all tests
cargo fmt                                    # format code (CI runs: cargo fmt --check)
cargo clippy --all-targets -- -D warnings    # lints; warnings fail CI
cargo deny check                             # licenses, advisories, sources
```

Run a service (Ctrl-C to stop):
```bash
cargo run -p aret-tracks
curl -s localhost:8082/health                # {"status":"ok","service":"tracks","version":"0.1.0"}
curl -si localhost:8082/v1/tracks            # 401 problem+json: login required
```

## Code style
We follow the [Google Rust style guide](https://google.github.io/styleguide/rustguide.html)
(the general rules, not the Chrome/Fuchsia-specific ones). Formatting and most rules are enforced by
`cargo fmt`, `clippy.toml` and the lints in `Cargo.toml`. Notes on the nightly-only formatting rules
we follow by hand are in [rustfmt.toml](rustfmt.toml).

## Local stack (Docker Compose)
Everything the services need, on your computer, with one command ([compose.yaml](compose.yaml)):

| Service | Image | Address (this computer only) |
|---|---|---|
| PostgreSQL 18 + PostGIS 3.7 | built from [dev/postgres/Dockerfile](dev/postgres/Dockerfile) (official `postgres:18` + PGDG PostGIS; works on ARM) | `127.0.0.1:5432` |
| Ory Kratos (accounts, ADR-0008) | `aret-kratos:dev`: v26.2.0 rebuilt with updated libraries (`dev/kratos-build`) | public `:4433`, admin `:4434` |
| NATS JetStream (events, ADR-0009) | `aret-nats:dev`: `nats:2.15-alpine` + Alpine's security fixes (`dev/nats`) | `:4222`, monitoring `:8222` |
| Mailpit (catches all emails) | `aret-mailpit:dev`: `axllent/mailpit:v1.35.1` + Alpine's security fixes (`dev/mailpit`) | web UI `:8025` |
| aret-identity / aret-tracks / aret-places / aret-weather | built from this repo | `:8081` / `:8082` / `:8083` / `:8084` |
| Gateway (Caddy + rate limits) | built from [dev/gateway/Dockerfile](dev/gateway/Dockerfile) (`caddy:2.11` + `caddy-ratelimit`) | **http://127.0.0.1:8080** |
| Valhalla routing engine (profile `routing`; plan your own route, ADR-0006) | `aret-valhalla:dev`: `ghcr.io/valhalla/valhalla-scripted:3.9.3` + Ubuntu's security fixes (`dev/valhalla`) | `:8002` |
| Beszel (status and load of every container and of the machine; [Monitoring](#monitoring)) | `aret-beszel:dev` + `aret-beszel-agent:dev`: 0.21.2 rebuilt with the current Go (`dev/beszel-hub`, `dev/beszel-agent`) | **http://127.0.0.1:8090** |

Requirements: Docker with Compose (e.g. `brew install colima docker docker-compose`, then `colima start`).

```bash
scripts/dev-env.sh            # once: private .env + session-JWT keys in dev/secrets/ (git-ignored)
docker compose up -d          # start (add --build after changing Rust code)
docker compose ps             # status; kratos-migrate and postgres-setup show "exited (0)"
docker compose logs -f kratos # follow one service's logs
docker compose down           # stop; `down -v` also deletes all local data
```

Postgres has one role per service ([dev/postgres/setup.sh](dev/postgres/setup.sh), run by the one-shot
`postgres-setup` service on every `up`, so a new service's role appears without wiping data):
`kratos` owns database `kratos`; `tracks` and `identity` own their schemas in database `aret`.
After pulling changes that add a variable, run `scripts/dev-env.sh` again: it adds the missing ones
and keeps your existing values.
Kratos config: [dev/kratos/](dev/kratos/) — accounts hold only a verified email (GDPR data minimisation).

Try a registration the way the iOS app will (Kratos API flow), then open Mailpit at
http://127.0.0.1:8025 to see the verification email:
```bash
FLOW=$(curl -s 127.0.0.1:4433/self-service/registration/api | jq -r .id)
curl -s -X POST "127.0.0.1:4433/self-service/registration?flow=$FLOW" \
  -H 'Content-Type: application/json' \
  -d "{\"method\":\"password\",\"traits\":{\"email\":\"hiker@example.com\"},\"password\":\"$(openssl rand -base64 18)\"}" \
  | jq '{identity: .identity.id, email: .identity.traits.email, got_session_token: (.session_token != null)}'
```

## Monitoring
**[Beszel](https://beszel.dev)** at **http://127.0.0.1:8090**: the status, CPU, memory and network of every
container and of the machine, with history. Its agent finds the containers by itself through Docker's socket,
so a new service shows up without any setup. The dashboard is for you only: reach it from the internet only
through the tunnel behind Cloudflare Access ("Internet access" below), never with an open port.

Once, after the first `docker compose up -d`:
1. Open http://127.0.0.1:8090 and create the admin account (it's only for this dashboard).
2. **Add System**: name `aret`, host/IP `/beszel_socket/beszel.sock`. Copy the **key** and the **token** it
   shows into `.env` as `BESZEL_KEY=` and `BESZEL_TOKEN=`.
3. `docker compose up -d beszel-agent`: the machine and its containers appear within a minute.

Without the key the agent just keeps retrying; the rest of the stack doesn't depend on it.

## Internet access (Cloudflare Tunnel)
For a server on the internet (the home test server, production): **[Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/)**,
the `cloudflared` service (profile `tunnel`). It dials out to Cloudflare, so no port is opened on the
router or the server's firewall and its address stays hidden; Cloudflare's free plan covers it. It shares
the `edge` network with the gateway and Beszel only, never with the databases, Kratos's admin API or NATS.

1. On Cloudflare's dashboard (Zero Trust → Networks → Tunnels), create a tunnel of type *Cloudflared* and
   copy its token into `.env` as `CLOUDFLARE_TUNNEL_TOKEN=`.
2. Add its public hostnames: `api.<domain>` → HTTP `gateway:8081` (the tunnel-only entrance, never
   published); `status.<domain>` → HTTP `beszel:8090`.
3. Protect `status.<domain>` with **Cloudflare Access** (an application allowing only your email: a
   one-time code before the page loads), so Beszel's login page isn't open to the internet.
4. In `.env`: `COMPOSE_PROFILES=tunnel`, `ARET_PUBLIC_URL=https://api.<domain>` (Kratos's links and
   the login's issuer) and `BESZEL_URL=https://status.<domain>`. Then `docker compose up -d`; the tunnel
   comes back after every reboot.

The gateway trusts Cloudflare's `Cf-Connecting-Ip` header only on `:8081`, which no port publishes
and only the tunnel uses, so rate limits apply per hiker and nobody can fake an address on `:8080`.
Every answer carries protective headers (`nosniff`, no framing, a CSP that runs nothing, HSTS over
https). The ports in this file stay on 127.0.0.1: nothing else on
the network reaches the stack. Close everything at once: `docker compose stop cloudflared`.

## Gateway and the app (local only)
**http://127.0.0.1:8080**, started with the stack: every API on one address, like the production
gateway. [dev/gateway/Caddyfile](dev/gateway/Caddyfile) routes `/kratos/*` → Kratos and
`/api/identity/*`, `/api/tracks/*`, `/api/places/*`, `/api/weather/*` → the services, with rate limits;
`/health` answers for monitoring. Kratos's public URL is therefore `http://127.0.0.1:8080/kratos/` (port
4433 still works for curl and the iOS Simulator).

The client is **[aret-app](https://github.com/aret-app/aret-app)** (Flutter: web, iOS, Android); its
README says how to run it against this stack. Its web dev server runs on `http://127.0.0.1:5600`, the one
origin the gateway allows with cookies (use `127.0.0.1`, not `localhost`, or the browser treats the login
cookies as third-party and drops them). Kratos's browser pages (`ui_url`, only reached from links in
emails) point there too. The developer tools in the app's dev build show service health, the session JWT
and a log of its calls.

## Maps
aret-maps builds the map data on GitHub and publishes it as releases; a server only downloads them, with
aret-infra's [`server/fetch-maps.sh`](https://github.com/aret-app/aret-infra/blob/main/server/fetch-maps.sh)
(checksums checked, the files in use replaced only when complete), into one maps folder
(`ARET_MAPS_FOLDER` in `.env`, `./dev/maps` by default):

| File | From | Used by |
|---|---|---|
| `italy.pmtiles` | `italy-*`, monthly | places-svc: the basemap of all of Italy |
| `routing/valhalla_tiles.tar`, `routing/admins.sqlite` | `italy-*`, monthly | Valhalla (profile `routing`) |
| `routes.pmtiles`, `terrain.pmtiles` | `routes-*`, weekly | places-svc: the route and relief tiles; elevation of planned routes |
| `catalogue/` | `routes-*`, weekly | places-svc: routes and places for search and tours |

```bash
../aret-infra/server/fetch-maps.sh ./dev/maps      # /srv/aret/maps on a server
docker compose restart routing places
```

places-svc serves the tiles as `GET /api/places/v1/maps/{basemap|routes|terrain}/{z}/{x}/{y}`, behind the
login like every API, read from the files on demand (503 until downloaded), with their own rate limit of
3,000 tiles a minute per address.

## Closed beta: testers' accounts
On the servers sign-up is closed (`ARET_SIGNUP_OPEN=false` in `.env`): the team creates each tester's
account and sends them the credentials. Their username is a Pokémon name, a pseudonym that says nothing
about them; their email is only for the account.

```bash
docker compose exec identity /service admin add-tester tester@example.org          # a free Pokémon name
docker compose exec identity /service admin add-tester tester@example.org pikachu  # this one
docker compose exec identity /service admin reset-password pikachu                 # forgot the password
```

`add-tester` prints the username and a generated password (16 characters, no look-alikes) to send to the
tester, who can change the password in the app. The email is marked verified, since no email is sent
yet: there's no mailbox, so Kratos's codes go to Mailpit. `reset-password` replaces the recovery email:
a new password, and the account is signed out everywhere.

**To open Aret to everyone later:** a mailbox for `no-reply@<domain>`, then in `.env`
`ARET_SMTP_URL=smtps://…` and `ARET_MAIL_FROM=no-reply@<domain>` (Kratos sends the verification and
recovery codes), and `ARET_SIGNUP_OPEN=true`. In the app, turn the closed beta off (aret-app,
`config/prod.json`) so sign-up and password recovery show again.

## Login check (session JWTs)
Two tokens, like an access and a refresh token. The **Kratos session** (a token in the phone's
Keychain or Keystore, an HTTP-only cookie on the web) lasts **30 days** and only buys JWTs; logout and a
password change end it at once. The **JWT** lasts 10 minutes and goes with every API call. Services
never call Kratos per request ([ADR-0008](https://github.com/aret-app/aret-docs/blob/main/docs/adr/0008-authentication.md)):

1. A logged-in client asks Kratos for a short-lived JWT: `GET /sessions/whoami?tokenize_as=aret`
   (cookie or session token) → field `tokenized`. Template in [dev/kratos/kratos.yml](dev/kratos/kratos.yml):
   ES256, 10 minutes, audience `aret-api` ([jwt-claims.jsonnet](dev/kratos/jwt-claims.jsonnet)).
2. It calls our APIs with `Authorization: Bearer <jwt>`.
3. `crates/aret-auth` verifies signature (public JWKS), `exp`/`nbf` (±30 s), issuer and audience, then gives
   the handler an `AuthenticatedUser { id }` (the Kratos identity id). Anything else → 401 problem+json.

The key pair comes from `scripts/dev-env.sh` (`dev/secrets/`, git-ignored): Kratos gets the private key,
services the public one. Production keys will be managed separately (never these dev keys).

## Tracks API (aret-tracks)
Every route needs a session JWT (see *Login check*). JSON, errors as problem+json.

| Route | What it does |
|---|---|
| `POST /v1/tracks` | Save a track: `{ id, title?, points: [{ lat, lon, ele, time }] }`. The **client generates `id`** (UUID v7): retrying the same upload returns **200** with the stored track instead of a duplicate; another user's id → 409. New → **201**. |
| `POST /v1/tracks/{id}/points` | **Live recording:** append a batch `{ title?, route?: { kind: tour\|route\|plan, ref }, points: [{ time, lat, lon, ele?, speed? }], breaks: [{ started_at, ended_at?, lat, lon }] }` (≤ 5,000 points). The first batch with points creates the track (`completed: false`; title and route count only then). Idempotent: a point whose `time` is stored is ignored, a break is updated by `started_at` (a later batch closes an ongoing one; a stale retry never reopens it). Any order. Answers **200** with the summary; 409 if the track is completed; 404 for another user's id. |
| `PATCH /v1/tracks/{id}` | `{ completed, title? }`: finish a hike, or `completed: false` to resume it |
| `GET /v1/tracks?limit=&cursor=&completed=` | My tracks, newest first (20 per page, max 100); `next_cursor` until the last page; `completed=false` → the resumable ones |
| `GET /v1/tracks/{id}` | One track with all points (time order) and breaks; other users' tracks → 404 |
| `POST /v1/tracks/gpx?id=&title=` | Import a **GPX** file (body, `application/gpx+xml`): first `<trk>`, all segments joined; same rules and answers as `POST /v1/tracks`. Missing elevations are interpolated; points without time are rejected (a planned route, not a recording). |
| `GET /v1/tracks/{id}/gpx` | Export as **GPX 1.1** download (`aret-<date>-<id>.gpx`) |
| `DELETE /v1/tracks/{id}` | **Delete** a track with its points and breaks (also one still in progress) → **204**, again **204** on a retry. Unknown ids and other users' tracks → 404, the same answer, so ids can't be probed. A **tombstone** (id, owner, time: nothing else) is kept **90 days**, then removed by a job every 6 hours; until then every write to the id (batch, upload, GPX import, PATCH) answers **410 Gone**, so a phone that was offline can't bring the track back, and drops its pending uploads. Tombstones go with the account on `user.deleted`. Deletion takes the owner's exclusive lock (writes take it shared), so a batch racing it either lands first and is deleted, or sees the tombstone. |

Summaries carry `completed`, `route` (or null) and `break_count`; whole uploads and GPX imports are
completed, without route. The server recomputes **distance** (PostGIS, on the WGS 84 ellipsoid) and
**ascent/descent** (changes under 3 m are noise; points without elevation are skipped) from all stored
points after every write. Points live in table `track_points` (one row per time), breaks in `track_breaks`;
`tracks` keeps the summary and a `LineStringZM` for spatial queries
([migrations](services/tracks/migrations/)); migrations run at startup.
Limits: 1–100,000 points per track (2 for a whole upload, time never going backwards), title ≤ 200
characters, body ≤ 16 MB.

**Tests against a real database:** `cargo test` creates a throwaway database per test on the local stack's
Postgres (password from your `.env`) and drops it afterwards. Without the stack running they print
`skipped: …` and pass. CI always runs them (`TEST_DATABASE_URL`, `REQUIRE_DB=1`).

## Events (NATS JetStream)
Services announce what happened as events on the `ARET_EVENTS` stream (subjects `aret.>`, kept 30
days; ADR-0009, [crates/aret-events](crates/aret-events/src/lib.rs)). Events carry **ids only**,
never personal data:

```json
{"id": "<uuid>", "occurred_at": "2026-11-26T10:00:00Z", "type": "user_created", "user_id": "<kratos identity id>"}
```

Each service connects as its **own NATS user** (`NATS_URL=nats://<service>:<password>@nats:4222`,
passwords from `scripts/dev-env.sh`), allowed only to publish its own events and read its own consumer
([dev/nats/nats.conf](dev/nats/nats.conf)): no container can publish `aret.user.deleted` but
aret-identity. A new publisher or consumer needs its own entry there.

| Subject | When | Published by |
|---|---|---|
| `aret.user.created` | an account was registered (#12) | aret-identity |
| `aret.user.deleted` | the user deleted their account (#13): every service purges their data | aret-identity |
| `aret.purge.completed` | a service finished purging a deleted user (`"service": "tracks"`) | aret-tracks |

Services react through **durable JetStream consumers** (`aret_events::consumer`): JetStream remembers
what each one handled, redelivers on failure, and a new consumer first replays the stream. Handlers
must be idempotent.

**No event is lost:** a service writes the event to its `outbox` table in the same transaction as
its change; a relay publishes it and marks it sent. Event ids are deterministic (UUID v5 of
subject + user), so retries and duplicates are dropped by the outbox and by JetStream (1 h window).
Consumers must still tolerate a repeat.

**How aret-identity learns about new accounts:** Kratos calls `POST /internal/kratos/registration`
(secret header, body from [webhook-registration.jsonnet](dev/kratos/webhook-registration.jsonnet))
after saving the account, fire-and-forget, so sign-ups never wait for or fail on identity-svc.
Every 5 minutes a catch-up loop lists all accounts through the Kratos admin API and announces any the
web hook missed. (A blocking hook can't be used: Kratos runs it before the account has an id.)
`/internal/*` is never routed by the gateway.

Check: after a sign-up, `curl -s '127.0.0.1:8222/jsz?streams=true' | jq '.account_details[0].stream_detail[0].state.messages'`.

## Place and route search (aret-places)
"Search a place → see the routes to it" (ADR-0017, aret-backend#24), answered from **our own copy** of
OpenStreetMap: no search ever calls Overpass, Nominatim or another third-party service. **Every call
needs a login** (`Authorization: Bearer <session JWT>`, 401 otherwise); every answer has
`data.attribution`, `data.license` and the data's dates (reference data, ODbL).

| Route | What it does |
|---|---|
| `GET /v1/places?q=pania dela croce&limit=&near=lon,lat` | Places by name: typo-, case- and accent-tolerant (`pg_trgm` + `unaccent`), exact and prefix matches first, peaks/passes/huts before villages; with `near`, the nearest of comparable names first (+0.15 / (1 + km / 10)). No springs or drinking water (below) |
| `GET /v1/routes?near=node/3140315349` (or `?lat=&lon=`, `&radius_m=`) | Routes that **reach** the place (≤ 200 m) first, then routes **nearby** (default 3 km, at most 10 km); each with length, ascent, descent, highest point, walking time, difficulty, `complete`, start point |
| `GET /v1/routes/{osm_id}` | One route: all fields, GeoJSON geometry, elevation profiles |
| `GET /v1/routes/{osm_id}/gpx` | The route as GPX 1.1 (one segment per line; gaps stay gaps), with the OpenStreetMap credit |
| `GET /v1/tours?to=<place id>&limit=&closest=` | **Ready-to-walk tours**: round trips from a car park or village to the place and back, quickest first; with `closest=true`, those coming closest when none reaches it (below) |
| `GET /v1/tours/detail?to=<place id>&from=<start id>` | One tour's **detail card** (below) |
| `GET /v1/tours/gpx?to=<place id>&from=<start id>` | The tour as GPX 1.1: one track with elevations, the places passed as waypoints, the credits |

**No drinking water:** springs and drinking-water points in the catalogue are never loaded (migration
`0002_no_water_points.sql` removed the ones already there). Aret can't vouch that a source exists, flows or is
safe to drink, so it doesn't point hikers to one.

**Data:** the catalogue in the maps folder (`catalogue/`: gzip GeoJSON + `version.json`, see *Maps*).
places-svc checks it at start and every 6 hours; a new build is **verified against its SHA-256** and
replaces the old one **in one transaction**, so searches never see half a catalogue and a bad file keeps
the old one. Until the first load, searches answer 503.

### Tours
What a hiker wants after searching "Monte Sagro": a few complete outings, not the trail network.
- **Trail network:** all routes, joined **only where they really share a point**: the same OSM node,
  where paths branch or a route ends. A route ending 40 m from another stays unconnected, so a tour
  never bridges a gap. Shared stretches count once.
- **Starts:** car parks and trailheads within 300 m of a junction or route end, villages within 800 m.
  An unnamed car park is named after the closest village (3 km) or named peak, pass or hut (800 m), e.g.
  "car park near Foce del Piglionico".
- **Way up:** the least walking effort through the network, up to 9 hours of effort one way.
- **Loop:** a second search avoids the way up. If it shares at most 30% of it and takes at most 1.5×
  as long, the tour goes up one way and down the other; otherwise it's an out-and-back.
- **Totals:** distance, climbing and DIN 33466 time per direction. Difficulty is the hardest along the
  way, "unknown" if any stretch is unknown. Up to 6 tours from starts at least 1 km apart.
- **Answer:** `id` (`<place>~<start>`), title, `shape` (`loop`/`out_and_back`), `start` (id, name, kind,
  position, elevation), `via_up`/`via_down` (route labels), totals, and `geometry` (just the walked part).
- **A place no tour reaches** (more than 200 m from every marked trail, or on a trail joined to no start):
  `reaches: false`. With `closest=true` the answer lists the tours to the network points closest to it
  instead: up to 3 points within 3 km (straight line), at least 500 m apart, closest first; same ranking
  and limits. Each tour then has `approach_m` (straight-line metres from its closest point to the place)
  and `approach` (`{ele, distance_m, position}` of that point). No viewshed: nothing claims the place is
  visible. Without `closest`, older clients get the empty list as before. The detail and GPX work for them too.
- **Detail card** (`/v1/tours/detail`): everything the app's tour card shows, so the app computes nothing.
  **Only numbers and data** (OpenStreetMap, TINITALY), no generated text: the summary above plus
  `profile.samples` every 50 m as `[distance_m, ele, lon, lat]` (**the position lets the app move a marker
  on the map while the user moves along the elevation chart**), `difficulties` (the CAI grade stretch by
  stretch, `[{from_m, to_m, difficulty}]`, back to back over the whole tour, to colour the chart),
  `highest`/`lowest` (elevation, distance, position), `climbs` and
  `descents` of at least 100 m (from/to, change, average and steepest gradient over 100 m), `waypoints`
  (named peaks, passes, huts and villages within 75 m of the track, in order, with distance from the
  start) and the `gpx` path. No social data (photos, ratings, comments): there is none yet.

The network (about 10,000 junctions for the pilot region) is built **in the background** within
15 seconds of a new catalogue, in about 10 s; tours then take ~100 ms. It's **saved** once per
catalogue (`PLACES_DATA_DIR`, Compose: volume `places-data`), so a restart loads it instead of
reading every route and building it again: for all of Italy that build is places-svc's memory peak.

**Coverage follows OpenStreetMap's route relations** (ADR-0015), which in the pilot region hold almost
all marked trails: aret-maps' `trail-gaps` measurement found 15,609 km of trail in hiking relations and
only 39 km of marked paths outside any relation (2026-11-27). The classic Pania della Croce outing is
there: from Foce del Piglionico by CAI 117 past Rifugio Rossi, then CAI 126 and the Via Normale. Tours
can still miss a trail where a relation has a gap (91 incomplete routes; gaps are never bridged) or
where the path is unmarked (about 12,000 km of other paths). Routing over every path (ADR-0006) comes
later, with "design your own route".

Route labels: "CAI 126" for CAI trails; other routes by name (e.g. "Fosco Maraini 6"), else their number.

The app's map uses it: search a place, pick it, and see its tours in a list and on the map (time,
distance, climb, difficulty, loop or out and back); tap one, in the list or on the map, for its detail card
(km of each difficulty grade; elevation chart coloured by steepness that marks the spot on the map; climbs
and descents, places along the way, GPX download). `GET /v1/routes?near=` (the whole network
around a place) stays for the later "design your own route" mode.

### Plan your own route
`POST /v1/plan` with `{"points": [[lon, lat], …], "round_trip": false}` (optionally `"max_sac": 3`): a route from the
first point through the others to the last, over **every path, track and road** (Valhalla, ADR-0006), or back
to the start with `round_trip`. `POST /v1/plan/gpx` gives the same route as GPX.

- **Difficulty:** OSM's `sac_scale`. **No limit by default**, like tolls in a car navigator: the hiker may
  set `max_sac` (1–5) to avoid harder paths, and Valhalla then never uses them. The answer always gives the
  hardest grade met (`difficulty`), so a T5 stretch never goes unnoticed. Stretches without a grade are
  `road`, `track` or `path`.
- **Answer:** length, climb, DIN 33466 time, the hardest grade, the line, and **the same detail as a tour**:
  profile every 50 m with positions, difficulty stretch by stretch, climbs, highest/lowest, places passed.
- **Elevation:** TINITALY from `terrain.pmtiles` in the maps folder, smoothed like the catalogue, so a
  planned route and a tour over the same trail climb the same metres.
- **Round trip:** the way back is Valhalla's alternative sharing the least of the way out
  (`shared_back_pct`).
- **Errors:** 422 when a point is more than 500 m from any path or road, or nothing joins the points within
  the allowed grade; 503 when the routing service isn't running (`ROUTING_URL` unset or down).

Example: Foce del Piglionico → Pania della Croce is 3.9 km, +816 m, 3 h 20, hardest T3; back to the start
by another way, 7.9 km and 5 h 55.

**Running it locally:** Valhalla is in the Compose profile `routing` and reads the Italy graph from the maps
folder (*Maps*): `docker compose --profile routing up -d`.

Valhalla runs lean, as planned for a 4 GB server (ADR-0019): no Valhalla elevation data (our elevation comes
from TINITALY) and a 256 MB tile cache, set by the service's start command in `compose.yaml`. It uses under
100 MB for all of Italy.

The app's **Plan** section adds points from the place search or by tapping the map, reorders and removes
them, and shows the route with the tour detail card.

## Weather (aret-weather)
Rain radar and rain along a route for the region (ADR-0018, #26, #27). Like the maps, the data is **fetched on
a schedule for the whole region** and served from our copy, so no hiker's request or position reaches a
third party (ADR-0017). No database: the data is served from memory and kept in `WEATHER_DATA_DIR` (Compose:
volume `weather-data`), so a restart reuses it.

**Calls to the sources never grow with the number of hikers**: hikers only reach our copy, radar tiles never
change (cached by phones and, in production, the CDN), and the gateway limits each address. When things go
wrong, three safeguards keep Open-Meteo's calls down:
- **A hard cap over any 24 hours** (`WEATHER_FORECAST_DAILY_CALLS`, default 8,000; free tier 10,000),
  checked and **recorded on disk before every call**, so even a crash loop can't pass it. Over the cap the
  fetch is skipped (logged as an error) until there's room.
- **Back-off after failures:** 10 min, 20, 40… up to the refresh interval, and at least Open-Meteo's
  `Retry-After` when it answers 429.
- **Nothing is fetched twice:** a saved forecast younger than the refresh interval and saved radar frames are
  reused after a restart; at most one radar fetch per 5-minute step.

**Demo mode** (`WEATHER_DEMO=1`) serves **made-up** weather for testing on a dry day, for the app: two rain cells cross the region every two hours (a thunderstorm with a 30 mm/h core in the north,
light rain in the south), and every afternoon rain arrives between 12:00 and 14:00 UTC (later further east),
with thunderstorms in the northern half. It fetches and saves nothing, and every credit and radar product
says **DEMO**: never in production.

```bash
WEATHER_DEMO=1 docker compose up -d weather   # demo on
docker compose up -d weather                  # back to real data
```

Each running copy of the service fetches on its own and counts against the same free tier: run **one** in
production, and keep developer stacks on the pilot region (about 440 calls a day).

| Source | What | How often | Licence and credit |
|---|---|---|---|
| [Radar-DPC](https://dpc-radar.readthedocs.io) (Protezione Civile), public WMTS, layer `radar:sri` | Rain radar: surface rainfall intensity, radar + rain gauges, ~1 km | Zoom 7 only (2 tiles for the pilot region, 35 for all of Italy) every 5 min **while someone uses the radar** (an hour after the last look; the first look after a pause waits for a fresh frame); zooms 5–6 made from it, keeping the heaviest rain; 2 h kept | CC BY-SA, "Radar-DPC, Dipartimento della Protezione Civile" |
| [Open-Meteo](https://open-meteo.com) | Hourly rain, chance of rain, thunderstorms (WMO codes 95–99) for 24 h | A 0.15° grid (about 15 km), **land points only** (`services/weather/data/italy-land-points.txt`), every 6 h: the pilot region 109 points, ~440 calls a day; all of Italy 1,810 points, 7,240 calls a day; free tier is 10,000 | CC BY 4.0, "Weather data by Open-Meteo.com"; free for non-commercial use |

**Every call needs a login** (session JWT, 401 otherwise), radar tiles included: the app's map sends the
login header with them, so tiles are `Cache-Control: private` (kept on the device, never by a shared cache).

| Endpoint | What |
|---|---|
| `GET /v1/radar` | Frames of the last 2 h (oldest first) with tile URL templates, zooms, bounds, `stale` (newest frame > 15 min old), the colour `legend` (mm/h → colour), credit |
| `GET /v1/radar/{frame}/{z}/{x}/{y}` | One PNG tile, repainted in Aret's blue rain scale; never changes, cached 2 h on the device. 204 outside the region |
| `GET /v1/forecast?lat=&lon=` | Hourly rain for 24 h at the nearest grid point; 404 outside the region, 503 until the first fetch |
| `POST /v1/route` | `{points: [[lon, lat, ele?]…], start, pace, walking_min?, length_m?}` → every 500 m: distance, arrival, rain, chance, storm; plus `rain_likely_from` (chance ≥ 50 %) and `storm_risk_from` |

- **Arrival times** share out the route's DIN 33466 walking time (the time on the cards) by each stretch's
  effort, times the hiker's **pace** (1.2 = 20 % slower). The phone computes the pace from the hiker's own
  tracks, so they never leave it. Send the tour or plan card's profile samples as points (`[lon, lat, ele]`)
  with its `duration_min` and `length_m` as `walking_min` and `length_m`, so times and distances agree with the card
  (straight lines between 50 m samples cut the corners of switchbacks).
- **Numbers only, never a promise of dry weather:** no field says "dry". An absent `rain_likely_from` doesn't
  mean it won't rain: summer storms form within minutes. The forecast is hourly because the models behind it
  are; finer steps would only be interpolation.
- **One colour scale:** Radar-DPC's tiles come in its own colours (cyan to purple); weather-svc reads the
  rain rate back from each pixel (the nearest point on Radar-DPC's legend ramp) and repaints it in Aret's
  **blue scale**, light blue for drizzle to deep blue for downpours and violet above 100 mm/h, dropping the
  grey veil of the radar's area (`palette.rs`). The demo uses the same scale. Allowed by Radar-DPC's
  CC BY-SA, credited as "colours adapted by Aret".
- The radar frames carry the time weather-svc fetched them (on the 5-minute step); the radar itself runs a few
  minutes behind. Radar-DPC's WMTS only serves the latest picture, which is why we keep the history.

The app's **rain radar** layer animates the last two hours over the map; the tour and planner cards show
**Rain along the way** for a start time and pace.

## API contract (OpenAPI)
[`openapi/aret.json`](openapi/aret.json) is the whole API as clients see it through the gateway (OpenAPI 3.1):
identity, tracks, places and weather under `/api/identity`, `/api/tracks`, `/api/places` and `/api/weather`, with every answer's
fields, the errors (problem+json) and which calls need the bearer token. It is **generated from the code**
(`utoipa` annotations on the handlers, typed answers in `services/places/src/schema.rs`), and a test fails when
the file and the code disagree. After changing an endpoint:

```bash
cargo run -p aret-openapi > openapi/aret.json
```

CI publishes it as the `openapi` artifact; the iOS app generates its client from it (`swift-openapi-generator`).
Kratos's own endpoints (login, registration, recovery) are documented by Ory, not here.

## Rate limits
The gateway blocks an address that sends too many requests: **429 Too Many Requests**, a `Retry-After`
header and a problem+json body. Limits per client IP, over a sliding minute
([Caddyfile](dev/gateway/Caddyfile), module [caddy-ratelimit](https://github.com/mholt/caddy-ratelimit)):

| What | Limit |
|---|---|
| Account forms: login, registration, recovery, verification, settings (`POST /kratos/self-service/*`) | 10 / minute |
| Route planning (`/api/places/v1/plan*`) | 60 / minute |
| Radar tiles (`/api/weather/v1/radar/*`; an animation loads many at once) | 1,200 / minute |
| Any other API call (`/api/*`, `/kratos/*`) | 300 / minute |

The test page's own files aren't limited, and services calling each other inside the stack (Kratos web hooks)
don't go through the gateway. **Behind Cloudflare** (ADR-0019) Caddy must list Cloudflare's
addresses as `trusted_proxies`, or hikers would share the limits of a few Cloudflare addresses.

## Usernames
Every account has a **username**, chosen at registration (ADR-0021): a public name for the few interactions
between hikers to come, and a second way to log in (email **or** username).

- **Format:** 3–30 lowercase letters, digits, dots and underscores, starting and ending with a letter or
  digit; reserved words (`admin`, `aret`, `support`, …) refused. The app lowercases what is typed.
- **Unique:** it's a Kratos login identifier ([identity schema](dev/kratos/identity.schema.json)), so Kratos
  refuses a taken name.
- **30-day rules**, checked by identity-svc's web hook before Kratos saves a name (registration and
  settings), with a message next to the field:
  - one change every 30 days, except one right after registering (to fix a typo);
  - a released name (renamed away, or the account erased) stays reserved for 30 days, so nobody can
    pose as its previous owner.
- **History** in identity-svc (`usernames` table). The registration and change hooks record each name, and
  the catch-up loop reconciles from Kratos if a call was lost. identity-svc reads only the username, never
  the email.

Accounts created before usernames existed can still log in by email; Kratos asks for a username the next
time they change their profile.

## Account deletion (GDPR right to erasure)
`DELETE /v1/account` on aret-identity (aret-backend#13), with a **30-day grace period** (ADR-0020); the app's
account card has a **Delete account** button.

1. Needs a session JWT from a login in the **last 15 minutes** (claim `authenticated_at`, added by
   [jwt-claims.jsonnet](dev/kratos/jwt-claims.jsonnet)); otherwise **403**.
2. **Disabled at once:** the Kratos identity becomes `inactive` (nobody can sign in) and every session is
   revoked. Answers **202** with `erase_after`, 30 days later; repeating keeps that date. The data stays
   untouched and isn't shown or used. Already-issued JWTs work until they expire (up to 10 minutes).
   If Kratos is unreachable, the catch-up loop retries the disable.
3. **Erased after 30 days:** the catch-up loop (every 5 minutes) marks the account deleted (the `users` row
   stays as an ids-only tombstone) and queues `user.deleted` in one transaction, then deletes the identity
   from Kratos: email, password and sessions are gone.
4. tracks-svc deletes all the user's tracks, keeps a tombstone (`deleted_users`) and queues
   `purge.completed`, in one transaction. A per-user lock stops an upload racing the purge from leaving a
   track behind.
5. identity-svc records each `purge.completed` (`purges` table) and logs a warning when a service in
   `Service::ALL_WITH_USER_DATA` hasn't confirmed a day after the erasure. **A new service holding
   user data must consume `user.deleted`, answer `purge.completed` and be added to that list.**

**Support commands** (run in the identity container; account id or email):

```bash
docker compose exec identity /service admin status someone@example.com
docker compose exec identity /service admin restore someone@example.com
docker compose exec identity /service admin erase-now someone@example.com
```

`restore` undoes a deletion during the 30 days. `erase-now` erases at once, for a **request by email**:
first check it comes from the account owner (GDPR Art. 12(6)), e.g. answer only to the account's own
address. Either way GDPR's limit is one month from the request (Art. 12(3)); 30 days stays within it.

Nothing is kept after the erasure. Keeping anonymous statistics is an open decision (aret-app/aret-docs#25).

## Account recovery (forgot password)
Kratos's recovery flow with a one-time code ([dev/kratos/kratos.yml](dev/kratos/kratos.yml), aret-backend#15):

| Step | Browser (the app's web build) | Phones (API flow, `/self-service/recovery/api`) |
|---|---|---|
| 1. Email | `POST recovery?flow=…` `{method: code, email, csrf_token}` → `sent_email` | same, no CSRF token |
| 2. Code | → `200 passed_challenge`, signed in by cookie; `continue_with: show_settings_ui` | → `200 passed_challenge`; `continue_with: set_ory_session_token` **+** `show_settings_ui` |
| 3. New password | `POST settings?flow=…` `{method: password, password}` → `success` | same, with `X-Session-Token` |

Rules (all tested end to end):
- **Privacy:** an address with no account gets the same answer and **no email**
  (`notify_unknown_recipients: false`), so nobody can probe who has an account.
- Codes expire after **15 minutes**; after **5 wrong codes** the flow restarts and a new code is needed.
- Setting the password needs a recent login (`privileged_session_max_age: 15m`, recovery provides it).
- A new password **signs out every other session** (`revoke_active_sessions` hook).
- `feature_flags.use_continue_with_transitions: true` is required: without it the app gets a browser
  redirect and **no session token** after recovery. Registration then needs the
  `show_verification_ui` hook to keep returning the verification flow.

## Configuration (environment variables)
| Variable | Default | Meaning |
|---|---|---|
| `ARET_HTTP_ADDR` | `127.0.0.1:<service port>` | Listen address (`0.0.0.0:8080` in containers) |
| `RUST_LOG` | `info` | Log level, e.g. `debug` or `aret_tracks=debug,info` |
| `ARET_LOG_FORMAT` | text | `json` for structured logs (set in containers) |
| `DATABASE_URL` | — (required by aret-tracks, aret-identity) | e.g. `postgres://tracks:<TRACKS_DB_PASSWORD>@127.0.0.1:5432/aret` |
| `NATS_URL` | — (required by aret-identity) | e.g. `nats://127.0.0.1:4222` |
| `NATS_URL` (aret-tracks) | — (required) | Same as above: tracks purges on `user.deleted` |
| `ARET_MAPS_DIR` | — (required by aret-places) | The maps folder (*Maps*); Compose mounts `ARET_MAPS_FOLDER` there |
| `PLACES_DATA_DIR` | unset (built at every start) | aret-places: folder the trail network is saved in, once per catalogue (Compose: `/data`) |
| `WEATHER_DATA_DIR` | unset (memory only) | aret-weather: folder for the forecast, radar frames and call record (Compose: `/data`) |
| `WEATHER_FORECAST_REFRESH_HOURS` | `6` | aret-weather: hours between Open-Meteo fetches, 1–24 |
| `WEATHER_FORECAST_DAILY_CALLS` | `8000` | aret-weather: hard cap on Open-Meteo calls over any 24 hours (all of Italy needs 7,240) |
| `WEATHER_DEMO` | unset | aret-weather: `1` serves made-up weather for testing (never in production) |
| `WEATHER_REGION` / `RADAR_WMTS` / `OPEN_METEO_URL` | pilot box / Radar-DPC / Open-Meteo | aret-weather: area and sources |
| `KRATOS_ADMIN_URL` | — (required by aret-identity) | Kratos admin API, e.g. `http://127.0.0.1:4434`; private network only |
| `ARET_KRATOS_WEBHOOK_SECRET` | — (required by aret-identity) | Shared secret of the Kratos web hook, ≥ 32 characters (`KRATOS_WEBHOOK_SECRET` in `.env`) |
| `ARET_JWKS_PATH` | `dev/secrets/jwks.public.json` | Public keys that verify Kratos session JWTs (services with login) |
| `ARET_PUBLIC_URL` | `http://127.0.0.1:8080` | Compose: the gateway's public address. Kratos's public URL and the JWT issuer are `<it>/kratos/` |
| `ARET_JWT_ISSUER` | `http://127.0.0.1:8080/kratos/` | Expected `iss` of session JWTs: Kratos's public URL (Compose sets it from `ARET_PUBLIC_URL`) |

Never commit secrets: use a git-ignored `.env` and commit only `.env.example`.

## Container images
```bash
docker build --build-arg SERVICE=aret-tracks -t aret-tracks .
docker run --rm -p 8082:8080 aret-tracks
```
Static (musl) binary on `gcr.io/distroless/static-debian12:nonroot`: no shell, non-root, a few MB.

**Production server:** nothing is compiled there. [`compose.prod.yaml`](compose.prod.yaml)
(`COMPOSE_FILE=compose.yaml:compose.prod.yaml` in its `.env`) runs the images CI publishes on main:
the four services (CI), and the gateway, Kratos and Beszel ([rebuilt-images.yml](.github/workflows/rebuilt-images.yml),
only when their folders change). Postgres, NATS, Mailpit and Valhalla are built on the server: their
builds only add Debian/Alpine/Ubuntu packages (Postgres is also too big for GHCR's free storage), and
aret-infra's `server/refresh-images.sh` rebuilds them weekly with the latest security fixes. Kratos
runs without `--dev`, and the gateway publishes no port: only the tunnel reaches it.

## Errors
Handlers return `aret_common::error::ApiError`, sent as RFC 9457 `application/problem+json`:
```json
{ "type": "about:blank", "title": "Unauthorized", "status": 401, "detail": "missing bearer token" }
```

## License
AGPL-3.0 ([ADR-0011](https://github.com/aret-app/aret-docs/blob/main/docs/adr/0011-licenses.md)).
