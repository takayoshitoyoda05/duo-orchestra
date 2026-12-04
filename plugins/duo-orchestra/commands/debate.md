---
description: Fable（Claude）と Carbon（Gemini）に話し合わせて、より良い答えを出す（読むだけ）
argument-hint: "\"問い\" <対象のファイル・ディレクトリ…>"
disable-model-invocation: true
allowed-tools: Bash(${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh:*), Read, Grep
---

ユーザーが Fable と Carbon の話し合いを明示的に頼んだ。引数: $ARGUMENTS

1. 引数を「問い」と「対象（ファイル・ディレクトリ）」に分ける。対象が無い・曖昧なら、何を見せるかを聞く（リポジトリ全体は渡さない）
2. 問いを、会話を知らない相手にも通じる形に整える（目的・何を決めたいか・判断の基準）。自分の結論や予想は書かない（両者を引きずらないため）
3. 機密データ（共同研究データ、秘密情報、`.env`）が対象に含まれるなら実行せず確認する
4. 時間の目安を伝える：全体で 15〜20 分（Carbon が 1 回数分〜10 分を 3 回）、Fable はサブスクの使用量から引かれる（API 換算で合計 $1〜3 相当）
5. 実行（長いので Bash の `run_in_background` で）：
   `${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh debate "<問い>" --files <対象…>`
   git の外の資料なら `--files` の代わりに `--dir <path>`。往復を増やすなら `--rounds 2`、Carbon の深さは `--carbon high`
6. `BLOCKED:` で止まったら一覧をユーザーに見せ、認められたときだけ `--allow-secrets` を付けて呼び直す
7. 結果（最終回答。手直しが入らなかったときは Carbon の検証も）を伝える。**最後の判断は自分がする**：
   - 合意した点でも、数字・固有名詞・ファイル:行は確かめてから使う
   - 残る相違点は、両者の根拠を並べ、どちらが正しいか（または何を確かめれば決まるか）を自分の判断として添える
   - やり取りの全文は出力の末尾のファイル。必要なところだけ読む
