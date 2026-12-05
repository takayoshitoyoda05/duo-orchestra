#!/usr/bin/env bash
# Rust 版をビルドして bin/agy-run に置く（agy-run.sh はこれを優先して使う）。テストも流す
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
# ビルドの中間ファイルはプラグインの外に置く（入れた先に写らないように）
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/agy-run-target}"
CARGO="${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}"
# バイナリに作った人のホームのパス（ユーザー名）を埋め込まない（コミットして配るので）
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build"
"$CARGO" build --release --locked --offline
install -m 755 "$CARGO_TARGET_DIR/release/agy-run" ../bin/agy-run.new && mv ../bin/agy-run.new ../bin/agy-run
AGY_RUN="$PWD/../bin/agy-run" ../tests/run-tests -j "${JOBS:-8}" | tail -2
