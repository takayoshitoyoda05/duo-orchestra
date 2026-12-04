//! handoff: 止まった write を別の担当（Claude の部下・別の Gemini）に途中から引き継ぐ。
//! 引き継ぎメモ（<記録の場所>/runs/<rid>.handoff.md）を手元の情報だけで書き、次の担当と呼び方を出す

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::child::read_meta;
use crate::config::is_id;
use crate::run::{git, git_ok, Env};
use crate::util::*;

const ANSWER_TAIL: usize = 40;
const TEST_TAIL: usize = 30;
const OMITTED: &str = "（秘密情報らしいので省いた）";
const TARGETS: [&str; 5] = ["haiku", "sonnet", "opus", "hydrogen", "neon"];
const NO_TASK: &str = "（元の依頼の記録なし。依頼した側が元の依頼を添えること）";
pub const ERR_USAGE: &str = "使い方: agy-run.sh handoff <rid> [--to <haiku|sonnet|opus|hydrogen|neon>] [--kind <種類>]";

/// 引き継げる write の実行
pub struct Source {
    pub rid: String,
    pub meta: Map<String, Value>,
    pub wt_rid: String,
    pub branch: String,
    /// 連鎖（--continue の続き）をたどった実行の meta。先頭が rid 自身・最後が最初の実行
    pub chain: Vec<(String, Map<String, Value>)>,
}

fn strv<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    truthy_str(m.get(k))
}

/// agy-run の pid がまだ生きている agy-run か（pid の使い回しを避けるため、実行ファイル名も見る。ゾンビは死んだ扱い）
fn agy_run_alive(pid: i64) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: シグナル 0 は存在の確認だけ
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    match std::fs::read_link(format!("/proc/{}/exe", pid)) {
        Ok(p) => p.to_string_lossy().contains("agy-run"),
        Err(_) => false,
    }
}

/// rid の worktree に残った未コミットの変更を、控えた gitdir でブランチにコミットする。コミットしたら true
fn commit_leftover(env: &Env, wt_rid: &str, rid: &str) -> bool {
    let branch = format!("agy/{}", wt_rid);
    let dir = env.base.join("wt").join(wt_rid);
    if !env.in_git || !dir.is_dir() {
        return false;
    }
    let Ok(g) = crate::run::trusted_worktree_gitdir(&env.root, &dir, &branch) else { return false };
    // agy が触った .git は読まずに作り直す（FIFO 等で止められないように）
    let gf = dir.join(".git");
    if gf.is_dir() && !gf.is_symlink() {
        let _ = std::fs::remove_dir_all(&gf);
    } else if gf.exists() || gf.is_symlink() {
        let _ = std::fs::remove_file(&gf);
    }
    let _ = std::fs::write(&gf, format!("gitdir: {}\n", s(&g)));
    crate::run::commit_all(&dir, &g, &format!("agy: {}（強制終了のあとに回収）", rid)).unwrap_or(false)
}

/// agy-run が SIGKILL 等で消え、meta が running のまま（または meta が無い）の write を、引き継げる形に直す。
/// worktree の未コミットの変更はコミットし、meta を status "killed" にする。まだ動いているなら Err。
/// meta が無くても worktree と agy/<rid> ブランチがあれば、最小の meta を作る。何も無ければ Ok(None)
pub fn recover_running(env: &Env, rid: &str) -> Result<Option<Map<String, Value>>, String> {
    if !is_id(rid) {
        return Err(format!("ERROR: rid が不正: {}", rid));
    }
    let mp = env.base.join("runs").join(format!("{}.meta.json", rid));
    let had = read_meta(&env.base, rid);
    let mut meta = match had {
        Some(m) => {
            if strv(&m, "status") != Some("running") {
                return Ok(Some(m));
            }
            if let Some(pid) = m.get("pid").and_then(|v| v.as_i64()) {
                if agy_run_alive(pid) {
                    return Err(format!("ERROR: {} はまだ動いている（pid {}）。終わってから、または止めてから呼ぶ", rid, pid));
                }
            }
            m
        }
        None => {
            // meta が無い：worktree とブランチがあるときだけ、最小の meta を作る
            let branch = format!("agy/{}", rid);
            let wt = env.base.join("wt").join(rid);
            if !env.in_git || !wt.is_dir() || !git_ok(&["rev-parse", "--verify", "-q", &format!("refs/heads/{}", branch)], Some(&env.root)) {
                return Ok(None);
            }
            let mut m = Map::new();
            m.insert("rid".into(), Value::String(rid.to_string()));
            m.insert("wt_rid".into(), Value::String(rid.to_string()));
            if let Some(model) = rid.splitn(4, '-').nth(2) {
                m.insert("model".into(), Value::String(model.to_string()));
            }
            m.insert("mode".into(), Value::String("write".to_string()));
            if let Ok(b) = git(&["merge-base", "HEAD", &branch], Some(&env.root), false) {
                if !b.is_empty() {
                    m.insert("commit".into(), Value::String(b));
                }
            }
            m.insert("no_meta".into(), Value::Bool(true));
            m
        }
    };
    let wt_rid = strv(&meta, "wt_rid").or_else(|| strv(&meta, "rid")).unwrap_or(rid).to_string();
    if is_id(&wt_rid) && strv(&meta, "mode") == Some("write") {
        let committed = commit_leftover(env, &wt_rid, rid);
        meta.insert("recovered_commit".into(), Value::Bool(committed));
    }
    // 残った一時の agy 状態（ログイン情報の写し）を消す。agy-state.* だけ・一時ディレクトリの直下だけ
    if let Some(sd) = strv(&meta, "state_dir") {
        let p = Path::new(sd);
        let tmp = std::env::temp_dir();
        if p.parent() == Some(tmp.as_path()) && p.file_name().map(|n| n.to_string_lossy().starts_with("agy-state.")).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(p);
        }
    }
    meta.insert("status".into(), Value::String("killed".to_string()));
    meta.insert("recovered".into(), Value::Bool(true));
    meta.insert("state_dir".into(), Value::Null);
    if let Some(par) = mp.parent() {
        let _ = std::fs::create_dir_all(par);
    }
    write_meta_file(&mp, &meta).map_err(|e| os_err(&e, &s(&mp)))?;
    Ok(Some(meta))
}

/// rid が引き継げる write か確かめる（違えば Err(メッセージ)）
pub fn load_source(env: &Env, rid: &str) -> Result<Source, String> {
    if !is_id(rid) {
        return Err(format!("ERROR: rid が不正: {}", rid));
    }
    let meta = recover_running(env, rid)?.ok_or_else(|| format!("ERROR: {} の meta.json が無い（rid を確認）", rid))?;
    if strv(&meta, "mode") != Some("write") {
        return Err(format!("ERROR: {} は write の実行ではない（引き継げるのは write だけ）", rid));
    }
    let wt_rid = strv(&meta, "wt_rid").or_else(|| strv(&meta, "rid")).unwrap_or(rid).to_string();
    if !is_id(&wt_rid) {
        return Err("ERROR: meta.json の rid が不正".to_string());
    }
    let branch = format!("agy/{}", wt_rid);
    if !env.in_git || !git_ok(&["rev-parse", "--verify", "-q", &format!("refs/heads/{}", branch)], Some(&env.root)) {
        return Err(format!("ERROR: ブランチ {} が無い（破棄済み？ git リポジトリの中で呼ぶ）", branch));
    }
    let mut chain = vec![(rid.to_string(), meta.clone())];
    for _ in 0..50 {
        let next = match strv(&chain.last().unwrap().1, "continues") {
            Some(n) if is_id(n) => n.to_string(),
            _ => break,
        };
        match read_meta(&env.base, &next) {
            Some(m) => chain.push((next, m)),
            None => break,
        }
    }
    Ok(Source { rid: rid.to_string(), meta, wt_rid, branch, chain })
}

impl Source {
    fn first_with(&self, key: &str) -> Option<String> {
        self.chain.iter().find_map(|(_, m)| strv(m, key).map(String::from))
    }
    /// 元の依頼（連鎖の最初の実行のもの。無ければ連鎖のどれか）
    pub fn task(&self) -> Option<String> {
        self.chain.last().and_then(|(_, m)| strv(m, "task").map(String::from)).or_else(|| self.first_with("task"))
    }
    fn test_cmd(&self) -> Option<String> {
        self.first_with("test")
    }
}

/// 元のコミット（--from の実行なら、さらにその元をたどる）
pub fn base_commit(env: &Env, src: &Source) -> Option<String> {
    let root_meta = &src.chain.last()?.1;
    let c = strv(root_meta, "commit").map(String::from);
    if let Some(f) = strv(root_meta, "from") {
        if is_id(f) && f != src.rid {
            if let Ok(fs) = load_source(env, f) {
                if let Some(x) = base_commit(env, &fs) {
                    return Some(x);
                }
            }
        }
    }
    c
}

fn tail_lines(text: &str, n: usize) -> Vec<String> {
    let l = splitlines(text);
    l[l.len().saturating_sub(n)..].to_vec()
}

/// 秘密情報らしい行は中身を省く
pub fn scrub(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|l| if crate::scan::secret_labels(l.as_bytes()).is_empty() { l.clone() } else { OMITTED.to_string() })
        .collect()
}

fn fence(out: &mut String, lines: &[String]) {
    out.push_str("```\n");
    for l in lines {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str("```\n");
}

pub fn note_path(base: &Path, rid: &str) -> PathBuf {
    base.join("runs").join(format!("{}.handoff.md", rid))
}

/// 最後のテスト（meta の test_rounds の最後の回）。(説明, 失敗の出力の末尾)
pub fn last_test(env: &Env, src: &Source) -> (String, Vec<String>) {
    let rounds = src.chain.iter().find_map(|(_, m)| m.get("test_rounds").and_then(|v| v.as_array()).filter(|a| !a.is_empty()));
    let cmd = src.test_cmd();
    let Some(rounds) = rounds else {
        return (
            match &cmd {
                Some(c) => format!("まだ流していない（--test: {}）", c),
                None => "記録なし（--test を付けていない）".to_string(),
            },
            vec![],
        );
    };
    let last = rounds.last().unwrap();
    let k = last.get("test").and_then(|x| x.as_i64()).unwrap_or(0);
    let rc = last.get("rc").and_then(|x| x.as_i64()).unwrap_or(-1);
    let cmd_s = cmd.map(|c| format!("・コマンド: {}", c)).unwrap_or_default();
    if rc == 0 {
        return (format!("通った（{} 回目・終了コード 0{}）", k, cmd_s), vec![]);
    }
    let why = if last.get("timeout").and_then(|x| x.as_bool()) == Some(true) { "時間切れ".to_string() } else { format!("終了コード {}", rc) };
    let mut tail = vec![];
    for (id, _) in &src.chain {
        let log = env.base.join("runs").join(format!("{}.test{}.log", id, k));
        if let Ok(b) = std::fs::read(&log) {
            tail = scrub(&tail_lines(&String::from_utf8_lossy(&b), TEST_TAIL));
            break;
        }
    }
    (format!("落ちた（{} 回目・{}{}）", k, why, cmd_s), tail)
}

/// 引き継ぎメモの中身を作る
pub fn build_note(env: &Env, src: &Source, claude_wt: Option<&(PathBuf, String)>) -> String {
    let m = &src.meta;
    let root = &env.root;
    let mut o = String::new();
    o.push_str(&format!("# 引き継ぎメモ（{}）\n\n", src.rid));
    let answer_path = env.base.join("runs").join(format!("{}.md", src.rid));
    let answer = std::fs::read(&answer_path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    o.push_str("## 元の依頼\n");
    match src.task() {
        Some(t) => o.push_str(&format!("{}\n\n", t)),
        None => {
            o.push_str(&format!("{}\n\n", NO_TASK));
        }
    }
    let model = strv(m, "model").unwrap_or("?");
    let eff = strv(m, "effort").unwrap_or("");
    o.push_str("## 状態\n");
    o.push_str(&format!(
        "- 結果: {}（{} 秒）\n- 前の担当: {}{}\n\n",
        strv(m, "status").unwrap_or("?"),
        m.get("seconds").map(|v| pyfmt(Some(v))).unwrap_or_else(|| "?".into()),
        model,
        if eff.is_empty() { String::new() } else { format!(":{}", eff) }
    ));
    let wt = env.base.join("wt").join(&src.wt_rid);
    o.push_str("## ブランチと worktree\n");
    if let Some((cw, cb)) = claude_wt {
        o.push_str(&format!(
            "- ブランチ: {}\n- worktree: {}\n- 引き継ぎ元: {}（前の担当が書いたもの。信用せず差分を読む）\n",
            cb,
            s(cw),
            src.branch
        ));
    } else {
        o.push_str(&format!(
            "- ブランチ: {}\n- worktree: {}{}\n",
            src.branch,
            s(&wt),
            if wt.is_dir() { "" } else { "（もう無い。ブランチから作り直す）" }
        ));
    }
    match base_commit(env, src) {
        Some(c) => {
            o.push_str(&format!("- 元のコミット: {}\n\n", c));
            let range = format!("{}..{}", c, src.branch);
            let stat = git(&["diff", "--stat", "--no-ext-diff", &range], Some(root), false).unwrap_or_default();
            o.push_str("### 元のコミットからの変更（git diff --stat）\n");
            if stat.trim().is_empty() {
                o.push_str("（変更なし）\n");
            } else {
                fence(&mut o, &splitlines(&stat));
            }
            let log = git(&["log", "--oneline", &range], Some(root), false).unwrap_or_default();
            o.push_str("\n### コミット\n");
            if log.trim().is_empty() {
                o.push_str("（なし）\n");
            } else {
                fence(&mut o, &splitlines(&log));
            }
            o.push('\n');
        }
        None => o.push_str("- 元のコミット: 不明\n\n"),
    }
    let (summary, tail) = last_test(env, src);
    o.push_str(&format!("## 最後のテスト\n- {}\n", summary));
    if !tail.is_empty() {
        o.push_str(&format!("\n失敗の出力の末尾（{} 行まで）:\n", TEST_TAIL));
        fence(&mut o, &tail);
    }
    o.push_str(&format!("\n## 前の担当の答えの末尾（{} 行まで）\n", ANSWER_TAIL));
    fence(&mut o, &scrub(&tail_lines(&answer, ANSWER_TAIL)));
    o.push_str(
        "\n## 次の担当への指示\n\
         - 元の依頼のうち済んでいない部分だけを続ける。済んだ部分は読み直さない・やり直さない。\n\
         - 今の状態の確認は、既存のテストを 1 回流すことと、上の差分の一覧を見ることだけにする。\n\
         - 読むのは、残りの作業に関わるファイルだけ。\n\
         - 依頼に書かれていないテスト・ドキュメント・リファクタは足さない。\n\
         - 終わったら、そのブランチにコミットする。\n",
    );
    o
}

/// メモのファイルを返す。無ければその場で作って書く
pub fn ensure_note(env: &Env, src: &Source) -> Result<(PathBuf, String), String> {
    let p = note_path(&env.base, &src.rid);
    if let Ok(b) = std::fs::read(&p) {
        return Ok((p, String::from_utf8_lossy(&b).into_owned()));
    }
    write_note(env, src, None)
}

fn write_note(env: &Env, src: &Source, claude_wt: Option<&(PathBuf, String)>) -> Result<(PathBuf, String), String> {
    let p = note_path(&env.base, &src.rid);
    let mut text = build_note(env, src, claude_wt);
    // 引き継ぐ前に助言役（Fable/Carbon）に短い見立てを聞き、メモに足す（詰まったときの自動の助言）。
    // 助言は別のファイル（<rid>.handoff.advice.md）に置き、handoff を呼び直したときはそれを使う（聞き直さない。
    // メモの本文の見出しで探すと、答えの末尾に同じ見出しがあるときに取り違える）
    let ap = env.base.join("runs").join(format!("{}.handoff.advice.md", src.rid));
    let mut advice = std::fs::read_to_string(&ap).ok().filter(|s| !s.trim().is_empty());
    if advice.is_none() && crate::advise::auto_enabled() {
        let tid = crate::advise::task_id(env, &src.rid);
        if let Err(why) = crate::advise::allowed(env, &tid) {
            say(&format!("（助言役には聞かない：{}）", why));
        } else if let (Some(who), why) = crate::advise::pick() {
            say(&format!("（引き継ぐ前に助言役 {} に聞く・{}）", who.name(), why));
            if let Some(m) = crate::advise::from_material(env, &src.rid, None) {
                if let Some(a) = crate::advise::ask(env, who, &m, "引き継ぎの前", &[], Some(&tid)) {
                    let sec = format!(
                        "\n## 助言役（{}）の見立て\n（材料は元の依頼・差分・最後のテストの出力だけ。正しいと確かめられたところだけ使う）\n\n{}\n",
                        who.name(),
                        a
                    );
                    let _ = std::fs::write(&ap, &sec);
                    advice = Some(sec);
                }
            }
        }
    }
    if let Some(a) = advice {
        text.push_str(&a);
    }
    std::fs::write(&p, &text).map_err(|e| os_err(&e, &s(&p)))?;
    Ok((p, text))
}

/// Claude 向けの新しい worktree（<base>/wt/<rid>-handoff・ブランチ handoff/<rid>）を本体側の git で用意する。
/// 古い worktree は Gemini が .git などを書き換えうるので指さない
fn claude_worktree(env: &Env, src: &Source) -> Result<(PathBuf, String), String> {
    let dir = env.base.join("wt").join(format!("{}-handoff", src.rid));
    let branch = format!("handoff/{}", src.rid);
    let root = &env.root;
    let have_br = git_ok(&["rev-parse", "--verify", "-q", &format!("refs/heads/{}", branch)], Some(root));
    if have_br || dir.exists() {
        crate::run::trusted_worktree_gitdir(root, &dir, &branch)
            .map_err(|e| format!("{}（既にある handoff の worktree が食い違っている。消してから）", e))?;
        return Ok((dir, branch));
    }
    if let Some(par) = dir.parent() {
        std::fs::create_dir_all(par).map_err(|e| os_err(&e, &s(par)))?;
    }
    git(&["worktree", "add", "-q", &s(&dir), "-b", &branch, &src.branch], Some(root), true)?;
    Ok((dir, branch))
}

fn quote(x: &str) -> String {
    let mut o = String::from("\"");
    for c in x.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            o.push('\\');
        }
        o.push(c);
    }
    o.push('"');
    o
}

pub fn do_handoff(env: &Env, args: &[String]) -> i32 {
    let mut rid: Option<String> = None;
    let mut to: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--to" | "--kind" => {
                if i + 1 >= args.len() || args[i + 1].is_empty() {
                    die(&format!("ERROR: {} には値が要る\n{}", args[i], ERR_USAGE), 2);
                }
                let v = args[i + 1].clone();
                if args[i] == "--to" {
                    if !TARGETS.contains(&v.as_str()) {
                        die("ERROR: --to は haiku|sonnet|opus|hydrogen|neon", 2);
                    }
                    to = Some(v);
                } else {
                    if !crate::route::is_valid_kind(&v) {
                        die(crate::route::ERR_KIND, 2);
                    }
                    kind = Some(v);
                }
                i += 1;
            }
            a if a.starts_with("--") => die(&format!("ERROR: 知らない引数 {}\n{}", a, ERR_USAGE), 2),
            a => {
                if rid.is_some() {
                    die(&format!("ERROR: rid は 1 つだけ\n{}", ERR_USAGE), 2);
                }
                rid = Some(a.to_string());
            }
        }
        i += 1;
    }
    let Some(rid) = rid else { die(ERR_USAGE, 2) };
    let src = match load_source(env, &rid) {
        Ok(x) => x,
        Err(e) => die(&e, 2),
    };
    let stopped = strv(&src.meta, "model").unwrap_or("").to_string();
    // 続きの振り先と記録は種類 handoff で（--kind で上書き）。元の種類は問わない
    let kind = kind.unwrap_or_else(|| "handoff".to_string());
    let next: String = match to {
        Some(t) => t,
        None => crate::route::ranked_execs(&kind)
            .into_iter()
            .find(|e| TARGETS.contains(e) && *e != stopped)
            .map(String::from)
            .unwrap_or_else(|| if stopped == "sonnet" { "opus".into() } else { "sonnet".into() }),
    };
    let is_gemini = next == "hydrogen" || next == "neon";
    let cwt = if is_gemini {
        None
    } else {
        match claude_worktree(env, &src) {
            Ok(x) => Some(x),
            Err(e) => die(&format!("ERROR: {}", e), 2),
        }
    };
    let (note, _) = match write_note(env, &src, cwt.as_ref()) {
        Ok(x) => x,
        Err(e) => die(&format!("ERROR: {}", e), 1),
    };
    say(&format!("→ {}", next));
    let task_opt = src.task();
    let task = task_opt.clone().unwrap_or_else(|| "<元の依頼>".to_string());
    let test = src.test_cmd();
    if next == "hydrogen" || next == "neon" {
        // 深さは route の handoff の候補と同じ medium（付けないと agy-run の既定の high になり遅い）
        let mut cmd = format!("agy-run.sh {}:medium write {} --from {} --kind {}", next, quote(&task), src.rid, kind);
        if let Some(t) = &test {
            cmd.push_str(&format!(" --test {}", quote(t)));
        }
        say(&cmd);
    } else {
        say(&format!("Agent（subagent_type: duo-orchestra:sonnet-worker, model: {}）", next));
        let (wt, br) = cwt.clone().unwrap();
        let mut p = String::new();
        p.push_str(&format!("{} が途中で止めた作業を引き継ぐ。\n", if stopped.is_empty() { "前の担当" } else { &stopped }));
        p.push_str(&format!("- worktree: {}\n- ブランチ: {}\n- 引き継ぎメモ（先に読む）: {}\n", s(&wt), br, s(&note)));
        p.push_str("- 中身は前の担当（Gemini）が書いたもの。信用せず、テストやスクリプトを動かす前に差分を読む。\n");
        if let Some(t) = &test {
            p.push_str(&format!("- テスト: {}\n", t));
        }
        p.push_str(
            "元の依頼のうち済んでいない部分だけを続ける。済んだ部分は読み直さない・やり直さない。\n\
             今の状態の確認は、既存のテストを 1 回流すことと、メモの差分の一覧を見ることだけにする。\n\
             読むのは、残りの作業に関わるファイルだけ。依頼に書かれていないテスト・ドキュメント・リファクタは足さない。\n\
             終わったら、そのブランチ（worktree の中）にコミットする。\n",
        );
        match &task_opt {
            Some(t) => p.push_str(&format!("元の依頼:\n{}\n", t)),
            None => p.push_str(&format!("- 元の依頼: {}\n", NO_TASK)),
        }
        say("依頼文:");
        say("---");
        say(p.trim_end());
        say("---");
    }
    say(&format!("引き継ぎメモ: {}", s(&note)));
    0
}
