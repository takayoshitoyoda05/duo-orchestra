#!/usr/bin/env python3
"""devaccel の外部の作業単位（project.json の parallel.external）：件を `claude -p` の代わりに Gemini に書かせる。

usage: devaccel-unit.py PROMPT              cwd = その件の worktree（claude の単位と同じ）
       devaccel-unit.py --count N           N 件の束のうち Gemini に回す件数を 1 行で出す（route --parallel N の
                                            割り振りそのまま。片側に寄せる配分でも、もう一方に 3 割ほどは回す
                                            （両方の枠を使い分ける）。Gemini が枠切れのときだけ 0）
環境変数: AGY_DEVACCEL_SPEC（既定 hydrogen:low。仕様が明確な実装は low で medium と同じ結果・3 割速い）、AGY_DEVACCEL_TEST（箱の中のテスト。既定 scripts/check.sh fast）

Runs the gemini plugin's `agy-run.sh SPEC write PROMPT --test "scripts/check.sh fast"` from the unit's
worktree: Gemini writes in agy-run's own sandboxed worktree (branch agy/<id>, from this worktree's HEAD), the
checks run there confined (no network; agy-run installs the uv deps first), and failures go back to Gemini in
the same conversation. Then the unit's worktree is fast-forwarded to Gemini's branch, so devaccel_batch settles
and re-checks it exactly like a claude unit (its own commit, the main checkout's check.sh, confined).
Prints the same JSON shape as `claude -p --output-format json` ({"result", "is_error", "total_cost_usd": 0}).
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True


def agy_run() -> str:
    """同じプラグインの agy-run.sh（このファイルの隣）"""
    return str(Path(__file__).resolve().with_name("agy-run.sh"))


def count(n: int) -> int:
    r = subprocess.run([agy_run(), "route", "impl", "--parallel", str(n), "--json"], capture_output=True, text=True)
    try:
        j = json.loads(r.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        print(0)
        return 0
    g = sum(int(v) for k, v in (j.get("parallel") or {}).items() if k in ("hydrogen", "neon"))
    print(g if not j.get("gemini_exhausted") else 0)
    return 0


def out(result: str, err: bool) -> int:
    print(json.dumps({"result": result, "is_error": err, "total_cost_usd": 0}, ensure_ascii=False))
    return 0 if not err else 1


def main() -> int:
    if len(sys.argv) == 3 and sys.argv[1] == "--count":
        return count(int(sys.argv[2]))
    if len(sys.argv) != 2:
        return out("usage: devaccel-unit.py PROMPT | --count N", True)
    prompt = sys.argv[1]
    spec = os.environ.get("AGY_DEVACCEL_SPEC") or "hydrogen:low"
    run = agy_run()
    wt = Path.cwd()
    # agy-run's runs/worktrees go outside the unit's tree (never committed by settle); one dir per unit
    home = wt.parent / (wt.name + ".agy")
    env = {**os.environ, "AGY_HOME": str(home)}
    task = (prompt + "\n\n完了条件: `scripts/check.sh fast`(整形・lint・型・テスト)が通る。"
            "整形の差分は気にしない(検査が直す)。コミットは agy-run がする。")
    test = os.environ.get("AGY_DEVACCEL_TEST") or "scripts/check.sh fast"
    r = subprocess.run([run, spec, "write", task, "--test", test, "--kind", "impl"],
                       cwd=wt, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True)
    text = r.stdout + r.stderr
    m = re.search(r"\bid: (\d{8}-\d{6}-[a-z]+-\d+)", text)
    branch = f"agy/{m.group(1)}" if m else ""
    ok_branch = branch and subprocess.run(["git", "rev-parse", "-q", "--verify", f"refs/heads/{branch}"],
                                          cwd=wt, capture_output=True).returncode == 0
    if not ok_branch:
        return out(f"agy-run rc={r.returncode}: " + " ".join(text.split())[-300:], True)
    # the fixes (--test rounds) are commits on the same branch; take its tip
    ff = subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "merge", "-q", "--ff-only", branch],
                        cwd=wt, capture_output=True, text=True)
    # agy-run's worktree and branch are no longer needed (the commits are now on the unit branch)
    wts = subprocess.run(["git", "worktree", "list", "--porcelain"], cwd=wt, capture_output=True, text=True).stdout
    for blk in wts.split("\n\n"):
        if f"branch refs/heads/{branch}" in blk:
            d = blk.split("\n")[0].removeprefix("worktree ")
            subprocess.run(["git", "worktree", "remove", "--force", d], cwd=wt, capture_output=True)
    subprocess.run(["git", "branch", "-D", branch], cwd=wt, capture_output=True)
    if ff.returncode != 0:
        return out(f"could not take Gemini's branch: {ff.stderr.strip()[:200]}", True)
    summary = re.sub(r"\s+", " ", text.split("## 要約")[-1])[:400] if "## 要約" in text else " ".join(text.split())[-300:]
    return out(f"[gemini {spec}] " + summary, r.returncode not in (0, 1))


if __name__ == "__main__":
    sys.exit(main())
