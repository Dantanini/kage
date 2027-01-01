#!/bin/bash
# Prefer the separately built read-only helper; keep source-only installs usable.
set -uo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -x "$root/target/release/kage-busy" ]; then
    exec "$root/target/release/kage-busy" "$@"
fi
exec python3 "$root/scripts/family_busy.py" "$@"
