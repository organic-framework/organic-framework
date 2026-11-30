#!/bin/sh
set -eu
# This file is a container entrypoint, never a host test runner.
test "$(id -u)" = 65534
test -d /src
test -d /opt/of-packages
sh -n /src/scripts/test.sh
export XDG_DATA_HOME=/tmp/of-evidence-data
export XDG_CACHE_HOME=/tmp/of-evidence-cache
mkdir -p "$XDG_DATA_HOME" "$XDG_CACHE_HOME"
of-rs --help
of-rs init --help
of-rs bench add --help
of-rs bench check --help
of-rs bench call --help
# Packaging must exist before this smoke can pass.
test -f /src/Benchfile.spec
test -f /src/main.lua
project=/tmp/of-evidence-smoke
# Exercise real package discovery, including the optional package's nested path.
of-rs init --project "$project" --org evidence-smoke --packages-dir /opt/of-packages --apply
lua5.4 /src/tests/check-optional.lua
of-rs bench add --project "$project" of-evidence --path /src
of-rs bench check --project "$project"
lua5.4 /src/tests/bench-input.lua
args=$(cat /tmp/of-evidence-args.json)
of-rs bench call --project "$project" of-evidence lib.schema validate "$args" > /tmp/of-evidence-validate.json
of-rs bench call --project "$project" of-evidence lib.evidence assess "$args" > /tmp/of-evidence-assess.json
of-rs bench call --project "$project" of-evidence lib.topology project "$args" > /tmp/of-evidence-topology.json
of-rs bench call --project "$project" of-evidence lib.evidence assess '[null]' > /tmp/of-evidence-invalid.json
lua5.4 /src/tests/bench-check.lua
