//! batch: tasks.json の依頼を並列で流す（同時に AGY_PARALLEL 本まで）

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use serde_json::{Map, Value};

use crate::child::{first_line_id, par_map, read_meta, run_self_warn};
use crate::config::*;
use crate::run::Env;
use crate::util::*;

fn py_list(v: &[String]) -> String {
    format!("[{}]", v.iter().map(|x| format!("'{}'", x)).collect::<Vec<_>>().join(", "))
}

fn blank(v: &Value) -> bool {
    matches!(v, Value::String(x) if x.trim().is_empty())
}

pub fn run_batch(env: &Env, path: &str, json: bool) -> i32 {
    let base = &env.base;
    let items: Value = match std::fs::read(path) {
        Err(e) => die(&format!("ERROR: {} を読めない: {}", path, os_err(&e, path)), 2),
        Ok(b) => match String::from_utf8(b) {
            Err(e) => die(&format!("ERROR: {} を読めない: {}", path, e), 2),
            Ok(t) => match serde_json::from_str(&t) {
                Ok(v) => v,
                Err(e) => die(&format!("ERROR: {} を読めない: {}", path, e), 2),
            },
        },
    };
    let items = match &items {
        Value::Array(a) if !a.is_empty() => a,
        _ => die("ERROR: batch のファイルは空でない JSON 配列", 2),
    };
    const ALLOWED: [&str; 15] = [
        "spec", "mode", "task", "dir", "auto", "continue", "allow_secrets", "files", "out", "test", "fix_rounds", "kind", "deny", "from", "attach",
    ];
    let mut jobs: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    for (n, it) in items.iter().enumerate() {
        let w = format!("[{}]", n);
        let it: &Map<String, Value> = match it {
            Value::Object(m) => m,
            _ => die(&format!("ERROR: {} はオブジェクトでない", w), 2),
        };
        let mut unknown: Vec<String> = it.keys().filter(|k| !ALLOWED.contains(&k.as_str())).cloned().collect();
        unknown.sort();
        if !unknown.is_empty() {
            die(&format!("ERROR: {} 知らないキー {}", w, py_list(&unknown)), 2);
        }
        let spec = match it.get("spec") {
            Some(Value::String(x)) if efforts(x.split(':').next().unwrap_or("")).is_some() => x.clone(),
            _ => die(&format!("ERROR: {} spec は hydrogen|neon|carbon[:effort]", w), 2),
        };
        let (m, e) = spec.split_once(':').unwrap_or((spec.as_str(), ""));
        if let Some(allowed) = efforts(m) {
            if !e.is_empty() && !allowed.contains(&e) {
                die(&format!("ERROR: {} {} で使える深さは {}", w, m, allowed.join("|")), 2);
            }
        }
        let mode = match it.get("mode") {
            Some(Value::String(x)) if x == "read" || x == "write" => x.clone(),
            _ => die(&format!("ERROR: {} mode は read|write", w), 2),
        };
        let task = match it.get("task") {
            Some(Value::String(x)) if !x.trim().is_empty() => x.clone(),
            _ => die(&format!("ERROR: {} task が要る", w), 2),
        };
        for (k, t) in [
            ("dir", 's'),
            ("continue", 's'),
            ("out", 's'),
            ("kind", 's'),
            ("from", 's'),
            ("files", 'l'),
            ("deny", 'l'),
            ("attach", 'l'),
            ("auto", 'b'),
            ("allow_secrets", 'b'),
        ] {
            if let Some(v) = it.get(k) {
                let ok = match t {
                    's' => v.is_string(),
                    'l' => v.is_array(),
                    _ => v.is_boolean(),
                };
                if !ok {
                    die(&format!("ERROR: {} {} の型が違う", w, k), 2);
                }
            }
        }
        for k in ["dir", "continue", "out", "kind", "from"] {
            if it.get(k).map(blank).unwrap_or(false) {
                die(&format!("ERROR: {} {} が空", w, k), 2);
            }
        }
        if let Some(v) = it.get("kind").and_then(|v| v.as_str()) {
            if !crate::route::is_valid_kind(v) {
                die(&format!("ERROR: {} kind は impl|impl-repo|debug|perf|review|grade|ask|read|handoff", w), 2);
            }
        }
        let deny: Vec<String> = match it.get("deny") {
            Some(Value::Array(a)) => {
                let strs: Vec<String> = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                if strs.len() != a.len() || strs.iter().any(|x| x.trim().is_empty()) {
                    die(&format!("ERROR: {} deny は空でない文字列の配列", w), 2);
                }
                strs
            }
            _ => Vec::new(),
        };
        let attach: Vec<String> = match it.get("attach") {
            Some(Value::Array(a)) => {
                let strs: Vec<String> = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                if strs.len() != a.len() || strs.iter().any(|x| x.trim().is_empty()) {
                    die(&format!("ERROR: {} attach は空でない文字列の配列", w), 2);
                }
                strs
            }
            _ => Vec::new(),
        };
        let files: Option<Vec<String>> = match it.get("files") {
            Some(Value::Array(a)) => {
                if a.iter().any(blank) {
                    die(&format!("ERROR: {} --files に空のパス", w), 2);
                }
                let strs: Vec<String> = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                if a.is_empty() || strs.len() != a.len() || strs.iter().any(|x| x.starts_with("--")) {
                    die(&format!("ERROR: {} files は空でない文字列の配列（-- で始まらない）", w), 2);
                }
                Some(strs)
            }
            _ => None,
        };
        let has = |k: &str| it.contains_key(k);
        for k in ["test", "fix_rounds"] {
            if has(k) && mode != "write" {
                die(&format!("ERROR: {} {} は write のときだけ", w, k), 2);
            }
        }
        if let Some(v) = it.get("test") {
            if !matches!(v, Value::String(x) if !x.trim().is_empty()) {
                die(&format!("ERROR: {} test は空でない文字列", w), 2);
            }
        }
        if let Some(v) = it.get("fix_rounds") {
            if !matches!(v.as_u64(), Some(0..=5)) {
                die(&format!("ERROR: {} fix_rounds は 0〜5 の整数", w), 2);
            }
            if !has("test") {
                die(&format!("ERROR: {} fix_rounds は test と一緒に使う", w), 2);
            }
        }
        if has("from") && (mode != "write" || has("continue") || has("dir") || has("files")) {
            die(&format!("ERROR: {} from は write のときだけ・continue・dir・files とは併用できない", w), 2);
        }
        if has("dir") && (mode != "read" || has("continue")) {
            die(&format!("ERROR: {} dir は read のときだけ・continue とは併用できない", w), 2);
        }
        if has("files") && (mode != "read" || has("continue") || has("dir")) {
            die(&format!("ERROR: {} files は read のときだけ・dir・continue とは併用できない", w), 2);
        }
        let sv = |k: &str| it.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        if has("out") {
            let ok = s(&abspath(Path::new(&sv("out"))));
            if claimed.contains(&ok) {
                die(&format!("ERROR: {} out が他の依頼と同じ", w), 2);
            }
            claimed.insert(ok);
        }
        let mut a: Vec<String> = vec![spec.clone(), mode.clone(), task];
        if has("dir") {
            a.extend(["--dir".to_string(), sv("dir")]);
        }
        if it.get("auto").and_then(|v| v.as_bool()) == Some(true) {
            a.push("--auto".into());
        }
        if it.get("allow_secrets").and_then(|v| v.as_bool()) == Some(true) {
            a.push("--allow-secrets".into());
        }
        if has("out") {
            a.extend(["--out".to_string(), sv("out")]);
        }
        for d in deny {
            a.extend(["--deny".to_string(), d]);
        }
        for x in attach {
            a.extend(["--attach".to_string(), x]);
        }
        if let Some(f) = files {
            a.push("--files".into());
            a.extend(f);
        }
        if has("test") {
            a.extend(["--test".to_string(), sv("test")]);
        }
        if let Some(n) = it.get("fix_rounds").and_then(|v| v.as_u64()) {
            a.extend(["--fix-rounds".to_string(), n.to_string()]);
        }
        if has("kind") {
            a.extend(["--kind".to_string(), sv("kind")]);
        }
        if has("from") {
            a.extend(["--from".to_string(), sv("from")]);
        }
        if has("continue") {
            let cont = sv("continue");
            a.extend(["--continue".to_string(), cont.clone()]);
            if !is_id(&cont) {
                die(&format!("ERROR: {} continue の id が不正", w), 2);
            }
            let mut keys: BTreeSet<String> = BTreeSet::new();
            keys.insert(format!("rid:{}", cont));
            if let Some(cm) = read_meta(base, &cont) {
                let wt = match truthy_str(cm.get("wt_rid")) {
                    Some(x) => x.to_string(),
                    None => pyfmt(cm.get("rid")),
                };
                keys.insert(format!("wt:{}", wt));
                let cv = cm.get("conversation_id");
                if cv.map(|x| !matches!(x, Value::Null | Value::Bool(false)) && !matches!(x, Value::String(s) if s.is_empty())).unwrap_or(false) {
                    keys.insert(format!("conv:{}", pyfmt(cv)));
                }
            }
            if let Some(d) = keys.intersection(&claimed).next() {
                die(&format!("ERROR: {} は他の依頼と同じ会話・worktree を続ける（{}）。1 つにまとめるか直列に", w, d), 2);
            }
            claimed.extend(keys);
        }
        jobs.push((spec, mode, a));
    }

    if jobs.iter().any(|j| matches!(j.0.split(':').next().unwrap_or(""), "neon" | "carbon")) {
        // 子の stderr は捨てているので、ここで 1 回だけ出す（止めない）
        if let Some(w) = crate::budget::saving_warn() {
            crate::util::say_err(&w);
        }
    }
    let t0 = Instant::now();
    let res = par_map(&jobs, cfg().parallel, &|j: &(String, String, Vec<String>)| {
        run_self_warn(&j.2)
    });
    let (mut ok, mut fail, mut timeout, mut blocked) = (0usize, 0usize, 0usize, 0usize);
    let mut tok = [0i64; 4];
    let mut rows: Vec<Value> = Vec::new();
    for (n, (job, r)) in jobs.iter().zip(res.into_iter()).enumerate() {
        let (rc, outp, warns) = r.unwrap_or((1, String::new(), vec![]));
        say(&format!("=== [{}] {} {} ===", n, job.0, job.1));
        for w in &warns {
            say(w);
        }
        if outp.trim().is_empty() {
            say(&format!("（出力なし・終了コード {}）", rc));
        } else {
            say(outp.trim_end_matches('\n'));
        }
        let meta = first_line_id(&outp).and_then(|id| read_meta(base, &id)).unwrap_or_default();
        if rc == 3 || rc == 4 {
            blocked += 1;
        } else if rc == 0 {
            ok += 1;
        } else if matches!(meta.get("status").and_then(|x| x.as_str()), Some("timeout" | "stalled")) {
            timeout += 1;
        } else {
            fail += 1;
        }
        for (i, k) in ["in_tok", "out_tok", "think_tok", "cache_tok"].iter().enumerate() {
            tok[i] += meta_int(meta.get(*k));
        }
        if json {
            // 道具が読む 1 件分：id・終了コード・状態と、write なら成果のブランチと worktree
            let s = |k: &str| meta.get(k).and_then(|x| x.as_str()).map(|x| Value::String(x.into())).unwrap_or(Value::Null);
            let mut o = Map::new();
            o.insert("i".into(), n.into());
            o.insert("spec".into(), job.0.clone().into());
            o.insert("mode".into(), job.1.clone().into());
            o.insert("rc".into(), rc.into());
            o.insert("id".into(), s("rid"));
            o.insert("status".into(), s("status"));
            // --test の結果（最初の write の meta に付く。無ければ null）
            o.insert("test_ok".into(), meta.get("test_ok").cloned().unwrap_or(Value::Null));
            let wt = meta.get("wt_rid").and_then(|x| x.as_str()).filter(|_| job.1 == "write");
            o.insert("branch".into(), wt.map(|w| Value::String(format!("agy/{}", w))).unwrap_or(Value::Null));
            o.insert("worktree".into(), if wt.is_some() { s("dir") } else { Value::Null });
            rows.push(Value::Object(o));
        }
    }
    say(&format!(
        "=== 合計 {} 件: ok {} / fail {} / timeout {} / blocked {}  tokens in {} / out {} / think {} / cache {}  ({}s) ===",
        jobs.len(),
        ok,
        fail,
        timeout,
        blocked,
        tok[0],
        tok[1],
        tok[2],
        tok[3],
        t0.elapsed().as_secs()
    ));
    if json {
        // 最後の 1 行：機械で読む結果（依頼の順）
        println!("{}", serde_json::json!({"tasks": rows, "ok": ok, "fail": fail, "timeout": timeout, "blocked": blocked}));
    }
    if ok == jobs.len() {
        0
    } else {
        1
    }
}

/// int(meta.get(k) or 0)（読めない値は 0）
pub fn meta_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(x)) => x.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}
