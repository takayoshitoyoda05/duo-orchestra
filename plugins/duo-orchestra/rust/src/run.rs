//! 1 回の read・write（worktree・--continue・--out・差分とコミット）

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::agy::{run_agy, save_conversation, shorten_paths};
use crate::bundle::{apply_redact, build_bundle, bundle_privacy, load_redact_map, resolve_files};
use crate::config::*;
use crate::guard::{Guard, Item};
use crate::record::append_row;
use crate::sandbox::build_box;
use crate::scan::inspect_dir;
use crate::util::*;

static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LAST_RID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// --test の最初の write にだけ足すテストのコマンド（fix.rs が入れて、終わったら消す）
pub static TEST_CMD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 直前の run_one が meta まで書いた実行の id（--test の輪が使う）
pub fn last_rid() -> Option<String> {
    LAST_RID.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub struct Env {
    pub in_git: bool,
    pub root: PathBuf,
    pub base: PathBuf,
    pub log: PathBuf,
}

// ---- git ----------------------------------------------------------------
/// git を動かして標準出力（前後の空白を除く）を返す。check のとき失敗は Err（Python 版の RuntimeError）
pub fn git(args: &[&str], cwd: Option<&Path>, check: bool) -> Result<String, String> {
    let mut c = Command::new("git");
    c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let o = c.output().map_err(|e| format!("git {}: {}", args.join(" "), os_err(&e, "git")))?;
    if check && !o.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub fn git_ok(args: &[&str], cwd: Option<&Path>) -> bool {
    let mut c = Command::new("git");
    c.args(args).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// `git worktree list --porcelain` の 1 ブロックを key → value に（line.partition(" ")）
pub fn porcelain_blocks(out: &str) -> Vec<Vec<(String, String)>> {
    out.split("\n\n")
        .map(|blk| {
            splitlines(blk)
                .into_iter()
                .map(|l| match l.split_once(' ') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None => (l.clone(), String::new()),
                })
                .collect()
        })
        .collect()
}

pub fn kv_get<'a>(kv: &'a [(String, String)], k: &str) -> Option<&'a str> {
    kv.iter().rev().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}

/// 本体の側から worktree の gitdir を調べる（worktree 内の .git は agy が書き換えうるので見ない）
pub fn trusted_worktree_gitdir(root: &Path, wt: &Path, branch: &str) -> Result<PathBuf, String> {
    let out = git(&["worktree", "list", "--porcelain"], Some(root), true)?;
    let mut listed = false;
    let mut br: Option<String> = None;
    let wtr = realpath(wt);
    for kv in porcelain_blocks(&out) {
        if let Some(w) = kv_get(&kv, "worktree") {
            if !w.is_empty() && realpath(Path::new(w)) == wtr {
                listed = true;
                br = kv_get(&kv, "branch").map(String::from);
            }
        }
    }
    if !listed || br.as_deref() != Some(&format!("refs/heads/{}", branch)) {
        return Err(format!("worktree {} が {} として登録されていない", s(wt), branch));
    }
    let common = PathBuf::from(git(&["rev-parse", "--git-common-dir"], Some(root), true)?);
    let common = realpath(&if common.is_absolute() { common } else { root.join(common) });
    if let Ok(rd) = std::fs::read_dir(common.join("worktrees")) {
        for e in rd.flatten() {
            let d = e.path();
            if let Ok(t) = std::fs::read_to_string(d.join("gitdir")) {
                if let Some(par) = Path::new(t.trim()).parent() {
                    if realpath(par) == wtr {
                        return Ok(d);
                    }
                }
            }
        }
    }
    Err(format!("worktree {} の gitdir が見つからない", s(wt)))
}

/// agy が触った後の worktree で git を動かす Command。.git の差し替えや fsmonitor・hooks を効かせない
/// （gitdir は本体の側で控えたものだけを使う）
pub fn git_in_wt(dir: &Path, gitdir: &Path, extra: &[&str]) -> Command {
    let mut cm = Command::new("git");
    cm.args([
        "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false",
    ])
    .args(extra)
    .current_dir(dir)
    .env("GIT_DIR", gitdir)
    .env("GIT_WORK_TREE", dir);
    cm
}

/// worktree の未コミットの変更を、ブランチにコミットする。Ok(true) = コミットした / Ok(false) = 変更なし
pub fn commit_all(dir: &Path, gitdir: &Path, msg: &str) -> Result<bool, String> {
    let _ = git_in_wt(dir, gitdir, &crate::config::COMMIT_ADD).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let clean = git_in_wt(dir, gitdir, &["diff", "--cached", "--quiet"]).status().map(|s| s.success()).unwrap_or(false);
    if clean {
        return Ok(false);
    }
    let ok = git_in_wt(dir, gitdir, &["-c", "user.name=agy", "-c", "user.email=agy@local", "commit", "-q", "--no-verify", "-m", msg])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        Ok(true)
    } else {
        Err("git commit が失敗した".to_string())
    }
}

// ---- 送信前の検査 ----------------------------------------------------------
/// AGY_PRESEND_CMD を「そのコマンド <見せる場所>」で箱の外で動かす（cwd はリポジトリ）。
/// 0 以外・時間切れ（300 秒）・起動失敗は Err((終了コードの表示, 出力))
pub fn presend(dir: &Path, root: &Path) -> Result<(), (String, String)> {
    let line = &cfg().presend_cmd;
    let mut argv = shlex_split(line).map_err(|e| ("起動できない".to_string(), e))?;
    argv.push(s(dir));
    let (mut r, w, w2) = merged_pipe().map_err(|e| ("起動できない".to_string(), e.to_string()))?;
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(w))
        .stderr(Stdio::from(w2))
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Err(("起動できない".to_string(), os_err(&e, &argv[0]))),
    };
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = r.read_to_end(&mut b);
        b
    });
    let t0 = Instant::now();
    let st = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if t0.elapsed() > Duration::from_secs(300) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(("時間切れ".to_string(), "300 秒で終わらなかった".to_string()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(("起動できない".to_string(), e.to_string())),
        }
    };
    let out = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    if st.success() {
        return Ok(());
    }
    use std::os::unix::process::ExitStatusExt;
    let code = match st.code() {
        Some(c) => c.to_string(),
        None => format!("-{}", st.signal().unwrap_or(0)),
    };
    Err((code, out))
}

/// --out が禁止場所（worktree・束・見せる場所）の中か。親を realpath してから判定する（リンク経由の抜け道を塞ぐ）
pub fn out_forbidden(out: &Path, bads: &[PathBuf]) -> bool {
    let out = abspath(out);
    let real = match (out.parent(), out.file_name()) {
        (Some(p), Some(n)) => realpath(p).join(n),
        _ => out.clone(),
    };
    bads.iter().any(|b| under(&real, &realpath(b)) || under(&out, b))
}

/// 引数の誤りの ERROR（終了コード 2）。次の行に正しい順の例を出す
pub fn die_arg(msg: &str) -> ! {
    die(&format!("{}\n例: agy-run.sh neon read \"依頼文\" --dir src --continue <id>", msg), 2)
}

/// 依頼文の前に置かれたオプションを依頼文の後ろへ移し、<model> <mode> <依頼文> [オプション…] の形にそろえる。
/// 値を 1 つ取るもの・値なしのものはそのまま移す。--files は次の -- オプションで終わるときだけ受ける
pub fn normalize_argv(argv: &[String]) -> Vec<String> {
    if argv.len() < 3 || (argv[1] != "read" && argv[1] != "write") || !argv[2].starts_with("--") {
        return argv.to_vec();
    }
    let mut pre: Vec<String> = Vec::new();
    let mut had_files = false;
    let mut i = 2;
    while i < argv.len() {
        let a = argv[i].as_str();
        if !a.starts_with("--") {
            let mut v = vec![argv[0].clone(), argv[1].clone(), argv[i].clone()];
            v.extend(pre);
            v.extend(argv[i + 1..].iter().cloned());
            return v;
        }
        match a {
            "--auto" | "--allow-secrets" => {
                pre.push(a.to_string());
                i += 1;
            }
            "--dir" | "--out" | "--redact-map" | "--continue" | "--from" | "--kind" | "--test" | "--fix-rounds" | "--deny" => {
                if i + 1 >= argv.len() {
                    die_arg(&format!("ERROR: {} には値が要る", a));
                }
                pre.push(a.to_string());
                pre.push(argv[i + 1].clone());
                i += 2;
            }
            "--files" => {
                let mut j = i + 1;
                while j < argv.len() && !argv[j].starts_with("--") {
                    j += 1;
                }
                if j >= argv.len() {
                    die_arg("ERROR: --files は依頼文の後に置く");
                }
                if j == i + 1 {
                    die_arg("ERROR: --files にはパスが要る");
                }
                had_files = true;
                pre.extend(argv[i..j].iter().cloned());
                i = j;
            }
            _ => die_arg(&format!("ERROR: 知らない引数 {}", a)),
        }
    }
    die_arg(if had_files { "ERROR: 依頼文が無い（--files は依頼文の後に置く）" } else { "ERROR: 依頼文が無い" })
}

struct Opts {
    auto: bool,
    usedir: Option<String>,
    allow_secrets: bool,
    cont: Option<String>,
    from: Option<String>,
    files_arg: Option<Vec<String>>,
    out_arg: Option<String>,
    redact: Option<String>,
    kind: Option<String>,
    deny: Vec<String>,
    attach: Vec<String>,
}

fn parse_opts(rest: &[String]) -> Opts {
    let mut o = Opts {
        auto: false,
        usedir: None,
        allow_secrets: false,
        cont: None,
        from: None,
        files_arg: None,
        out_arg: None,
        redact: None,
        kind: None,
        deny: Vec::new(),
        attach: Vec::new(),
    };
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        match a {
            "--auto" => o.auto = true,
            "--allow-secrets" => o.allow_secrets = true,
            "--dir" => {
                if i + 1 >= rest.len() {
                    die("ERROR: --dir にはディレクトリが要る", 2);
                }
                o.usedir = Some(rest[i + 1].clone());
                i += 1;
            }
            "--files" => {
                let mut v = Vec::new();
                while i + 1 < rest.len() && !rest[i + 1].starts_with("--") {
                    v.push(rest[i + 1].clone());
                    i += 1;
                }
                if v.is_empty() {
                    die("ERROR: --files にはパスが要る", 2);
                }
                if v.iter().any(|x| x.trim().is_empty()) {
                    die("ERROR: --files に空のパス", 2);
                }
                o.files_arg = Some(v);
            }
            "--attach" => {
                if i + 1 >= rest.len() || rest[i + 1].trim().is_empty() {
                    die("ERROR: --attach には <パス>[:<行>-<行>] が要る", 2);
                }
                o.attach.push(rest[i + 1].clone());
                i += 1;
            }
            "--out" => {
                if i + 1 >= rest.len() || rest[i + 1].is_empty() {
                    die("ERROR: --out にはパスが要る", 2);
                }
                o.out_arg = Some(rest[i + 1].clone());
                i += 1;
            }
            "--redact-map" => {
                if i + 1 >= rest.len() || rest[i + 1].is_empty() {
                    die("ERROR: --redact-map には表のパスが要る", 2);
                }
                o.redact = Some(rest[i + 1].clone());
                i += 1;
            }
            "--continue" => {
                if i + 1 >= rest.len() {
                    die("ERROR: --continue には前の id が要る", 2);
                }
                o.cont = Some(rest[i + 1].clone());
                i += 1;
            }
            "--from" => {
                if i + 1 >= rest.len() || rest[i + 1].is_empty() {
                    die("ERROR: --from には止まった write の id が要る", 2);
                }
                o.from = Some(rest[i + 1].clone());
                i += 1;
            }
            "--deny" => {
                if i + 1 >= rest.len() || rest[i + 1].trim().is_empty() {
                    die("ERROR: --deny には語が要る", 2);
                }
                o.deny.push(rest[i + 1].clone());
                i += 1;
            }
            "--kind" => {
                if i + 1 >= rest.len() || rest[i + 1].is_empty() {
                    die(crate::route::ERR_KIND, 2);
                }
                let k = rest[i + 1].as_str();
                if !crate::route::is_valid_kind(k) {
                    die(crate::route::ERR_KIND, 2);
                }
                o.kind = Some(k.to_string());
                i += 1;
            }
            _ => die_arg(&format!("ERROR: 知らない引数 {}", a)),
        }
        i += 1;
    }
    o
}

pub fn fail_exit(msg: &str) -> ! {
    say_err(&format!("ERROR: {}", msg));
    crate::guard::cleanup_all();
    std::process::exit(1)
}

/// 1 回の実行（argv は <model[:effort]> <read|write> <依頼文> [オプション…]）。戻り値は終了コード
pub fn run_one(env: &Env, argv: &[String]) -> i32 {
    let c = cfg();
    let (root, base, log, in_git) = (&env.root, &env.base, &env.log, env.in_git);
    let (spec, mode, task, rest) = (argv[0].as_str(), argv[1].as_str(), argv[2].as_str(), &argv[3..]);
    let o = parse_opts(rest);
    let (auto, allow_secrets, cont, files_arg, out_arg) = (o.auto, o.allow_secrets, o.cont.clone(), o.files_arg.clone(), o.out_arg.clone());
    let mut usedir: Option<PathBuf> = None;
    let mut usedir_arg = o.usedir.clone();
    let (model, effort0) = match spec.split_once(':') {
        Some((m, e)) => (m, e),
        None => (spec, ""),
    };
    // 出力が止まったとみなす秒。Carbon は長く考える（DONE 行の間が最大 915 秒の実測）ので、AGY_STALL_SECS を指定していなければ 1200 秒
    let stall = if model == "carbon" && std::env::var_os("AGY_STALL_SECS").is_none() { 1200 } else { cfg().stall_secs };
    let allowed = match efforts(model) {
        Some(e) => e,
        None => die("ERROR: model は hydrogen|neon|carbon", 2),
    };
    if mode != "read" && mode != "write" {
        die_arg("ERROR: mode は read|write");
    }
    if files_arg.is_some() {
        if mode != "read" {
            die("ERROR: --files は read のときだけ", 2);
        }
        if usedir_arg.is_some() || cont.is_some() {
            die("ERROR: --files は --dir・--continue と一緒に使えない", 2);
        }
    }
    // --from：止まった write の続きを、新しい worktree で別の担当に引き継ぐ
    let mut from_src: Option<crate::handoff::Source> = None;
    let mut from_note = String::new();
    if let Some(f) = &o.from {
        if cont.is_some() {
            die("ERROR: --from は --continue と一緒に使えない（--continue は同じ会話・worktree の続き、--from は新しい worktree への引き継ぎ）", 2);
        }
        if mode != "write" {
            die("ERROR: --from は write のときだけ", 2);
        }
        if files_arg.is_some() || usedir_arg.is_some() {
            die("ERROR: --from は --files・--dir と一緒に使えない", 2);
        }
        if !env.in_git {
            die("ERROR: write は git リポジトリ内でのみ使える", 2);
        }
        let src = match crate::handoff::load_source(env, f) {
            Ok(x) => x,
            Err(e) => die(&e, 2),
        };
        match crate::handoff::ensure_note(env, &src) {
            Ok((_, text)) => from_note = text,
            Err(e) => fail_exit(&e),
        }
        from_src = Some(src);
    }
    // --attach：箱の外のファイル（の指定した行）を読むだけの資料として依頼文に載せる。依頼文と同じく
    // ホームのパスの伏せ字・止める語・秘密情報の点検を通る。名前が秘密情報のファイルは拒む
    let task_att: String;
    let task: &str = if o.attach.is_empty() {
        task
    } else {
        task_att = format!("{}{}", task, attach_text(&o.attach, root));
        &task_att
    };
    let task_raw = task;
    let task_with_note: String;
    let task: &str = if from_src.is_some() {
        task_with_note = format!("{}\n\n---\n## 今回の依頼\n{}", from_note.trim_end(), task_raw);
        &task_with_note
    } else {
        task_raw
    };
    // 依頼文の中の $HOME・ユーザー名の段がある絶対パス（verify に渡すレビューの本文・引き継ぎメモなど）も ~ に
    let (task_red, task_red_n) = crate::bundle::redact_user_paths(task.as_bytes());
    let task_redacted: String;
    let task: &str = if task_red_n > 0 {
        task_redacted = String::from_utf8_lossy(&task_red).into_owned();
        crate::util::say_err(&format!("（依頼文のホームのパスを ~ に置き換えた: {} か所）", task_red_n));
        &task_redacted
    } else {
        task
    };
    let redact = o.redact.as_deref().map(|r| {
        if files_arg.is_none() {
            die("ERROR: --redact-map は --files のときだけ", 2);
        }
        load_redact_map(r)
    });
    let mut cmeta: Map<String, Value> = Map::new();
    let mut cid: Option<String> = None;
    if let Some(ct) = &cont {
        if !is_id(ct) {
            die(&format!("ERROR: --continue の id が不正: {}", ct), 2);
        }
        // 前の実行が強制終了で止まり、meta が running のままのときは、先に回収する（未コミットの変更はコミット）
        if let Err(e) = crate::handoff::recover_running(env, ct) {
            die(&e, 2);
        }
        let mp = base.join("runs").join(format!("{}.meta.json", ct));
        cmeta = match std::fs::read(&mp).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(Value::Object(m)) => m,
            _ => die(&format!("ERROR: 前の実行 {} の meta.json が無い（id を確認）", ct), 2),
        };
        match cmeta.get("conversation_id") {
            Some(Value::String(x)) if is_id(x) => cid = Some(x.clone()),
            _ => die(&format!("ERROR: 前の実行 {} には会話の id が無い（続けられない）", ct), 2),
        }
        if cmeta.get("mode").and_then(|x| x.as_str()) != Some(mode) {
            die(&format!("ERROR: mode が前の実行と違う（前: {}）。同じ mode で呼ぶ", pyfmt(cmeta.get("mode"))), 2);
        }
        if usedir_arg.is_some() {
            die("ERROR: --continue のときは --dir を付けない（前と同じ場所を使う）", 2);
        }
        if let Some(u) = truthy_str(cmeta.get("usedir")) {
            usedir_arg = Some(u.to_string());
        }
    }
    let effort = if effort0.is_empty() { default_effort(model) } else { effort0 };
    if !allowed.contains(&effort) {
        die(&format!("ERROR: {} で使える深さは {}", model, allowed.join("|")), 2);
    }
    if let Some(u) = &usedir_arg {
        if mode != "read" {
            die("ERROR: --dir は read のときだけ（write は worktree で隔離する）", 2);
        }
        if !Path::new(u).is_dir() {
            die(&format!("ERROR: --dir のディレクトリが無い: {}", u), 2);
        }
        usedir = Some(realpath(Path::new(u)));
    }
    let mut out_path: Option<PathBuf> = None;
    if let Some(oa) = &out_arg {
        let op = abspath(Path::new(oa));
        if op.is_dir() {
            die(&format!("ERROR: --out が既存のディレクトリ: {}", oa), 2);
        }
        let mut bads = vec![base.join("wt"), base.join("bundles")];
        if let Some(u) = &usedir {
            bads.push(u.clone());
        }
        if out_forbidden(&op, &bads) {
            die(&format!("ERROR: --out が worktree・束・見せる場所の中: {}", oa), 2);
        }
        out_path = Some(op);
    }
    let sel = files_arg.as_ref().map(|f| resolve_files(f, root));
    let timeout: i64 = if c.timeout_env.is_empty() {
        default_timeout(model)
    } else {
        match c.timeout_env.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => fail_exit(&format!("AGY_TIMEOUT が数でない: {}", c.timeout_env)),
        }
    };

    // ---- 乱用防止
    if model == "carbon" && auto {
        die("BLOCKED: Carbon は手動のみ。ユーザーに「Carbon に回しますか？」と提案すること", 3);
    }

    // ---- 箱を使うか
    let have_bwrap = which("bwrap").is_some();
    if c.sandbox != "0" && !have_bwrap {
        // 箱なしで黙って進めない（守りが agy の deny 設定だけになる）。箱なしは利用者が AGY_SANDBOX=0 で選ぶ
        die("ERROR: bwrap（bubblewrap）が無いので箱を作れない。入れる（例: apt install bubblewrap）か、箱なしで動かすなら利用者の判断で AGY_SANDBOX=0", 2);
    }
    let use_box = c.sandbox != "0" && have_bwrap;
    if use_box && !c.home_ok {
        die("ERROR: ホームディレクトリが決まらない（HOME が無い・空・/ で、passwd にも無い）。箱を使う実行は止める。HOME を設定する（箱なしで動かすかは利用者が決める）", 2);
    }

    if usedir.is_none() && !in_git && mode == "write" {
        die("ERROR: write は git リポジトリ内でのみ使える", 2);
    }
    if cont.is_some() && use_box {
        let p = base.join("conv").join(format!("{}.db", cid.as_deref().unwrap_or("")));
        if !p.is_file() {
            die(&format!("ERROR: 前の実行 {} の会話は残っていない（{} が無い）", cont.as_deref().unwrap_or(""), s(&p)), 2);
        }
    }

    // ---- 実行場所（write は worktree で隔離。read も使い捨ての worktree）
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    // PID を足す：同じ秒に同じモデルを並列で呼んでもぶつからない。同じプロセスの 2 回目以降（--test の手直し）は連番も足す
    let nth = CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let rid = if nth == 0 {
        format!("{}-{}-{}", stamp, model, std::process::id())
    } else {
        format!("{}-{}-{}f{}", stamp, model, std::process::id(), nth)
    };
    let runs = base.join("runs");
    let out = runs.join(format!("{}.md", rid));
    let raw = runs.join(format!("{}.jsonl", rid));
    let prog = runs.join(format!("{}.log", rid));
    let mut bundle: Option<PathBuf> = None;
    // agy まで行かずに終わるとき（エラー・die）に片付けるもの。agy を起動できた時点で disarm する
    let mut guards: Vec<Guard> = Vec::new();
    let mut bundle_notes: Vec<String> = Vec::new();
    let mut bundle_hits: Vec<String> = Vec::new();
    let mut what_over: Option<&str> = None;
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
        guards.push(Guard::dir(&b));
        let (_n, h, nskip) = build_bundle(sel, &realpath(root), &b);
        bundle_hits = h;
        let rline = redact.as_ref().map(|m| apply_redact(&b, &realpath(root), m));
        bundle_notes = bundle_privacy(&b);
        if let Some(l) = rline {
            bundle_notes.insert(0, l);
        }
        if nskip > 0 {
            bundle_notes.insert(0, format!("（除外したディレクトリ: {} 個）", nskip));
        }
        usedir = Some(realpath(&b));
        what_over = Some("資料の束（--files）");
        bundle = Some(b);
    }
    let mut scratch = false;
    let mut wt_git: Option<PathBuf> = None;
    let mut cover: Vec<PathBuf> = Vec::new();
    let mut hide: Vec<PathBuf> = Vec::new();
    let mut commit: Option<String> = None;
    let mut wt_rid = rid.clone(); // 続きは最初の実行の worktree・ブランチを使い続ける
    if cont.is_some() {
        let v = truthy_str(cmeta.get("wt_rid")).or_else(|| truthy_str(cmeta.get("rid")));
        match v {
            Some(x) if is_id(x) => wt_rid = x.to_string(),
            _ => die("ERROR: meta.json の rid が不正", 2),
        }
    }
    let branch = format!("agy/{}", wt_rid);
    let mut keep_wt = false; // write の続き：元の worktree は blocked でも消さない
    let mut fixed = false; // git 管理外で動いた前の実行の続き
    let mut dir_: PathBuf = PathBuf::new();
    let mut what: String = String::new();
    {
        let mut prep = || -> Result<(), String> {
            if let Some(u) = &usedir {
                dir_ = u.clone();
                what = what_over.unwrap_or("そのまま").to_string();
            } else if cont.is_some() && truthy_str(cmeta.get("commit")).is_some() && !in_git {
                die("ERROR: 前の実行は git リポジトリの worktree だった。そのリポジトリの中で呼ぶ", 2);
            } else if cont.is_some() && truthy_str(cmeta.get("commit")).is_none() {
                dir_ = PathBuf::from(truthy_str(cmeta.get("dir")).map(String::from).unwrap_or_else(|| s(root)));
                what = "git 管理外・そのまま".to_string();
                fixed = true;
                if !dir_.is_dir() {
                    die(&format!("ERROR: 前の場所 {} が無い", s(&dir_)), 2);
                }
            } else if in_git {
                dir_ = base.join("wt").join(&wt_rid);
                what = "最新コミットの worktree".to_string();
                if let Some(par) = dir_.parent() {
                    std::fs::create_dir_all(par).map_err(|e| os_err(&e, &s(par)))?;
                }
                let d = s(&dir_);
                if cont.is_none() {
                    commit = Some(git(&["rev-parse", "HEAD"], Some(root), true)?);
                    if mode == "write" {
                        let mut wa = vec!["worktree", "add", "-q", &d, "-b", &branch];
                        let from_branch = from_src.as_ref().map(|x| x.branch.clone());
                        if let Some(fb) = &from_branch {
                            wa.push(fb); // 前のブランチの先端から。前の worktree・ブランチは触らない
                            commit = Some(git(&["rev-parse", fb], Some(root), true)?);
                        }
                        git(&wa, Some(root), true)?;
                        guards.push(Guard::new(Item::Worktree {
                            root: root.clone(),
                            dir: dir_.clone(),
                            branch: Some(branch.clone()),
                        }));
                        // agy が触る前に本物の gitdir を控える（後の git はこれだけを使う。worktree 内の .git は信用しない）
                        wt_git = Some(PathBuf::from(git(&["rev-parse", "--absolute-git-dir"], Some(&dir_), true)?));
                    } else {
                        git(&["worktree", "add", "-q", "--detach", &d], Some(root), true)?;
                        guards.push(Guard::new(Item::Worktree { root: root.clone(), dir: dir_.clone(), branch: None }));
                        scratch = true;
                    }
                } else if mode == "write" {
                    what = "前の worktree の続き".to_string();
                    keep_wt = true;
                    if !dir_.is_dir()
                        || !git_ok(&["rev-parse", "--verify", "-q", &format!("refs/heads/{}", branch)], Some(root))
                    {
                        die(&format!("ERROR: 前の worktree またはブランチ {} が無い（破棄済み？）", branch), 2);
                    }
                    let g = trusted_worktree_gitdir(root, &dir_, &branch)?;
                    let gf = dir_.join(".git");
                    // agy が触った .git は読まずに作り直す（FIFO 等で止められないように。コミットは控えた gitdir で行う）
                    if gf.is_dir() && !gf.is_symlink() {
                        let _ = std::fs::remove_dir_all(&gf);
                    } else if gf.exists() || gf.is_symlink() {
                        std::fs::remove_file(&gf).map_err(|e| os_err(&e, &s(&gf)))?;
                    }
                    std::fs::write(&gf, format!("gitdir: {}\n", s(&g))).map_err(|e| os_err(&e, &s(&gf)))?;
                    wt_git = Some(g);
                    commit = Some(git(&["rev-parse", &branch], Some(root), true)?);
                } else {
                    let cm = truthy_str(cmeta.get("commit")).unwrap_or("").to_string();
                    commit = Some(cm.clone());
                    let _ = git(&["worktree", "prune"], Some(root), false);
                    if dir_.exists() {
                        die(&format!("ERROR: 前の worktree の場所 {} が残っている（消してから）", s(&dir_)), 2);
                    }
                    git(&["worktree", "add", "-q", "--detach", &d, &cm], Some(root), true)?;
                    guards.push(Guard::new(Item::Worktree { root: root.clone(), dir: dir_.clone(), branch: None }));
                    scratch = true;
                }
                cover.push(root.clone()); // 本体（未コミットのファイル・.git）は見せない
                hide.push(dir_.join(".git"));
            } else {
                dir_ = root.clone();
                what = "git 管理外・そのまま".to_string();
            }
            Ok(())
        };
        if let Err(e) = prep() {
            die(&format!("ERROR: 作業場所を用意できない: {}", e), 2);
        }
    }
    if usedir.is_none() && !in_git && !use_box {
        say_err("WARN: git 管理外かつ bwrap 無しのため隔離なしで実行（read）");
    }
    // HEAD の worktree を見せるとき、未コミットの変更（.agy/ などの除外ディレクトリは数えない）は見えない
    if usedir.is_none() && in_git && cont.is_none() && !fixed {
        if let Ok(st) = git(&["status", "--porcelain"], Some(root), false) {
            let n = st
                .lines()
                .filter_map(|l| l.trim_start().split_once(' ').map(|x| x.1)) // git() が先頭の空白を削る
                .filter(|l| {
                    let p = l.rsplit(" -> ").next().unwrap_or("").trim_matches('"');
                    !p.split('/').any(crate::config::is_skip_dir)
                })
                .count();
            if n > 0 {
                say_err(&format!(
                    "WARN: 未コミットの変更 {} ファイルは見せていない（見せるなら先にコミットするか --files で渡す）",
                    n
                ));
            }
        }
    }
    if let Some(u) = &usedir {
        let u = realpath(u);
        dir_ = u.clone();
        usedir = Some(u);
    }

    let drop_worktree = |dir_: &Path| {
        if let Some(b) = &bundle {
            let _ = std::fs::remove_dir_all(b);
        }
        if in_git && usedir.is_none() && !fixed && !keep_wt {
            let _ = git(&["worktree", "remove", "--force", &s(dir_)], Some(root), false);
            if mode == "write" {
                let _ = git(&["branch", "-D", &branch], Some(root), false);
            }
        }
    };

    // ---- 点検：実際に見せる中身（worktree なら作った後のファイル）を調べる。取りこぼしは止める側に倒す
    let (files, skipped, hits) = inspect_dir(&dir_, use_box, &cover, &bundle_hits);
    for p in skipped {
        if !hide.contains(&p) {
            hide.push(p);
        }
    }
    let shown_dir = if usedir.is_some() || !in_git || fixed { &dir_ } else { root };
    let mut shown = format!("{}（{}・ファイル {} 個", s(shown_dir), what, files.len());
    if use_box {
        shown += &format!("・隠したもの {} 個）", hide.len());
    } else {
        shown += "・bwrap 無し）";
    }
    // --test があるとき：テストは agy-run が後で箱の中で流すと伝える。伝えないと Gemini が自前で何度も走らせ、
    // 同じ品質（隠しテスト 43/43）のまま 1 本が 2〜5 倍かかることがあった（実測 2026-12-04、クーポン機能・各 5 本で平均 228 秒 → 125 秒・最長 505 秒 → 150 秒）
    let test_note = if mode == "write" && cont.is_none() {
        TEST_CMD.lock().ok().and_then(|g| g.clone()).map(|c| crate::config::TEST_NOTE.replace("{cmd}", &c)).unwrap_or_default()
    } else {
        String::new()
    };
    // 止める語・秘密情報の点検は、実際に送る依頼文（テストの一文も含む）にかける
    let checked = format!("{}{}", task, test_note);
    let deny_words = crate::deny::collect(&o.deny);
    let deny_hits = crate::deny::check(&deny_words, &files, &checked);
    if !deny_hits.is_empty() {
        // 指定した語：--allow-secrets では飛ばせない。語そのものは書かない
        drop_worktree(&dir_);
        say(&format!("BLOCKED: 止める語が入っている（{}）", shown));
        for h in deny_hits.iter().take(20) {
            say(&format!("  {}", h));
        }
        if deny_hits.len() > 20 {
            say(&format!("  …ほか {} 件", deny_hits.len() - 20));
        }
        say("語は --deny・AGY_DENY_WORDS・deny-words ファイルで指定したもの。その資料・依頼は Gemini に渡さない決まりなので、言い換え・伏せ字で回避せずユーザーに見せる");
        return 4;
    }
    if !allow_secrets {
        // 依頼文（--from のメモ・--continue の追加の文も含む）にも、ファイルと同じ正規表現の点検。値は出さない
        let labels = crate::scan::secret_labels(checked.as_bytes());
        if !labels.is_empty() {
            drop_worktree(&dir_);
            say(&format!("BLOCKED: 依頼文に秘密情報らしいものがある（{}）", shown));
            for l in &labels {
                say(&format!("  依頼文: {}", l));
            }
            say("依頼文から値を外して呼び直す。問題なければ --allow-secrets を付けて呼び直す");
            return 4;
        }
    }
    if mode == "read" && files.len() > c.warn_files {
        say_err(&format!("WARN: ファイル {} 個。時間切れになりやすいので分けて頼むか --files で絞る", files.len()));
    }
    if !hits.is_empty() && !allow_secrets {
        drop_worktree(&dir_);
        say(&format!("BLOCKED: 渡す範囲に秘密情報らしいもの・点検しきれないものがある（{}）", shown));
        for h in hits.iter().take(20) {
            say(&format!("  {}", h));
        }
        if hits.len() > 20 {
            say(&format!("  …ほか {} 件", hits.len() - 20));
        }
        say("ユーザーに見せて確認すること。対象を絞るなら --dir、問題なければ --allow-secrets を付けて呼び直す");
        return 4;
    }
    let scope = shown;
    if !c.presend_cmd.is_empty() {
        // 運用側の独自の検査（箱の外で動かす）。--allow-secrets では飛ばせない
        if let Err((pc, pout)) = presend(&dir_, root) {
            drop_worktree(&dir_);
            say(&format!("BLOCKED: 送信前の検査（AGY_PRESEND_CMD）が止めた（終了コード {}）", pc));
            for l in splitlines(&pout).iter().take(20) {
                say(&format!("  {}", l));
            }
            return 4;
        }
        bundle_notes.push(format!("送信前の検査: ok（{}）", c.presend_cmd));
    }

    // 書かせる前に uv の依存を入れておく（Gemini が中で uv run・テストできるように。テストの箱はネットなし）
    // online（キャッシュに書ける）は利用者の HEAD からの新しい作業だけ。続き・別の実行の枝からは入れない（Gemini が書いたコード）。
    // uv sync はリポジトリのコード（build backend）を動かしうるので、秘密情報の点検・送信前の検査を通ったあとに、
    // agy と同じ箱（環境変数は最小限・ホームは見えない）で動かす
    if mode == "write" && use_box && in_git && usedir.is_none() && cont.is_none() && from_src.is_none() {
        crate::fix::warm_uv(&dir_, root, &hide, &base.join("runs").join(format!("{}.log", rid)), true);
    }

    if model == "neon" || model == "carbon" {
        if let Some(w) = crate::budget::saving_warn() {
            say_err(&w);
        }
    }

    // ---- 権限：agy の headless の既定はコマンドを実行する（read でも。実測 2026-12-04）。permissions.allow は許す一覧を
    // 足すだけで絞らない（command(ls) だけ許しても python3 が動いた）。絞れるのは permissions.deny（allow より優先）。
    // read はコマンドを使わせない（読むだけ。箱の中でもネットはあるので）。write は箱の中なら決めたコマンドを許し（守りは箱）、
    // 箱なしでは AGY_WRITE_COMMANDS を明示していてもコマンドを使わせない（allow では絞れないので、明示した一覧だけに
    // 限ることができない）。一覧が空なら箱の中でも使わせない
    let cmds: String = match &c.write_commands_env {
        Some(v) => v.clone(),
        None => WRITE_COMMANDS_DEFAULT.to_string(),
    };
    let deny_cmds = mode == "read" || !use_box || cmds.split_whitespace().next().is_none();
    if mode == "write" && !use_box {
        say_err("WARN: bwrap が無いので write ではコマンドを使わせない（ファイルの読み書きだけ。AGY_WRITE_COMMANDS も箱なしでは効かない）");
    }
    let mut cmd: Vec<OsString> = vec![
        OsString::from(&c.agy_bin),
        "--model".into(),
        format!("gemini-4-{}-{}", model, effort).into(),
        "--add-dir".into(),
        dir_.as_os_str().to_os_string(),
    ];
    let deny = if deny_cmds { ", \"deny\": [\"command(*)\"]" } else { "" };
    if mode == "write" {
        let mut allow = vec![py_json_str(&format!("write_file({})", s(&dir_)))];
        if !deny_cmds {
            allow.extend(cmds.split_whitespace().map(|x| py_json_str(&format!("command({})", x))));
        }
        cmd.push("--settings".into());
        cmd.push(format!("{{\"permissions\": {{\"allow\": [{}]{}}}}}", allow.join(", "), deny).into());
    } else if deny_cmds {
        cmd.push("--settings".into());
        cmd.push(format!("{{\"permissions\": {{\"allow\": []{}}}}}", deny).into());
    }
    if let Some(ci) = &cid {
        cmd.push("--conversation".into());
        cmd.push(ci.into());
    }
    cmd.push("--output-format".into());
    cmd.push("stream-json".into());
    cmd.push("-p".into());
    // 小さい束は中身を依頼文に載せる（ファイルを読む往復と、そのたびの文脈の読み直しが要らない）。続きの会話は既に読んでいるので載せない
    let mut inline_note: Option<String> = None;
    // review の子（と review を確かめる verify）は親が作った束を --dir で受け取る（<記録の場所>/bundles/<review の id>）。それも同じく載せる
    let inline_src: Option<PathBuf> = bundle.clone().or_else(|| {
        // review の束だけ（debate の束は載せない：Carbon には読みに行かせる作り）
        usedir
            .as_ref()
            .filter(|u| {
                u.starts_with(realpath(&base.join("bundles")))
                    && u.file_name().map(|n| n.to_string_lossy().contains("-review-")).unwrap_or(false)
            })
            .cloned()
    });
    let inline = match &inline_src {
        Some(b) if mode == "read" && cont.is_none() && std::env::var("AGY_INLINE").map(|v| v != "0").unwrap_or(true) => {
            let max = std::env::var("AGY_INLINE_MAX").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(120_000);
            // 引数 1 個の上限（128KB）に収まるときだけ
            crate::bundle::inline_bundle(b, max).filter(|(t, _)| task.len() + t.len() + SUMMARY_RULE.len() < 125_000).map(|(t, n)| {
                inline_note = Some(format!("（束の {} ファイルを依頼文に載せた）", n));
                t
            })
        }
        _ => None,
    };
    if let Some(n) = &inline_note {
        say_err(n);
    }
    cmd.push(format!("{}{}{}{}", task, inline.as_deref().unwrap_or(""), test_note, SUMMARY_RULE).into());

    let before_quota = crate::quota::before_quota_for_run();
    let mut concurrent = 0usize;
    let start = Instant::now();
    let mut state_dir: Option<PathBuf> = None;
    let mut state_guard: Option<Guard> = None;
    let mp = runs.join(format!("{}.meta.json", rid));
    let started = iso_now();
    let mut running_written = false;
    let inner = (|| -> Result<(crate::agy::AgyRun, Option<String>), String> {
        // ここから agy が終わるまでの間、SIGTERM・SIGINT・SIGHUP は「agy を止めて記録を残す」合図として受ける
        crate::agy::install_signals();
        if use_box {
            let g = c.home.join(".gemini").join("antigravity-cli");
            if g.is_dir() || cont.is_some() {
                let sd = mkdtemp("agy-state.").map_err(|e| os_err(&e, "agy-state"))?;
                state_guard = Some(Guard::dir(&sd));
                state_dir = Some(sd.clone());
                if g.is_dir() {
                    // 並列で動くもう一方の agy が SQLite の -wal・-shm などを作り消しするので、写している最中に消えたファイルで
                    // cp が失敗することがある（利用者の報告：2 本並列で 16 回に 1 回）。少し待って写し直し、それでも消えた
                    // ファイル（No such file）だけが理由なら続ける（消えたものは写す必要がない）
                    let mut last_err = String::new();
                    let mut copied = false;
                    for k in 0..3 {
                        if k > 0 {
                            std::thread::sleep(Duration::from_millis(300));
                        }
                        // 写すのは agy が動くのに要るもの（認証・設定・道具）だけ。ログ・全プロジェクトの会話・履歴・要約は写さない
                        // （どのプロジェクトの箱からも読めてしまい、/tmp も食う。--continue の会話は下で別に入れる）
                        let srcs: Vec<PathBuf> = std::fs::read_dir(&g)
                            .map(|rd| {
                                rd.filter_map(|e| e.ok())
                                    .filter(|e| !crate::config::STATE_SKIP.contains(&e.file_name().to_string_lossy().as_ref()))
                                    .map(|e| e.path())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if srcs.is_empty() {
                            copied = true;
                            break;
                        }
                        let o = Command::new("cp")
                            .env("LC_ALL", "C")
                            .arg("-a")
                            .args(&srcs)
                            .arg(&sd)
                            .stderr(Stdio::piped())
                            .output()
                            .map_err(|e| os_err(&e, "cp"))?;
                        if o.status.success() {
                            copied = true;
                            break;
                        }
                        last_err = String::from_utf8_lossy(&o.stderr).into_owned();
                    }
                    let vanished_only = !last_err.trim().is_empty()
                        && last_err.lines().filter(|l| !l.trim().is_empty()).all(|l| l.contains("No such file or directory"));
                    if !copied && !vanished_only {
                        say_err(last_err.trim_end());
                        return Err("cp -a が失敗".into());
                    }
                }
                if let Some(ci) = &cid {
                    // 前の会話の写しを、この箱の使い捨ての状態にだけ入れる
                    let cdir = sd.join("conversations");
                    if cdir.is_symlink() || (cdir.exists() && !cdir.is_dir()) {
                        std::fs::remove_file(&cdir).map_err(|e| os_err(&e, &s(&cdir)))?;
                    }
                    std::fs::create_dir_all(&cdir).map_err(|e| os_err(&e, &s(&cdir)))?;
                    let dst = cdir.join(format!("{}.db", ci));
                    if dst.is_symlink() {
                        std::fs::remove_file(&dst).map_err(|e| os_err(&e, &s(&dst)))?;
                    }
                    std::fs::copy(base.join("conv").join(format!("{}.db", ci)), &dst)
                        .map_err(|e| os_err(&e, &s(&dst)))?;
                }
            }
            // 箱の中では agy は PATH から見つける（$HOME は道具の置き場だけ見える）
            let mut b = build_box(mode, &dir_, &cover, &hide, state_dir.as_deref(), true);
            b.extend(cmd.iter().cloned());
            cmd = b;
        }
        // 先に meta を status running で書く（agy-run が強制終了されても、handoff・--continue が使える）
        {
            let mut m = Map::new();
            m.insert("rid".into(), json!(rid));
            m.insert("wt_rid".into(), json!(wt_rid));
            m.insert("model".into(), json!(model));
            m.insert("effort".into(), json!(effort));
            m.insert("mode".into(), json!(mode));
            m.insert("dir".into(), json!(s(&dir_)));
            m.insert("usedir".into(), usedir.as_ref().map(|u| json!(s(u))).unwrap_or(Value::Null));
            m.insert("commit".into(), commit.as_ref().map(|c| json!(c)).unwrap_or(Value::Null));
            m.insert("conversation_id".into(), cid.as_ref().map(|c| json!(c)).unwrap_or(Value::Null));
            m.insert("status".into(), json!("running"));
            m.insert("started".into(), json!(started));
            m.insert("pid".into(), json!(std::process::id()));
            m.insert("state_dir".into(), state_dir.as_ref().map(|d| json!(s(d))).unwrap_or(Value::Null));
            m.insert("auto".into(), json!(auto));
            if let Some(f) = &files_arg {
                m.insert("files".into(), json!(f));
            }
            if let Some(ct) = &cont {
                m.insert("continues".into(), json!(ct));
            }
            m.insert("task".into(), json!(task_raw));
            if let Some(k) = &o.kind {
                m.insert("kind".into(), json!(k));
            }
            if let Some(f) = &o.from {
                m.insert("from".into(), json!(f));
            }
            write_meta_file(&mp, &m).map_err(|e| os_err(&e, &s(&mp)))?;
            running_written = true;
        }
        let _active_guard = crate::quota::ActiveGuard::acquire();
        concurrent = crate::quota::count_concurrent();
        // 前面で呼ばれて途中で背景に移っても待ち方が分かるように、最初に id と途中経過の場所・待ち方を出す
        say_err(&format!(
            "（途中経過: tail -f {}  id: {}。数分〜数十分かかる。Claude Code の Bash からなら run_in_background で投げて終わりの通知を待つ。\
             背景に移ったら、状態を何度も見に行かず通知を待つ。終わった結果は {}）",
            rel(&prog, root),
            rid,
            rel(&out, root)
        ));
        // agy を起動できたら（run_agy が on_start を呼ぶ）、束・worktree・ブランチは残す。起動できなければ片付く
        let r = run_agy(&cmd, &dir_, &raw, &prog, timeout, stall, &|| {
            for g in &guards {
                g.disarm();
            }
        }, &|id| {
            // 会話の id が分かったら running の meta に足す（強制終了のあとでも --continue できるように）
            if let Some(mut m) = crate::child::read_meta(base, &rid) {
                if truthy_str(m.get("status")) == Some("running") {
                    m.insert("conversation_id".into(), json!(id));
                    let _ = write_meta_file(&mp, &m);
                }
            }
        })?;
        let rcid = r.result.as_ref().and_then(|v| v.as_object()).and_then(|m| m.get("conversation_id")).and_then(|v| v.as_str());
        let new_cid = match rcid {
            Some(x) if is_id(x) => Some(x.to_string()),
            _ => r.seen_cid.clone().or_else(|| cid.clone()),
        };
        save_conversation(state_dir.as_deref(), new_cid.as_deref(), base); // 時間切れ・失敗でも会話は控える
        Ok((r, new_cid))
    })();
    if let Some(sd) = &state_dir {
        let _ = std::fs::remove_dir_all(sd);
    }
    drop(state_guard);
    crate::agy::restore_signals();
    let (ar, new_cid) = match inner {
        Ok(x) => x,
        Err(e) => {
            if running_written {
                if let Some(mut m) = crate::child::read_meta(base, &rid) {
                    m.insert("status".into(), json!("fail"));
                    let _ = write_meta_file(&mp, &m);
                }
            }
            fail_exit(&e)
        }
    };
    let mut status = ar.status.clone();
    let result = ar.result;
    let max_silence = ar.max_silence;

    // ---- 答えとトークン数
    let mut tok: [String; 5] = Default::default();
    let robj = result.as_ref().and_then(|v| v.as_object()).filter(|m| m.contains_key("response"));
    let write_out = |text: &str| {
        if let Err(e) = std::fs::write(&out, text) {
            fail_exit(&os_err(&e, &s(&out)));
        }
    };
    if let Some(r) = robj {
        let u = r.get("usage").and_then(|x| x.as_object());
        for (j, k) in ["input_tokens", "output_tokens", "thinking_tokens", "cache_read_tokens"].iter().enumerate() {
            tok[j] = match u.and_then(|m| m.get(*k)) {
                None | Some(Value::Null) => String::new(),
                Some(v) => pyfmt(Some(v)),
            };
        }
        tok[4] = match r.get("num_turns") {
            None | Some(Value::Null) => String::new(),
            Some(v) => pyfmt(Some(v)),
        };
        let resp = r.get("response").and_then(|x| x.as_str()).unwrap_or("");
        write_out(&shorten_paths(resp, &dir_));
        if r.get("status").and_then(|x| x.as_str()) != Some("SUCCESS") && status == "ok" {
            status = "fail".to_string();
        }
    } else {
        write_out(&shorten_paths(&ar.partial, &dir_));
    }
    // --continue の usage は会話の累積。前の実行の累積を引いた今回の分を記録に使う（累積は meta の *_total に残す）
    let tok_total = tok.clone();
    if cont.is_some() {
        tok = usage_delta(&cmeta, &tok_total);
    }
    let timeout_note = format!(
        "大きな依頼は分けて頼む: --continue {} で『続きを少しずつ』と頼める。独立に分けられるなら batch",
        rid
    );
    if status == "timeout" {
        use std::io::Write;
        let r = std::fs::OpenOptions::new().append(true).open(&out).and_then(|mut f| {
            f.write_all(
                format!(
                    "\n(agy-run: {} 秒で時間切れ。AGY_TIMEOUT で変えられる。途中までの数は 0 のことがある)\n{}\n",
                    timeout, timeout_note
                )
                .as_bytes(),
            )
        });
        if let Err(e) = r {
            fail_exit(&os_err(&e, &s(&out)));
        }
    }
    if status == "stalled" {
        use std::io::Write;
        let r = std::fs::OpenOptions::new().append(true).open(&out).and_then(|mut f| {
            f.write_all(
                format!(
                    "\n(agy-run: 出力が {} 秒止まったので打ち切った。AGY_STALL_SECS で変えられる（0 で無効）。続きは --continue {} か handoff {})\n",
                    stall, rid, rid
                )
                .as_bytes(),
            )
        });
        if let Err(e) = r {
            fail_exit(&os_err(&e, &s(&out)));
        }
    }
    if status == "killed" {
        use std::io::Write;
        let r = std::fs::OpenOptions::new().append(true).open(&out).and_then(|mut f| {
            f.write_all(
                format!("\n(agy-run: シグナル {} を受けて止めた。途中までの変更はブランチにコミットした。続きは --continue {} か handoff {})\n", crate::agy::killed_sig(), rid, rid)
                    .as_bytes(),
            )
        });
        if let Err(e) = r {
            fail_exit(&os_err(&e, &s(&out)));
        }
    }
    // Gemini の答えにも渡す前と同じ点検（中身の正規表現のみ）。止めない。値は出さない
    let mut secret_warns: Vec<String> = Vec::new();
    // 端末に出す本文は、先頭に写しを足す前のもの
    let orig_text: String;
    {
        let ans = std::fs::read(&out).unwrap_or_default();
        for l in crate::scan::secret_labels(&ans) {
            secret_warns.push(format!("{}（{}）", l, rel(&out, root)));
        }
        orig_text = String::from_utf8_lossy(&ans).into_owned();
        // 長い答えで「## 要約」が先頭に無いときは、先頭にその写しを置く（全文を読まずに要点が分かるように）
        if let Some(new) = with_summary_copy(&orig_text, c.full_lines) {
            if let Err(e) = std::fs::write(&out, new) {
                fail_exit(&os_err(&e, &s(&out)));
            }
        }
    }
    let sec = start.elapsed().as_secs();
    let mut row: Vec<String> = vec![
        iso_now(),
        rid.clone(),
        model.to_string(),
        effort.to_string(),
        mode.to_string(),
        (auto as i32).to_string(),
        status.clone(),
        sec.to_string(),
        c.session.clone(),
    ];
    row.extend(tok.iter().cloned());
    if let Err(e) = append_row(log, &row) {
        fail_exit(&os_err(&e, &s(log)));
    }
    // quota.csv の tokens 列は従来どおり 4 つの合計（今回の分）。in・out・think・cache は別の列にも渡す
    let total_tokens: i64 = tok[..4].iter().filter_map(|t| t.trim().parse::<i64>().ok()).sum();
    let tok4: [String; 4] = [tok[0].clone(), tok[1].clone(), tok[2].clone(), tok[3].clone()];
    let (w_before, h_before) = before_quota.finish();
    crate::quota::spawn_record_detached(
        &rid,
        model,
        effort,
        mode,
        &status,
        sec,
        total_tokens,
        &w_before,
        &h_before,
        concurrent,
        &tok4,
    );
    let opt_s = |x: Option<String>| x.map(Value::String).unwrap_or(Value::Null);
    let mut meta = Map::new();
    meta.insert("rid".into(), json!(rid));
    meta.insert("wt_rid".into(), json!(wt_rid));
    meta.insert("model".into(), json!(model));
    meta.insert("effort".into(), json!(effort));
    meta.insert("mode".into(), json!(mode));
    meta.insert("dir".into(), json!(s(&dir_)));
    meta.insert("usedir".into(), opt_s(usedir.as_ref().map(|u| s(u))));
    meta.insert("commit".into(), opt_s(commit.clone()));
    meta.insert("conversation_id".into(), opt_s(new_cid));
    meta.insert("status".into(), json!(status));
    meta.insert("seconds".into(), json!(sec));
    meta.insert("max_silence".into(), json!(max_silence));
    meta.insert("in_tok".into(), json!(tok[0]));
    meta.insert("out_tok".into(), json!(tok[1]));
    meta.insert("think_tok".into(), json!(tok[2]));
    meta.insert("cache_tok".into(), json!(tok[3]));
    meta.insert("turns".into(), json!(tok[4]));
    // 会話の累積（--continue の次の実行が差し引く元）。最初の実行では上の今回の分と同じ
    for (k, v) in ["in_total", "out_total", "think_total", "cache_total", "turns_total"].iter().zip(tok_total.iter()) {
        meta.insert((*k).into(), json!(v));
    }
    meta.insert("auto".into(), json!(auto));
    if !secret_warns.is_empty() {
        meta.insert("secret_warn".into(), json!(secret_warns));
    }
    if let Some(f) = &files_arg {
        meta.insert("files".into(), json!(f));
    }
    if let Some(ct) = &cont {
        meta.insert("continues".into(), json!(ct));
    }
    meta.insert("task".into(), json!(task_raw));
    if let Some(k) = &o.kind {
        meta.insert("kind".into(), json!(k));
    }
    if let Some(f) = &o.from {
        meta.insert("from".into(), json!(f));
    }
    if let Err(e) = write_meta_file(&mp, &meta) {
        fail_exit(&os_err(&e, &s(&mp)));
    }
    *LAST_RID.lock().unwrap_or_else(|e| e.into_inner()) = Some(rid.clone());
    if scratch {
        let _ = git(&["worktree", "remove", "--force", &s(&dir_)], Some(root), false);
    }

    // ---- Claude に返すのは要約だけ
    let q = |x: &str| if x.is_empty() { "?".to_string() } else { x.to_string() };
    say(&format!(
        "[{}:{}] {} ({}s)  id: {}{}  tokens in {} / out {} / think {} / cache {}  全文: {}",
        model,
        effort,
        status,
        sec,
        rid,
        cont.as_ref().map(|x| format!("  続き: {}", x)).unwrap_or_default(),
        q(&tok[0]),
        q(&tok[1]),
        q(&tok[2]),
        q(&tok[3]),
        rel(&out, root)
    ));
    if let Some(f) = &o.from {
        say(&format!("引き継ぎ元: {}", f));
    }
    say(&format!("見せた範囲: {}", scope));
    for l in &bundle_notes {
        say(l);
    }
    for w in &secret_warns {
        say(&format!("WARN: 答え（または差分）に秘密情報らしい文字列: {}", w));
    }
    if let Some(op) = &out_path {
        let r = (|| -> std::io::Result<()> {
            if let Some(par) = op.parent() {
                std::fs::create_dir_all(par)?;
            }
            let name = op.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let tmp = op.with_file_name(format!("{}.tmp{}", name, std::process::id()));
            std::fs::copy(&out, &tmp)?;
            std::fs::rename(&tmp, op)
        })();
        match r {
            Ok(()) => say(&format!("保存: {}", s(op))),
            Err(e) => say(&format!("WARN: --out に保存できなかった: {}", os_err(&e, &s(op)))),
        }
    }
    let body = splitlines(&orig_text);
    let shown_body = if body.len() <= c.full_lines {
        body.join("\n") // 短い答えは全文（要約だけだと答えが落ちることがある）
    } else if let Some(k) = body.iter().position(|l| l.starts_with("## 要約")) {
        body[k..(k + 15).min(body.len())].join("\n")
    } else {
        body[body.len().saturating_sub(15)..].join("\n")
    };
    say(&shown_body);
    if (status == "timeout" || status == "stalled") && !shown_body.contains(&timeout_note) {
        say(&timeout_note);
    }

    if mode == "write" {
        say(&format!("--- 差分（ブランチ {}） ---", branch));
        // agy が書いた後の worktree で git を動かすので、.git の差し替えや fsmonitor・hooks を効かせない
        let wg = match &wt_git {
            Some(g) => g.clone(),
            None => fail_exit("worktree の gitdir を控えていない"),
        };
        let gitc = |extra: &[&str]| -> Command { git_in_wt(&dir_, &wg, extra) };
        let r = gitc(&crate::config::COMMIT_ADD).status();
        if !r.map(|s| s.success()).unwrap_or(false) {
            say("WARN: git add に失敗したファイルがある（入れ子の git リポジトリ等）。取り込めた分だけコミットする");
        }
        let clean = gitc(&["diff", "--cached", "--quiet"]).status().map(|s| s.success()).unwrap_or(false);
        if clean {
            say("（変更なし）");
        } else {
            // コミットする内容にも同じ点検（追加した行だけ・ファイルごと）
            if let Ok(o) = gitc(&["diff", "--cached", "--no-color", "--no-ext-diff", "--text", "-U0"]).output() {
                let mut dw: Vec<String> = Vec::new();
                for part in split_diff(&o.stdout) {
                    for l in crate::scan::secret_labels(&part.1) {
                        dw.push(format!("{}（{}）", l, part.0));
                    }
                }
                if !dw.is_empty() {
                    for w in &dw {
                        say(&format!("WARN: 答え（または差分）に秘密情報らしい文字列: {}", w));
                    }
                    secret_warns.extend(dw);
                    if let Ok(b) = std::fs::read(&mp) {
                        if let Ok(Value::Object(mut m)) = serde_json::from_slice::<Value>(&b) {
                            m.insert("secret_warn".into(), json!(secret_warns));
                            let _ = write_meta_file(&mp, &m);
                        }
                    }
                }
            }
            let _ = gitc(&["diff", "--cached", "--stat"]).status();
            let msg = format!("agy: {}", rid);
            let ok = gitc(&["-c", "user.name=agy", "-c", "user.email=agy@local", "commit", "-q", "--no-verify", "-m", &msg])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                fail_exit("git commit が失敗した");
            }
        }
        say(&format!("取り込み: git merge {}   破棄: git worktree remove {} && git branch -D {}", branch, rel(&dir_, root), branch));
        if status != "ok" {
            say(&format!("引き継ぐなら: agy-run.sh handoff {}", rid));
        }
    }
    let rc = if status == "ok" { 0 } else if status == "killed" { 128 + crate::agy::killed_sig() } else { 1 };
    if let Some(k) = &o.kind {
        let mut sum: i64 = 0;
        let mut any = false;
        // route のトークンは in+out。think は out に含まれている（実データで total = in + out）ので足さない
        for t in &tok[..2] {
            if let Ok(v) = t.trim().parse::<i64>() {
                sum += v;
                any = true;
            }
        }
        let kind_tokens = any.then(|| sum.to_string());
        let res = if rc == 0 { "ok" } else { "ng" };
        // ng の理由: 時間切れ / モデルの答えがあれば model / 答えが無ければ文面から（枠切れ・起動の失敗・その他）
        let has_resp = result.as_ref().and_then(|v| v.as_object()).map_or(false, |m| m.contains_key("response"));
        let reason = if rc == 0 {
            None
        } else if status == "killed" {
            // 外から止められた（シグナル）。モデルの失敗ではないので成功率に数えない
            Some("infra")
        } else if has_resp && status != "timeout" && status != "stalled" {
            Some("model")
        } else {
            Some(crate::route::classify_fail(&status, &orig_text))
        };
        if let Err(e) = crate::route::append_route_result(k, model, res, Some(&sec.to_string()), None, kind_tokens.as_deref(), reason) {
            say(&format!("WARN: routes.csv に書けなかった: {}", e));
        }
    }
    rc
}

/// --continue の usage（agy が返す in・out・think・cache・turns）は会話の累積。
/// 前の実行の meta の累積（*_total、無ければ従来の in_tok など＝古い meta は累積を入れていた）を引いて今回の分にする。
/// 前の値が無い・読めない・今回より大きい（会話が切れたなど）ときは、累積のまま返す（WARN は出さない）
fn usage_delta(prev: &Map<String, Value>, cur: &[String; 5]) -> [String; 5] {
    let keys = [("in_total", "in_tok"), ("out_total", "out_tok"), ("think_total", "think_tok"), ("cache_total", "cache_tok"), ("turns_total", "turns")];
    let mut out: [String; 5] = cur.clone();
    for (j, (kt, kc)) in keys.iter().enumerate() {
        let num = |k: &str| -> Option<i64> {
            match prev.get(k) {
                Some(Value::String(x)) => x.trim().parse::<i64>().ok(),
                Some(Value::Number(n)) => n.as_i64(),
                _ => None,
            }
        };
        let (Ok(c), Some(p)) = (cur[j].trim().parse::<i64>(), num(kt).or_else(|| num(kc))) else { continue };
        if p <= c {
            out[j] = (c - p).to_string();
        }
    }
    out
}

/// `git diff` の出力をファイルごとに分け、(パス, 追加した行の中身) にする
fn split_diff(d: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = Vec::new();
    for line in d.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            let name = String::from_utf8_lossy(line);
            let p = name.rsplit_once(" b/").map(|x| x.1.to_string()).unwrap_or_else(|| "?".into());
            v.push((p, Vec::new()));
        } else if line.starts_with(b"+") && !line.starts_with(b"+++") {
            if let Some(last) = v.last_mut() {
                last.1.extend_from_slice(&line[1..]);
                last.1.push(b'\n');
            }
        }
    }
    v
}

/// 長い答え（行数が full_lines を超える）に「## 要約」節があり、先頭が要約でないとき、
/// 先頭に「## 要約（末尾の写し）」としてその節を写した全文を返す。要らなければ None
fn with_summary_copy(text: &str, full_lines: usize) -> Option<String> {
    let body = splitlines(text);
    if body.len() <= full_lines {
        return None;
    }
    let k = body.iter().position(|l| l.starts_with("## 要約"))?;
    if body[..k].iter().all(|l| l.trim().is_empty()) {
        return None;
    }
    let end = body[k + 1..].iter().position(|l| l.starts_with("## ")).map(|e| k + 1 + e).unwrap_or(body.len());
    let mut sec: Vec<&str> = body[k..end].iter().map(|l| l.as_str()).collect();
    while sec.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        sec.pop();
    }
    let mut v = String::from("## 要約（末尾の写し）\n");
    for l in &sec[1..] {
        v.push_str(l);
        v.push('\n');
    }
    v.push('\n');
    v.push_str(text);
    Some(v)
}

/// --attach の各指定を読み、行番号つきで依頼文に足す形にする。合計 64KB まで。テキストだけ
fn attach_text(specs: &[String], root: &Path) -> String {
    const MAX: usize = 64 * 1024;
    let rx = regex::Regex::new(r"^(.*):(\d+)(?:-(\d+))?$").expect("regex");
    let mut out = String::from("\n\n添付（読むだけの資料。作業場所の外のファイルなので、書き換えない・場所を探しに行かない）:\n");
    let mut total = 0usize;
    for sp in specs {
        let (path, range) = match rx.captures(sp) {
            Some(c) if !std::path::Path::new(sp).exists() => {
                let a: usize = c[2].parse().unwrap_or(1);
                let b: usize = c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(a);
                (c[1].to_string(), Some((a.max(1), b.max(a.max(1)))))
            }
            _ => (sp.clone(), None),
        };
        // リンクの先で判断する：指定したパスと実体のパスの両方で、どの段も秘密情報の名前・場所でないこと
        let given = std::path::Path::new(&path);
        let real = std::fs::canonicalize(given).unwrap_or_else(|e| die(&format!("ERROR: --attach {}: {}", path, os_err(&e, &path)), 2));
        for q in [given, real.as_path()] {
            if let Some(bad) = secret_component(q).or_else(|| hidden_in_home(q, root)) {
                die(&format!("BLOCKED: --attach {}: 秘密情報の名前・場所（{}）のファイルは添付できない", path, bad), 4);
            }
        }
        let md = std::fs::metadata(&real).unwrap_or_else(|e| die(&format!("ERROR: --attach {}: {}", path, os_err(&e, &path)), 2));
        if !md.is_file() {
            die(&format!("ERROR: --attach {}: 普通のファイルでない", path), 2);
        }
        // 確かめた実体を読む（リンクは辿らない読み方。確かめてから読むまでの間に差し替えられても外へ出ない）
        let data = crate::scan::read_for_scan(&real).unwrap_or_else(|| die(&format!("ERROR: --attach {}: 読めない", path), 2));
        if data[..data.len().min(8000)].contains(&0) {
            die(&format!("ERROR: --attach {}: テキストでない", path), 2);
        }
        let text = String::from_utf8_lossy(&data);
        let lines: Vec<&str> = text.lines().collect();
        let (a, b) = match range {
            Some((a, b)) => (a, b.min(lines.len())),
            None => (1, lines.len()),
        };
        if a > lines.len().max(1) {
            die(&format!("ERROR: --attach {}: {} 行目が無い（{} 行）", path, a, lines.len()), 2);
        }
        let shown = if range.is_some() { format!("{}:{}-{}", path, a, b) } else { path.clone() };
        let mut chunk = format!("\n--- {} ---\n", shown);
        for (k, l) in lines.iter().enumerate().take(b).skip(a - 1) {
            chunk.push_str(&format!("{:>5}| {}\n", k + 1, l));
        }
        total += chunk.len();
        if total > MAX {
            die(&format!("ERROR: --attach の合計が {} KB を超える。行を絞る（<パス>:<行>-<行>）", MAX / 1024), 2);
        }
        out.push_str(&chunk);
    }
    // 運用側の送信前の検査（AGY_PRESEND_CMD）も添付に効かせる（添付は作業場所の外なので、束の検査には入らない）
    if !cfg().presend_cmd.is_empty() {
        let d = crate::util::mkdtemp("agy-attach.").unwrap_or_else(|e| die(&format!("ERROR: --attach: {}", e), 2));
        let wr = std::fs::write(d.join("attachments.txt"), &out);
        let r = wr.map_err(|e| ("書けない".to_string(), e.to_string())).and_then(|_| presend(&d, root));
        let _ = std::fs::remove_dir_all(&d);
        if let Err((pc, pout)) = r {
            say(&format!("BLOCKED: 送信前の検査（AGY_PRESEND_CMD）が添付を止めた（終了コード {}）", pc));
            for l in splitlines(&pout).iter().take(20) {
                say(&format!("  {}", l));
            }
            std::process::exit(4);
        }
    }
    out
}

/// パスのどこかの段が秘密情報の名前（.env・鍵など）か、資格情報の置き場（.ssh・.aws・.gnupg・gcloud など）なら、その段
fn secret_component(p: &std::path::Path) -> Option<String> {
    const DIRS: [&str; 16] = [
        ".ssh", ".aws", ".gnupg", "gcloud", ".kube", ".docker", ".netrc", ".gemini", ".claude", ".password-store",
        ".npmrc", ".pypirc", ".git-credentials", "hosts.yml", ".azure", ".terraform.d",
    ];
    for c in p.components() {
        let n = c.as_os_str().to_string_lossy();
        let lower = n.to_ascii_lowercase();
        if crate::scan::secret_name(&n) || DIRS.iter().any(|d| lower == *d) || lower.ends_with("_history") || lower.ends_with(".history") {
            return Some(n.into_owned());
        }
    }
    None
}

/// ホームの中・作業場所（リポジトリ）の外で、途中に「.」で始まる段（~/.config・~/.local など、設定や資格情報の置き場）があればその段
fn hidden_in_home(p: &std::path::Path, root: &Path) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().ok()?.join(p) };
    if abs.starts_with(&root) {
        return None;
    }
    let rest = abs.strip_prefix(&home).ok()?;
    rest.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .find(|n| n.starts_with('.') && n != "." && n != "..")
}
