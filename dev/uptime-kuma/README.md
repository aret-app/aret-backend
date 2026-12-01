# Uptime Kuma: status of every service

[Uptime Kuma](https://github.com/louislam/uptime-kuma) (MIT, self-hosted, spec §9) runs in the local
stack at **http://127.0.0.1:3001**. It checks each service every minute, keeps the history and can
notify (e-mail, Telegram, …). Its settings and monitors live in the `uptime-kuma-data` volume, so
they survive `docker compose down` (not `down -v`).

On the beta server it will run the same way; ideally on a **separate machine**, so it notices when
the server itself is down.

## First start
1. `docker compose up -d uptime-kuma` (or the whole stack), then open http://127.0.0.1:3001.
2. Choose **SQLite** as the database and create the admin account. It's only for this Uptime Kuma;
   keep the password in your password manager.
3. Add the monitors below (**Add New Monitor**). Uptime Kuma has no configuration file for monitors,
   so this list is the source of truth: keep it in sync when services change.

## Monitors
Inside the stack, services are reached by their Compose name (`identity`, `places`, …), not
`127.0.0.1`. Interval 60 s unless noted.

| Name | Type | Address | Checks |
|---|---|---|---|
| Gateway | HTTP(s) | `http://gateway:8080/` | the gateway and test console answer |
| aret-identity | HTTP(s) | `http://identity:8080/health` | service up |
| aret-tracks | HTTP(s) | `http://tracks:8080/health` | service up |
| aret-places | HTTP(s) | `http://places:8080/health` | service up |
| aret-places search | HTTP(s) - Keyword | `http://places:8080/v1/places?q=pania%20della%20croce`, keyword `Pania della Croce` | the catalogue is loaded and search works (answers 503 until it is) |
| aret-weather | HTTP(s) | `http://weather:8080/health` | service up |
| Rain radar fresh | HTTP(s) - Json Query | `http://weather:8080/v1/radar`, interval 300 s; expression `stale`, expected value `false` | a radar frame in the last 15 minutes (Radar-DPC reachable) |
| Forecast loaded | HTTP(s) | `http://weather:8080/v1/forecast?lat=44.1&lon=10.3`, interval 600 s | the Open-Meteo grid is loaded (503 until it is) |
| Kratos | HTTP(s) | `http://kratos:4433/health/ready` | accounts and login ready |
| Postgres | TCP Port | `postgres`, port `5432` | database accepts connections |
| NATS JetStream | HTTP(s) | `http://nats:8222/healthz?js-enabled-only=true` | event bus with JetStream |
| Valkey | TCP Port | `valkey`, port `6379` | cache up |
| RustFS | TCP Port | `rustfs`, port `9000` | object storage up |
| Mailpit | TCP Port | `mailpit`, port `8025` | test mail up (local only) |
| Map tiles | HTTP(s) | `https://aret-tiles.pages.dev/tiles/0/0/0.pbf`, interval 300 s | Cloudflare Pages serves the basemap |
| Weekly catalogue | HTTP(s) - Json Query | `https://aret-tiles.pages.dev/catalogue/version.json`, interval 3600 s; expression `$toMillis(built_at) > $toMillis($now()) - 8*24*60*60*1000`, expected value `true` | the weekly build published in the last 8 days |

The last two check the public site from this computer. A **status page** (Status Pages → New) can
show them all on one page, e.g. for the team.

## Notes
- Version pinned in `compose.yaml` (`2.5.12-slim-rootless`: no bundled MariaDB or Chromium, runs as
  a non-root user). Upgrade by changing the tag; read the release notes first (3.0 is in beta).
- `docker compose down -v` deletes the monitors along with all other local data.
