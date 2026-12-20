#!/bin/sh
# Start Alewo-Hub, connect Claude Code and Codex on this device, and open the public endpoint.
set -eu
exec "$(dirname -- "$(readlink -f -- "$0")")/scripts/alewo-hub" "$@" up
