#!/usr/bin/env bash
# Run as the operator, not as root. Only the reviewed privileged commands use sudo.
set -euo pipefail
exec python3 -I "$(dirname -- "${BASH_SOURCE[0]}")/accept-ar.py" "$@"
