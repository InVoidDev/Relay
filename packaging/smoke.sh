#!/usr/bin/env bash
# Starts a packed Relay as a user would, on settings of its own: smoke.sh PROGRAM
set -euo pipefail
program=$1
dir=$(mktemp -d)
native() { if command -v cygpath > /dev/null; then cygpath -w "$1"; else echo "$1"; fi; }
mkdir "$dir/project"
printf '# Hello\n' > "$dir/project/README.md"
printf 'fn main() {}\n' > "$dir/project/main.rs"
RELAY_HOME=$(native "$dir/home"); export RELAY_HOME RELAY_LOG=warn,relay=debug
"$program" --version | tee "$dir/version"
grep -q '^relay [0-9]' "$dir/version"
"$program" "$(native "$dir/project")" "$(native "$dir/project/main.rs")" > "$dir/log" 2>&1 &
pid=$!
trap 'kill $pid 2> /dev/null || true; cat "$dir/log"' EXIT
for _ in $(seq 120); do grep -q "first frame after" "$dir/log" && break; kill -0 $pid; sleep 0.5; done
grep "first frame after" "$dir/log"
# A second start hands its file over and ends.
"$program" "$(native "$dir/project/README.md")" &
second=$!
for _ in $(seq 40); do kill -0 $second 2> /dev/null || break; sleep 0.5; done
if kill -0 $second 2> /dev/null; then echo "the second start did not end"; kill $second; exit 1; fi
sleep 3
kill -0 $pid
if grep -E "ERROR|panicked" "$dir/log"; then exit 1; fi
if [ -n "${SCREENSHOT:-}" ]; then eval "$SCREENSHOT" || echo "no screenshot"; fi
echo "works"
