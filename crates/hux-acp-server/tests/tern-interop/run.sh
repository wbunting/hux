#!/usr/bin/env bash
# Tern ⇄ hux ACP interop smoke test. Offline: the wrapped provider is
# stub_agent.py, and hux runs with an empty HOME and only PATH inherited.
#
#   ./run.sh                 # test the hux on PATH
#   ./run.sh /path/to/hux  # test a specific build
#
# Builds the harness into $CARGO_TARGET_DIR (default: ./target).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
hux="${1:-$(command -v hux)}"
command -v python3 >/dev/null || { echo "python3 is required for the stub agent" >&2; exit 2; }
cargo build --quiet --manifest-path "$here/Cargo.toml"
target="${CARGO_TARGET_DIR:-$here/target}"
exec "$target/debug/tern-acp-interop" "$hux" "$here/stub_agent.py"
