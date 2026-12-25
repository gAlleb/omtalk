#!/bin/bash
# Run from the repository root. Start a private bus, audio server and null sink.
# The policy-only profile deliberately leaves hardware discovery disabled.
set -euo pipefail

if [[ $# == 0 ]]; then
    test_bin=$(cargo test --locked -p omtalk --bin omtalk --no-run --message-format=json |
        python3 -c '
import json, sys
tests = [o["executable"] for o in map(json.loads, sys.stdin)
         if o.get("executable") and o["target"]["name"] == "omtalk" and o["profile"]["test"]]
[executable] = tests
print(executable)')
    exec dbus-run-session -- bash "$0" "$test_bin"
fi

dir=$(mktemp -d /tmp/omtalk-audio.XXXXXXXX)
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait || true
    rm -rf -- "$dir"
}
trap cleanup EXIT
export HOME="$dir" XDG_RUNTIME_DIR="$dir" XDG_CONFIG_HOME="$dir/config"
export XDG_STATE_HOME="$dir/state" XDG_CACHE_HOME="$dir/cache" GIO_USE_VFS=local
export PIPEWIRE_RUNTIME_DIR="$dir" PULSE_SERVER="unix:$dir/pulse/native"
export PULSE_SINK=omtalk_audio_test PULSE_SOURCE=omtalk_audio_test.monitor
unset PULSE_COOKIE PULSE_RUNTIME_PATH PIPEWIRE_REMOTE

wait_socket() {
    for _ in {1..100}; do
        if [[ -S "$1" ]]; then return 0; fi
        sleep .05
    done
    cat "$dir"/*.log >&2
    return 1
}
pipewire >"$dir/server.log" 2>&1 &
pids+=("$!")
wait_socket "$dir/pipewire-0"
wireplumber -p policy >"$dir/policy.log" 2>&1 &
pids+=("$!")
pipewire-pulse >"$dir/pulse.log" 2>&1 &
pids+=("$!")
wait_socket "$dir/pulse/native"
pactl load-module module-null-sink sink_name="$PULSE_SINK" >/dev/null
for _ in {1..100}; do
    if pactl list short sources | awk '{print $2}' | grep -Fxq "$PULSE_SOURCE"; then break; fi
    sleep .05
done
[[ $(pactl list short sources | awk '{print $2}') == "$PULSE_SOURCE" ]] || {
    echo "Expected only the virtual monitor" >&2
    exit 1
}
kill -0 "${pids[@]}"
"$1" --ignored --exact audio::device_tests::virtual_device_play_pause_seek_stop_and_record
