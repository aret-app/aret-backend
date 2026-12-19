# Beszel's hub (dashboard) 0.21.2 rebuilt with the current Go and golang.org/x/net: the official
# image was built with versions the security audit flags (aret-infra). Same steps as Beszel's own
# release (internal/dockerfile_hub and its docker-images workflow). Drop it for the official image
# once a Beszel release is built with them.
FROM oven/bun:1.4.5 AS site
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates
RUN git clone --depth 1 --branch v0.21.2 https://github.com/henrygd/beszel /src
WORKDIR /src/internal/site
RUN bun install --no-save && bun run build

FROM golang:1.27.5-alpine AS build
COPY --from=site /src /src
WORKDIR /src
RUN apk add --no-cache ca-certificates \
 && go get golang.org/x/net@v0.65.0 \
 && go mod tidy \
 && CGO_ENABLED=0 go build -trimpath -ldflags "-w -s" -o /beszel ./internal/cmd/hub

FROM scratch
COPY --from=build /beszel /
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
VOLUME ["/beszel_data"]
EXPOSE 8090
ENTRYPOINT ["/beszel"]
CMD ["serve", "--http=0.0.0.0:8090"]
