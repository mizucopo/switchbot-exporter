#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
  before|cleanup) ;;
  after)
    bash tests/docker_smoke.sh "${LOCAL_IMAGE:?}"
    ;;
  *) printf 'Unknown Docker quality hook phase: %s\n' "${1:-}" >&2; exit 2 ;;
esac
