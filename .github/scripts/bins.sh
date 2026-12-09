#!/usr/bin/env bash
# Prints the names of the workspace's binary targets, one per line (none while rookery is only a
# library). The musl, Android and release jobs check and ship exactly these.
set -euo pipefail

cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[].targets[] | select(.kind | index("bin")) | .name' \
  | sort -u
