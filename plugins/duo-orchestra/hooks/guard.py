#!/usr/bin/env python3
"""PreToolUse（Bash）: agy-run の手動限定の操作は、実行前にユーザーの確認を求める（ask）。

対象: --allow-secrets（batch の "allow_secrets" も）・Carbon・debate と、箱・点検・止める語を弱める環境変数の指定
（AGY_SANDBOX=0 など。agy-run と同じコマンドの中にあれば、前置き・export・env のどれでも）。
SKILL の決まりでは「ユーザーが認めたときだけ」だが、文章だけでは司令塔が自分で付けられるので仕組みで止める。

迷ったら確認する側に倒す（fail closed）。agy-run を含むコマンドで、次のどれかなら ask:
- 生の文字列に carbon / debate / allow-secrets・allow_secrets がある（引用・変数・別名の呼び方に依らず拾う。誤って聞くのは許容）
- 変数展開・コマンド置換・eval・sh -c などで中身を組み立てている（何が走るか読めない）
- 引用符の外にグロブ・波かっこ（* ? [ {）がある（展開後の語が見えない）
- batch の依頼ファイルが相対パス・読めない・中に allow_secrets / carbon がある、agy-run が 2 回以上ある
agy-run を含まないコマンドは何もしない。
"""
import json
import os
import re
import shlex
import sys

MANUAL = re.compile(r"carbon|debate|allow[-_]?secrets|--force", re.I)
SAFE_VARS = re.compile(r"\$\{?(?:CLAUDE_PLUGIN_ROOT|HOME|PWD)\}?(?![A-Za-z0-9_])")
# 箱・点検・止める語を弱める（または別の実装・別のバイナリに差し替える）環境変数。値に依らず聞く
WEAK_NAMES = (r"(AGY_SANDBOX(?:_RO)?|AGY_PASS_ENV|AGY_WRITE_COMMANDS|AGY_TEST_UNBOXED|AGY_PRESEND_CMD"
              r"|AGY_IMPL|AGY_BIN|AGY_CLAUDE_BIN|AGY_FAKE_\w*|AGY_ADC_AUTH|AGY_ADVISOR_(?:PER_TASK|PER_HOUR|FABLE_MODEL|TIMEOUT)"
              r"|XDG_CONFIG_HOME|XDG_STATE_HOME|XDG_CACHE_HOME|HOME|PATH|TMPDIR|LD_\w+|GIT_\w+|AGY_TEST_NO_PASSWD)")
WEAKEN = re.compile(r"(?<![A-Za-z0-9_])" + WEAK_NAMES + r"\s*\+?=")
# 代入以外で同じ変数を変える書き方（export NAME・declare・printf -v・read・unset など）
# command・builtin・then・do・else・time・! を前に付けた形、declare -n ref=PATH（名前参照）も拾う
WEAKEN_DECL = re.compile(r"(?:^|[;&|({\n]\s*)(?:(?:command|builtin|then|do|else|time|!)\s+)*"
                         r"(?:(?:export|declare|typeset|readonly|local|unset|read|mapfile|readarray)"
                         r"(?:\s+(?:-\S+|[A-Za-z_]\w*(?:\+?=\S*)?))*?(?:\s+[A-Za-z_]\w*=|\s+)|printf\s+-v\s*)" + WEAK_NAMES + r"(?![A-Za-z0-9_])")
# 引用符の外に弱める変数の名前が語として出たら、書き方を問わず確認にする（依頼文は普通引用符の中なので止めない）
WEAK_WORD = re.compile(r"(?<![A-Za-z0-9_])" + WEAK_NAMES + r"(?![A-Za-z0-9_])")
QUOTED = re.compile(r"'[^']*'|\"(?:[^\"\\]|\\.)*\"")
ENV_CMD = re.compile(r"(?:^|[;&|(\s])(?:env|unset)\s+-|(?:^|[;&|(\s])unset\s+(?:AGY_|XDG_CONFIG_HOME|HOME)")
INDIRECT = re.compile(r"\$|`|\beval\b|\b(?:ba|z|da)?sh\s+-c\b|\bxargs\b|\bsource\b|(?:^|\s)\.\s")


def ask(reason: str) -> None:
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "ask",
                                             "permissionDecisionReason": "duo-orchestra: " + reason + "。ユーザーが頼んだ・認めたときだけ実行する"}},
                     ensure_ascii=False))
    sys.exit(0)


def unquoted(cmd: str, chars: str) -> bool:
    """引用符（' と "）の外に chars のどれかがあるか。バックスラッシュの次の 1 文字は飛ばす"""
    q = ""
    i = 0
    while i < len(cmd):
        c = cmd[i]
        if c == "\\" and q != "'":
            i += 2
            continue
        if q:
            if c == q:
                q = ""
        elif c in "'\"":
            q = c
        elif c in chars:
            return True
        i += 1
    return False


def strings_in(x) -> list[str]:
    """JSON を解いたあとの全ての文字列（キーも）。\\u0063arbon のような書き方も解いた形で見る"""
    if isinstance(x, str):
        return [x]
    if isinstance(x, dict):
        return [s for k, v in x.items() for s in [str(k)] + strings_in(v)]
    if isinstance(x, list):
        return [s for v in x for s in strings_in(v)]
    return []


def batch_check(cmd: str, words: list[str], cwd: str) -> None:
    # agy-run が 2 回以上あると、どれがどのファイルを読むか対応が取れない
    if len(re.findall(r"agy-run", cmd)) > 1 or words.count("batch") > 1:
        ask("batch を含むコマンドに agy-run・batch が複数あり、読むファイルを確かめられない")
    i = words.index("batch")
    if i + 1 >= len(words):
        ask("batch の依頼ファイルが分からない（中身を確かめられない）")
    p = words[i + 1]
    # 相対パスは cd・env -C などで場所が変わると別のファイルになる。絶対パスだけ確かめる
    if not os.path.isabs(p):
        ask("batch の依頼ファイルが相対パス（絶対パスで渡せば中身を確かめて通す）")
    try:
        with open(p, encoding="utf-8") as f:
            raw = f.read()
        jobs = json.loads(raw)
    except (OSError, ValueError):
        ask(f"batch の依頼ファイル {p} を読めない（中身を確かめられない）")
    if not isinstance(jobs, list):
        ask(f"batch の依頼ファイル {p} の形が分からない")
    if MANUAL.search(raw) or any(MANUAL.search(s) for s in strings_in(jobs)):
        ask(f"batch の依頼ファイル {p} に Carbon・debate・allow_secrets がある")


def main() -> None:
    try:
        data = json.load(sys.stdin)
    except ValueError:
        return
    if data.get("tool_name") != "Bash":
        return
    cmd = str((data.get("tool_input") or {}).get("command") or "")
    if "agy-run" not in cmd:
        return
    # 引用符・バックスラッシュで語を割る書き方（car"bon"・car\\bon）も拾う
    m = MANUAL.search(cmd) or MANUAL.search(re.sub(r"[\\'\"]", "", cmd))
    if m:
        ask(f"コマンドに「{m.group(0)}」がある（--allow-secrets・Carbon・debate・助言役の上限を超える --force は手動のみ）")
    w = WEAKEN.search(cmd) or WEAKEN.search(re.sub(r"[\\'\"]", "", cmd))
    if w:
        ask(f"コマンドに「{w.group(1)}=」がある（箱・点検・止める語を弱める設定は利用者が決める）")
    d = WEAKEN_DECL.search(cmd) or WEAKEN_DECL.search(re.sub(r"[\\'\"]", "", cmd))
    if d:
        ask(f"コマンドが {d.group(1)} を書き換えている（箱・点検・止める語を弱める設定は利用者が決める）")
    u = WEAK_WORD.search(QUOTED.sub(" ", cmd))
    if u:
        ask(f"コマンドの引用符の外に {u.group(1)} がある（箱・点検・止める語を弱める設定は利用者が決める）")
    if ENV_CMD.search(cmd):
        ask("env・unset で agy-run の環境を変えている（箱・点検・止める語が外れうる）")
    # プラグインの場所・ホームは決まった値なので、変数でも読める扱いにする（SKILL・コマンドの書き方が ${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh）
    plain = SAFE_VARS.sub("", cmd)
    if INDIRECT.search(plain):
        ask("agy-run の呼び出しを変数・置換・eval などで組み立てていて、何が走るか確かめられない")
    try:
        words = shlex.split(cmd, posix=True)
    except ValueError:
        ask("コマンドを解釈できない")
    # 引用符の外のグロブ・波かっこは、シェルが展開してから agy-run に渡るので、ここで見た語と実際の引数がずれる
    if unquoted(plain, "*?[{"):
        ask("引用符の外にグロブ・波かっこ（* ? [ {）があり、展開後に何が走るか確かめられない（パスは展開せずに 1 つずつ書く）")
    if "batch" in words:
        batch_check(cmd, words, str(data.get("cwd") or ""))


if __name__ == "__main__":
    main()
