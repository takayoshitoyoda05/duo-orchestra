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

1.17.0：「白い形は黙って通し（allow）、それ以外を聞く」に変えた。白い形 = 単一の単純なコマンドで、プログラムが
${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh かこのプラグインの scripts/agy-run.sh の絶対パス、環境変数の前置き・
; & | < > $( ` バックスラッシュ ${ ・改行（引用符の外）が無く、引数は引用符で囲んだ平文か普通の語で、手動限定の語
（carbon・debate・allow-secrets・--force・batch・budget・AGY_*）を含まないもの。構文で完全に確かめられたときだけ allow。
agy・devaccel-・プラグインの場所・.config/agy-run に触れるのに白い形でないコマンドは、検査に引っかからなくても ask。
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


def allow() -> None:
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow",
                                             "permissionDecisionReason": "gemini: 手動限定でない単純な agy-run.sh の呼び出し"}},
                     ensure_ascii=False))
    sys.exit(0)


# 関係あり：agy-run.sh・bin/agy-run・agy・devaccel-*.py を実行する、.config/agy-run・deny-words に触れる、AGY_ の変数を代入する。
# 生の文字列と、引用符・バックスラッシュ・行継続を除いた形の両方で見る（読むだけのコマンドは先に無言にする）
RELATED = re.compile(r"(?:^|[\s;&|(`!{,<>=])(?:\S*/)?(?:agy-run(?:\.sh)?|agy|devaccel-[\w-]*\.py|agy-[\w?*\[\]]*\.sh)(?=$|[\s;&|)`},<>])"
                     r"|\.config/agy-run|deny-words|(?<![A-Za-z0-9_])AGY_\w*\s*\+?=", re.I)
READONLY_CMDS = {"cd", "cat", "grep", "rg", "head", "tail", "ls", "wc", "diff", "sha256sum"}


def _segments(cmd: str) -> list[str] | None:
    """引用符の外の ; & | と改行で割る。割れなければ None"""
    segs, cur, q = [], "", ""
    for c in cmd:
        if q:
            cur += c
            if c == q:
                q = ""
        elif c in "'\"":
            q = c
            cur += c
        elif c in ";&|\n":
            segs.append(cur)
            cur = ""
        else:
            cur += c
    if q:
        return None
    segs.append(cur)
    return [x.strip() for x in segs if x.strip()]


def _readonly_segment(seg: str) -> bool:
    try:
        w = shlex.split(seg, posix=True)
    except ValueError:
        return False
    if not w:
        return False
    name, args = w[0], w[1:]
    if name in READONLY_CMDS:
        return not (name in ("grep", "rg") and any(a.startswith("--pre") for a in args))
    if name == "sed":
        # sed -n '<行番号の表示だけ>' <ファイル…> の形だけ（-n 以外のオプション・e w r などを含むスクリプトは不可）
        if len(args) < 2 or args[0] != "-n" or re.fullmatch(r"[0-9]+(?:,[0-9$]+)?p|\$p", args[1]) is None:
            return False
        return not any(a.startswith("-") for a in args[2:])
    if name == "find":
        return not any(a in ("-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fls", "-fprintf") for a in args)
    if name == "git":
        if not args or args[0] not in ("log", "diff", "show", "status"):
            return False
        ok = re.compile(r"--oneline|--stat|--name-only|--name-status|-p|--no-color|--|-n[0-9]+|-U[0-9]+|[^-].*\Z")
        return all(ok.fullmatch(a) for a in args[1:])
    return False


def is_readonly(cmd: str) -> bool:
    """コマンド全体が読むだけの道具だけでできているか（書き込み・置換・実行につながる形があれば False）"""
    if re.search(r"[>\\(){$<`#\n\r]", cmd):
        return False
    segs = _segments(cmd)
    return bool(segs) and all(_readonly_segment(x) for x in segs)


SAFE_UNQUOTED = re.compile(r"[A-Za-z0-9_./:=@%+,-]")
PLUGIN_PREFIX = "${CLAUDE_PLUGIN_ROOT}/scripts/agy-run.sh"
OWN_SCRIPT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "scripts", "agy-run.sh"))
# 白い形でも通さない語（手動限定・サブコマンド）
WHITE_DENY_WORD = re.compile(r"(?<![A-Za-z0-9_])(?:batch|budget)(?![A-Za-z0-9_])|AGY_", re.I)


SPEC = re.compile(r"(?:hydrogen|neon)(?::(?:low|medium|high|xhigh))?\Z")


def rel_path_ok(p: str, cwd: str) -> bool:
    """相対パスで、.. ・~ ・先頭 / ・. で始まる名前を含まず、realpath が cwd の下にある"""
    if not p or p.startswith(("/", "~", "-")) or "~" in p or "\n" in p:
        return False
    parts = [x for x in p.split("/") if x]
    if not parts or ".." in parts or any(x.startswith(".") for x in parts):
        return False
    root = os.path.realpath(cwd)
    full = os.path.realpath(os.path.join(cwd, p))
    if not full.startswith(root.rstrip("/") + "/"):
        return False
    return not any(x.startswith(".") for x in os.path.relpath(full, root).split("/"))


def grammar_ok(words: list[str], cwd: str) -> bool:
    """allow してよい形だけ（明示した形以外は全部 False）：
    <spec> read|write <依頼> [--files <相対パス…> | --dir <相対パス>] [--auto（neon のときだけ）]
    stats / quota（引数なし）/ route <種類> [--files <相対パス…>]"""
    if words in (["stats"], ["quota"]):
        return True
    if words[0] == "route":
        if len(words) < 2 or words[1].startswith("-") or not re.fullmatch(r"[a-z][a-z-]*", words[1]):
            return False
        rest = words[2:]
        if not rest:
            return True
        return rest[0] == "--files" and len(rest) > 1 and all(rel_path_ok(x, cwd) for x in rest[1:])
    if len(words) < 3 or not SPEC.match(words[0]) or words[1] not in ("read", "write") or words[2].startswith("-"):
        return False
    rest = words[3:]
    if rest and rest[-1] == "--auto":
        if not words[0].startswith("neon"):
            return False
        rest = rest[:-1]
    if not rest:
        return True
    if rest[0] == "--files":
        return len(rest) > 1 and all(rel_path_ok(x, cwd) for x in rest[1:])
    if rest[0] == "--dir":
        return len(rest) == 2 and rel_path_ok(rest[1], cwd)
    return False


def is_white(cmd: str, cwd: str = "") -> bool:
    """構文で完全に白い形と確かめられたときだけ True"""
    if cmd != cmd.strip() or not cmd or not cwd or not os.path.isabs(cwd):
        return False
    if cmd.startswith(PLUGIN_PREFIX):
        rest = cmd[len(PLUGIN_PREFIX):]
    elif cmd.startswith(OWN_SCRIPT):
        rest = cmd[len(OWN_SCRIPT):]
    else:
        return False
    if rest and rest[0] not in " \t":
        return False
    if "\\" in cmd or "\0" in cmd or "\r" in cmd:
        return False
    # 引用符の外は安全な文字と空白だけ。単一引用符の中は何でも（$ も文字）、二重引用符の中は $ ` ! を認めない
    q = ""
    prev = " "
    closed = False
    for c in rest:
        if not q and prev in "'\"" and c not in " \t" and closed:
            return False   # 閉じた引用符の直後に語が続く（'a'b）形は不可
        closed = False
        if q == "'":
            if c == "'":
                q = ""
                closed = True
        elif q == '"':
            if c == '"':
                q = ""
                closed = True
            elif c in "$`!":
                return False
        elif c in "'\"":
            if prev not in " \t":
                return False   # 語の途中で引用符が始まる（a'b'）形は不可
            q = c
        elif c in " \t":
            pass
        elif not SAFE_UNQUOTED.match(c):
            return False
        prev = c
    if q:
        return False
    try:
        words = shlex.split(rest, posix=True)
    except ValueError:
        return False
    if not words:
        return False
    whole = " ".join(words)
    if MANUAL.search(cmd) or MANUAL.search(whole) or MANUAL.search(re.sub(r"[\\'\"]", "", cmd)):
        return False
    for t in (cmd, whole):
        if WHITE_DENY_WORD.search(t) or WEAKEN.search(t) or WEAK_WORD.search(QUOTED.sub(" ", t)):
            return False
    if any(w in ("batch", "budget") or re.match(r"[A-Za-z_]\w*\+?=", w) for w in words):
        return False
    return grammar_ok(words, cwd)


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
    flat = re.sub(r"\\\n", "", cmd)
    flat = re.sub(r"[\\'\"]", "", flat)
    ro = is_readonly(cmd)
    if not (RELATED.search(cmd) or RELATED.search(flat)):
        return
    if ro:
        # 読むだけ：agy-run は走らないので無言。ただし手動限定の語・弱める変数の代入は、読むだけでも必ず検査する
        if MANUAL.search(cmd) or MANUAL.search(flat):
            ask("コマンドに手動のみの語（--allow-secrets・Carbon・debate・--force）がある")
        if WEAKEN.search(cmd) or WEAKEN.search(flat) or WEAKEN_DECL.search(cmd) or WEAKEN_DECL.search(flat):
            ask("箱・点検・止める語を弱める変数の代入がある")
        return
    if is_white(cmd, str(data.get("cwd") or "")):
        allow()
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
    if "batch" in words and "agy-run" in cmd:
        batch_check(cmd, words, str(data.get("cwd") or ""))
    # ここまで引っかからなくても、白い形でなければ聞く（白い形は上で allow 済み）
    ask("agy・プラグインの部品・設定に触れるコマンドで、単純な agy-run.sh の呼び出しの形ではない（形を確かめられない）")


if __name__ == "__main__":
    main()
