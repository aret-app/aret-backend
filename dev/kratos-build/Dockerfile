# Ory Kratos v26.2.0 (Apache-2.0) rebuilt with its vulnerable libraries updated and a current Go: Ory's
# own image has 65 known vulnerabilities (2 critical) and no release or commit has fixed them since
# March 2026 (the security audit, aret-infra). Postgres only: no SQLite, so no cgo.
# shortcut: our own build of Ory's code; go back to oryd/kratos when a release ships these fixes
FROM golang:1.27.5-alpine AS build
RUN apk add --no-cache git
RUN git clone --depth 1 --branch v26.2.0 https://github.com/ory/kratos /src
WORKDIR /src
# The versions Trivy flagged, raised to these (checked: 0 findings, 338 migrations, login flow)
RUN go get golang.org/x/net@v0.65.0 golang.org/x/crypto@v0.62.0 golang.org/x/text@v0.45.0 \
      golang.org/x/mod@v0.44.0 github.com/go-jose/go-jose/v3@v3.0.5 github.com/go-jose/go-jose/v4@v4.1.9 \
      github.com/jackc/pgx/v5@v5.13.0 github.com/nyaruka/phonenumbers@v1.8.1 \
      go.opentelemetry.io/otel@v1.48.0 go.opentelemetry.io/otel/sdk@v1.48.0 google.golang.org/grpc@v1.86.0 \
      github.com/grpc-ecosystem/grpc-gateway/v2@v2.29.0 \
 && go mod tidy \
 && CGO_ENABLED=0 go build -trimpath -buildvcs=false \
      -ldflags "-s -w -X github.com/ory/kratos/driver/config.Version=v26.2.0" -o /kratos .

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=build /kratos /usr/bin/kratos
ENTRYPOINT ["kratos"]
