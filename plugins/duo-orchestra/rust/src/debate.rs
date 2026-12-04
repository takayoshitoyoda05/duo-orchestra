//! debate: Claude（Fable）と Carbon が同じ資料で議論し、合意点と相違点をまとめる

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::batch::meta_int;
use crate::child::{child_call, exit_code, ChildRes};
use crate::config::*;
use crate::guard::Guard;
use crate::record::append_row;
use crate::run::{fail_exit, out_forbidden, presend, Env};
use crate::scan::{inspect_dir, read_for_scan};
use crate::util::*;
use crate::bundle::{apply_redact, build_bundle, bundle_privacy, load_redact_map, resolve_files};

const FORMAT_R0: &str = "次の形で答える。\n## 結論\n## 主張（各主張に「根拠」「確度（確認済み／推測）」「反証のしかた」を付ける）\n## 不確かな点";
const DIFF_HEAD: &str = "## 残る相違点";

/// 資料を本文に埋め込むために読む。リンクは辿らない・SKIP_DIRS と 2 進ファイルは入れない
pub fn collect_material(d: &Path) -> (Vec<(String, String)>, Vec<String>, usize) {
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut total = 0usize;
    os_walk(d, &mut |cur, dirs, names| {
        let mut keep: Vec<std::ffi::OsString> = dirs
            .iter()
            .filter(|x| !is_skip_dir(&x.to_string_lossy()) && !cur.join(x).is_symlink())
            .cloned()
            .collect();
        keep.sort();
        *dirs = keep;
        let mut ns: Vec<std::ffi::OsString> = names.to_vec();
        ns.sort();
        for n in ns {
            if n == std::ffi::OsStr::new(".git") {
                continue;
            }
            let q = cur.join(&n);
            let r = rel(&q, d);
            if q.is_symlink() {
                skipped.push(format!("{}（リンク）", r));
                continue;
            }
            let data = match read_for_scan(&q) {
                Some(x) if !x[..x.len().min(8000)].contains(&0) => x,
                _ => {
                    skipped.push(format!("{}（2 進・読めない）", r));
                    continue;
                }
            };
            if let Ok(md) = std::fs::metadata(&q) {
                if md.len() as usize > data.len() + 1 {
                    skipped.push(format!("{}（大きすぎて途中まで）", r));
                }
            }
            total += data.len();
            parts.push((r, String::from_utf8_lossy(&data).into_owned()));
        }
        true
    });
    (parts, skipped, total)
}

pub struct FableRes {
    pub ok: bool,
    pub text: String,
    pub err: String,
    pub sec: u64,
    pub usd: f64,
    pub in_tok: Option<Value>,
    pub out_tok: Option<Value>,
    pub cache: Option<Value>,
    pub turns: Option<Value>,
}

fn fable_fail(err: String, sec: u64) -> FableRes {
    FableRes { ok: false, text: String::new(), err, sec, usd: 0.0, in_tok: None, out_tok: None, cache: None, turns: None }
}

fn chars(t: &str, n: usize) -> String {
    t.chars().take(n).collect()
}

pub fn fable_call(model: &str, sid: &str, resume: bool, prompt: &str, cwd: &Path) -> FableRes {
    fable_call_t(model, sid, resume, prompt, cwd, cfg().fable_timeout)
}

/// 時間切れ（秒）を指定して呼ぶ（助言役は短く切る）
pub fn fable_call_t(model: &str, sid: &str, resume: bool, prompt: &str, cwd: &Path, timeout_secs: i64) -> FableRes {
    let c = cfg();
    let mut cmd = Command::new(&c.claude_bin);
    cmd.args([
        "-p",
        "--model",
        model,
        if resume { "--resume" } else { "--session-id" },
        sid,
        "--tools",
        "",
        "--strict-mcp-config",
        "--permission-mode",
        "dontAsk",
        "--setting-sources",
        "",
        "--output-format",
        "json",
    ])
    .current_dir(cwd)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    crate::child::set_parent_death_term(&mut cmd);
    let t0 = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => return fable_fail(format!("claude を起動できない: {}", os_err(&e, &c.claude_bin)), 0),
    };
    let stdin = child.stdin.take();
    let data = prompt.as_bytes().to_vec();
    let _w = std::thread::spawn(move || {
        if let Some(mut si) = stdin {
            let _ = si.write_all(&data);
        }
    });
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let ho = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(r) = so.as_mut() {
            let _ = r.read_to_end(&mut b);
        }
        b
    });
    let he = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(r) = se.as_mut() {
            let _ = r.read_to_end(&mut b);
        }
        b
    });
    let limit = Duration::from_secs(timeout_secs.max(1) as u64);
    let st = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if t0.elapsed() > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return fable_fail(format!("{} 秒で時間切れ", timeout_secs), t0.elapsed().as_secs());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return fable_fail(format!("claude を起動できない: {}", e), 0),
        }
    };
    let stdout = String::from_utf8_lossy(&ho.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&he.join().unwrap_or_default()).into_owned();
    let sec = t0.elapsed().as_secs();
    let rc = exit_code(&st);
    let j: Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(_) => {
            let t = if stderr.is_empty() { &stdout } else { &stderr };
            return fable_fail(format!("出力を読めない（終了コード {}）: {}", rc, chars(t, 300)), sec);
        }
    };
    let obj = match &j {
        Value::Object(m) if rc == 0 && !truthy(m.get("is_error")) => m,
        Value::Object(m) => {
            return fable_fail(format!("claude の失敗: {}", chars(&pyfmt(m.get("result")), 300)), sec);
        }
        other => return fable_fail(format!("claude の失敗: {}", chars(&other.to_string(), 300)), sec),
    };
    let text = match obj.get("result") {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Null) | Some(Value::Bool(false)) | None => String::new(),
        Some(v) => pyfmt(Some(v)),
    };
    let usd = match obj.get("total_cost_usd") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(x)) => x.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let empty = Map::new();
    let u = match obj.get("usage") {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    FableRes {
        ok: true,
        text,
        err: String::new(),
        sec,
        usd,
        in_tok: u.get("input_tokens").cloned(),
        out_tok: u.get("output_tokens").cloned(),
        cache: u.get("cache_read_input_tokens").cloned(),
        turns: obj.get("num_turns").cloned(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(x)) => !x.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// uuid4 の文字列
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_ok();
    if !ok {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mix = n ^ ((std::process::id() as u128) << 64);
        b = mix.to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: Vec<String> = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!("{}-{}-{}-{}-{}", h[0..4].join(""), h[4..6].join(""), h[6..8].join(""), h[8..10].join(""), h[10..16].join(""))
}

/// 反論の往復で「## 残る相違点」が「なし」か
pub fn no_diff(text: &str) -> bool {
    let rx = match Regex::new(&format!(r"{}[^\n]*\n+", regex::escape(DIFF_HEAD))) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let m = match rx.find(text) {
        Some(m) => m,
        None => return false,
    };
    let rest = &text[m.end()..];
    let g = match rest.find("\n## ") {
        Some(i) => &rest[..i],
        None => rest,
    };
    let g = g.trim();
    g.starts_with("なし") && g.chars().count() < 40
}

fn or_q(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(x)) if !x.is_empty() => x.clone(),
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
        _ => "?".to_string(),
    }
}

struct St {
    usd: f64,
    fn_n: u32,
    ctok: [i64; 4],
    chain: Option<String>,
}

struct Ctx<'a> {
    env: &'a Env,
    did: String,
    fmodel: String,
    fsid: String,
    fcwd: PathBuf,
    effort: String,
    allow: bool,
    first_args: Vec<String>,
    st: Mutex<St>,
}

impl Ctx<'_> {
    fn lock(&self) -> std::sync::MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fable(&self, label: &str, prompt: &str, resume: bool) -> FableRes {
        let mut r = fable_call(&self.fmodel, &self.fsid, resume, prompt, &self.fcwd);
        let n = {
            let mut g = self.lock();
            g.fn_n += 1;
            g.fn_n
        };
        if r.ok {
            // claude -p の total_cost_usd は同じ session の累計。1 回分は前回との差、合計は最後の累計
            {
                let mut g = self.lock();
                let inc = (r.usd - g.usd).max(0.0);
                g.usd = g.usd.max(r.usd);
                r.usd = inc;
            }
            let opt = |v: &Option<Value>| match v {
                None | Some(Value::Null) => String::new(),
                Some(x) => pyfmt(Some(x)),
            };
            let row = vec![
                iso_now(),
                format!("{}-f{}", self.did, n),
                "fable".to_string(),
                self.fmodel.clone(),
                "debate".to_string(),
                "0".to_string(),
                "ok".to_string(),
                r.sec.to_string(),
                cfg().session.clone(),
                opt(&r.in_tok),
                opt(&r.out_tok),
                String::new(),
                opt(&r.cache),
                opt(&r.turns),
            ];
            if let Err(e) = append_row(&self.env.log, &row) {
                fail_exit(&os_err(&e, &s(&self.env.log)));
            }
            say(&format!("[{} fable] ok {}s ${:.2}", label, r.sec, r.usd));
        } else {
            say(&format!("[{} fable] fail {}s {}", label, r.sec, r.err));
        }
        r
    }

    fn carbon(&self, label: &str, prompt: &str) -> ChildRes {
        let cont = self.lock().chain.clone();
        let a: Vec<String> = match &cont {
            Some(c) => {
                let mut v = vec!["--continue".to_string(), c.clone()];
                if self.allow {
                    v.push("--allow-secrets".into());
                }
                v
            }
            None => self.first_args.clone(),
        };
        let r = child_call(&format!("carbon:{}", self.effort), prompt, &self.env.base, &a);
        let empty = Map::new();
        let m = r.meta.as_ref().unwrap_or(&empty);
        {
            let mut g = self.lock();
            if let Some(id) = &r.rid {
                g.chain = Some(id.clone());
            }
            for (j, k) in ["in_tok", "out_tok", "think_tok", "cache_tok"].iter().enumerate() {
                g.ctok[j] += meta_int(m.get(*k));
            }
        }
        let st = match truthy_str(m.get("status")) {
            Some(x) => x.to_string(),
            None => (if r.rc == 3 || r.rc == 4 { "blocked" } else { "fail" }).to_string(),
        };
        say(&format!(
            "[{} carbon] {} {}s tokens in {} / out {} / think {}  id: {}",
            label,
            if r.rc != 0 { st.as_str() } else { "ok" },
            r.sec,
            or_q(m.get("in_tok")),
            or_q(m.get("out_tok")),
            or_q(m.get("think_tok")),
            r.rid.clone().unwrap_or_else(|| "None".to_string())
        ));
        r
    }

    /// 2 つ同時に動かす（Fable と Carbon）
    fn pair(&self, label: &str, fp: &str, cp: &str, resume: bool) -> (FableRes, ChildRes) {
        std::thread::scope(|sc| {
            let h1 = sc.spawn(|| self.fable(label, fp, resume));
            let h2 = sc.spawn(|| self.carbon(label, cp));
            (
                h1.join().unwrap_or_else(|_| fable_fail("内部エラー".into(), 0)),
                h2.join().unwrap_or_else(|_| ChildRes::failed()),
            )
        })
    }
}

fn write_or_die(p: &Path, text: &str) {
    if let Err(e) = std::fs::write(p, text) {
        fail_exit(&os_err(&e, &s(p)));
    }
}

struct Rec<'a> {
    ctx: &'a Ctx<'a>,
    runs: PathBuf,
    tr: Vec<String>,
    t_start: Instant,
    mdir: PathBuf,
    out_arg: Option<String>,
}

impl Rec<'_> {
    fn trlog(&mut self, title: &str, prompt: &str, ans: &str) {
        self.tr.push(format!("\n## {}\n\n### 依頼\n\n{}\n\n### 答え\n\n{}\n", title, prompt, ans));
        // 途中で止まっても、そこまでの記録は残す
        write_or_die(&self.runs.join(format!("{}.debate.md", self.ctx.did)), &self.tr.join("\n"));
    }

    fn finish(&self, code: i32, synthesis: Option<&str>, check: Option<&str>, why: &str, note: &str) -> i32 {
        let tp = self.runs.join(format!("{}.debate.md", self.ctx.did));
        write_or_die(&tp, &self.tr.join("\n"));
        let wall = self.t_start.elapsed().as_secs();
        let mut body: Vec<String> = Vec::new();
        if !why.is_empty() {
            body.push(format!("（途中で止まった: {}）", why));
        }
        if let Some(sy) = synthesis.filter(|x| !x.is_empty()) {
            body.push(sy.trim().to_string());
        }
        if let Some(ck) = check.filter(|x| !x.is_empty()) {
            body.push(format!("## Carbon の検証\n{}", ck.trim()));
        }
        if !note.is_empty() {
            body.push(format!("（{}）", note));
        }
        say("");
        say(&body.join("\n\n"));
        let g = self.ctx.lock();
        let ct = g.ctok;
        say(&format!(
            "\n合計: Fable ${:.2} / Carbon tokens in {} / out {} / think {} / cache {}  ({}s)\n記録: {}",
            g.usd,
            ct[0],
            ct[1],
            ct[2],
            ct[3],
            wall,
            s(&tp)
        ));
        if self.out_arg.is_some() && (synthesis.map(|x| !x.is_empty()).unwrap_or(false) || check.map(|x| !x.is_empty()).unwrap_or(false)) {
            let oa = self.out_arg.as_deref().unwrap_or("");
            let op = abspath(Path::new(oa));
            let r = (|| -> std::io::Result<()> {
                if let Some(par) = op.parent() {
                    std::fs::create_dir_all(par)?;
                }
                let name = op.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let tmp = op.with_file_name(format!("{}.tmp{}", name, std::process::id()));
                std::fs::write(&tmp, body.join("\n\n") + "\n")?;
                std::fs::rename(&tmp, &op)
            })();
            match r {
                Ok(()) => say(&format!("保存: {}", s(&op))),
                Err(e) => say(&format!("WARN: --out に保存できなかった: {}", os_err(&e, &s(&op)))),
            }
        }
        let mut meta = Map::new();
        meta.insert("rid".into(), json!(self.ctx.did));
        meta.insert("mode".into(), json!("debate"));
        meta.insert("model".into(), json!("fable+carbon"));
        meta.insert("effort".into(), json!(self.ctx.effort));
        meta.insert("fable_model".into(), json!(self.ctx.fmodel));
        meta.insert("fable_usd".into(), json!((g.usd * 10000.0).round() / 10000.0));
        meta.insert("carbon_tokens".into(), json!(ct));
        meta.insert("seconds".into(), json!(wall));
        meta.insert("usedir".into(), json!(s(&self.mdir)));
        meta.insert("carbon_last_id".into(), g.chain.clone().map(Value::String).unwrap_or(Value::Null));
        meta.insert("status".into(), json!(if code == 0 { "ok" } else { "fail" }));
        write_or_die(&self.runs.join(format!("{}.meta.json", self.ctx.did)), &(json_indent1(&Value::Object(meta)) + "\n"));
        code
    }
}

pub fn do_debate(env: &Env, args: &[String]) -> i32 {
    let c = cfg();
    let (root, base) = (&env.root, &env.base);
    let mut question: Option<String> = None;
    let mut redact_arg: Option<String> = None;
    let mut files_arg: Option<Vec<String>> = None;
    let (mut dir_arg, mut out_arg): (Option<String>, Option<String>) = (None, None);
    let mut deny_cli: Vec<String> = Vec::new();
    let (mut rounds, mut effort, mut fmodel, mut allow) = (1u32, "medium".to_string(), "claude-fable-5-2".to_string(), false);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let nxt = args.get(i + 1);
        if a == "--auto" {
            die("BLOCKED: debate は手動のみ。ユーザーに「Fable と Carbon で議論させますか？」と提案すること", 3);
        } else if a == "--files" {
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
        } else if matches!(a, "--dir" | "--out" | "--rounds" | "--carbon" | "--fable-model" | "--deny") {
            let nx = match nxt {
                Some(x) if !x.is_empty() => x.clone(),
                _ => die(&format!("ERROR: {} に値が要る", a), 2),
            };
            i += 1;
            match a {
                "--dir" => dir_arg = Some(nx),
                "--out" => out_arg = Some(nx),
                "--deny" => deny_cli.push(nx),
                "--rounds" => match nx.parse::<u32>() {
                    Ok(n) if nx.bytes().all(|b| b.is_ascii_digit()) && n <= 5 => rounds = n,
                    _ => die("ERROR: --rounds は 0〜5", 2),
                },
                "--carbon" => effort = nx,
                _ => fmodel = nx,
            }
        } else if a == "--redact-map" {
            match nxt {
                Some(x) if !x.is_empty() => redact_arg = Some(x.clone()),
                _ => die("ERROR: --redact-map には表のパスが要る", 2),
            }
            i += 1;
        } else if a == "--allow-secrets" {
            allow = true;
        } else if a.starts_with("--") {
            die(&format!("ERROR: 知らない引数 {}", a), 2);
        } else if question.is_none() {
            question = Some(a.to_string());
        } else {
            die(&format!("ERROR: 問いは 1 つ（引用符で囲む）: {}", a), 2);
        }
        i += 1;
    }
    let question = match question {
        Some(q) if !q.trim().is_empty() => q,
        _ => die(
            "使い方: agy-run.sh debate \"<問い>\" (--files <p1> ... | --dir <path>) [--rounds N] [--carbon <effort>] \
             [--fable-model <id>] [--out <path>] [--redact-map <file.tsv>] [--deny <語>] [--allow-secrets]",
            2,
        ),
    };
    let carbon_eff = efforts("carbon").unwrap_or(&[]);
    if !carbon_eff.contains(&effort.as_str()) {
        die(&format!("ERROR: carbon で使える深さは {}", carbon_eff.join("|")), 2);
    }
    if files_arg.is_some() == dir_arg.is_some() {
        die("ERROR: debate は資料を --files か --dir のどちらか 1 つで指定する（Fable に渡す範囲を決めるため）", 2);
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
    let did = format!("{}-debate-{}", stamp, std::process::id());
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
    // ---- 資料を決める（束は 1 度だけ作り、Carbon にも Fable にも同じものを見せる）
    let mut notes: Vec<String> = Vec::new();
    let mut bundle: Option<PathBuf> = None;
    let mut bguard: Option<Guard> = None;
    let bhits: Vec<String>;
    let mdir: PathBuf;
    if let Some(sel) = &sel {
        let b = base.join("bundles").join(&did);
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
        mdir = realpath(&b);
        bundle = Some(b);
    } else {
        bhits = Vec::new();
        mdir = realpath(Path::new(dir_arg.as_deref().unwrap_or(".")));
    }
    let mut first_args = vec!["--dir".to_string(), s(&mdir)];
    if allow {
        first_args.push("--allow-secrets".into());
    }
    let remove_bundle = |g: &Option<Guard>| {
        if let Some(g) = g {
            g.clean_now();
        }
    };

    // Fable に渡す前の点検（Carbon の子と同じ点検を、Fable にも先に効かせる）
    let (files, _sk, hits) = inspect_dir(&mdir, use_box, &[], &bhits);
    // 止める語（--deny・AGY_DENY_WORDS・deny-words）：--allow-secrets では飛ばせない。語そのものは書かない
    let deny_words = crate::deny::collect(&deny_cli);
    let deny_hits = crate::deny::check(&deny_words, &files, &question);
    if !deny_hits.is_empty() {
        remove_bundle(&bguard);
        say("BLOCKED: 止める語が入っている（debate）");
        for h in deny_hits.iter().take(20) {
            say(&format!("  {}", h));
        }
        if deny_hits.len() > 20 {
            say(&format!("  …ほか {} 件", deny_hits.len() - 20));
        }
        say("語は --deny・AGY_DENY_WORDS・deny-words ファイルで指定したもの。その資料・問いは Gemini に渡さない決まりなので、言い換え・伏せ字で回避せずユーザーに見せる");
        return 4;
    }
    if !hits.is_empty() && !allow {
        remove_bundle(&bguard);
        say("BLOCKED: 渡す範囲に秘密情報らしいもの・点検しきれないものがある（debate）");
        for h in hits.iter().take(20) {
            say(&format!("  {}", h));
        }
        say("ユーザーに見せて確認すること。対象を絞るか、問題なければ --allow-secrets を付けて呼び直す");
        return 4;
    }
    if !c.presend_cmd.is_empty() {
        if let Err((pc, pout)) = presend(&mdir, root) {
            remove_bundle(&bguard);
            say(&format!("BLOCKED: 送信前の検査（AGY_PRESEND_CMD）が止めた（終了コード {}）", pc));
            for l in splitlines(&pout).iter().take(20) {
                say(&format!("  {}", l));
            }
            return 4;
        }
        notes.push(format!("送信前の検査: ok（{}）", c.presend_cmd));
    }
    let (parts, skipped, total) = collect_material(&mdir);
    if total as i64 > c.debate_max_bytes {
        remove_bundle(&bguard);
        die(
            &format!(
                "ERROR: 資料が大きすぎる（{} bytes > {}）。ファイルを絞る（AGY_DEBATE_MAX_BYTES で上限を変えられる）",
                total, c.debate_max_bytes
            ),
            2,
        );
    }
    if parts.is_empty() {
        remove_bundle(&bguard);
        die("ERROR: 資料に読めるテキストファイルが無い", 2);
    }
    let material = parts.iter().map(|(r, t)| format!("=== {} ===\n{}", r, t)).collect::<Vec<_>>().join("\n\n");
    if let Some(w) = crate::budget::saving_warn() {
        say_err(&w);
    }
    for l in &notes {
        say(l);
    }
    if !skipped.is_empty() {
        let head: Vec<&str> = skipped.iter().take(5).map(|x| x.as_str()).collect();
        say(&format!("（Fable に渡さなかったファイル: {}{}）", head.join(", "), if skipped.len() > 5 { " …" } else { "" }));
    }

    // ---- 記録
    let tr0 = format!("# debate {}\n\n問い: {}\n\n資料: {} ファイル・{} bytes（{}）\n", did, question, parts.len(), total, s(&mdir));
    let fcwd = match mkdtemp("agy-debate.") {
        Ok(p) => p,
        Err(e) => fail_exit(&os_err(&e, "agy-debate")),
    };
    let _fguard = Guard::dir(&fcwd);
    // ここまで来たら束は残す（Carbon の続き・verify が使う）
    if let Some(g) = &bguard {
        g.disarm();
    }
    let ctx = Ctx {
        env,
        did: did.clone(),
        fmodel,
        fsid: uuid4(),
        fcwd,
        effort,
        allow,
        first_args,
        st: Mutex::new(St { usd: 0.0, fn_n: 0, ctok: [0; 4], chain: None }),
    };
    let mut rec = Rec { ctx: &ctx, runs: runs.clone(), tr: vec![tr0], t_start: Instant::now(), mdir: mdir.clone(), out_arg };

    // ---- R0：それぞれ独立に答える
    let fp0 = format!("次の資料だけを根拠に、問いに答える。資料に無いことは推測と明記する。\n\n{}\n\n---\n問い: {}\n\n{}", material, question, FORMAT_R0);
    let cp0 = format!("作業ディレクトリの資料だけを根拠に、問いに答える。資料に無いことは推測と明記する。\n\n問い: {}\n\n{}", question, FORMAT_R0);
    let (fr, cr) = ctx.pair("R0", &fp0, &cp0, false);
    if cr.rc == 3 || cr.rc == 4 {
        say(cr.stdout.trim_end_matches('\n'));
        if let Some(b) = &bundle {
            let _ = std::fs::remove_dir_all(b);
        }
        return cr.rc;
    }
    let fail_text = |r: &FableRes| if r.text.is_empty() { format!("（失敗: {}）", r.err) } else { r.text.clone() };
    let cfail_text = |r: &ChildRes| if r.text.is_empty() { "（失敗）".to_string() } else { r.text.clone() };
    rec.trlog("R0 Fable", &fp0, &fail_text(&fr));
    rec.trlog("R0 Carbon", &cp0, &cfail_text(&cr));
    if !fr.ok || !cr.ok {
        let why = if !fr.ok { format!("Fable の失敗: {}", fr.err) } else { format!("Carbon の失敗（終了コード {}）", cr.rc) };
        let mut have: Vec<String> = Vec::new();
        if fr.ok {
            have.push(format!("## Fable の答え\n{}", fr.text));
        }
        if cr.ok {
            have.push(format!("## Carbon の答え\n{}", cr.text));
        }
        let joined = have.join("\n\n");
        return rec.finish(1, Some(&joined), None, &why, "");
    }
    let (mut fa, mut ca) = (fr.text.clone(), cr.text.clone());

    // ---- 反論の往復
    for rd in 1..=rounds {
        if rd > 1 && no_diff(&fa) && no_diff(&ca) {
            break;
        }
        let cross = format!(
            "相手の答えが下にある。相手の各主張について「同意／反論／保留」と根拠を述べる。そのうえで自分の答えを直す。\n\
             次の形で答える。\n## 各主張への応答\n## 直した答え（## 結論 / ## 主張 / ## 不確かな点 の形）\n\
             {}（なければ「なし」）\n\n--- 相手の答え ---\n",
            DIFF_HEAD
        );
        let (fq, cq) = (format!("{}{}", cross, ca), format!("{}{}", cross, fa));
        let label = format!("R{}", rd);
        let (fr, cr) = ctx.pair(&label, &fq, &cq, true);
        rec.trlog(&format!("R{} Fable", rd), &fq, &fail_text(&fr));
        rec.trlog(&format!("R{} Carbon", rd), &cq, &cfail_text(&cr));
        if !fr.ok || !cr.ok {
            let why = if !fr.ok { format!("Fable の失敗: {}", fr.err) } else { format!("Carbon の失敗（終了コード {}）", cr.rc) };
            let syn = format!("## 双方の最新の答え\n\n### Fable\n{}\n\n### Carbon\n{}", fa, ca);
            return rec.finish(1, Some(&syn), None, &why, "");
        }
        fa = fr.text.clone();
        ca = cr.text.clone();
        if no_diff(&fa) && no_diff(&ca) {
            say("（双方が相違点なしと答えたので、ここで切り上げ）");
            break;
        }
    }

    // ---- まとめ（Fable）
    // 最終回答は元の問いの形式で（話し合いの記録の形にしない）。両者の案・指摘は落とさず、誤りは除く
    let sp = format!(
        "相手の最終的な答えが下にある。あなたの最終的な答えと合わせて、元の問いへの最終回答を 1 つ書く。\n\
         - 元の問いが求める形式・完了条件のとおりに書く（話し合いのメモの形にしない）\n\
         - 双方が出した案・指摘は、正しいものを落とさずに入れる（同じものはまとめる）。誤りと分かったものは入れない\n\
         - 最終回答の後に、短く ## 合意した点 / ## 残る相違点（双方の根拠） / ## 確かめるべきこと（最小の確認手順） を付ける\n\n\
         --- 元の問い ---\n{}\n\n--- 相手の最終的な答え ---\n{}",
        question, ca
    );
    let sr = ctx.fable("まとめ", &sp, true);
    rec.trlog("まとめ Fable", &sp, &fail_text(&sr));
    if !sr.ok {
        let syn = format!("## 双方の最新の答え\n\n### Fable\n{}\n\n### Carbon\n{}", fa, ca);
        return rec.finish(1, Some(&syn), None, &format!("まとめ（Fable）の失敗: {}", sr.err), "");
    }
    let synth = sr.text.clone();

    // ---- 検証（Carbon）
    let kp = format!(
        "次は、あなたの主張と相手の主張をまとめた文書。誤り・抜け・あなたの主張の取り違えがないか確かめる。\n\
         問題がなければ「異議なし」だけ書く。あれば箇条書きで、どの部分がどう違うかを書く。\n\n{}",
        synth
    );
    let kr = ctx.carbon("検証", &kp);
    rec.trlog("検証 Carbon", &kp, &cfail_text(&kr));
    if !kr.ok {
        return rec.finish(1, Some(&synth), None, &format!("Carbon の検証が失敗（終了コード {}）", kr.rc), "");
    }
    let check = crate::verify::strip_summary_loose(&kr.text);
    // ---- 検証を受けた手直し（Fable）。異議が無ければ要らない
    let head200: String = check.chars().take(200).collect();
    if !head200.contains("異議なし") {
        let rp = format!(
            "相手が最終回答を検証した結果が下にある。正しい指摘だけ取り入れて最終回答を書き直す（形式は同じ）。\n\
             取り入れなかった指摘は、最後に ## 取り入れなかった指摘 として理由つきで挙げる。\n\n--- 相手の検証 ---\n{}",
            check
        );
        let rr = ctx.fable("手直し", &rp, true);
        rec.trlog("手直し Fable", &rp, &fail_text(&rr));
        if rr.ok {
            // 手直し前の版への検証をそのまま付けると本文と食い違う。指摘の扱いは本文の ## 取り入れなかった指摘 にある
            return rec.finish(0, Some(&rr.text), None, "", "Carbon の検証を受けて手直し済み（検証の全文は記録ファイル）");
        }
    }
    rec.finish(0, Some(&synth), Some(&check), "", "")
}
