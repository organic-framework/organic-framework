FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# Provision test tools only. Source is mounted at runtime, never copied here.
RUN apt-get update \
    && apt-get install -y --no-install-recommends lua5.4 lua-cjson \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
USER 65534:65534
