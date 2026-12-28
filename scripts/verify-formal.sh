#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TLA_JAR="${TLA2TOOLS_JAR:-$HOME/.cache/formal-verification/tla2tools.jar}"
LAKE_BIN="${LAKE_BIN:-$(command -v lake || echo "$HOME/.elan/bin/lake")}"

echo "==> Running Rust property-based tests"
(cd "$ROOT_DIR" && cargo test pbt --locked)

echo "==> Building Lean 4 formal proofs"
if [ ! -x "$LAKE_BIN" ]; then
  echo "error: lake not found (set LAKE_BIN or install elan)" >&2
  exit 1
fi
(cd "$ROOT_DIR/formal/lean" && "$LAKE_BIN" build)

echo "==> Model checking TLA+ specifications with TLC"
if [ ! -f "$TLA_JAR" ]; then
  echo "error: tla2tools.jar not found at $TLA_JAR (set TLA2TOOLS_JAR)" >&2
  exit 1
fi

TMP_META="$(mktemp -d)"
trap 'rm -rf "$TMP_META"' EXIT

for spec in CleanSafety CopyWorkerPool StagedRemoval; do
  echo "--- TLC: $spec ---"
  java -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
    -workers auto -cleanup -metadir "$TMP_META/$spec" \
    -config "$ROOT_DIR/formal/tla/${spec}.cfg" \
    "$ROOT_DIR/formal/tla/${spec}.tla"
done

echo "==> All formal verifications passed!"
