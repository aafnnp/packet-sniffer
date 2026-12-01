#!/usr/bin/env bash
set -euo pipefail

command="${1:-build}"
if (($# > 0)); then
  shift
fi

case "$command" in
  build)
    exec nsh package crates/desktop-ui --target harmonyos "$@"
    ;;
  run)
    exec nsh run crates/desktop-ui --target harmonyos "$@"
    ;;
  test)
    exec cargo test --workspace --locked "$@"
    ;;
  *)
    echo "Usage: $0 [build|run|test] [options]" >&2
    exit 2
    ;;
esac
