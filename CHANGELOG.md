# Changelog

## 1.1.0 (2026-12)
- Hook: only a few explicit, simple `agy-run.sh` call shapes are allowed without asking. Any other command that runs the plugin's scripts, writes its config, or sets its environment variables asks first. Read-only commands (cat, grep, sed -n, git log, ...) are left alone. Path options are limited to relative paths inside the working directory.
- `--allow-secrets` no longer bypasses checks that could not be completed (file-count limit reached, links pointing outside the checked tree, special files). Those stop the run. BLOCKED and ERROR messages no longer suggest how to switch the protections off; they tell the agent to show the message to the user.
- Write sandbox: the default allowed commands no longer include `python3`, `pytest` or `uv`. The sandbox that runs your tests no longer gets the Gemini sign-in files.
- Stop words: a warning is printed when there are none; a `deny-words` file with a BOM or invalid UTF-8 is now an error.
- `scripts/devaccel-review.py` only deletes its working copy when it carries a marker file (`.devaccel-review-scratch`) and is not the home directory, the current directory, `/`, the repository root or a parent of them.
- Build: `rust/build.sh` uses `--locked --offline`. `*.pyc` is ignored.
- Tests no longer touch the real home directory or the real temporary directory by default.

## 1.0.x (2026-12)
- 公開前の安全の点検を反映：箱の PID 1 から環境変数が読めた件、write 前の uv sync の順番、リポジトリに仕込んだ .agy、bwrap が無いときの既定、秘密情報の点検の形・名前・UTF-16・2 進・大きいファイル、--attach の範囲、助言役・添付への AGY_PRESEND_CMD
- README に「守れること・守れないこと」、英語の README
- フックが export・declare・printf -v・read・+=・引用符の外の変数名でも確認を出す

## 1.0.0 (2026-12-04)
- 以前 `gemini` という名前で開発していたプラグイン（1.15.6）を改名して公開用にした
