#!/usr/bin/env python3
"""devaccel の PR 前レビュー（project.json の pr.review）：差分を Gemini に一貫性の観点で見せ、直すべき点を返す。

usage: DEVACCEL_PR_TITLE=… devaccel-review.py < DIFF     DEVACCEL_REVIEW_TREE = 見せるコミットの写し（devaccel が用意。設定になるファイルを消してから読む）
出力: 直すべき点があれば箇条書き（stdout）、無ければ何も出さない。終了コード 0。Gemini に届かない・失敗したときも
何も出さない（レビューで ship を止めない）。

実測（2026-12-03、click の新しい引数の追加 10 本・伏せたまま hydrogen:medium）：「レビューして」だけだと既存の
一覧への登録漏れを 1/5 しか拾えず、下の「同じ種類の既存の要素が現れる場所をすべて挙げて照合」の観点を足すと 5/5・
誤検出 0/5、1 本 38〜64 秒。
環境変数: AGY_DEVACCEL_REVIEW_SPEC（既定 hydrogen:medium）
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

MAX_DIFF = 60_000

PROMPT = """目的: マージ前のレビュー。直すべき点だけを返す（好みの問題・言い換えは書かない）。
依頼（この変更が応えるもの）: {title}

観点:
1. 既存コードとの一貫性。変更で新しく足した引数・設定・種類・コマンドなどの要素ごとに、変更前のコードで同じ種類の既存の要素（例: 同じクラスの既存の引数の 1 つ）が現れる場所をリポジトリからすべて探して列挙し（引数・属性・型注釈・辞書や一覧への登録・docstring・ドキュメント・変更履歴・テストなど）、新しい要素が同じ場所に同じ形で足されているかを 1 つずつ確かめる。足りない場所は指摘にする。
2. 依頼に対する誤り（境界・既定値で既存の動きが変わる・エラーの出し方が既存の流儀と違う）。

差分:
```diff
{diff}
```

完了条件: 最後に次の形だけで答える。直すべき点が無ければ「指摘なし」の 1 行だけ。
指摘:
- <どこ（ファイル:行）> — <何が足りない・違うか>（確度: 高/中）
"""


CONTEXT_NAMES = {"gemini.md", "claude.md", "agents.md", "agent.md"}


def strip_config(tree: Path) -> None:
    """写しから、ツールが設定・指示として読みうるものを消す（どの深さでも・大文字小文字を問わない・リンクは辿らない）：
    すべてのドットファイルとドットディレクトリ（.git・.gemini・.agy・.claude・.env* など）と、自動で読まれる指示の文書。
    レビューに要るのはコードと差分なので、残すほうを絞る。"""
    for dirpath, dirnames, filenames in os.walk(tree, topdown=True, followlinks=False):
        d = Path(dirpath)
        for n in [x for x in dirnames + filenames if x.startswith(".") or x.lower() in CONTEXT_NAMES]:
            p = d / n
            if p.is_dir() and not p.is_symlink():
                shutil.rmtree(p, ignore_errors=True)
            else:
                p.unlink(missing_ok=True)
        dirnames[:] = [x for x in dirnames if (d / x).exists()]


SCRATCH_MARK = ".devaccel-review-scratch"


def check_tree(tree: Path) -> str | None:
    """消してよい写しか確かめる。だめなら理由を返す（None ならよい）。
    ホーム・cwd・/・cwd のリポジトリの根、またはそれらの親は消さない。さらに devaccel が作った印のファイルが無ければ消さない。"""
    try:
        t = tree.resolve()
    except OSError as e:
        return f"{tree} を解決できない（{e}）"
    protected = {Path("/").resolve(), Path.home().resolve(), Path.cwd().resolve()}
    for start in (Path.cwd().resolve(),):
        for cand in (start, *start.parents):
            if (cand / ".git").exists():
                protected.add(cand)
                break
    for pth in protected:
        if t == pth or t in pth.parents:
            return f"DEVACCEL_REVIEW_TREE={t} は {pth} と同じかその親（消さない）"
    if not (t / SCRATCH_MARK).is_file() or (t / SCRATCH_MARK).is_symlink():
        return f"DEVACCEL_REVIEW_TREE={t} に印のファイル {SCRATCH_MARK} が無い（devaccel が作った写しだけを消す）"
    return None


def main() -> int:
    # 題は環境変数で受け取る（古い devaccel は引数で渡す。ここではオプションとして解釈せず、ただの文字列として扱う）
    title = (os.environ.get("DEVACCEL_PR_TITLE") or " ".join(sys.argv[1:]))[:300]
    diff = sys.stdin.read()
    # 上限はバイトで測る（依頼文は 1 つの引数で渡すので、日本語の多い差分は文字数より大きくなる）
    if not diff.strip() or len(diff.encode("utf-8")) > MAX_DIFF:
        return 0
    spec = os.environ.get("AGY_DEVACCEL_REVIEW_SPEC") or "hydrogen:medium"
    run = str(Path(__file__).resolve().with_name("agy-run.sh"))
    env = dict(os.environ)
    cmd = [run, spec, "read", PROMPT.format(title=title, diff=diff)]
    tree = os.environ.get("DEVACCEL_REVIEW_TREE")
    if tree and Path(tree).is_dir():
        why = check_tree(Path(tree))
        if why:
            print(f"ERROR: {why}", file=sys.stderr)
            return 2
        # 写しはセッションが書いた中身：読むだけにし、設定として効くもの（ツールの設定・自動で読まれる指示）は消してから見せる。
        # agy-run の作業場所（.agy）も写しの中に作らせない
        strip_config(Path(tree))
        env["AGY_HOME"] = str(Path.home() / ".local/state/agy-run/devaccel-review")
        # 写しの .git は消したので、git が上の階層のリポジトリを見つけて見せる範囲が広がらないようにする
        env["GIT_CEILING_DIRECTORIES"] = str(Path(tree).resolve().parent)
    # Gemini 側の時間切れ（AGY_TIMEOUT）を待ち時間より短くし、agy-run が自分で止めて片付けられるようにする
    env.setdefault("AGY_TIMEOUT", "540")
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=600, env=env,
                           cwd=tree if tree and Path(tree).is_dir() else None)
    except (subprocess.TimeoutExpired, OSError):
        return 0  # 届かない・時間切れはレビューなし（ship を止めない）
    out = r.stdout
    m = re.search(r"全文: (\S+\.md)", out + r.stderr)
    if m and Path(m.group(1)).is_file():
        out = Path(m.group(1)).read_text(encoding="utf-8")
    if r.returncode != 0 or "指摘なし" in out[-200:]:
        return 0
    i = out.rfind("指摘:")
    # 指摘は「確度:」つきの箇条だけ（後ろに付く要約の箇条は混ぜない）
    items = [ln.rstrip() for ln in out[i:].splitlines()[1:] if ln.strip().startswith("-") and "確度" in ln] if i >= 0 else []
    if items:
        print("\n".join(items[:12]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
