#!/usr/bin/env bash
# 本体は Rust 版（bin/agy-run）。無い・実行できないときは止める（以前の Python 版は止める語・依頼文の点検・環境変数の
# 掃除が無く、安全の抜け道になっていたので 1.14.14 で消した）
d="$(dirname "$(readlink -f "$0")")"
if [ -x "$d/../bin/agy-run" ]; then
    exec "$d/../bin/agy-run" "$@"
fi
echo "ERROR: Rust 版 bin/agy-run が無い・実行できない。plugins/duo-orchestra/rust/build.sh でビルドする" >&2
exit 2
