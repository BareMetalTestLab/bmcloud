# BM test library: all the machinery lives here so the tests stay linear.
# A test sources this file and calls the bmc_* verbs:
#
#   bmc_use_device NAME               resolve a device name → id
#   bmc_wait_online [timeout]         wait for the stand socket
#   bmc_flash FILE [self]             upload + wait for the job to finish
#   bmc_socket_epoch                  current ws_connected_since (0 offline)
#   bmc_wait_reboot EPOCH [timeout]   a newer socket: the stand rebooted
#   bmc_stream_open PERIPH [BAUD]     open a stream → echoes its id
#   bmc_stream_expect ID PAT [secs]   wait until PAT appears in the stream
#   bmc_stream_expect_re ID RE [secs] the same, an extended regex
#   bmc_stream_send ID TEXT           write a line toward the DUT
#   bmc_stream_close ID               close the stream
#
# Env: BMCLOUD_URL, BMCLOUD_API_TOKEN (required), JOB_TIMEOUT_SECS.
# Requires curl (7.76+, for --fail-with-body) and jq. Open streams are
# closed and the scratch dir removed on exit. Progress goes to stderr,
# so verb output stays capturable.
#
# Contracts: the verbs are the user-facing API of the cloud — they change
# additively only, a served library must not break a running CI. Streams
# are text-oriented: expect matches decoded bytes, NUL bytes are dropped.

BMCLOUD_URL="${BMCLOUD_URL:-https://bmcloud.ru}"
JOB_TIMEOUT_SECS="${JOB_TIMEOUT_SECS:-300}"

: "${BMCLOUD_API_TOKEN:?set BMCLOUD_API_TOKEN (a cloud API token)}"
command -v curl >/dev/null || { echo 'FAIL: curl is required' >&2; exit 1; }
command -v jq >/dev/null || { echo 'FAIL: jq is required' >&2; exit 1; }

BMC_WORK="$(mktemp -d)"
BMC_DEVICE_ID=
: >"$BMC_WORK/open-streams"

_bmc_say() { printf '\n== %s\n' "$*" >&2; }
_bmc_die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

bmc_api() { # bmc_api METHOD PATH [BODY] [CONTENT_TYPE] — BODY: inline string or @file
    local method=$1 path=$2 data=${3:-} ct=${4:-application/json} out rc=
    local args=(-sS --fail-with-body -X "$method" -H "Authorization: Bearer $BMCLOUD_API_TOKEN")
    if [ -n "$data" ]; then
        args+=(--data-binary "$data" -H "Content-Type: $ct")
    fi
    out=$(curl "${args[@]}" "$BMCLOUD_URL$path") || rc=$?
    if [ -n "$rc" ]; then
        if [ -n "$out" ]; then printf '%s\n' "$out" >&2; fi # the server's error body
        return 1
    fi
    printf '%s' "$out"
}

bmc_hex2str() { # bmc_hex2str HEX — decode to stdout
    local i=1
    while [ "$i" -le "${#1}" ]; do
        printf "\\x${1:i-1:2}"
        i=$((i + 2))
    done
}

# ------------------------------------------------------------------ device

bmc_use_device() { # bmc_use_device NAME
    local name=${1:-}
    [ -n "$name" ] || _bmc_die "usage: bmc_use_device NAME"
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
# Several streams may be open at once; each verb takes the id echoed by
# bmc_stream_open. State is files under BMC_WORK: a capture-safe store
# ($(...) runs the open in a subshell, variable state would not survive it).

_bmc_stream_known() { # _bmc_stream_known ID — die unless opened here
    case $1 in
        '' | *[!0-9]*) _bmc_die "stream id expected, got '$1'" ;;
    esac
    [ -f "$BMC_WORK/stream-$1.log" ] || _bmc_die "unknown stream '$1': open it with bmc_stream_open first"
}

bmc_stream_open() { # bmc_stream_open PERIPH [BAUD] → echoes the stream id
    local periph=${1:-} baud=${2:-}
    [ -n "$periph" ] || _bmc_die "usage: bmc_stream_open PERIPH [BAUD]"
    [ -n "$BMC_DEVICE_ID" ] || _bmc_die "no device: call bmc_use_device first"
    local body sid
    body=$(jq -n --arg p "$periph" --argjson b "${baud:-null}" '{ periph: $p, baud: $b }')
    sid=$(bmc_api POST "/devices/$BMC_DEVICE_ID/streams" "$body" | jq -r .stream_id)
    case $sid in
        '' | *[!0-9]*) _bmc_die "stream open on '$periph' failed" ;;
    esac
    : >"$BMC_WORK/stream-$sid.log"
    printf -- '-1' >"$BMC_WORK/cursor-$sid" # seq starts at 0: -1 reads the first chunk too
    echo "$sid" >>"$BMC_WORK/open-streams"
    _bmc_say "stream $sid on $periph"
    echo "$sid"
}

_bmc_stream_wait() { # _bmc_stream_wait ID PAT TIMEOUT_SECS MODE(F|E)
    local sid=$1 pat=$2 timeout=$3 mode=$4 waited=0 resp
    _bmc_stream_known "$sid"
    local cur="$BMC_WORK/cursor-$sid" log="$BMC_WORK/stream-$sid.log"
    while :; do
        resp=$(bmc_api GET "/streams/$sid/data?cursor=$(cat "$cur")") || _bmc_die "stream read failed"
        jq -r .cursor <<<"$resp" >"$cur"
        while IFS= read -r hex; do
            if [ -n "$hex" ]; then bmc_hex2str "$hex" >>"$log"; fi
        done < <(jq -r '.chunks[].data' <<<"$resp")
        if grep -q"$mode" -- "$pat" "$log"; then
            return 0
        fi
        if [ "$waited" -ge "$timeout" ]; then
            if [ "$mode" = F ]; then
                printf 'FAIL: expected %q within %ss; last bytes:\n' "$pat" "$timeout" >&2
            else
                printf 'FAIL: expected /%s/ within %ss; last bytes:\n' "$pat" "$timeout" >&2
            fi
            tail -c 400 "$log" >&2
            exit 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
}

bmc_stream_expect() { # bmc_stream_expect STREAM_ID PATTERN [TIMEOUT_SECS=10]
    [ $# -ge 2 ] || _bmc_die "usage: bmc_stream_expect STREAM_ID PATTERN [TIMEOUT_SECS]"
    _bmc_stream_wait "$1" "$2" "${3:-10}" F
}

bmc_stream_expect_re() { # bmc_stream_expect_re STREAM_ID REGEX [TIMEOUT_SECS=10]
    [ $# -ge 2 ] || _bmc_die "usage: bmc_stream_expect_re STREAM_ID REGEX [TIMEOUT_SECS]"
    _bmc_stream_wait "$1" "$2" "${3:-10}" E
}

bmc_stream_send() { # bmc_stream_send STREAM_ID TEXT — a line toward the DUT
    [ $# -ge 2 ] || _bmc_die "usage: bmc_stream_send STREAM_ID TEXT"
    _bmc_stream_known "$1"
    bmc_api POST "/streams/$1/data" "$2"$'\n' application/octet-stream >/dev/null
}

bmc_stream_close() { # bmc_stream_close STREAM_ID
    local sid=${1:-}
    _bmc_stream_known "$sid"
    bmc_api DELETE "/streams/$sid" >/dev/null || true
    rm -f "$BMC_WORK/stream-$sid.log" "$BMC_WORK/cursor-$sid"
    grep -vxF "$sid" "$BMC_WORK/open-streams" >"$BMC_WORK/open-streams.tmp" || true
    mv "$BMC_WORK/open-streams.tmp" "$BMC_WORK/open-streams"
}

_bmc_stream_close_all() {
    local s
    while IFS= read -r s; do
        if [ -n "$s" ]; then bmc_api DELETE "/streams/$s" >/dev/null 2>&1 || true; fi
    done <"$BMC_WORK/open-streams"
    : >"$BMC_WORK/open-streams"
}

trap '_bmc_stream_close_all; rm -rf "$BMC_WORK"' EXIT
