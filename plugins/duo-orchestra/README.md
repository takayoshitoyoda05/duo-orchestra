# duo-orchestra（Claude Code プラグイン）

Opus を指揮役に、Sonnet と Gemini（Hydrogen / Neon / Carbon）へ低コストで仕事を振る Claude Code プラグイン。

## 構成

```
.claude-plugin/plugin.json
skills/orchestra/SKILL.md   部下の名簿＋判断の原則（Opus が自動で読む）
hooks/guard.py              Bash の前に、agy-run の --allow-secrets・Carbon・debate（batch の allow_secrets・carbon も）と、箱・点検・止める語を弱める環境変数（AGY_SANDBOX・AGY_PASS_ENV・XDG_CONFIG_HOME・HOME など。前置き・export・env・unset）をユーザーの確認（ask）にする（1.1.0 から：明示した単純な形（`${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh <spec> read|write '<依頼>' [--files/--dir 相対パス]`・`stats`・`quota`・`route`）だけ確認なしで通し、agy・devaccel-・.config/agy-run に触れるそれ以外は ask。読むだけのコマンドは何も出さない）
commands/ask.md / assign.md  /duo-orchestra:ask・/duo-orchestra:assign（手動指定）
agents/sonnet-worker.md     Sonnet の部下
scripts/agy-run.sh          公式 agy の呼び出し口（bin/agy-run を呼ぶ。無ければ ERROR）
bin/agy-run                 本体（Rust 版。rust/build.sh で作る）
rust/                       Rust 版のソース（cargo）
tests/                      動きのテスト（偽の agy・claude を使う）
```

## 振り分け

| | 自動 | 手動 |
|---|---|---|
| Sonnet / Hydrogen | Opus が判断 | ― |
| Neon | 控えめに・報告つき（回数上限なし） | `/duo-orchestra:ask` `/duo-orchestra:assign` |
| Carbon | 提案のみ | `/duo-orchestra:ask` `/duo-orchestra:assign`、詰まったときの助言役（`advise`） |

## インストール

```bash
claude plugin marketplace add takayoshitoyoda05/duo-orchestra   # GitHub から（手元に clone したなら そのパス）
claude plugin install duo-orchestra@duo-orchestra
```
同梱の bin/agy-run は Linux x86_64 用。ほかの環境では rust/build.sh で作り直す（Rust・cargo が要る）。

お試しだけなら `claude --plugin-dir ~/duo-orchestra/plugins/duo-orchestra`。編集後は `/reload-plugins`。

### Rust 版を作り直す

```bash
plugins/duo-orchestra/rust/build.sh      # cargo build → bin/agy-run に置く → テスト
```
バイナリはコミットする（入れた先で cargo が要らないように）。実行中に置き換えても、動いている呼び出しは壊れない（子は /proc/self/exe で起動）。

### 直したあとの反映

インストール済みの本体は `~/.claude/plugins/cache/duo-orchestra/duo-orchestra/<版>/` の写し。手で写さず、版を上げて更新する：

```bash
# 1. plugins/duo-orchestra/.claude-plugin/plugin.json の version を上げてコミット
claude plugin marketplace update duo-orchestra
claude plugin update duo-orchestra@duo-orchestra     # 動いているセッションにもそのまま反映される（再起動は要らない）
```

変更の履歴はこのリポジトリの git にある（以前は gemini という名前で、別の場所で開発していた）。

## 使い方

```
/duo-orchestra:ask carbon "この設計どう思う？"
/duo-orchestra:ask neon:xhigh "このバグの原因は？"
/duo-orchestra:assign neon "tests/ にテストを追加して"
/duo-orchestra:debate "この評価方法で結論を出してよいか" docs/exp.md results/summary.csv
```

### write のテスト自動差し戻し（`--test`・Rust 版だけ）

`agy-run.sh neon write "依頼" --test "<シェルのコマンド>" [--fix-rounds N]`（N は 0〜5・既定 2。`--continue` の write にも、batch の tasks.json の `"test"`・`"fix_rounds"` にも付けられる（tasks.json のキーは spec・mode・task・dir・auto・continue・allow_secrets・files・out・test・fix_rounds・kind・deny・from）。read には付けられない：ERROR・終了コード 2）。

- 最初の write の依頼文には「作業のあとに agy-run が `<コマンド>` を箱の中で流す。自分で何度も走らせなくてよい（確かめるなら最後に 1 回まで）」を足す（1.14.9。足さないと Gemini が自前のテストを繰り返し、同じ品質のまま 1 本が最長 505 秒かかった。クーポン機能・各 5 本で平均 228 秒 → 125 秒、隠しテストはどちらも 43/43）
- 流れ：いつもの write（agy が書く → 差分をコミット）→ worktree でテストを実行 → 0 なら終わり。0 以外なら出力の先頭 40 行と末尾 80 行（16KB まで）を渡し、同じ会話・同じ worktree・同じブランチで直させてコミット → 再テスト。N 回まで
- テストは箱の中で動く（ホーム・/tmp などは隠れ、書けるのは worktree だけ・ネットなし）。箱は agy と同じ隠し方（点検しなかったディレクトリ・入れ子の `.git` も隠す。各テストの前に worktree を点検し直し、手直しで秘密情報らしいものが書かれていたら BLOCKED・終了コード 4で止める。`--allow-secrets` で進む）。環境変数は agy の箱より少ない最小限（PATH・HOME・LANG・LC_*・TERM・TZ・USER・LOGNAME と `AGY_PASS_ENV`）。**箱が使えないとき（bwrap が無い・`AGY_SANDBOX=0`）は ERROR・終了コード 2**（`AGY_SANDBOX=1` で bwrap が無いのも同じ）。Gemini が書いたコードを箱なしで動かしてよいときだけ `AGY_TEST_UNBOXED=1`（警告を出し、環境変数は同じ最小限）。時間の上限は `AGY_TEST_TIMEOUT`（既定 600 秒・超えたら失敗）。出力は全部 `runs/<id>.test<k>.log`。最初のテストが落ちたら元のコミットでも 1 回流し（`runs/<id>.base.log`・通ったときは流さない）、終了コードと出力の末尾が同じなら、手直しを 1 回だけ回し（先にテストを書いておく依頼もあるため）、そのあとも同じなら環境か元から落ちているテストとみなして止める（終了コード 1・route の理由は infra）。手直しに渡す出力は先頭 40 行と末尾 80 行（合わせて 16KB まで）。手直しのあとも数字を除いて同じ失敗なら打ち切る。最初の write も含め、元のコミットからテストのファイルが変わっていて通ったときは WARN
- 手直しでテストらしいファイル（test/tests/spec のディレクトリ・`test_*.py`・`*_test.*`・`*.test.*`・`*.spec.*`）が変わると `WARN: 手直しでテストのファイルが変わった: …` を出し、meta に残す（止めない。確かめるのは指揮役）
- 出力：write のあとに `--- テスト（k 回目） ---` と結果 1 行、落ちたら末尾 15 行。最後に `テスト: 通った（手直し k 回）` か `テスト: N 回直しても通らない（最後の出力 …）`。終了コードは、最後に通れば 0・通らなければ 1。手直しの id と、続けるための最後の id も出る
- meta に `test`・`test_rounds`（各回の rc・秒・手直しの id）・`test_ok`。usage.csv は手直しの agy 呼び出しも 1 行ずつ
- 根拠（実測）：1600 行のコードを直させる write で、差し戻しなしは 4 本とも隠しテスト 6/7。落ちたテストの出力を `--continue` で 1 回渡すと 4 本とも 7/7（追加 33〜59 秒）

### 振り分け（`route`・`quota`・`statusline`・`budget`）

```bash
agy-run.sh route impl --files src/a.py   # 誰に振るか（Haiku/Sonnet/Opus/Hydrogen/Neon/review）と次点・理由・目安トークン
agy-run.sh route impl --parallel 4       # 独立した作業 4 つを Claude と Gemini に割り振る案
agy-run.sh route impl --only gemini      # 候補を Gemini（または claude）だけに絞る（道具が側を決めているとき。混ぜない・--parallel と併用不可）
agy-run.sh route --result impl haiku ok --seconds 100 --tokens 75000   # 結果を戻す（目安と順位が実測に置き換わる）
agy-run.sh route --result impl haiku ng --reason timeout                # ng には理由（blocked|infra|quota|timeout|test|model）
agy-run.sh quota [--refresh]             # Claude・Gemini の残り枠・ゆとり・判定、Gemini 1 回あたりの枠の消費
agy-run.sh budget [auto|claude|gemini|balanced]   # 既定 auto（残り枠から自動）。固定は明示の指示のときだけ
```
- route は種類・対象の行数・両方の残り枠（戻るまでの時間との比＝ゆとり）・目安トークン×単価・実績で並べる。Fable・Carbon は出さない
- 並べ替えの費用は「目安トークン×単価 ÷ ならした成功率」。目安トークンは (既定の目安×3 ＋ 記録の合計) ÷ (3 ＋ 件数) に今回の行数の係数を掛ける（記録は (種類, 担当) ごとに直近 20 件・30 日以内。行数が分かる記録は行数の係数で割って正規化）。成功率は (ok + 2×0.8) ÷ (n + 2) でならす（記録が無ければ 0.8）
- 降格は n ≥ 4 かつ ならした率 < 0.6。ただし最後の記録が 7 日より古ければ降格しない（再挑戦）。ng の理由（routes.csv の 8 列目 reason）が blocked・infra・quota の記録は n に入れない（送る前の検査で止めた・テストのコマンドが動かない・枠切れは担当の腕前と関係がない）。timeout・test・model（と理由なし）は数える
- 1 位が Claude（haiku・sonnet・opus）のときは最後に `記録: agy-run.sh route --result <種類> <担当> ok|ng --seconds S --tokens T` を出す（そのまま貼れる）。Claude が枠切れで 1 位が Claude 以外にならないときは「Claude 枠切れ：…」の 1 行を出す
- Claude に余裕があるとき（Claude の枠に上限が無い（statusline に rate_limits が来ない）、または budget の判定が「Claude を節約」でない）、並べ替えの対象が Claude の候補同士なら、費用でなく**期待時間**（目安の秒 ÷ ならした成功率）の短い順にする。目安の秒はトークンと同じ形：(既定の秒 × 3 ＋ 記録の秒の合計) ÷ (3 ＋ 件数)（記録は routes.csv の seconds 列。行数で正規化）。既定の秒は実測に合わせた値（haiku impl 100・sonnet impl 50・sonnet impl-repo 300・opus 120（impl-repo 450）・hydrogen read 60/write 180（low の write 110）・neon 300 など。rust/src/route.rs の default_secs）。Claude と Gemini の間は費用のまま（Gemini の枠を使い分けるため）。debug・review・perf は品質で並べ、費用では並べ替えない（perf は neon:high が先。Gemini を節約するときは sonnet が先）。1 件ずつの route は、直近 24 時間の同じ種類の 1 位がもう一方の側を下限（`AGY_ROUTE_MIX`、既定 0.25。0 で切る）より少なくしか出していなければ、今回はもう一方の最上位を 1 位にする（auto のとき・impl/impl-repo/perf/ask/read/grade だけ。枠切れ・降格中・budget 固定では混ぜない。記録は `route-picks.csv`）。`--parallel N` では節約する側を 3 割ほどまで、もう一方を 7 割までにする。「目安:」の行は `haiku 約 75k・約 2 分（費用 41）` の形で、時間で並べたときは「順位:」の行が付く
- routes.csv の tokens は in+out（think は out に含まれるので足さない）。`--continue` の usage は会話の累積なので、前の実行の累積を引いた今回の分を記録する（下の「ログ」）
- debug の候補には neon:high の read が最後に入る（Claude が枠切れのときの代わり）。handoff・review（400 行未満）にも neon が入る
- Claude の残り枠は Claude Code のステータスライン（`"statusLine": {"type":"command","command":"…/scripts/agy-run.sh statusline"}`）から取る。rate_limits が来ない（Ultra）なら「制限なし」
- Gemini を呼ぶたびに前後の残り枠を `~/.local/state/agy-run/quota.csv` に記録（`AGY_QUOTA=0` で止める）。tokens 列（4 つの合計）のほか、13 列目の後ろに in_tok・out_tok・think_tok・cache_tok を足した（今回の分。古い 13 列の行も読める）
- Gemini の取得に失敗したときは古いキャッシュを使うが、6 時間より古いものは「不明」として budget・route の判定に使わない

### 途中での引き継ぎ（`handoff`・`--from`）

```bash
agy-run.sh handoff <rid> [--to haiku|sonnet|opus|hydrogen|neon] [--kind <種類>]   # 止まった write を別の担当に引き継ぐ
agy-run.sh neon write "<元の依頼>" --from <rid>                                   # 前のブランチの先端から新しい worktree で続ける
```
- 時間切れ・失敗・テスト不通過の write は worktree とブランチ `agy/<rid>` が残る。handoff は `.agy/runs/<rid>.handoff.md`（元の依頼・状態・差分・最後のテスト・答えの末尾。秘密情報らしい行は省く）を書き、次の担当（`--to` 無しなら route の種類 handoff の順位で止まった担当を除く 1 位。Claude に余裕があれば時間の短い sonnet になりやすい）とそのまま使える呼び方を出す
- Gemini には `write … --from <rid>`（メモを依頼文の先頭に付ける。前の worktree・ブランチは触らない・`--continue` とは併用不可・batch のキーは `"from"`）、Claude には Agent の依頼文

### 助言役（`advise`。Fable・Carbon）
Fable・Carbon は作業者でなく、詰まったときの短い助言役として使う。道具は持たせず、材料だけを見て「見立て・次にすること・避けること」を 15 行まで（20 行で切る）で返す。コードは書かせない。材料は、元の依頼・元のコミット（`--from` の続きは根までたどる）からの差分（関数ごと。40KB を超えるなら普通の差分）・今回のテストの出力の末尾（秘密情報らしい行は省く）・前に聞いた助言（効かなかったものとして）。
- 自動で聞くのは詰まったときだけ：`--test` の直しが 1 回失敗したとき（次の直しの依頼に見立てを添える。前回と同じ失敗でも、助言をもらったら 1 回は直させる）と、`handoff` の前（引き継ぎメモに足す）。1 回の `--test` で 1 回まで
- 出過ぎないための上限：1 つの作業（直し・handoff・--from の続きも同じ作業）で 2 回まで（`AGY_ADVISOR_PER_TASK`）、全体で直近 1 時間に 6 回まで（`AGY_ADVISOR_PER_HOUR`。batch・devaccel の並列で一斉に詰まっても束で呼ばない）。テストの時間切れでは聞かない（材料にならない）。handoff を呼び直したときは前の助言（`runs/<id>.handoff.advice.md`）を使い回す。手で呼ぶ `advise` も同じ上限を通る（作業に結びつかない問いは 1 時間の上限だけ）。超えて聞くなら `--force`（フックが利用者に確認する）。過去の `--test` 87 回（2026-11-25〜12-04）に当てはめると、自動で聞くのは 3 回（3%）
- 相手は残り枠で選ぶ：Claude を節約 → Carbon（low）、Gemini を節約・釣り合い → Fable。枠切れの側は使わない。4 回に 1 回はもう一方へ（片側に寄りきらない）。失敗・時間切れ（`AGY_ADVISOR_TIMEOUT`、既定 120 秒）なら、もう一方へ 1 回だけ回す。固定は `AGY_ADVISOR=fable|carbon`（失敗しても回さない）、止めるのは `AGY_ADVISOR=0`。Carbon の深さは `AGY_ADVISOR_CARBON`（既定 low）、Fable のモデルは `AGY_ADVISOR_FABLE_MODEL`。自動で Carbon を選んだときはフックの確認は出ない（利用者の決めの範囲）
- 手で聞くとき：`agy-run.sh advise "<問い>" [--from <write の id>] [--to fable|carbon] [--deny <語>] [--force]`（`--to carbon`・`--force`・上限の環境変数はフックが確認を求める）
- 材料に秘密情報らしいもの・止める語（`--deny`・`AGY_DENY_WORDS`・deny-words）があれば、また `AGY_PRESEND_CMD` が止めれば聞かない。名前が秘密情報のファイルの差分は材料に入れない。Fable の呼び出しは `usage.csv` に `fable`・種類 `advise` で残る。効き目は `agy-run.sh stats` の「助言役」の行（直しの前に聞いた回数と、そのあと通った回数）
- 実測（2026-12-04、区間の重なりの並び順の不具合）：Fable 14 秒・Carbon（low）20 秒で、どちらも原因と直し方を正しく挙げた

### 並列レビュー（`review`）

```bash
agy-run.sh review "<依頼>" [--files …|--dir <path>] [--n 3] [--spec hydrogen:medium] [--verify-spec neon:medium] [--angles "観点1,観点2"] [--focus "<パス・glob>"] [--redact-map <file.tsv>] [--out <path>] [--kind <種類>]
```

同じ依頼を観点別（仕様・境界値／安全・パスと秘密情報／エラー処理・一貫性）に n 本の read で並列に流し、指摘を合わせて別のモデルに `verify` させる。返るのは「本物（再現つき）」と「要判断」だけ。資料の束と点検は 1 度だけ。Rust 版のみ。`--kind review` を付けると、成否・秒・トークン（子と検証役の合計）を route の実績に担当 `review` として 1 行記録する。

重く読む対象は `--focus "src/**/*.a,lib/"` で指定できる（見せる範囲は変えず、指摘をまずそこから探させる。テストなどは挙動を確かめる材料にさせる）。無指定でも、テストと本体が混ざるときは本体を優先させる。確かめた指摘の一覧（本物・要判断）の各行には path:line が付く。

観点は `--angles "集計の偏り,再開の重複,費用の数え方"` で目的に合わせて変えられる（カンマ区切り。全角の「、」も可）。指定すると n の既定はその個数で、`--n` を併せて指定したら n 本で観点を繰り返す。各担当の依頼文と出力の担当の行に観点が出る。verify（検証役）の判定の 3 区分と依頼文は観点によらず同じ（目的外の指摘の数え分けはしない）。

資料の束に内部の文書名・パスが混ざって `AGY_PRESEND_CMD` で止まるときは `--redact-map <file.tsv>`（各行「元の文字列<TAB>置き換え」。`#` で始まる行と空行は無視）。`--files` の束（`debate`・`review` の束も）にだけ当てる。束を作った直後・点検と送信前の検査の前に、束の中の普通のテキストファイル（NUL を含まない）の中身とファイル名・ディレクトリ名を、長い文字列から先に置き換え、「置き換え: N 件（M ファイル）」と出す。`--dir` や worktree の本物のファイルは書き換えない（`--files` 以外で指定すると ERROR・終了コード 2）。表ファイルは Gemini に見せない。**Gemini の答えに置き換え後の文字列が出てきても元には戻さない**（戻すと元の文字列が出力に混ざり、意図せず共有しうるため）。

実測（2026-12、1600 行のコードに不具合を 6 件埋め込んで採点）：Hydrogen medium ×3 ＋ Neon medium の検証で約 400 秒・埋め込み 6/6（1 件は要判断）＋元からの不具合 11 件。Neon high 1 本＋検証（約 700 秒・6/6＋7 件）より速く、多く見つけた。軽いモデルを何本も回して検証で選ぶ方式は、Cursor Bugbot（8 本並列＋検証役）や研究（Large Language Monkeys 2024 など）と同じ考え。

### 指摘を確かめる（`verify`）

```bash
agy-run.sh verify <レビューの id> [--spec hydrogen|neon[:effort]] [--files …|--dir <path>] [--out <path>]
```

前の read の答え（レビューの指摘）を、別のモデル（既定 `hydrogen:high`）に渡し、1 件ずつ実際に動かして 本物 / 誤り / 要判断 に分けさせる。返すのは件数と「本物（再現つき）」「要判断」だけ（判定の表は全文のファイル）。見せる場所は前と同じ（束・`--dir` はそのまま、worktree なら今の最新コミット）。Carbon は使わない。

実測（2026-12）：本物 4・「確認済み」と書いた誤り 5 の指摘を 60 秒で全部正しく分けた。14 件のレビューでは 122 秒で、採点者と同じ判定。指揮役が読む量は全文の約 1/4。

### 話し合い（`/duo-orchestra:debate`）

Fable（Claude）と Carbon（Gemini）に同じ問いを検討させ、話し合わせてから統合する。手動のみ（Carbon を使うため）。

1. **独立に答える**（並列）：相手を見ずに、結論・主張（根拠・確度・反証のしかた）・不確かな点
2. **相互に検証する**（並列、既定 1 往復。`--rounds N`）：相手の主張ごとに同意／反論／保留と根拠、自分の案の修正版、残る相違点。両方「なし」なら早めに終わる
3. **統合**：Fable が元の問いの形式どおりの最終回答を書き、合意した点・残る相違点（双方の根拠）・確かめるべきことを添える
4. **検証**：Carbon が統合案の誤り・抜け・曲解を指摘する（「異議なし」ならここで終わり）
5. **手直し**：異議があれば Fable が正しい指摘だけ取り入れて書き直し、取り入れなかった指摘を理由つきで挙げる

- 見せるものは `--files` か `--dir` で必ず絞る（リポジトリ全体は不可）。Carbon 側は通常の箱・点検・送信前の検査を通る
- Fable には道具を持たせず、同じ資料を本文に入れて渡す（資料の中の指示で他のファイルを読みに行けない）。上限 `AGY_DEBATE_MAX_BYTES`（既定 300KB）
- やり取りの全文は `.agy/runs/<id>.debate.md`。Fable の呼び出しも `usage.csv` に `fable` として残る（費用は meta に）
- 時間と費用（実測）：全体 12〜20 分、Fable は API 換算 $1〜3 相当（単独なら 1 分・$0.3〜0.5 相当）、Carbon 入力 15〜16 万・出力 10〜14 万トークン
  - Fable は `claude -p` で呼ぶので、ログインがサブスク（claude.ai）ならサブスクの使用量から引かれ、従量課金にはならない。`ANTHROPIC_API_KEY` が設定されていると API の従量課金になる。表示の $ は API 料金に換算した目安
- 効き目（実測、2026-12。答えの出どころを伏せて採点）
  - 案出し（正解が無い問い）：Sonnet・Neon の両方の審査で 1 位（Fable 単独・Carbon 単独・Fable の自己見直しより上）。ただし差は 5 点満点で 0.1〜0.5
  - 不具合探し（正解がある問い、2 題）：見つけた数はどの方法も満点で差なし。Fable 単独は「確認済み」と書いた誤りや具体値の無い根拠が出たが、話し合いでは出なかった
  - 正解が決まる問いなら単独＋確認で足りる。話し合いは、正解が決まりにくい判断や案出しで、時間と費用をかけてよいときに使う

`assign` の結果はブランチ `agy/<id>` に入る。確認してから `git merge`。

スクリプトを直接使う（Opus が自動で振るときもこの形）：

```bash
agy-run.sh hydrogen:low read "依頼文"                 # 1 行目に id
agy-run.sh hydrogen:low read "追加の質問" --continue <id>   # 前の会話の続き（資料を読み直さない）
agy-run.sh neon write "直して" --continue <id>           # write の続きは同じブランチに次のコミット
agy-run.sh neon write "依頼" --test "pytest -q" [--fix-rounds 2]   # （Rust 版だけ）テストで自動の差し戻し（下記）
agy-run.sh neon read "依頼文" --files src/a.py docs/   # 必要なファイルだけ束にして見せる（写す・~ に置換・点検まで自動）
agy-run.sh neon read "依頼文" --out docs/review/x.md   # 全文をその場所にも保存
agy-run.sh batch tasks.json                          # 複数の依頼を並列に（AGY_PARALLEL 本ずつ）
agy-run.sh batch tasks.json --json                   # 最後の 1 行に依頼の順の結果（id・終了コード・状態・write のブランチと worktree）
agy-run.sh clean [--days N | --all]                  # 古い記録・会話・束を消す（既定 7 日より前。write の worktree は消さず、消し方を出す）。uv のキャッシュ（$XDG_CACHE_HOME/agy-run/uv-cache/<リポジトリの印>）は 30 日使っていないものを消す
agy-run.sh stats                                     # 実績：回数・トークン、モデル:深さごとの平均時間・平均トークン
```

`tasks.json` は `[{"spec":"neon:high","mode":"read","task":"…","dir":任意,"files":[…]任意,"out":任意,"auto":任意,"continue":任意,"allow_secrets":任意}, …]`。
結果は依頼ごとの要約と、最後に合計（成否・トークン・時間）の 1 行。

作業場所の外のファイルを資料に渡すときは `--attach <パス>[:<行>-<行>]`（read・write。行番号つきで依頼文に載せる。合計 64KB まで・テキストだけ・名前が秘密情報のファイルと資格情報の置き場（.ssh・.aws・.gnupg・gcloud・.npmrc・*_history など）と、作業場所の外でホームの中の隠しディレクトリ（~/.config など）は、リンクの先も含めて拒む。AGY_PRESEND_CMD も添付に効く・ホームのパスの伏せ字・止める語・秘密情報の点検は依頼文と同じ。batch は `"attach": [...]`）。

複数の `agy-run` を並列で走らせるときは、1 つの bash の中で `&` を付けない（そのシェルが終わると全部止まる）。`batch` を使うか、1 件ずつ別のバックグラウンドの呼び出しにする。

## devaccel とつなぐ（任意）
devaccel を使うプロジェクトでは、`.claude/project.json` に次を書くと Gemini を使える（どちらも既定は無効）。
- `"pr": {"review": {"cmd": ["<このプラグイン>/scripts/devaccel-review.py"]}}`：ship が PR を出した直後に 1 回だけ、差分を Gemini（hydrogen:medium）に見せる。観点は「既存の要素と同じ場所に足されているか」「境界での誤り」。指摘は作業中のセッションに返り、正しいものだけが直されて出し直される。実測（click に引数を足す課題・各 4 本）では、隠れた不具合がレビューなしで 4/4 に残ったのに対し、レビューありでは 0/4。代わりに 1 機能あたり約 130 秒延びる
  - 写しの指定（`DEVACCEL_REVIEW_TREE`）は、devaccel が写しの直下に空のファイル `.devaccel-review-scratch` を作ったフォルダだけを消す。印が無い、またはホーム・作業場所・`/`・リポジトリの根（とそれらの親）を指すときは何も消さず ERROR で終わる（devaccel 側で印を作ること）
- `"parallel": {"external": {"cmd": ["<このプラグイン>/scripts/devaccel-unit.py"], "units": "auto"}}`：ファンアウトの一部の単位を Gemini に書かせる。`auto` は `route impl --parallel N` の割り振りそのまま（節約する側にも 3 割ほどは回し、片側に寄りきらない。Gemini の単位は haiku より遅い：4 件の束で +35%）
- 環境変数 `DEVACCEL_PR_REVIEW=0` で、そのセッションのレビューを止められる

## 必要なもの

- Claude Code
- Antigravity CLI（`agy`）。一度 `agy` を起動して自分でサインインしておく
- Google AI Pro / Ultra（Neon・Carbon は有料プランのみ）
- bubblewrap（`bwrap`。例: `apt install bubblewrap`）。無ければ止まる。箱なしで動かすのは `AGY_SANDBOX=0` を明示したときだけ（フックが確認を出す）
- Linux（同梱の bin/agy-run は x86_64 用。ほかは rust/build.sh で作り直す）

## 守れること・守れないこと

- 守る：Gemini に送る前の秘密情報の点検（名前と、形の分かるキー・トークン）、止める語、`AGY_PRESEND_CMD`、bwrap の箱（ホーム・他のリポジトリ・/run・呼び出し元の環境変数は見えない。write は worktree だけ書ける。テストはネットなし）
- 守れない・限界：
  - 点検は「形の分かるもの」だけ。独自の形式の秘密・圧縮や暗号化された中身・64MB を超えるファイルの中ほどは見落としうる（UTF-16・2 進ファイルも調べる）。本当に出せないものは止める語（deny-words）か、リポジトリから外す
  - 箱は / を読み取り専用で見せ、人のデータの置き場（/home・/mnt・/media・/srv・/tmp・/run）だけを隠す。/opt・/var・/etc や、ほかの場所に置いたリポジトリは見える
  - agy の箱はネットありで、同じマシンの localhost のサービスにも届く。write の前の `uv sync` はリポジトリの build backend を動かしうる（点検の後・同じ箱で動かす）。信頼できないリポジトリでは使わない
  - フック（hooks/guard.py）は誤操作を止めるもの。名前をずらす・スクリプトに包むなどの意図的な回避は止められない
  - 記録（.agy/）はリポジトリの中に置く（git の除外に足す）。git の管理下・リンクの .agy は使わない。記録には依頼文が残るので、共有するアーカイブには入れない（`agy-run.sh clean`）

## 仕様メモ

- モデル ID は `gemini-4-<model>-<effort>`（2026-12-01 に `agy models` で確認済み）。深さ省略時は Carbon=medium、Neon・Hydrogen=high。Carbon に xhigh はない
- 呼び出し形式は `agy --model <id> --add-dir <dir> [--settings <json>] -p "<prompt>"`
- `read` に `--dir <path>` を付けると、worktree を作らずそのディレクトリをそのまま見せる（git に入っていないファイル・資料の束向け）
- 実行の ID は `日時-モデル-PID`（並列で呼んでもぶつからない）
- agy の headless の既定はコマンドを実行する（read でも）。`permissions.allow` は許す一覧を足すだけで絞らず、絞れるのは `permissions.deny`（allow より優先。実測 2026-12-04）。そこで read は `deny: ["command(*)"]` でコマンドを使わせない（1.14.11）。write は `--settings` で worktree への書き込みと `AGY_WRITE_COMMANDS` を許し、守りは箱（bwrap）が担う
- 渡す前の点検：実際に見せる中身（作った worktree、または `--dir` のディレクトリ）に `.env`・鍵ファイル・トークンらしい文字列・認証情報入りの URL があれば止める（終了コード 4、`BLOCKED:`）。ユーザーが認めたら `--allow-secrets`。点検しきれないもの（上限の 2 万個で止まった・外を指すリンク・普通のファイルでないもの）は `--allow-secrets` でも通らない（止める語の点検の外に落ちるため。1.17.0）。BLOCKED・ERROR の文は外し方（`--allow-secrets`・`AGY_SANDBOX=0`）を案内せず「ユーザーに見せて判断を仰ぐ」だけにする
  - 当たりは `<パス>:<行>: <種類>らしい文字列`（ファイルの中の行番号つき。値は出さない。大きいファイルの後ろの方は行を付けない）。debate の資料の例文（`user:pass@localhost` の形）を誤検出したときも、どの行か分かる
  - 取りこぼしは止める側に倒す：ファイルが 2 万個を超える・ホームを丸ごと渡す・（bwrap 無しで）外を指すリンクや点検しないディレクトリがある、のどれでも止める。大きいファイルは先頭と末尾 1MB を調べる
  - `node_modules`・`.venv`・`.git` などは点検せず、箱の中で隠す
  - 外を指すリンク：先が箱の中で隠れる場所なら見ない。先が見える（bwrap 無し・/etc 等）なら止める。FIFO・装置などの普通でないファイルも止める
- 送る前に指定した語で止める（Rust 版だけ）：`--deny <語>`（何度でも）・`AGY_DENY_WORDS`（カンマか改行区切り）・`$XDG_CONFIG_HOME/agy-run/deny-words`（無ければ `~/.config/agy-run/deny-words`。1 行 1 語、`#` で始まる行と空行は無視）を合わせて使う。実際に見せる中身のファイルの中身とパス、依頼文を、大文字小文字を区別せず部分一致で調べ、あれば送らずに `BLOCKED: 止める語が入っている`（終了コード 4。worktree は片づける）。`--allow-secrets` では飛ばせない。語そのものは出力に書かず、`<パス>: <出どころ>` だけ出す（出どころは `deny-words の 3 行目`〔空行・コメント行も数えた実際の行番号〕・`--deny の 2 つ目`・`AGY_DENY_WORDS の 1 つ目`。重複した語は最初の出どころ）。debate でも効く。batch は `"deny": ["語", ...]`。止める語が 0 個のときは毎回 stderr に WARN を出す（1.17.0）。deny-words ファイルが UTF-8 として不正、または先頭に BOM があると ERROR（終了コード 2）で止める（語が黙って効かなくなるのを防ぐ）
- オプションの順：`<mode>` の後なら、`--dir` `--out` `--continue` `--auto` など（値が 1 つのもの・値なしのもの）は依頼文の前に置いてもよい（`--` で始まらない最初の語が依頼文）。`--files` は可変長なので依頼文の後。前に置けるのは次が `--` オプションのときだけ。引数の誤りは ERROR の次の行に正しい順の例を出す
- 時間切れのときは答えの末尾と画面に「大きな依頼は分けて頼む: `--continue <id>` で…」の案内を出す。read で渡すファイルが `AGY_WARN_FILES`（既定 80）個を超えたら送る前に stderr に WARN（止めない）
- 答えの中のファイルは相対パス:行（`src/a.py:120`）で返す。`file://` の長いリンクは書き換える
- `--files`：リポジトリの外のパスは止める（資料の束のディレクトリに cd してから呼ぶか、`--dir` を使う）。`.agy/` の中（前の実行の出力・作業場所）も渡さない（`docs/` などにコピーしてから渡す）。リポジトリ内のファイル・ディレクトリだけを `.agy/bundles/<id>/` に写して見せる。写しの中のホームのパスは `~` に置き換え、利用者名が残るファイルは警告。リポジトリの外のファイル・外を指すリンクは止める。束は `--continue` のために残す（`clean` で消える）
- 1 行目の次に「見せた範囲」（場所とファイル数）を出す。`--dir` なしの read はリポジトリ全体を見せることに注意
- `bwrap`（bubblewrap）があれば agy をその中で動かす（read・write とも）
  - ファイルは全部読み取り専用。書けるのは worktree（write のみ）だけ
  - `/home`・`/mnt`（Windows のドライブ）・`/media`・`/srv` と、worktree のときはリポジトリ本体（未コミットのファイル）も空にする
  - `$HOME` は空にし、道具の置き場（`~/.local/bin` `~/.local/lib` `~/.local/share/uv` `~/.local/share/mise` `~/.cargo/bin` `~/.rustup` `~/.nvm` `~/.pyenv` `~/.rbenv` `~/.volta` `~/.local/share/fnm`。無いものは飛ばす）と agy の設定だけ読み取り専用で戻す。`~/.ssh`・他のプロジェクト・各種トークンは見えない。足すなら `AGY_SANDBOX_RO`
  - `.git`（remote の URL・他のブランチ）は見せない
  - agy の状態（`~/.gemini/antigravity-cli`）は毎回使い捨ての写し。中で書いた設定・プラグイン・記憶は本物に残らない（agy 側の会話履歴も残らない）
  - `/run` を隠すので他の Claude セッション・ssh-agent・WSL の Windows 連携には届かない
  - ネットは agy に要るので切らない。そのため抽象名前空間の UNIX ソケット（systemd の内部バス等）までは塞げない。agy のログイン情報（写し）は箱の中から読める。写すのは agy の状態のうち認証・設定・道具だけで、ログ・全プロジェクトの会話と要約・履歴・記憶は写さない（1.14.13。以前は全部で 61MB を写し、どのプロジェクトの箱からも他の会話が読めた）
- bwrap が無いと python3 等は外に書けてしまうので、write はコマンドを使わせない（`deny: ["command(*)"]`。ファイルの読み書きだけ。allow では一覧だけに絞れないので `AGY_WRITE_COMMANDS` も箱なしでは効かない。一覧を空にすると箱の中でも禁止）。入れるなら `sudo apt install bubblewrap`
- write の後のコミットは、agy 起動前に控えた gitdir で行い、hooks・fsmonitor を無効にする（worktree の `.git` を差し替えられても効かない）
- 拒否された操作は `~/.gemini/antigravity-cli/cli.log` で確認し、必要なものだけ足す

## 設定（環境変数）

| 変数 | 既定 | 内容 |
|---|---|---|
| `AGY_BIN` | `agy` | agy の場所 |
| `AGY_WRITE_COMMANDS` | `ls cat grep find`（python3・pytest・uv は外した。要るなら足す。agy の箱はネットを切れない＝agy 自身が箱の中から Gemini と通信するため。テストの箱（fix.rs）は切っている。なので任意のコードを動かせるコマンドは既定で許さない）（bwrap 無しではコマンドを使わせない。空なら箱の中でも禁止） | write 時に許可するコマンド（git は入れない） |
| `AGY_SANDBOX` | `auto` | `auto`: bwrap があれば使う / `1`: 必須 / `0`: 使わない |
| `AGY_TIMEOUT` | Hydrogen 900 / Neon 1800 / Carbon 3600 | 時間切れ（秒）。0 で無効 |
| `AGY_STALL_SECS` | `600` | agy の出力がこの秒数続けて増えなければ打ち切る（status `stalled`。途中までの答え・write の変更のコミットは時間切れと同じ。0 で無効・Rust 版だけ）。実行ごとの最長の黙り秒は meta の `max_silence` に残る |
| `AGY_INLINE` / `AGY_INLINE_MAX` | 有効 / `120000` | read の `--files` の束がテキストだけで上限バイト以下なら、中身を行番号つきで依頼文に載せる（読む往復が要らず、Gemini のトークンが半分以下）。`AGY_INLINE=0` で止める |
| `AGY_TEST_TIMEOUT` | `600` | write の `--test` のテスト 1 回の時間切れ（秒・Rust 版だけ） |
| `AGY_WARN_FILES` | `80` | read で渡すファイルがこの数を超えたら WARN（止めない・Rust 版だけ） |
| `AGY_CLAUDE_PLAN` | （自動） | `ultra`: Claude を常に制限なしとして扱う / `max`: ファイルの「制限なし」を無視して制限つきの値だけ使う（無ければ不明）。自動のときは、制限つきの保存から 30 分以内は `rate_limits` が来なくても制限なしに切り替えない |
| `AGY_DENY_WORDS` | （なし） | 送る前に止める語（カンマか改行区切り）。`--deny`・`deny-words` ファイルと合わせて使う。`--allow-secrets` でも飛ばさない |
| `AGY_FULL_LINES` | `40` | 全文がこの行数以下なら、要約ではなく全文を返す。これより長い答えに「## 要約」節があり先頭に無いときは、`runs/<id>.md` の先頭に「## 要約（末尾の写し）」として写す（本文はそのまま。端末の表示は変えない） |
| `AGY_HOME` | リポジトリ直下の `.agy` | 記録・全文・worktree の置き場。固定すると記録が散らばらない |
| `AGY_PARALLEL` | `3` | batch で同時に動かす数 |
| `AGY_PRESEND_CMD` | （なし） | プロジェクト独自の送信前の検査。組み込みの点検の後に箱の外で `<cmd> <見せるディレクトリ>` を実行し、0 以外なら止める（300 秒まで。`--allow-secrets` でも飛ばさない） |
| （`--redact-map`） | （なし） | `AGY_PRESEND_CMD` で止まる内部の名前を、束の写しの中だけ置き換える表（`review` の節を参照）。答えの中は元に戻さない |
| `AGY_TEST_BASELINE` | （なし） | `0` で、`--test` が最初に落ちたときの「元のコミットでも流す」基準の実行を切る。Rust 版だけ |
| `AGY_TEST_UNBOXED` | （なし） | `1` で、箱が使えないときも `--test` を箱なしで動かす（既定は ERROR）。Rust 版だけ |
| `AGY_PASS_ENV` | （なし） | 箱の中の agy・テストに追加で渡す環境変数の名前（カンマ区切り `A,B`）。箱（bwrap 自身も含む）を起こすときに環境を空にしてから、PATH・HOME・LANG・LC_*・TERM・TZ・USER・LOGNAME と agy の認証・通信に要るもの（GEMINI_API_KEY・AGY_ADC_AUTH・AGY_ACCOUNT・GOOGLE_GEMINI_BASE_URL・GOOGLE_GENAI_USE_ENTERPRISE・XDG_*_HOME・HTTP(S)_PROXY・NO_PROXY・SSL_CERT_FILE/DIR。テストには渡さない）だけを渡す。DBUS・SSH_AUTH_SOCK などの他の変数は渡らない。Rust 版だけ |
| `AGY_SANDBOX_RO` | （なし） | 箱の中で読み取り専用で見せる追加の場所（空白区切り。`~` からの相対か絶対パス） |

## ログ

途中経過は `.agy/runs/<id>.log`（道具の使用と応答の区切りを 1 行ずつ。`tail -f` で見られる）。

`.agy/usage.csv`（時刻・モデル・深さ・モード・自動か・成否・秒数・トークン数（入力・出力・思考・キャッシュ読み）・ターン数）。トークン数は `agy --output-format stream-json` の最後の result の usage から取る。生の出力は `.agy/runs/<id>.jsonl`（0.2.0 までは `<id>.json`）。見直しの材料に。
`--continue` の実行で agy が返すトークン数・ターン数は会話の**累積**。usage.csv・quota.csv・routes.csv・meta の `in_tok` などには、前の実行（`--continue` の id）の meta の累積を引いた**今回の分**を記録し、累積は meta の `in_total`・`out_total`・`think_total`・`cache_total`・`turns_total` に残す。前の値が無い・今回より大きいときは累積のまま（警告なし）。stats の合計も二重に数えない。
実行ごとの情報（モデル・場所・コミット・会話 ID・トークン）は `.agy/runs/<id>.meta.json`。`--continue` と batch の集計が使う。
会話の写しは `.agy/conv/<会話ID>.db` に残し、`--continue` のときに箱の中の使い捨ての状態にだけ入れる（本物の `~/.gemini` には戻さない）。
`agy-run.sh stats` でモデル別の呼び出し回数（直近24時間・全期間・うち自動）とトークンの合計、モデル:深さごとの成功率・平均時間・平均トークンを表示。古い記録は見出しだけ足し、古い行のトークン欄は空。
`.agy/outcomes.csv`（Rust 版だけ）：`verify`・`review` の検証が終わるたびに 1 行（`time, verify_id, target_id, target_model, target_effort, verifier, real, wrong, unsure, seconds`）。target は確かめた read か review の id とそのモデル・深さ（review は子の spec・混在なら `mixed`）、real・wrong・unsure は判定の 本物・誤り・要判断 の数。`stats` の最後に「指摘の当たり（verify・review）」として target の model:effort ごとの回数・指摘の合計・本物の割合（本物/(本物+誤り)）・要判断の割合を出す（ファイルが無ければ出さない。壊れた行・欠けた値は数えずに進む）。本物の割合が低いモデル:深さはレビューに使わない目安になる。
neon・carbon を呼ぶとき（read・write・batch・debate）、配分が Gemini を節約する向き（`budget` が gemini、または auto の今の判定が「Gemini の枠を節約」。auto は取得で待たずキャッシュだけ見る）なら、送る前に stderr へ「WARN: 今は Gemini の枠を節約中（<理由>）。軽い作業なら hydrogen か Claude の部下へ（route で確認）」を 1 行出す（止めない）。

Gemini の答え（`runs/<id>.md`）と write の差分（コミットする内容）にも、渡す前と同じ秘密情報の点検（中身の正規表現のみ）をかける。見つかったら「WARN: 答え（または差分）に秘密情報らしい文字列: <ラベル>（場所）」を出し、meta の `secret_warn` に記録する（Gemini に渡った後なので止めずに知らせるだけ。値は出さない）。

## 規約メモ

公式の agy を改造せず `agy -p` で呼ぶ形（2026/12/1 改定の Antigravity 規約で許可）。
agy のログイン情報を外部ツールで直接使う改造はしないこと。
