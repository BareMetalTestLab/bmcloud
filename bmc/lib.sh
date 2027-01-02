# BM test library: all the machinery lives here so the tests stay linear.
# A test sources this file and calls the bmc_* verbs:
#
#   bmc_use_device                    resolve DEVICE_NAME → id
#   bmc_wait_online [timeout]         wait for the stand socket
#   bmc_flash FILE [self]             upload + wait for the job to finish
#   bmc_socket_epoch                  current ws_connected_since (0 offline)
#   bmc_wait_reboot EPOCH [timeout]   a newer socket: the stand rebooted
#   bmc_open PERIPH [BAUD]            open a peripheral stream
#   bmc_expect PATTERN [timeout]      wait until PATTERN appears in the stream
#   bmc_send TEXT                     write a line toward the DUT
#   bmc_close                         close the stream
#
# Env: BMCLOUD_URL, BMCLOUD_API_TOKEN (required), DEVICE_NAME,
#      JOB_TIMEOUT_SECS. Requires curl and jq.
# The open stream is closed and the scratch dir removed on exit.

BMCLOUD_URL="${BMCLOUD_URL:-https://bmcloud.ru}"
DEVICE_NAME="${DEVICE_NAME:-bmcloud-ci-esp32-c5}"
JOB_TIMEOUT_SECS="${JOB_TIMEOUT_SECS:-300}"

: "${BMCLOUD_API_TOKEN:?set BMCLOUD_API_TOKEN (a cloud API token)}"
command -v curl >/dev/null || { echo 'FAIL: curl is required' >&2; exit 1; }
command -v jq >/dev/null || { echo 'FAIL: jq is required' >&2; exit 1; }

BMC_WORK="$(mktemp -d)"
BMC_DEVICE_ID=
BMC_STREAM=
BMC_CURSOR=0
BMC_LOG="$BMC_WORK/stream.log"

_bmc_say() { printf '\n== %s\n' "$*"; }
_bmc_die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

bmc_api() { # bmc_api METHOD PATH [BODY] [CONTENT_TYPE] — BODY: inline string or @file
    local method=$1 path=$2 data=${3:-} ct=${4:-application/json}
    if [ -n "$data" ]; then
        curl -fsS -X "$method" --data-binary "$data" \
            -H "Authorization: Bearer $BMCLOUD_API_TOKEN" -H "Content-Type: $ct" "$BMCLOUD_URL$path"
    else
        curl -fsS -X "$method" -H "Authorization: Bearer $BMCLOUD_API_TOKEN" "$BMCLOUD_URL$path"
    fi
}

bmc_hex2str() { # bmc_hex2str HEX — decode to stdout
    local i=1
    while [ "$i" -le "${#1}" ]; do
        printf "\\x${1:i-1:2}"
        i=$((i + 2))
    done
}

# ------------------------------------------------------------------ device

bmc_use_device() { # bmc_use_device [NAME]
    local name=${1:-$DEVICE_NAME}
    local ids
    ids=$(
        bmc_api GET /devices | jq -r --arg n "$name" '[.[] | select(.name == $n) | .id] | join(" ")'
    )
    [ -n "$ids" ] || _bmc_die "device '$name' is not registered"
    [ "$ids" = "${ids%% *}" ] || _bmc_die "several devices named '$name' (ids: $ids), delete the stale one"
    BMC_DEVICE_ID=$ids
}

bmc_wait_online() { # bmc_wait_online [TIMEOUT_SECS=60]
    local timeout=${1:-60} waited=0 state
    while :; do
        state=$(bmc_api GET "/device/$BMC_DEVICE_ID/state" | jq -r .state)
        [ "$state" = "online" ] && return 0
        [ "$waited" -ge "$timeout" ] && _bmc_die "device state '$state', wanted online after ${timeout}s"
        sleep 5
        waited=$((waited + 5))
    done
}

bmc_socket_epoch() { # → ws_connected_since, 0 when offline
    bmc_api GET "/device/$BMC_DEVICE_ID/state" | jq -r '.ws_connected_since // 0'
}

bmc_wait_reboot() { # bmc_wait_reboot EPOCH [TIMEOUT_SECS=180]
    local epoch=$1 timeout=${2:-180} waited=0 state since
    while :; do
        read -r state since < <(
            bmc_api GET "/device/$BMC_DEVICE_ID/state" | jq -r '"\(.state) \(.ws_connected_since // 0)"'
        )
        if [ "$state" = "online" ] && [ "$since" != "$epoch" ]; then
            return 0
        fi
        [ "$waited" -ge "$timeout" ] && _bmc_die "the stand did not come back with a new socket after ${timeout}s"
        sleep 5
        waited=$((waited + 5))
    done
}

# ------------------------------------------------------------------- flash

bmc_flash() { # bmc_flash FILE [self] — upload + wait for done, die on failure
    local file=$1 self=${2:-}
    [ -n "$BMC_DEVICE_ID" ] || _bmc_die "no device: call bmc_use_device first"
    local qs="name=$(basename "$file")"
    [ "$self" = "self" ] && qs="$qs&self_update=true"
    local job
    job=$(bmc_api POST "/device/$BMC_DEVICE_ID/flash?$qs" "@$file" application/octet-stream | jq -r .job_id)
    _bmc_say "flash $(basename "$file")${self:+ ($self)} → job $job"

    local waited=0 row status error
    while :; do
        row=$(
            bmc_api GET /jobs | jq -r --argjson j "$job" \
                '.[] | select(.job_id == $j) | "\(.status)\t\(.error // "")"'
        )
        IFS=$'\t' read -r status error <<<"$row"
        [ "$status" = "done" ] && return 0
        [ "$status" = "failed" ] && _bmc_die "job $job failed: $error"
        [ "$waited" -ge "$JOB_TIMEOUT_SECS" ] && _bmc_die "job $job stuck in '$status' after ${JOB_TIMEOUT_SECS}s"
        sleep 5
        waited=$((waited + 5))
    done
}

# ----------------------------------------------------------------- stream

bmc_open() { # bmc_open PERIPH [BAUD]
    local periph=$1 baud=${2:-}
    [ -n "$BMC_DEVICE_ID" ] || _bmc_die "no device: call bmc_use_device first"
    local body
    body=$(jq -n --arg p "$periph" --argjson b "${baud:-null}" '{ periph: $p, baud: $b }')
    BMC_STREAM=$(bmc_api POST "/devices/$BMC_DEVICE_ID/streams" "$body" | jq -r .stream_id)
    BMC_CURSOR=0
    : >"$BMC_LOG"
    _bmc_say "stream $BMC_STREAM on $periph"
}

bmc_expect() { # bmc_expect PATTERN [TIMEOUT_SECS=10] — literal match in the stream
    local pat=$1 timeout=${2:-10} waited=0 resp
    [ -n "$BMC_STREAM" ] || _bmc_die "no open stream: call bmc_open first"
    while :; do
        resp=$(bmc_api GET "/streams/$BMC_STREAM/data?cursor=$BMC_CURSOR") || _bmc_die "stream read failed"
        BMC_CURSOR=$(jq -r .cursor <<<"$resp")
        while IFS= read -r hex; do
            [ -n "$hex" ] && bmc_hex2str "$hex" >>"$BMC_LOG"
        done < <(jq -r '.chunks[].data' <<<"$resp")
        if grep -qF -- "$pat" "$BMC_LOG"; then
            return 0
        fi
        if [ "$waited" -ge "$timeout" ]; then
            printf 'FAIL: expected %q within %ss; last bytes:\n' "$pat" "$timeout" >&2
            tail -c 400 "$BMC_LOG" >&2
            exit 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
}

bmc_send() { # bmc_send TEXT — a line toward the DUT
    [ -n "$BMC_STREAM" ] || _bmc_die "no open stream: call bmc_open first"
    bmc_api POST "/streams/$BMC_STREAM/data" "$1"$'\n' application/octet-stream >/dev/null
}

bmc_expect_re() { # bmc_expect_re REGEX [TIMEOUT_SECS=10] — ERE match in the stream
    local pat=$1 timeout=${2:-10} waited=0 resp
    [ -n "$BMC_STREAM" ] || _bmc_die "no open stream: call bmc_open first"
    while :; do
        resp=$(bmc_api GET "/streams/$BMC_STREAM/data?cursor=$BMC_CURSOR") || _bmc_die "stream read failed"
        BMC_CURSOR=$(jq -r .cursor <<<"$resp")
        while IFS= read -r hex; do
            [ -n "$hex" ] && bmc_hex2str "$hex" >>"$BMC_LOG"
        done < <(jq -r '.chunks[].data' <<<"$resp")
        if grep -qE -- "$pat" "$BMC_LOG"; then
            return 0
        fi
        if [ "$waited" -ge "$timeout" ]; then
            printf 'FAIL: expected /%s/ within %ss; last bytes:\n' "$pat" "$timeout" >&2
            tail -c 400 "$BMC_LOG" >&2
            exit 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
}

bmc_close() {
    if [ -n "$BMC_STREAM" ]; then
        bmc_api DELETE "/streams/$BMC_STREAM" >/dev/null || true
        BMC_STREAM=
    fi
}

trap 'bmc_close; rm -rf "$BMC_WORK"' EXIT
