//! verify: 前の read の指摘を、別のモデルに独立に確かめさせ、本物と要判断だけを返す

use std::path::Path;

use regex::Regex;
use serde_json::{Map, Value};

use crate::child::{child_call, read_meta};
use crate::config::*;
use crate::run::{git, git_ok, Env};
use crate::util::*;

pub const VERIFY_PROMPT: &str = "下は、別の担当者がこの場所のコードについて書いたレビューの指摘。各指摘が本当かを、指摘を信じずに独立に確かめる。
- 指摘を上から順に #1, #2, … と番号づける（1 つの項目に別々の問題が入っていれば分ける。同じ不具合の重複は 1 つにまとめて番号づける）
- できるだけ実際に動かして確かめる（関数を import して入力例を試す・小さいスクリプトを /tmp で動かす。対象のファイルは書き換えない）
- 判定は 3 つだけ。本物 = 確かめて起きた／コードから確実に言える。誤り = 起きない・仕様どおり・言い過ぎ。要判断 = 仕様の解釈次第・確かめきれない
- 好みの問題・設計の提案は 誤り ではなく 要判断 にする
答えは必ずこの形だけで書く（前置き不要）:
## 判定
| # | 指摘（20 字以内） | 判定 | 根拠（確かめたこと・path:line） |
## 本物
- #n path:line 何が起きるか 1 行（再現: 入力 → 実際の結果）
## 要判断
- #n path:line 何が決まれば決まるか 1 行

--- 指摘 ---
";
pub const VERIFY_MAX: usize = 100_000; // 依頼文はコマンドの引数で渡す（1 引数の上限 128KB より小さく）

const USAGE: &str = "使い方: agy-run.sh verify <id> [--spec hydrogen|neon[:effort]] [--files ...|--dir <path>] [--out <path>]";

/// 「## 要約」以降を落とす（Python の re.sub(r"\n+## 要約\n.*\Z", "", t, flags=S)）
pub fn strip_summary(t: &str) -> String {
    let rx = Regex::new(r"(?s)\n+## 要約\n.*\z").expect("regex");
    rx.replace(t, "").into_owned()
}

pub fn do_verify(env: &Env, args: &[String]) -> i32 {
    if args.is_empty() || args[0].starts_with("--") || !is_id(&args[0]) {
        die(USAGE, 2);
    }
    let rid = args[0].clone();
    let rest = &args[1..];
    let mut spec_opt: Option<String> = None;
    let mut scope: Option<Vec<String>> = None;
    let mut out_arg: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        if a == "--spec" && i + 1 < rest.len() {
            spec_opt = Some(rest[i + 1].clone());
            i += 1;
        } else if a == "--out" && i + 1 < rest.len() {
            out_arg = Some(rest[i + 1].clone());
            i += 1;
        } else if a == "--dir" && i + 1 < rest.len() && scope.is_none() {
            scope = Some(vec!["--dir".to_string(), rest[i + 1].clone()]);
            i += 1;
        } else if a == "--files" && scope.is_none() {
            let mut j = i + 1;
            while j < rest.len() && !rest[j].starts_with("--") {
                j += 1;
            }
            if j == i + 1 {
                die("ERROR: --files にはパスが要る", 2);
            }
            if rest[i + 1..j].iter().any(|x| x.trim().is_empty()) {
                die("ERROR: --files に空のパス", 2);
            }
            let mut v = vec!["--files".to_string()];
            v.extend(rest[i + 1..j].iter().cloned());
            scope = Some(v);
            i = j - 1;
        } else {
            die(&format!("ERROR: verify で使えない引数: {}", a), 2);
        }
        i += 1;
    }
    // 既定は指摘と別のモデル：Hydrogen の指摘は neon:medium、それ以外は hydrogen:high（同じモデルで確かめない）
    let spec = spec_opt.unwrap_or_else(|| {
        let m = read_meta(&env.base, &rid).and_then(|m| m.get("model").and_then(|x| x.as_str()).map(String::from));
        if m.as_deref() == Some("hydrogen") { "neon:medium" } else { "hydrogen:high" }.to_string()
    });
    verify_core(env, &rid, &spec, scope, out_arg.as_deref(), false, &|l| say(l)).rc
}

pub struct VerifyOut {
    pub rc: i32,
    /// 確かめた子（検証役）の id・meta
    pub vrid: Option<String>,
    pub vmeta: Option<Map<String, Value>>,
}

/// 記録 runs/<rid>.md・.meta.json の指摘を spec のモデルに確かめさせる。scope が None なら前と同じ場所を見せる
pub fn verify_core(
    env: &Env,
    rid: &str,
    spec: &str,
    scope: Option<Vec<String>>,
    out_arg: Option<&str>,
    allow_secrets: bool,
    emit: &dyn Fn(&str),
) -> VerifyOut {
    let base = &env.base;
    let (m, e) = spec.split_once(':').unwrap_or((spec, ""));
    if !(m == "hydrogen" || m == "neon") || (!e.is_empty() && !efforts(m).map(|x| x.contains(&e)).unwrap_or(false)) {
        die("ERROR: --spec は hydrogen|neon[:effort]（Carbon は手動のみなので使わない）", 2);
    }
    let missing = || -> ! { die(&format!("ERROR: {} の記録が無い（{}）", rid, s(&base.join("runs"))), 2) };
    let meta = match read_meta(base, rid) {
        Some(x) => x,
        None => missing(),
    };
    let text = match std::fs::read(base.join("runs").join(format!("{}.md", rid))) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(_) => missing(),
    };
    if meta.get("mode").and_then(|x| x.as_str()) != Some("read") {
        die("ERROR: verify できるのは read の結果だけ", 2);
    }
    if meta.get("model").and_then(|x| x.as_str()) == Some(m) {
        emit(&format!("WARN: 指摘と同じモデル（{}）で確かめている。別のモデルのほうが同じ見落としを避けやすい", m));
    }
    let text = strip_summary(&text).trim().to_string();
    if text.len() > VERIFY_MAX {
        die(&format!("ERROR: 指摘が長すぎる（{} bytes > {}）", text.len(), VERIFY_MAX), 2);
    }
    let scope = match scope {
        Some(sc) => sc,
        None => {
            // 前と同じ場所を見せる。束・--dir はそのまま、worktree なら今の最新コミット
            if let Some(ud) = truthy_str(meta.get("usedir")) {
                if !Path::new(ud).is_dir() {
                    die(&format!("ERROR: 前に見せた場所が無い（{}。clean で消えた？）。--files か --dir で指定する", ud), 2);
                }
                vec!["--dir".to_string(), ud.to_string()]
            } else {
                if let Some(c) = truthy_str(meta.get("commit")) {
                    if git_ok(&["rev-parse", "HEAD"], None) {
                        let head = git(&["rev-parse", "HEAD"], None, true).unwrap_or_default();
                        if head != c {
                            let h8: String = head.chars().take(8).collect();
                            let c8: String = c.chars().take(8).collect();
                            emit(&format!(
                                "WARN: 指摘のあとにコミットが進んでいる（{} → {}）。直した箇所は 誤り と出ることがある",
                                c8, h8
                            ));
                        }
                    }
                }
                Vec::new()
            }
        }
    };
    let mut extra = scope;
    extra.push("--auto".into());
    if allow_secrets {
        extra.push("--allow-secrets".into());
    }
    if let Some(o) = out_arg {
        extra.push("--out".into());
        extra.push(o.to_string());
    }
    let r = child_call(spec, &format!("{}{}", VERIFY_PROMPT, text), base, &extra);
    if !r.ok {
        let o = r.stdout.trim_end();
        if o.is_empty() {
            emit(&format!("（出力なし・終了コード {}）", r.rc));
        } else {
            emit(o);
        }
        return VerifyOut { rc: if r.rc != 0 { r.rc } else { 1 }, vrid: r.rid.clone(), vmeta: r.meta.clone() };
    }
    let body = strip_summary(&r.text);
    let rows_rx = Regex::new(r"(?m)^\|\s*#?\d+\s*\|[^|\n]*\|\s*(本物|誤り|要判断)\s*\|").expect("regex");
    let rows: Vec<String> = rows_rx.captures_iter(&body).map(|c| c[1].to_string()).collect();
    let cnt = |k: &str| rows.iter().filter(|x| x.as_str() == k).count();
    emit(r.stdout.split('\n').next().unwrap_or(""));
    let cwd = std::env::current_dir().unwrap_or_default();
    let vrid = r.rid.clone().unwrap_or_default();
    emit(&format!(
        "確かめた指摘: {}（{}:{}）→ 本物 {} / 誤り {} / 要判断 {}   判定の表: {}",
        rid,
        pyfmt(meta.get("model")),
        pyfmt(meta.get("effort")),
        cnt("本物"),
        cnt("誤り"),
        cnt("要判断"),
        rel(&base.join("runs").join(format!("{}.md", vrid)), &cwd)
    ));
    for sec in ["本物", "要判断"] {
        if let Some(g) = section(&body, sec) {
            let g = g.trim();
            if !g.is_empty() {
                emit(&format!("## {}\n{}", sec, g));
            }
        }
    }
    if rows.is_empty() {
        emit("WARN: 判定の表を読み取れなかった。全文を見る");
    } else {
        // 当たり外れの記録（outcomes.csv）。記録できなくても検証の結果は変えない
        let (tm, te) = target_spec(base, &meta);
        let sec = r.meta.as_ref().map(|m| crate::batch::meta_int(m.get("seconds"))).unwrap_or(r.sec as i64);
        let row = vec![
            iso_now(),
            vrid.clone(),
            rid.to_string(),
            tm,
            te,
            spec.to_string(),
            cnt("本物").to_string(),
            cnt("誤り").to_string(),
            cnt("要判断").to_string(),
            sec.to_string(),
        ];
        if let Err(e) = crate::record::append_outcome(base, &row) {
            emit(&format!("WARN: outcomes.csv に書けなかった: {}", e));
        }
    }
    VerifyOut { rc: 0, vrid: r.rid.clone(), vmeta: r.meta.clone() }
}

/// 確かめた対象の model・effort。review なら子（children_ok）の spec。子が混在なら effort は "mixed"
fn target_spec(base: &Path, meta: &Map<String, Value>) -> (String, String) {
    let st = |m: &Map<String, Value>, k: &str| m.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut specs: Vec<(String, String)> = Vec::new();
    if meta.get("kind").and_then(|x| x.as_str()) == Some("review") {
        let ids = meta.get("children_ok").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        for c in ids.iter().filter_map(|x| x.as_str()) {
            if let Some(cm) = read_meta(base, c) {
                specs.push((st(&cm, "model"), st(&cm, "effort")));
            }
        }
    }
    if specs.is_empty() {
        specs.push((st(meta, "model"), st(meta, "effort")));
    }
    let models: std::collections::BTreeSet<&String> = specs.iter().map(|x| &x.0).collect();
    let efforts: std::collections::BTreeSet<&String> = specs.iter().map(|x| &x.1).collect();
    let one = |s: std::collections::BTreeSet<&String>| if s.len() == 1 { (*s.iter().next().unwrap()).clone() } else { "mixed".to_string() };
    (one(models), one(efforts))
}

/// `^## <sec>\n(.*?)(?=^## |\Z)`（lookahead が無いので手で切る）
fn section(body: &str, sec: &str) -> Option<String> {
    let head = Regex::new(&format!(r"(?m)^## {}\n", regex::escape(sec))).ok()?;
    let m = head.find(body)?;
    let next = Regex::new(r"(?m)^## ").ok()?;
    let end = next.find_at(body, m.end()).map(|x| x.start()).unwrap_or(body.len());
    Some(body[m.end()..end].to_string())
}

/// 「## 要約」以降を落とす（debate の検証用。Python の re.sub(r"\n+## 要約.*\Z", "", t, flags=S)）
pub fn strip_summary_loose(t: &str) -> String {
    let rx = Regex::new(r"(?s)\n+## 要約.*\z").expect("regex");
    rx.replace(t, "").into_owned()
}
