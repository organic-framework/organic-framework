#!/bin/sh
# Host wrapper: execute only fixed suites inside an existing local image.
set -eu

if [ "$#" -ne 1 ]; then
  echo 'Usage: sh scripts/test.sh unit|coverage|bench' >&2
  exit 2
fi
case "$1" in
  unit|coverage|bench) suite=$1 ;;
  *) echo 'Unknown suite; use unit, coverage, or bench.' >&2; exit 2 ;;
esac

package_root=$(CDPATH= cd -P "$(dirname "$0")/.." && pwd)
image=${OF_EVIDENCE_TEST_IMAGE:-of-evidence-test:local}

run_container() {
  exec docker run --rm --pull never --network none --read-only \
    --user 65534:65534 --cap-drop ALL --security-opt no-new-privileges \
    --pids-limit 64 --memory 512m --cpus 1 \
    --tmpfs /tmp:rw,nosuid,nodev,noexec,size=128m \
    --env HOME=/tmp --env XDG_CONFIG_HOME=/tmp/of-evidence-config \
    --env XDG_STATE_HOME=/tmp/of-evidence-state \
    --workdir /src --mount "type=bind,src=$package_root,dst=/src,readonly" \
    "$@"
}

case "$suite" in
  unit) run_container --entrypoint lua5.4 "$image" tests/test.lua ;;
  coverage) run_container --entrypoint lua5.4 "$image" tests/coverage.lua ;;
  bench)
    packages_dir=${OF_EVIDENCE_PACKAGES_DIR:-$package_root/../..}
    packages_dir=$(CDPATH= cd -P "$packages_dir" && pwd)
    run_container --mount "type=bind,src=$packages_dir,dst=/opt/of-packages,readonly" \
      --entrypoint sh "$image" tests/bench-smoke.sh
    ;;
esac
