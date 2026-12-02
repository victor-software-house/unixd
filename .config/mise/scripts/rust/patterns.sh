#!/usr/bin/env bash
# Runs every Rust ast-grep practice rule rendered under .ast-grep/rules/.
set -euo pipefail

status=0
for rule in .ast-grep/rules/rust-*.yml; do
  if [ -f "$rule" ]; then
    ast-grep scan --rule "$rule" "$@" || status=$?
  fi
done
exit "$status"
