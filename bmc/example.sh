#!/usr/bin/env bash
# A user test: flash the DUT, talk to a peripheral, wait for data.
# The verbs and everything behind them (auth, polling, hex, timeouts)
# live in lib.sh.
#
# In CI (env: BMCLOUD_URL, BMCLOUD_API_TOKEN, DEVICE_NAME):
#   curl -fsSL https://bmcloud.ru/bmc.sh -o bmc.sh
#   . ./bmc.sh
#   ./my-test.sh            # your copy of this scenario
#
# Locally against the built-in farm simulator:
#   cd bmcloud-server
#   BMCLOUD_BIND_ADDR=127.0.0.1:3000 cargo run                # terminal 1: server
#   BMCLOUD_URL=http://127.0.0.1:3000 cargo run --bin farm    # terminal 2: 10 stands
#   curl -fsSc /tmp/c -X POST http://127.0.0.1:3000/login -H 'Content-Type: application/json' \
#       -d '{"email":"farmer@bmcloud.local","password":"Farmer1!x"}' -o /dev/null
#   export BMCLOUD_API_TOKEN=$(curl -fsSb /tmp/c -X POST http://127.0.0.1:3000/api-token | jq -r .token)
#   head -c 8192 /dev/urandom > app.bin   # any blob passes on the simulator
#   cd .. && BMCLOUD_URL=http://127.0.0.1:3000 DEVICE_NAME=esp32-sim-01 ./bmc/example.sh
set -euo pipefail
. "$(dirname "$0")"/lib.sh

bmc_use_device "${DEVICE_NAME:?set DEVICE_NAME}"
bmc_flash app.bin

s=$(bmc_stream_open uart0 115200)
bmc_stream_expect "$s" 'tick' 10
bmc_stream_send "$s" 'version'
bmc_stream_expect_re "$s" 'version=\S+' 5
bmc_stream_close "$s"

echo 'example passed'
