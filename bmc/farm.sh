#!/usr/bin/env bash
# Repo test: every lib.sh verb against the farm simulator.
# Assumes a running server and farm (how to start them: see example.sh).
# Runs in CI as part of the test job (.github/workflows/deploy.yml).
set -euo pipefail

export BMCLOUD_URL="${BMCLOUD_URL:-http://127.0.0.1:3000}"
cookies="$(mktemp)"
curl -fsSc "$cookies" -X POST "$BMCLOUD_URL/login" -H 'Content-Type: application/json' \
    -d '{"email":"farmer@bmcloud.local","password":"Farmer1!x"}' -o /dev/null
export BMCLOUD_API_TOKEN
BMCLOUD_API_TOKEN=$(curl -fsSb "$cookies" -X POST "$BMCLOUD_URL/api-token" | jq -r .token)
rm -f "$cookies"

. "$(dirname "$0")"/lib.sh

bmc_use_device esp32-sim-01
bmc_wait_online 30
bmc_socket_epoch >/dev/null

head -c 8192 /dev/urandom >"$BMC_WORK/fw.bin"
bmc_flash "$BMC_WORK/fw.bin"

s=$(bmc_stream_open uart0 115200)
bmc_stream_expect "$s" 'tick' 15
bmc_stream_send "$s" 'ping'
bmc_stream_expect "$s" 'ping' 10
bmc_stream_expect_re "$s" 'uart0:' 5
bmc_stream_close "$s"

echo 'farm verbs passed'
