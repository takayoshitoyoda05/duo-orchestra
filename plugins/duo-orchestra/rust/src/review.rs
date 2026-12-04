//! review: 同じ依頼に観点を 1 つずつ足した read を n 本並列で流し、答えを連ねて別のモデルに確かめさせる
//!（Python 版には無い、Rust 版だけのサブコマンド）

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::batch::meta_int;
use crate::bundle::{apply_redact, build_bundle, bundle_privacy, load_redact_map, resolve_files};
use crate::child::{child_call, par_map};
use crate::config::*;
use crate::guard::Guard;
use crate::run::{fail_exit, out_forbidden, presend, Env};
use crate::scan::inspect_dir;
use crate::util::*;
use crate::verify::{strip_summary, verify_core, VERIFY_MAX};

pub const PERSPECTIVES: [&str; 3] = [
    "仕様・入出力・境界値・数値と文字列の処理",
    "安全・入力の検証・ファイルとパスとリンク・権限・秘密情報",
    "エラー処理と後始末・呼び出し間の一貫性・並行性・外部コマンドの呼び方",
];
const MAX_N: usize = 10;
const USAGE: &str = "使い方: agy-run.sh review \"<依頼>\" [--files <p1> ... | --dir <path>] [--n 3] [--spec hydrogen:medium] \
                     [--verify-spec neon:medium] [--angles \"観点1,観点2,...\"] [--focus \"<パス・glob,...>\"] [--redact-map <file.tsv>] [--out <path>] [--kind <種類>] [--allow-secrets]";

fn check_spec(opt: &str, spec: &str) {
    let (m, e) = spec.split_once(':').unwrap_or((spec, ""));
    let ok = (m == "hydrogen" || m == "neon") && (e.is_empty() || efforts(m).map(|x| x.contains(&e)).unwrap_or(false));
    if !ok {
        die(&format!("ERROR: {} は hydrogen|neon[:effort]（Carbon は手動のみなので使わない）", opt), 2);
    }
}

/// --kind が付いていれば route の実績（routes.csv）に 1 行記録する（担当は review）
fn record_review(kind: &Option<String>, ok: bool, sec: u64, tokens: Option<i64>, reason: Option<&str>) {
    let Some(k) = kind else { return };
    let res = if ok { "ok" } else { "ng" };
    let t = tokens.filter(|x| *x > 0).map(|x| x.to_string());
    if let Err(e) = crate::route::append_route_result(k, "review", res, Some(&sec.to_string()), None, t.as_deref(), if ok { None } else { reason }) {
        say(&format!("WARN: routes.csv に書けなかった: {}", e));
    }
}

pub fn do_review(env: &Env, args: &[String]) -> i32 {
    let c = cfg();
    let (root, base) = (&env.root, &env.base);
    let mut task: Option<String> = None;
    let mut files_arg: Option<Vec<String>> = None;
    let (mut dir_arg, mut out_arg): (Option<String>, Option<String>) = (None, None);
    let mut kind: Option<String> = None;
    let (mut n, mut allow) = (3usize, false);
    let (mut n_given, mut angles, mut redact_arg): (bool, Option<Vec<String>>, Option<String>) = (false, None, None);
    let mut focus: Option<String> = None;
    let (mut spec, mut vspec) = ("hydrogen:medium".to_string(), "neon:medium".to_string());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--files" => {
                let mut v = Vec::new();
                while i + 1 < args.len() && !args[i + 1].starts_with("--") {
                    v.push(args[i + 1].clone());
                    i += 1;
                }
                if v.is_empty() {
                    die("ERROR: --files にはパスが要る", 2);
                }
                if v.iter().any(|x| x.trim().is_empty()) {
                    die("ERROR: --files に空のパス", 2);
                }
                files_arg = Some(v);
            }
            "--dir" | "--out" | "--n" | "--spec" | "--verify-spec" | "--angles" | "--focus" | "--redact-map" | "--kind" => {
                let nx = match args.get(i + 1) {
                    Some(x) if !x.is_empty() => x.clone(),
                    _ => die(&format!("ERROR: {} に値が要る", a), 2),
                };
                i += 1;
                match a {
                    "--dir" => dir_arg = Some(nx),
                    "--out" => out_arg = Some(nx),
                    "--redact-map" => redact_arg = Some(nx),
                    "--focus" => focus = Some(nx),
                    "--kind" => {
                        if !crate::route::is_valid_kind(&nx) {
                            die(crate::route::ERR_KIND, 2);
                        }
                        kind = Some(nx);
                    }
                    "--angles" => {
                        let v: Vec<String> = nx.split(|ch| ch == ',' || ch == '、').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
                        if v.is_empty() {
                            die("ERROR: --angles に観点が要る（カンマ区切り）", 2);
                        }
                        if v.len() > MAX_N {
                            die(&format!("ERROR: --angles は {} 個まで", MAX_N), 2);
                        }
                        angles = Some(v);
                    }
                    "--n" => match nx.parse::<usize>() {
                        Ok(k) if nx.bytes().all(|b| b.is_ascii_digit()) && (1..=MAX_N).contains(&k) => {
                            n = k;
                            n_given = true;
                        }
                        _ => die(&format!("ERROR: --n は 1〜{}", MAX_N), 2),
                    },
                    "--spec" => spec = nx,
                    _ => vspec = nx,
                }
            }
            "--allow-secrets" => allow = true,
            _ if a.starts_with("--") => die(&format!("ERROR: 知らない引数 {}", a), 2),
            _ => {
                if task.is_none() {
                    task = Some(a.to_string());
                } else {
                    die(&format!("ERROR: 依頼は 1 つ（引用符で囲む）: {}", a), 2);
                }
            }
        }
        i += 1;
    }
    let task = match task {
        Some(t) if !t.trim().is_empty() => t,
        _ => die(USAGE, 2),
    };
    let persp: Vec<String> = match &angles {
        Some(v) => v.clone(),
        None => PERSPECTIVES.iter().map(|x| x.to_string()).collect(),
    };
    if angles.is_some() && !n_given {
        n = persp.len();
    }
    check_spec("--spec", &spec);
    check_spec("--verify-spec", &vspec);
    if files_arg.is_some() && dir_arg.is_some() {
        die("ERROR: --files と --dir は一緒に使えない", 2);
    }
    if let Some(d) = &dir_arg {
        if !Path::new(d).is_dir() {
            die(&format!("ERROR: --dir のディレクトリが無い: {}", d), 2);
        }
    }
    let sel = files_arg.as_ref().map(|f| resolve_files(f, root));
    let redact = redact_arg.as_deref().map(|r| {
        if files_arg.is_none() {
            die("ERROR: --redact-map は --files のときだけ", 2);
        }
        load_redact_map(r)
    });
    let have_bwrap = which("bwrap").is_some();
    if c.sandbox != "0" && !have_bwrap {
        // 箱なしで黙って進めない（守りが agy の deny 設定だけになる）。箱なしは利用者が AGY_SANDBOX=0 で選ぶ
        die("ERROR: bwrap（bubblewrap）が無いので箱を作れない。入れる（例: apt install bubblewrap）か、箱なしで動かすなら利用者の判断で AGY_SANDBOX=0", 2);
    }
    let use_box = c.sandbox != "0" && have_bwrap;
    if use_box && !c.home_ok {
        die("ERROR: ホームディレクトリが決まらない（HOME が無い・空・/ で、passwd にも無い）。箱を使う実行は止める。HOME を設定する（箱なしで動かすかは利用者が決める）", 2);
    }

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let rid = format!("{}-review-{}", stamp, std::process::id());
    let runs = base.join("runs");
    if let Some(oa) = &out_arg {
        let op = abspath(Path::new(oa));
        if op.is_dir() {
            die(&format!("ERROR: --out が既存のディレクトリ: {}", oa), 2);
        }
        let mut bads = vec![base.join("wt"), base.join("bundles")];
        if let Some(d) = &dir_arg {
            bads.push(PathBuf::from(d));
        }
        if out_forbidden(&op, &bads) {
            die(&format!("ERROR: --out が worktree・束・見せる場所の中: {}", oa), 2);
        }
    }

    // ---- 見せる場所を決める（束は 1 度だけ作り、全員と検証役に同じものを見せる。点検も 1 度）
    let mut notes: Vec<String> = Vec::new();
    let mut bguard: Option<Guard> = None;
    let mut bhits: Vec<String> = Vec::new();
    let mdir: Option<PathBuf>;
    if let Some(sel) = &sel {
        let b = base.join("bundles").join(&rid);
        if let Some(par) = b.parent() {
            if let Err(e) = std::fs::create_dir_all(par) {
                fail_exit(&os_err(&e, &s(par)));
            }
        }
        if let Err(e) = std::fs::create_dir(&b) {
            fail_exit(&os_err(&e, &s(&b)));
        }
        bguard = Some(Guard::dir(&b));
        let (_n, h, nskip) = build_bundle(sel, &realpath(root), &b);
        bhits = h;
        let rline = redact.as_ref().map(|m| apply_redact(&b, &realpath(root), m));
        notes = bundle_privacy(&b);
        if let Some(l) = rline {
            notes.insert(0, l);
        }
        if nskip > 0 {
            notes.insert(0, format!("（除外したディレクトリ: {} 個）", nskip));
        }
        mdir = Some(realpath(&b));
    } else {
        mdir = dir_arg.as_deref().map(|d| realpath(Path::new(d)));
    }
    if let Some(m) = &mdir {
        let (_f, _sk, hits) = inspect_dir(m, use_box, &[], &bhits);
        if !hits.is_empty() && !allow {
            if let Some(g) = &bguard {
                g.clean_now();
            }
            say("BLOCKED: 渡す範囲に秘密情報らしいもの・点検しきれないものがある（review）");
            for h in hits.iter().take(20) {
                say(&format!("  {}", h));
            }
            say("ユーザーに見せて確認すること。対象を絞るか、問題なければ --allow-secrets を付けて呼び直す");
            record_review(&kind, false, 0, None, Some("blocked"));
            return 4;
        }
        if !c.presend_cmd.is_empty() {
            if let Err((pc, pout)) = presend(m, root) {
                if let Some(g) = &bguard {
                    g.clean_now();
                }
                say(&format!("BLOCKED: 送信前の検査（AGY_PRESEND_CMD）が止めた（終了コード {}）", pc));
                for l in splitlines(&pout).iter().take(20) {
                    say(&format!("  {}", l));
                }
                record_review(&kind, false, 0, None, Some("blocked"));
                return 4;
            }
            notes.push(format!("送信前の検査: ok（{}）", c.presend_cmd));
        }
    }
    // ここまで来たら束は残す（子が読む・verify が使う）
    if let Some(g) = &bguard {
        g.disarm();
    }
    for l in &notes {
        say(l);
    }

    // ---- 子を流す
    let t_start = Instant::now();
    let mut extra: Vec<String> = Vec::new();
    if let Some(m) = &mdir {
        extra.extend(["--dir".to_string(), s(m)]);
    }
    extra.push("--auto".into());
    if allow {
        extra.push("--allow-secrets".into());
    }
    let jobs: Vec<(usize, String, String)> = (0..n)
        .map(|k| {
            let p = persp[k % persp.len()].as_str();
            // 重く読む対象。--focus が無くても、テストと本体が混ざるときは本体を先に読ませる（テストの頑健さに指摘が偏った報告から）
            let weight = match &focus {
                Some(f) => format!("重く読む対象: {}。指摘はまずこの対象から探す。それ以外（テスト・補助のスクリプトなど）は対象の挙動を確かめる材料として使い、対象外への指摘は明らかな不具合だけにする。", f),
                None => "テストと本体（製品のコード）が混ざっているときは、本体を優先して読む。テスト側への指摘は、本体の不具合を見逃させるものだけにする。".to_string(),
            };
            let prompt = format!(
                "{}\n\n---\nこのレビューであなたが担当する観点: {}\nこの観点を中心に調べる。{}\n指摘は番号づけた箇条書きにし、各指摘に path:line と、起きることの再現（入力 → 結果）を付ける。",
                task, p, weight
            );
            (k + 1, p.to_string(), prompt)
        })
        .collect();
    let results = par_map(&jobs, c.parallel, &|j: &(usize, String, String)| child_call(&spec, &j.2, base, &extra));
    let results: Vec<_> = results.into_iter().map(|r| r.unwrap_or_else(crate::child::ChildRes::failed)).collect();

    let n_ok = results.iter().filter(|r| r.ok).count();
    // 1 本も答えが無いなら、作った束は使い道が無いので消す
    let drop_bundle = || {
        if bguard.is_some() {
            if let Some(m) = &mdir {
                let _ = std::fs::remove_dir_all(m);
            }
        }
    };
    if n_ok == 0 {
        if let Some(r) = results.first().filter(|r| results.iter().all(|x| x.rc == 3 || x.rc == 4) && r.rc != 0) {
            // どの子も渡す前に止められた。見せたものは無い
            say(r.stdout.trim_end_matches('\n'));
            drop_bundle();
            record_review(&kind, false, t_start.elapsed().as_secs(), None, Some("blocked"));
            return r.rc;
        }
    }

    // ---- 記録（runs/<id>.md・meta）
    let mut pieces: Vec<String> = Vec::new();
    let mut commit: Option<String> = None;
    let mut tok = [0i64; 4];
    for (j, r) in jobs.iter().zip(results.iter()) {
        if let Some(m) = &r.meta {
            for (q, k) in ["in_tok", "out_tok", "think_tok", "cache_tok"].iter().enumerate() {
                tok[q] += meta_int(m.get(*k));
            }
            if r.ok && commit.is_none() {
                commit = truthy_str(m.get("commit")).map(String::from);
            }
        }
        if r.ok {
            pieces.push(format!("=== 担当 {}（{}） ===\n{}", j.0, j.1, strip_summary(&r.text).trim()));
        }
    }
    let combined = pieces.join("\n\n") + "\n";
    let (m, e) = spec.split_once(':').unwrap_or((spec.as_str(), ""));
    let effort = if e.is_empty() { default_effort(m) } else { e };
    let md_path = runs.join(format!("{}.md", rid));
    let meta_path = runs.join(format!("{}.meta.json", rid));
    let write_meta = |vrid: Option<&str>, sec: u64, status: &str| {
        let mut meta = Map::new();
        meta.insert("rid".into(), json!(rid));
        meta.insert("mode".into(), json!("read"));
        meta.insert("kind".into(), json!("review"));
        meta.insert("model".into(), json!(m));
        meta.insert("effort".into(), json!(effort));
        meta.insert("dir".into(), mdir.as_ref().map(|d| json!(s(d))).unwrap_or(Value::Null));
        meta.insert("usedir".into(), mdir.as_ref().map(|d| json!(s(d))).unwrap_or(Value::Null));
        meta.insert("commit".into(), if mdir.is_some() { Value::Null } else { commit.clone().map(Value::String).unwrap_or(Value::Null) });
        meta.insert("n".into(), json!(n));
        meta.insert("children".into(), json!(results.iter().filter_map(|r| r.rid.clone()).collect::<Vec<_>>()));
        meta.insert("children_ok".into(), json!(results.iter().filter(|r| r.ok).filter_map(|r| r.rid.clone()).collect::<Vec<_>>()));
        meta.insert("verify_spec".into(), json!(vspec));
        meta.insert("verify_id".into(), vrid.map(|x| json!(x)).unwrap_or(Value::Null));
        meta.insert("seconds".into(), json!(sec));
        meta.insert("status".into(), json!(status));
        meta.insert("auto".into(), json!(true));
        if let Err(er) = std::fs::write(&meta_path, json_indent1(&Value::Object(meta)) + "\n") {
            fail_exit(&os_err(&er, &s(&meta_path)));
        }
    };
    if let Err(er) = std::fs::write(&md_path, &combined) {
        fail_exit(&os_err(&er, &s(&md_path)));
    }
    let status0 = if n_ok == 0 { "fail" } else if n_ok == n { "ok" } else { "partial" };
    write_meta(None, t_start.elapsed().as_secs(), status0);

    let header_lines = |sec: u64, vtok: [i64; 4], status0: &str| -> Vec<String> {
        let t = [tok[0] + vtok[0], tok[1] + vtok[1], tok[2] + vtok[2], tok[3] + vtok[3]];
        let mut v = vec![format!(
            "[review:{}] {} ({}s)  id: {}  tokens in {} / out {} / think {} / cache {}  子 {} 本（ok {} / 失敗 {}）  全文: {}",
            n,
            status0,
            sec,
            rid,
            t[0],
            t[1],
            t[2],
            t[3],
            n,
            n_ok,
            n - n_ok,
            rel(&md_path, root)
        )];
        for (j, r) in jobs.iter().zip(results.iter()) {
            v.push(format!(
                "  担当 {} {} {}s {}  id: {}  （{}）",
                j.0,
                spec,
                r.sec,
                if r.ok { "ok".to_string() } else { format!("失敗（終了コード {}）", r.rc) },
                r.rid.clone().unwrap_or_else(|| "-".into()),
                j.1
            ));
        }
        v
    };
    if n_ok == 0 {
        for l in header_lines(t_start.elapsed().as_secs(), [0; 4], status0) {
            say(&l);
        }
        say("全部の子が失敗した。確かめる指摘が無い");
        write_meta(None, t_start.elapsed().as_secs(), "fail");
        drop_bundle();
        let all_tok = tok[0] + tok[1] + tok[2];
        record_review(&kind, false, t_start.elapsed().as_secs(), Some(all_tok), Some("model"));
        return 1;
    }
    if combined.trim().len() > VERIFY_MAX {
        for l in header_lines(t_start.elapsed().as_secs(), [0; 4], "too_long") {
            say(&l);
        }
        say(&format!("ERROR: 指摘が長すぎる（{} bytes > {}）。--n を減らすか観点ごとに分ける", combined.trim().len(), VERIFY_MAX));
        write_meta(None, t_start.elapsed().as_secs(), "too_long");
        record_review(&kind, false, t_start.elapsed().as_secs(), Some(tok[0] + tok[1] + tok[2]), Some("infra"));
        return 2;
    }

    // ---- 検証（verify と同じ処理）
    let lines: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let out = verify_core(env, &rid, &vspec, None, out_arg.as_deref(), allow, &|l| {
        lines.lock().unwrap_or_else(|e| e.into_inner()).push(l.to_string())
    });
    let sec = t_start.elapsed().as_secs();
    let mut vtok = [0i64; 4];
    if let Some(vm) = &out.vmeta {
        for (q, k) in ["in_tok", "out_tok", "think_tok", "cache_tok"].iter().enumerate() {
            vtok[q] = meta_int(vm.get(*k));
        }
    }
    let vfail = out.rc != 0;
    let status1 = if vfail { "verify_failed" } else { status0 };
    write_meta(out.vrid.as_deref(), sec, status1);
    for l in header_lines(sec, vtok, status1) {
        say(&l);
    }
    record_review(&kind, !vfail && out.rc == 0, sec, Some(tok[0] + tok[1] + vtok[0] + vtok[1]) /* think は out に含まれる（agy の total_tokens = in + out）ので足さない */, Some("model"));
    if n_ok < n {
        say(&format!("（失敗した子 {} 本は除いて、残り {} 本の答えで確かめた）", n - n_ok, n_ok));
    }
    for l in lines.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        say(l);
    }
    if vfail {
        say(&format!("検証役が失敗した（終了コード {}）。子の答えは残っている。agy-run.sh verify {} でやり直せる", out.rc, rid));
        return 1;
    }
    out.rc
}
