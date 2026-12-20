#!/bin/sh
# Close the public endpoint and stop Alewo-Hub.
set -eu
exec "$(dirname -- "$(readlink -f -- "$0")")/scripts/alewo-hub" "$@" stop
