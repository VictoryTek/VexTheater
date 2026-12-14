#!/usr/bin/env bash
# dev.sh — run a command in the flake devShell with cargo's target dir outside the repo.
# Usage: bash scripts/dev.sh cargo clippy --all-targets
#        bash scripts/dev.sh bash -c 'cargo build && cargo test'   # one store copy for several steps
# `path:.` copies the repo into the Nix store per call; CARGO_TARGET_DIR keeps target/ out of it.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/vextheater/target}"
exec nix develop path:. -c "$@"
