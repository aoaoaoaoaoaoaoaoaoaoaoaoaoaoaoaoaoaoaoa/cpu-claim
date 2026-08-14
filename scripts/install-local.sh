#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
LIBEXEC_DIR="${HOME}/.local/libexec"

if [[ ${1:-} == --uninstall ]]; then
  rm -f -- \
    "${BIN_DIR}/cpu-claim" \
    "${LIBEXEC_DIR}/cpu-lanes" \
    "${LIBEXEC_DIR}/lean-core-cap"
  printf 'removed cpu-claim and cpu-lanes\n'
  exit 0
fi
if [[ $# -ne 0 ]]; then
  printf 'usage: %s [--uninstall]\n' "$0" >&2
  exit 64
fi

cargo build --manifest-path "${ROOT}/Cargo.toml" --release --locked --package cpu-claim
TARGET="$({
  cargo metadata --format-version 1 --no-deps --manifest-path "${ROOT}/Cargo.toml" |
    jq -er '.target_directory'
})/release/cpu-claim"

install -d -m 755 -- "$BIN_DIR" "$LIBEXEC_DIR"
install_atomically() {
  local source=$1
  local destination=$2
  local stage
  stage="$(mktemp "${destination}.XXXXXX")"
  trap 'rm -f -- "${stage}"' RETURN
  install -m 755 -- "$source" "$stage"
  mv -f -- "$stage" "$destination"
  trap - RETURN
}

install_atomically "$TARGET" "${BIN_DIR}/cpu-claim"
install_atomically "${ROOT}/assets/cpu-lanes" "${LIBEXEC_DIR}/cpu-lanes"
install_atomically "${ROOT}/assets/lean-core-cap" "${LIBEXEC_DIR}/lean-core-cap"
printf 'installed cpu-claim and cpu-lanes\n'
