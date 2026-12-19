# Beszel's agent 0.21.2 rebuilt with the current Go and golang.org/x/net: the official image was
# built with versions the security audit flags (aret-infra). Same steps as Beszel's own release
# (internal/dockerfile_agent). Drop it for the official image once a Beszel release is built with
# them.
FROM golang:1.27.5-alpine AS build
RUN apk add --no-cache git ca-certificates
RUN git clone --depth 1 --branch v0.21.2 https://github.com/henrygd/beszel /src
WORKDIR /src
RUN go get golang.org/x/net@v0.65.0 \
 && go mod tidy \
 && CGO_ENABLED=0 go build -trimpath -ldflags "-w -s" -o /agent ./internal/cmd/agent \
 && mkdir -p /empty-tmp

FROM scratch
COPY --from=build /agent /agent
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
COPY --from=build /empty-tmp /tmp
# AMD GPU names, read by the agent on Linux
COPY --from=build /src/agent/test-data/amdgpu.ids /usr/share/libdrm/amdgpu.ids
VOLUME ["/var/lib/beszel-agent"]
ENTRYPOINT ["/agent"]
