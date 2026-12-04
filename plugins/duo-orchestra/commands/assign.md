---
description: Gemini にタスクを任せる（worktree のブランチで作業）
argument-hint: "<hydrogen|neon|carbon>[:low|medium|high|xhigh] \"依頼内容\""
disable-model-invocation: true
allowed-tools: Bash(${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh:*), Bash(git diff:*), Bash(git log:*), Read
---

ユーザーが Gemini を明示的に指定した（作業を任せる）。引数: $ARGUMENTS

1. 先頭の語をモデル指定（例 `carbon`, `neon:xhigh`）、残りを依頼内容として解釈する
2. 依頼内容を、会話を知らない相手にも通じる依頼文に整える（目的・対象・制約・完了条件）
3. 機密データ（共同研究データ、秘密情報、`.env`）が対象に含まれるなら実行せず確認する。`BLOCKED:` で止まったら一覧をユーザーに見せ、認められたときだけ `--allow-secrets` を付けて呼び直す
4. 未コミットの変更があれば、Gemini からは見えないことを伝える
5. 実行：`${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh <model[:effort]> write "<依頼文>"`。**Bash の `run_in_background` で投げる**（数分〜30 分かかり、前面だと Bash の時間切れで止まる）。終われば通知が来るので、状態を何度も見に行かない。この会話で前に Gemini に頼んだことの続き（追加の質問・直し）なら、前の結果の 1 行目の id を使って `--continue <id>` を付ける（読んだ資料が残っているので速く安い）
6. ブランチ `agy/<id>` の差分を確認し、問題点を添えて「取り込むか」をユーザーに聞く
