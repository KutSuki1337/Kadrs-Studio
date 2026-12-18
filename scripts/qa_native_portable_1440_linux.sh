#!/usr/bin/env bash
# Real FFmpeg/FFprobe proof, actively includes the expensive opt-in 1440p fixtures.
# Linux QA only. Does not launch Windows targets or alter an existing project.
set -euo pipefail
[[ $(uname -s) == Linux ]] || { echo 'This QA harness is Linux only.' >&2; exit 64; }
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
command -v ffmpeg >/dev/null
command -v ffprobe >/dev/null
seed="${1:-${KADRS_NATIVE_1440_FIXTURES:-}}"
[[ -n "$seed" ]] || { echo 'Pass the directory of the original 1440p120/60 MP4 and stereo WAV QA fixtures.' >&2; exit 64; }
seed=$(realpath "$seed")
for f in 'Original Native 120.mp4' 'Original Native 60.mp4' 'Original A1 stereo.wav';do test -s "$seed/$f";done
tmp=$(mktemp -d "${TMPDIR:-/tmp}/kadrs-1440-qa.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
export KADRS_NATIVE_1440_FIXTURES="$seed" KADRS80_INPUT_FIXTURE="$seed"
export KADRS_NATIVE_1440_STATE_TMP="$tmp" KADRS80_QA_WORKSPACE="$tmp"
export KADRS_QA_CADENCE60_SOURCE="$seed/Original Native 60.mp4" KADRS_QA_CADENCE120_OUTPUT="$tmp/cadence-control.mp4"
export RAYON_NUM_THREADS="${RAYON_NUM_THREADS:-2}"
for target in native_portable_1440_state_linux native_portable_1440_render_linux native_portable_1440_negative_linux;do
 cargo test --locked --offline --jobs 1 --test "$target" -- --include-ignored --test-threads 1 --nocapture
done
