//! write の --test：テストを箱の中で流し、落ちたら出力を渡して同じ会話・worktree・ブランチで直させる（Rust 版だけ）

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::child::{exit_code, read_meta};
use crate::config::cfg;
use crate::run::{git, last_rid, Env};
use crate::sandbox::build_box;
use crate::util::*;

const HEAD_LINES: usize = 40;
const TAIL_LINES: usize = 80;
const TAIL_BYTES: usize = 16384;
const LINE_MAX: usize = 2000;

/// 手直しの依頼に付ける出力：先頭 40 行と末尾 80 行（重なるなら全体）、合わせて 16KB まで。間は「…（N 行省略）…」
/// （コンパイルエラーは最初のエラーが先頭側に出るので、末尾だけだと落ちる）
/// 助言の材料用（tail_of と同じ）
pub fn tail_pub(text: &[u8]) -> String {
    tail_of(text)
}

fn tail_of(text: &[u8]) -> String {
    let st = String::from_utf8_lossy(text).into_owned();
    let lines: Vec<String> = st
        .lines()
        .map(|l| if l.len() > LINE_MAX { l.chars().take(LINE_MAX).collect::<String>() } else { l.to_string() })
        .collect();
    let n = lines.len();
    let size = |h: usize, t: usize| -> usize {
        lines[..h].iter().map(|l| l.len() + 1).sum::<usize>() + lines[n - t..].iter().map(|l| l.len() + 1).sum::<usize>()
    };
    if n <= HEAD_LINES + TAIL_LINES && size(n, 0) <= TAIL_BYTES {
        return lines.join("\n");
    }
    let mut h = HEAD_LINES.min(n);
    let mut t = TAIL_LINES.min(n - h);
    // 16KB に収まるまで減らす（先頭側が多いうちは先頭から。末尾が一番大事）
    while size(h, t) > TAIL_BYTES && (h > 0 || t > 0) {
        if h > 0 && h * 2 > t {
            h -= 1;
        } else if t > 0 {
            t -= 1;
        } else {
            h -= 1;
        }
    }
    let mut out: Vec<String> = lines[..h].to_vec();
    out.push(format!("…（{} 行省略）…", n - h - t));
    out.extend(lines[n - t..].iter().cloned());
    out.join("\n")
}

/// 失敗の出力を、揺れ（数字・作業場所の道）を除いて比べる形にする：末尾 20 行の空でない行
fn norm_fail(data: &[u8], dirs: &[&str]) -> String {
    let mut st = String::from_utf8_lossy(data).into_owned();
    for d in dirs {
        if !d.is_empty() {
            st = st.replace(d, "<D>");
        }
    }
    let mut ls: Vec<String> = Vec::new();
    for l in st.lines() {
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        let mut o = String::new();
        let mut in_num = false;
        for ch in l.chars() {
            if ch.is_ascii_digit() {
                if !in_num {
                    o.push('#');
                }
                in_num = true;
            } else {
                in_num = false;
                o.push(ch);
            }
        }
        ls.push(o);
    }
    let from = ls.len().saturating_sub(20);
    ls[from..].join("\n")
}

/// テストの出力の末尾に、ネットに出られなかった跡（名前解決・接続の失敗）があればその語を返す
fn net_failure(tail: &str) -> Option<&'static str> {
    const PAT: [&str; 7] = [
        "Temporary failure in name resolution",
        "dns error",
        "Could not resolve host",
        "Name or service not known",
        "Network is unreachable",
        "nodename nor servname provided",
        "getaddrinfo failed",
    ];
    PAT.iter().copied().find(|p| tail.contains(p))
}

/// 元のコミットでテストを 1 回流す（基準の実行）。(終了コード, 出力, 作業場所の道)。流せなければ None
fn baseline_run(env: &Env, commit: &str, test: &str, use_box: bool, first: &str, timeout: u64) -> Option<(i32, Vec<u8>, String)> {
    let dir = env.base.join("wt").join(format!("{}-base", first));
    let ds = s(&dir);
    if let Some(par) = dir.parent() {
        std::fs::create_dir_all(par).ok()?;
    }
    git(&["worktree", "add", "-q", "--detach", &ds, commit], Some(&env.root), false).ok()?;
    let log = env.base.join("runs").join(format!("{}.base.log", first));
    let hide = vec![dir.join(".git")];
    let r = exec_test(test, &dir, &env.root, use_box, &hide, &log, timeout);
    let data = std::fs::read(&log).unwrap_or_default();
    let _ = git(&["worktree", "remove", "--force", &ds], Some(&env.root), false);
    let _ = git(&["worktree", "prune"], Some(&env.root), false);
    match r {
        Ok((rc, _, false)) => Some((rc, data, ds)),
        _ => None,
    }
}

pub fn is_test_path(p: &str) -> bool {
    let lower = p.to_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    let dirs = &parts[..parts.len().saturating_sub(1)];
    if dirs.iter().any(|d| matches!(*d, "test" | "tests" | "spec")) {
        return true;
    }
    let stem = name.split('.').next().unwrap_or("");
    if matches!(stem, "test" | "tests" | "spec") {
        return true;
    }
    (name.starts_with("test_") && name.ends_with(".py"))
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// uv のプロジェクトの作業場所に依存を入れる（テストの箱はネットを切るので、中で uv run すると取得できずに落ちる。
/// 2026-12-03 に devaccel の試験リポジトリで実際に起きた。Gemini が中で uv run して半端な .venv を残すこともある）。
/// - online（書かせる前・コミットどおりのコード）: ネットありの箱で `uv sync --frozen`
/// - offline（テストの前・Gemini が書いた後）: ネットなしの箱で `uv sync --frozen --offline`（取得済みのものだけ）
/// キャッシュは agy-run 専用で、リポジトリごと（$XDG_CACHE_HOME/agy-run/uv-cache/<git の共通ディレクトリの印>）。
/// 同じリポジトリの worktree（devaccel の単位）どうしは共有する（以前は <AGY_HOME>/uv-cache で単位ごとに空から取り直していた：
/// 依存 7 個で uv sync 7.8 秒 → 3.7 秒）。別のリポジトリとは分ける（online の warm はプロジェクトのビルドも動かすので、
/// あるリポジトリのコードが別のリポジトリのキャッシュに細工できないように）。利用者の ~/.cache/uv は書けるようにしない（箱の中のコードが
/// 利用者の以後の uv に混ぜ物を仕込めないように）。失敗しても止めない。AGY_WARM_UV=0 で止める
/// agy-run 専用の uv キャッシュの mount。書き込めるのは、利用者の HEAD から始めた直後の online の warm だけ。
/// Gemini が手を入れた後（テストの箱・offline の warm）は、書き込みが箱を出ると消える overlay にする
/// （書いたコードがキャッシュに細工して、次の実行に持ち込むのを防ぐ）
fn cache_mount(cache: &Path, writable: bool) -> Vec<OsString> {
    let c = cache.as_os_str().to_os_string();
    if writable {
        vec!["--bind".into(), c.clone(), c]
    } else if overlay_ok() {
        vec!["--overlay-src".into(), c.clone(), "--tmp-overlay".into(), c]
    } else {
        // 古い bwrap（0.11 より前）は overlay が無い。読み取り専用で渡す（offline の uv sync は取得済みのものだけ使う）
        vec!["--ro-bind".into(), c.clone(), c]
    }
}

/// bwrap が --overlay-src を使えるか（0.11 以上）。1 回だけ調べる
fn overlay_ok() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        let v = Command::new("bwrap").arg("--version").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let nums: Vec<u32> = v.split_whitespace().last().unwrap_or("").split('.').filter_map(|x| x.parse().ok()).collect();
        let ok = matches!(nums.as_slice(), [a, b, ..] if (*a, *b) >= (0, 11));
        if !ok {
            say_err("WARN: bwrap が古く overlay を使えない（0.11 以上が要る）。uv のキャッシュは読み取り専用で渡す");
        }
        ok
    })
}

/// agy-run 専用の uv キャッシュの場所（リポジトリごと。root の git の共通ディレクトリから決める）
fn uv_cache(root: &Path) -> Option<PathBuf> {
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"], Some(root), false).ok()?;
    let common = realpath(Path::new(common.trim()));
    // FNV-1a 64（区分けのための印。秘密ではない）
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s(&common).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    crate::quota::cache_dir().map(|d| d.join("uv-cache").join(format!("{:016x}", h)))
}

pub fn warm_uv(dir: &Path, root: &Path, hide: &[PathBuf], log: &Path, online: bool) {
    if !dir.join("uv.lock").is_file() || std::env::var("AGY_WARM_UV").as_deref() == Ok("0") {
        return;
    }
    let Some(cache) = uv_cache(root) else { return };
    if std::fs::create_dir_all(&cache).is_err() {
        return;
    }
    // 使った印（clean が 30 日使っていないものを消す）
    let _ = std::fs::File::open(&cache).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    let mut a = build_box("write", dir, &[root.to_path_buf()], hide, None, false);
    let chdir = a.len() - 2; // 最後は --chdir <dir>。その前にキャッシュの mount を差し込む
    a.splice(chdir..chdir, cache_mount(&cache, online));
    a.extend(["--setenv".into(), "UV_CACHE_DIR".into(), cache.into_os_string()]);
    if !online {
        a.push("--unshare-net".into());
    }
    a.extend(["uv".into(), "sync".into(), "-q".into(), "--frozen".into()]);
    if !online {
        a.push("--offline".into());
    }
    let wl = log.with_extension(if online { "warm.log" } else { "warm-test.log" });
    let Ok(f1) = std::fs::File::create(&wl) else { return };
    let Ok(f2) = f1.try_clone() else { return };
    let t0 = Instant::now();
    let mut c = Command::new(&a[0]);
    crate::sandbox::box_env(&mut c, false);
    c.args(&a[1..]).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::from(f1)).stderr(Stdio::from(f2));
    match c.status() {
        Ok(st) if st.success() => {
            if online {
                say_err(&format!("（書かせる前に uv の依存を入れた: {} 秒）", t0.elapsed().as_secs()))
            }
        }
        _ => say_err(&format!("WARN: uv sync が失敗した（{}）。そのまま続ける", s(&wl))),
    }
}

/// テストを 1 回流す。(終了コード, 秒, 時間切れか)。出力は log に全部
fn exec_test(
    cmd: &str,
    dir: &Path,
    root: &Path,
    use_box: bool,
    hide: &[PathBuf],
    log: &Path,
    timeout: u64,
) -> Result<(i32, u64, bool), String> {
    let mut a: Vec<OsString> = Vec::new();
    if use_box {
        warm_uv(dir, root, hide, log, false);
        a = build_box("write", dir, &[root.to_path_buf()], hide, None, false);
        // uv のプロジェクト：テストの `uv run` も入れたときと同じ agy-run 専用のキャッシュをオフラインで使う
        // （空のホームのキャッシュだと、プロジェクト自身を組み立て直すためにネットを取りに行って毎回落ちていた）
        if dir.join("uv.lock").is_file() && std::env::var("AGY_WARM_UV").as_deref() != Ok("0") {
            if let Some(cache) = uv_cache(root).filter(|c| c.is_dir()) {
                let chdir = a.len() - 2;
                a.splice(chdir..chdir, cache_mount(&cache, false));
                a.extend(["--setenv".into(), "UV_CACHE_DIR".into(), cache.into_os_string()]);
                a.extend(["--setenv".into(), "UV_OFFLINE".into(), "1".into()]);
            }
        }
        a.push("--unshare-net".into()); // テストにネットは要らない（agy の箱には付けない）
    }
    a.extend(["bash".into(), "-c".into(), cmd.into()]);
    let f1 = std::fs::File::create(log).map_err(|e| os_err(&e, &s(log)))?;
    let f2 = f1.try_clone().map_err(|e| e.to_string())?;
    let mut c = Command::new(&a[0]);
    // 箱でも箱なしでも、環境変数は最小限に（箱は bwrap 自身の環境も読めるので、起こす側で空にする）
    crate::sandbox::box_env(&mut c, false);
    c.args(&a[1..]).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::from(f1)).stderr(Stdio::from(f2));
    // SAFETY: setsid だけを呼ぶ（時間切れでグループごと止めるため）
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let t0 = Instant::now();
    let mut ch = c.spawn().map_err(|e| format!("{}: {}", a[0].to_string_lossy(), e))?;
    let pid = ch.id() as i32;
    loop {
        match ch.try_wait() {
            Ok(Some(st)) => return Ok((exit_code(&st), t0.elapsed().as_secs(), false)),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if t0.elapsed() >= Duration::from_secs(timeout) {
            // SAFETY: プロセスグループへのシグナル
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            let _ = ch.wait();
            return Ok((124, t0.elapsed().as_secs(), true));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn patch_meta(base: &Path, id: &str, test: &str, rounds: &[Value], ok: bool) {
    if let Some(mut m) = read_meta(base, id) {
        m.insert("test".into(), json!(test));
        m.insert("test_rounds".into(), json!(rounds));
        m.insert("test_ok".into(), json!(ok));
        let p = base.join("runs").join(format!("{}.meta.json", id));
        let _ = std::fs::write(&p, json_indent1(&Value::Object(m)) + "\n");
    }
}

/// テストのコマンドだけを meta に控える（テストを流せなかったとき）
fn patch_test_only(base: &Path, id: &str, test: &str, kind: Option<&str>) {
    if let Some(mut m) = read_meta(base, id) {
        m.insert("test".into(), json!(test));
        if let Some(k) = kind {
            m.insert("kind".into(), json!(k));
        }
        let p = base.join("runs").join(format!("{}.meta.json", id));
        let _ = std::fs::write(&p, json_indent1(&Value::Object(m)) + "\n");
    }
}

/// write（run_one）が失敗したときの ng の理由: 送る前に止めた(4)=blocked・時間切れ=timeout・
/// 起動できなかった（meta も答えも無い）=infra・答えが短い（エラーの文面）なら枠切れかを文面で見る・それ以外は model
fn write_fail_reason(base: &Path, rids: &[String], rc: i32) -> &'static str {
    if rc == 4 {
        return "blocked";
    }
    let Some(rid) = rids.last() else { return "infra" };
    let Some(m) = read_meta(base, rid) else { return "infra" };
    let status = m.get("status").and_then(|x| x.as_str()).unwrap_or("");
    if status == "timeout" || status == "stalled" {
        return "timeout";
    }
    if status == "killed" {
        return "infra"; // 外から止められた。モデルの失敗ではない
    }
    let text = std::fs::read_to_string(base.join("runs").join(format!("{}.md", rid))).unwrap_or_default();
    if text.len() < 600 {
        crate::route::classify_fail(status, &text)
    } else {
        "model"
    }
}

fn record_test_route(
    kind: Option<&str>,
    model: &str,
    base: &Path,
    rids: &[String],
    ok: bool,
    total_start: Instant,
    reason: Option<&str>,
) {
    let Some(k) = kind else { return };
    let sec = total_start.elapsed().as_secs();
    // route のトークンは in+out。think は out に含まれている（実データで total = in + out）ので足さない。
    // 手直しは --continue なので agy の usage は会話の累積だが、run.rs が各 rid の meta に今回の分
    // （累積から前の rid の累積を引いたもの）を入れるので、rid ごとの値を足せば全体の合計になる
    let mut sum: i64 = 0;
    let mut any = false;
    for rid in rids {
        if let Some(m) = read_meta(base, rid) {
            for key in ["in_tok", "out_tok"] {
                if let Some(v) = m.get(key).and_then(|x| x.as_str()).and_then(|s| s.trim().parse::<i64>().ok()) {
                    sum += v;
                    any = true;
                }
            }
        }
    }
    let tokens = any.then(|| sum.to_string());
    let res = if ok { "ok" } else { "ng" };
    if let Err(e) = crate::route::append_route_result(k, model, res, Some(&sec.to_string()), None, tokens.as_deref(), if ok { None } else { reason }) {
        say(&format!("WARN: routes.csv に書けなかった: {}", e));
    }
}

/// argv から --test・--fix-rounds・--kind を取り出して write を流し、テストの輪を回す。付いていなければ ただの run_one
pub fn run_with_test(env: &Env, argv: &[String]) -> i32 {
    let mut test: Option<String> = None;
    let mut rounds_arg: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut rest: Vec<String> = argv[..3].to_vec();
    let mut i = 3;
    while i < argv.len() {
        match argv[i].as_str() {
            "--test" | "--fix-rounds" => {
                if i + 1 >= argv.len() {
                    die(&format!("ERROR: {} には値が要る", argv[i]), 2);
                }
                if argv[i] == "--test" {
                    test = Some(argv[i + 1].clone());
                } else {
                    rounds_arg = Some(argv[i + 1].clone());
                }
                i += 1;
            }
            "--kind" => {
                if i + 1 >= argv.len() || argv[i + 1].is_empty() {
                    die(crate::route::ERR_KIND, 2);
                }
                let k = argv[i + 1].as_str();
                if !crate::route::is_valid_kind(k) {
                    die(crate::route::ERR_KIND, 2);
                }
                kind = Some(k.to_string());
                i += 1;
            }
            _ => rest.push(argv[i].clone()),
        }
        i += 1;
    }
    if test.is_none() && rounds_arg.is_none() {
        return crate::run::run_one(env, argv);
    }
    let test = match test {
        Some(t) if !t.trim().is_empty() => t,
        Some(_) => die("ERROR: --test のコマンドが空", 2),
        None => die("ERROR: --fix-rounds は --test と一緒に使う", 2),
    };
    if argv[1] != "write" {
        die("ERROR: --test は write のときだけ（read には付けられない）", 2);
    }
    let n: usize = match rounds_arg.as_deref() {
        None => 2,
        Some(v) => match v.trim().parse::<usize>() {
            Ok(x) if x <= 5 => x,
            _ => die("ERROR: --fix-rounds は 0〜5", 2),
        },
    };
    let c = cfg();
    let timeout: u64 = match std::env::var("AGY_TEST_TIMEOUT") {
        Ok(v) if !v.trim().is_empty() => match v.trim().parse::<u64>() {
            Ok(x) if x > 0 => x,
            _ => die(&format!("ERROR: AGY_TEST_TIMEOUT が正の数でない: {}", v), 2),
        },
        _ => 600,
    };
    let have_bwrap = which("bwrap").is_some();
    if c.sandbox != "0" && !have_bwrap {
        // 箱なしで黙って進めない（守りが agy の deny 設定だけになる）。箱なしは利用者が AGY_SANDBOX=0 で選ぶ
        die("ERROR: bwrap（bubblewrap）が無いので箱を作れない。入れる（例: apt install bubblewrap）か、箱なしで動かすなら利用者の判断で AGY_SANDBOX=0", 2);
    }
    let use_box = c.sandbox != "0" && have_bwrap;
    let unboxed_ok = std::env::var("AGY_TEST_UNBOXED").map(|v| v == "1").unwrap_or(false);
    if !use_box && !unboxed_ok {
        die("ERROR: --test は箱（bwrap）の中で動かす。箱が使えない（bwrap が無い・AGY_SANDBOX=0）。箱なしで動かすかは利用者が決める（司令塔が自分で回避しない）", 2);
    }
    let allow_secrets = rest[3..].iter().any(|a| a == "--allow-secrets");
    // 手直しの呼び出しに引き継ぐもの
    let mut pass: Vec<String> = rest[3..].iter().filter(|a| matches!(a.as_str(), "--auto" | "--allow-secrets")).cloned().collect();
    // 止める語は手直しの送信にも効かせる（--deny <語> の組をそのまま引き継ぐ）
    for (k, w) in rest[3..].iter().zip(rest[3..].iter().skip(1)) {
        if k == "--deny" {
            pass.push(k.clone());
            pass.push(w.clone());
        }
    }
    let model = argv[0].split(':').next().unwrap_or(argv[0].as_str());
    let total_start = Instant::now();
    let mut rids: Vec<String> = Vec::new();

    if let Ok(mut g) = crate::run::TEST_CMD.lock() {
        *g = Some(test.clone());
    }
    let rc = crate::run::run_one(env, &rest);
    if let Ok(mut g) = crate::run::TEST_CMD.lock() {
        *g = None;
    }
    if let Some(r) = last_rid() {
        rids.push(r);
    }
    if rc == 0 {
        if let Some(r) = rids.first() {
            patch_test_only(&env.base, r, &test, kind.as_deref());
        }
    }
    let first = match (rc, rids.first().cloned()) {
        (0, Some(r)) => r,
        _ => {
            let why = write_fail_reason(&env.base, &rids, rc);
            record_test_route(kind.as_deref(), model, &env.base, &rids, false, total_start, Some(why));
            if let Some(r) = rids.first() {
                patch_test_only(&env.base, r, &test, kind.as_deref()); // 引き継ぎ（handoff）が同じテストを案内できるように
            }
            return rc; // 書けなかった・止められた：テストは流さない
        }
    };
    if !use_box {
        say("WARN: AGY_TEST_UNBOXED=1 なのでテストを箱なしで動かす（環境変数は最小限）");
    }
    let base = &env.base;
    let mut last = first.clone();
    let mut rounds: Vec<Value> = Vec::new();
    let mut fixes: Vec<String> = Vec::new();
    let mut fix_id: Option<String> = None;
    let mut ok = false;
    // 最後に通らなかった理由（時間切れ=timeout・テストが落ちた=test・コマンドが動かない=infra）
    let mut fail_reason: &str = "test";
    let mut k = 0usize;
    let mut final_log: String;
    let mut pending_tf: Option<Vec<String>> = None;
    // 打ち切りの種類（"baseline"=元のコミットでも同じ失敗・"same"=前回と同じ失敗）
    let mut stop: Option<&str> = None;
    let mut prev_norm: Option<String> = None;
    // 元のコミットと同じ失敗だったとき：(基準の正規化した出力, 基準の作業場所の道)。手直しを 1 回だけ回し、まだ同じなら止める
    let mut base_same: Option<(String, String)> = None;
    // 元のコミットのテストもネットの失敗で落ちたか（そうならネットの失敗はコードのせいではない）
    let mut base_net = false;
    // 助言役（Fable/Carbon）に聞いたか（1 回の --test で 1 回まで）と、その助言
    let mut advised = false;
    let mut advice: Option<String> = None;
    let baseline_on = std::env::var("AGY_TEST_BASELINE").map(|v| v.trim() != "0").unwrap_or(true);
    let base_commit: Option<String> =
        read_meta(&env.base, &first).and_then(|m| m.get("commit").and_then(|x| x.as_str()).map(String::from)).filter(|c| !c.is_empty());
    loop {
        k += 1;
        let meta = match read_meta(base, &last) {
            Some(m) => m,
            None => die("ERROR: write の meta.json が読めない", 1),
        };
        let dir = std::path::PathBuf::from(meta.get("dir").and_then(|x| x.as_str()).unwrap_or(""));
        let branch = format!("agy/{}", meta.get("wt_rid").and_then(|x| x.as_str()).unwrap_or(&first));
        say(&format!("--- テスト（{} 回目） ---", k));
        let log = base.join("runs").join(format!("{}.test{}.log", first, k));
        final_log = rel(&log, &env.root);
        // 手直しで書かれた中身も含め、run_one と同じ点検・同じ隠す一覧（同じ cover）で箱を組む
        let (_f, skipped, hits) = crate::scan::inspect_dir(&dir, use_box, &[env.root.clone()], &[]);
        if !hits.is_empty() && !allow_secrets {
            say("BLOCKED: テストを流す前の点検で、秘密情報らしいもの・点検しきれないものがある（手直しで書かれた可能性）");
            for h in hits.iter().take(20) {
                say(&format!("  {}", h));
            }
            say("ユーザーに見せて確認すること。問題なければ --allow-secrets を付けて呼び直す");
            record_test_route(kind.as_deref(), model, base, &rids, false, total_start, Some("blocked"));
            return 4;
        }
        let mut hide: Vec<PathBuf> = vec![dir.join(".git")];
        for p in skipped {
            if !hide.contains(&p) {
                hide.push(p);
            }
        }
        let (trc, tsec, to) = match exec_test(&test, &dir, &env.root, use_box, &hide, &log, timeout) {
            Ok(x) => x,
            Err(e) => (127, 0, false).tap_err(&e),
        };
        let mut rd = json!({"test": k, "rc": trc, "seconds": tsec, "fix_id": fix_id});
        if let Some(tf) = pending_tf.take() {
            rd["test_files_changed"] = json!(tf);
        }
        let data = std::fs::read(&log).unwrap_or_default();
        if trc == 0 {
            say(&format!("ok  {}s  終了コード 0", tsec));
            rounds.push(rd);
            ok = true;
            break;
        }
        fail_reason = if to { "timeout" } else { "test" };
        if to {
            rd["timeout"] = json!(true);
            say(&format!("失敗  {}s  時間切れ（AGY_TEST_TIMEOUT {} 秒）", tsec, timeout));
        } else {
            say(&format!("失敗  {}s  終了コード {}", tsec, trc));
        }
        let tl = tail_of(&data);
        let ls: Vec<&str> = tl.lines().collect();
        say(&ls[ls.len().saturating_sub(15)..].join("\n"));
        rounds.push(rd);
        // 126/127 はテストのコマンド自体が動かない（見つからない・実行できない）。コードを直しても通らないので Gemini に回さない
        if !to && (trc == 126 || trc == 127) {
            fail_reason = "infra";
            say(&format!(
                "テスト: テストのコマンドが動かない（終了コード {}）。手直しはしない。箱の中で見えるか確かめる\
                 （リポジトリの外のファイルなら AGY_SANDBOX_RO に足す。コマンドはコミット済みか）。出力 {}",
                trc, final_log
            ));
            break;
        }
        let dir_s = s(&dir);
        // 基準の実行：最初のテストが落ちたときだけ、元のコミットでも流す（通ったときは時間を増やさない）。
        // 元のコミットでも同じ形で失敗するなら環境か元から落ちているテスト。Gemini には直させない
        if !to && k == 1 && baseline_on {
            if let Some(bc) = &base_commit {
                let t0 = Instant::now();
                if let Some((brc, bdata, bdir)) = baseline_run(env, bc, &test, use_box, &first, timeout) {
                    let secs = t0.elapsed().as_secs();
                    if let Some(r) = rounds.last_mut() {
                        r["baseline_rc"] = json!(brc);
                        r["baseline_seconds"] = json!(secs);
                    }
                    if brc != 0 && net_failure(&tail_of(&bdata)).is_some() {
                        base_net = true;
                    }
                    if brc == trc && norm_fail(&bdata, &[&bdir, &dir_s]) == norm_fail(&data, &[&bdir, &dir_s]) {
                        base_same = Some((norm_fail(&bdata, &[&bdir, &dir_s]), bdir));
                    }
                }
            }
        }
        // テストの箱にはネットが無い。名前解決・接続の失敗はコードを直しても通らない（依存の取得が箱の中で走った等）。
        // 実例 2026-12-03：uv の取得が箱の中で走って DNS で落ち、同じ失敗の手直しを回して「テスト不通過」と記録していた。
        // ただしエラーの文言を扱うコード（HTTP クライアントのエラー処理など）のテストも同じ語を出すので、元のコミットでも
        // ネットの失敗が出たとき、または 1 回直してもまだ出るときだけ止める
        if !to && (base_net || k > 1) {
            if let Some(m) = net_failure(&tl) {
                fail_reason = "infra";
                stop = Some("network");
                say(&format!(
                    "テスト: 箱の中でネットに出ようとして落ちた（{}）。テストの箱はネットを切るので、コードを直しても通らない。手直しはここまで。\
                     依存の取得なら uv.lock・事前の取得を確かめる。テストがネットを要るなら --test から外す。出力 {}",
                    m, final_log
                ));
                break;
            }
        }
        if let Some((bn, bdir)) = &base_same {
            // 手直しのあとも元のコミットと同じ失敗（または手直しを許していない）なら、ここまで
            if (k > 1 || n == 0) && !to && norm_fail(&data, &[bdir, &dir_s]) == *bn {
                fail_reason = "infra";
                stop = Some("baseline");
                say(&format!(
                    "テスト: 元のコミットと同じ失敗のまま（環境か、元から落ちているテストの可能性）。手直しはここまで。出力 {}（元のコミット: {}）",
                    final_log,
                    rel(&base.join("runs").join(format!("{}.base.log", first)), &env.root)
                ));
                break;
            }
        }
        // 前回の手直しのあとも同じ失敗なら、これ以上回さない
        let cur_norm = norm_fail(&data, &[&dir_s]);
        let same_again = k > 1 && !to && prev_norm.as_deref() == Some(cur_norm.as_str());
        // 直しが 1 回失敗した（2 回目のテストも落ちた）：次の直しの前に助言役に短い見立てを聞く（詰まったときだけ・1 回まで）。
        // 前回と同じ失敗でも、助言をもらったら 1 回は直させる
        let mut extra_round = false;
        // 時間切れは除く（失敗の出力が無く、見立ての材料にならない）
        if k >= 2 && !advised && !to && crate::advise::auto_enabled() && (k <= n || same_again) {
            advised = true;
            let tid = crate::advise::task_id(env, &last);
            if let Err(why) = crate::advise::allowed(env, &tid) {
                say(&format!("（助言役には聞かない：{}）", why));
            } else if let (Some(who), why) = crate::advise::pick() {
                say(&format!("（直しが通らないので助言役 {} に聞く・{}）", who.name(), why));
                if let Some(m) = crate::advise::from_material(env, &last, Some(&log)) {
                    let deny_cli: Vec<String> = pass.iter().zip(pass.iter().skip(1)).filter(|(k, _)| *k == "--deny").map(|(_, w)| w.clone()).collect();
                    advice = crate::advise::ask(env, who, &m, "直しの前", &deny_cli, Some(&tid));
                    if let Some(r) = rounds.last_mut() {
                        r["advisor"] = json!(who.name());
                        r["advised"] = json!(advice.is_some());
                    }
                    extra_round = advice.is_some() && same_again;
                }
            }
        }
        if same_again && !extra_round {
            stop = Some("same");
            say(&format!("テスト: 前回と同じ失敗なので打ち切る。引き継ぐなら agy-run.sh handoff {}", last));
            break;
        }
        prev_norm = Some(cur_norm);
        if k > n && !extra_round {
            break;
        }
        // 手直し：同じ会話の続きで、同じ worktree・ブランチに書かせる
        let before = git(&["rev-parse", &format!("refs/heads/{}", branch)], Some(&env.root), false).unwrap_or_default();
        let why = if to { format!("時間切れ（{} 秒）", timeout) } else { format!("終了コード {}", trc) };
        let same_note = if k == 1 && base_same.is_some() {
            "あなたの変更のあとも、テストの結果が元のコミットと同じ（変更が効いていない）。テストが先に書いてあって実装を求める依頼なら、通るように実装する。そうでなければ、変更が届いているか・環境の問題でないかを疑う。\n"
        } else {
            ""
        };
        let adv_note = match advice.take() {
            Some(a) => format!(
                "\n\n別のモデル（助言役）の見立て（材料はここまでの差分とこの出力だけ。正しいと確かめられたところだけ使う）:\n{}\n",
                a
            ),
            None => String::new(),
        };
        let prompt = format!(
            "{}テストを流したら次のとおり落ちた（{}）。原因を直す。テストを書き換えて通すのは禁止。正しい動きを壊さない。\n\n{}{}",
            same_note, why, tl, adv_note
        );
        let mut a: Vec<String> = vec![argv[0].clone(), "write".into(), prompt, "--continue".into(), last.clone()];
        a.extend(pass.iter().cloned());
        say(&format!("--- 手直し（{} 回目） ---", k));
        let frc = crate::run::run_one(env, &a);
        let lr = last_rid();
        if let Some(r) = &lr {
            if rids.last() != Some(r) {
                rids.push(r.clone());
            }
        }
        let nid = match (frc, lr) {
            (0, Some(r)) if r != last => r,
            _ => {
                say(&format!("テスト: 手直しの write が失敗したので打ち切る（最後の出力 {}）", final_log));
                patch_meta(base, &last, &test, &rounds, false);
                if last != first {
                    patch_meta(base, &first, &test, &rounds, false);
                }
                let why = write_fail_reason(base, &rids, frc);
                record_test_route(kind.as_deref(), model, base, &rids, false, total_start, Some(why));
                // シグナルで止められたなら、そのまま 128+番号で終わる（1 だと「直らなかった」と区別できない）
                let sig = crate::agy::killed_sig();
                return if sig != 0 { 128 + sig } else { 1 };
            }
        };
        fixes.push(nid.clone());
        fix_id = Some(nid.clone());
        last = nid;
        let after = git(&["rev-parse", &format!("refs/heads/{}", branch)], Some(&env.root), false).unwrap_or_default();
        if !before.is_empty() && before != after {
            let names = git(&["diff", "--name-only", &before, &after], Some(&env.root), false).unwrap_or_default();
            let tf: Vec<String> = names.lines().filter(|p| is_test_path(p)).map(String::from).collect();
            if !tf.is_empty() {
                say(&format!("WARN: 手直しでテストのファイルが変わった: {}", tf.join(", ")));
                pending_tf = Some(tf);
            }
        }
    }
    patch_meta(base, &last, &test, &rounds, ok);
    if last != first {
        patch_meta(base, &first, &test, &rounds, ok);
    }
    if ok {
        say(&format!("テスト: 通った（手直し {} 回）", fixes.len()));
        // 元のコミットからブランチの先端までに、テストのファイルが変わっていないか（最初の write も含む）
        if let Some(bc) = &base_commit {
            let tip = format!("refs/heads/agy/{}", read_meta(base, &first).and_then(|m| m.get("wt_rid").and_then(|x| x.as_str()).map(String::from)).unwrap_or_else(|| first.clone()));
            let names = git(&["diff", "--name-only", bc, &tip], Some(&env.root), false).unwrap_or_default();
            let tf: Vec<&str> = names.lines().filter(|p| is_test_path(p)).collect();
            if !tf.is_empty() {
                say(&format!(
                    "WARN: テストのファイルが変わった（{}）。依頼にテストの追加・変更が含まれていなければ、テストを書き換えて通した疑いがある",
                    tf.join(", ")
                ));
            }
        }
    } else if stop.is_some() {
        if stop == Some("same") {
            // 打ち切りの案内は出した。最後の出力の場所だけ添える
            say(&format!("最後の出力 {}", final_log));
        }
    } else {
        say(&format!("テスト: {} 回直しても通らない（最後の出力 {}）", fixes.len(), final_log));
        say(&format!("引き継ぐなら: agy-run.sh handoff {}", last));
    }
    if !fixes.is_empty() {
        say(&format!("手直しの id: {}", fixes.join(", ")));
    }
    say(&format!("続けるなら --continue {}", last));
    record_test_route(kind.as_deref(), model, base, &rids, ok, total_start, Some(fail_reason));
    if ok {
        0
    } else {
        1
    }
}

trait TapErr {
    fn tap_err(self, e: &str) -> Self;
}
impl TapErr for (i32, u64, bool) {
    fn tap_err(self, e: &str) -> Self {
        say(&format!("WARN: テストを起動できなかった: {}", e));
        self
    }
}
