//! 自分自身を子として動かす（batch・debate・verify・review が 1 回分の実行を呼ぶ入口）と、並列の道具

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use regex::Regex;
use serde_json::{Map, Value};

use crate::config::is_id;
use crate::util::self_command;

/// 子（自分自身）を動かして (終了コード, 標準出力) を返す。stderr は捨てる・stdin は空
pub fn run_self(args: &[String]) -> (i32, String) {
    let (rc, out, _) = run_self_inner(args, false);
    (rc, out)
}

/// run_self と同じだが、stderr の WARN 行も返す（batch が出力に添える。「未コミットの変更は見せていない」などが消えないように）
pub fn run_self_warn(args: &[String]) -> (i32, String, Vec<String>) {
    run_self_inner(args, true)
}

fn run_self_inner(args: &[String], keep_err: bool) -> (i32, String, Vec<String>) {
    let mut c = match self_command(args) {
        Ok(c) => c,
        Err(_) => return (127, String::new(), vec![]),
    };
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(if keep_err { Stdio::piped() } else { Stdio::null() });
    set_parent_death_term(&mut c);
    let child = match c.spawn() {
        Ok(ch) => ch,
        Err(_) => return (127, String::new(), vec![]),
    };
    let id = child.id();
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
    let r = child.wait_with_output();
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| *x != id);
    match r {
        Ok(o) => {
            let warns = String::from_utf8_lossy(&o.stderr)
                .lines()
                .filter(|l| l.starts_with("WARN") || l.starts_with("ERROR"))
                .map(String::from)
                .collect();
            (exit_code(&o.status), String::from_utf8_lossy(&o.stdout).into_owned(), warns)
        }
        Err(_) => (127, String::new(), vec![]),
    }
}

/// 親（この実行。verify・review・batch・debate）が止められたら、子にも SIGTERM が届くようにする。
/// 子の agy-run はそれを受けて agy を止め、途中までを記録して終わる（孤児として動き続けない）。
/// PDEATHSIG は「子を起こしたスレッド」が終わると届くので、起こしたスレッドで子を待つ呼び出し元だけで使う
pub fn set_parent_death_term(c: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: fork 後・exec 前に prctl と getppid だけを呼ぶ（async-signal-safe）
    let parent = unsafe { libc::getpid() };
    unsafe {
        c.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent {
                // prctl の前に親が既に終わっていた
                libc::raise(libc::SIGTERM);
            }
            Ok(())
        });
    }
}

/// 動いている子（自分自身）の pid。親が die・fail_exit で終わる前に、子が終わるのを待つ
static LIVE: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// 動いている子が全部終わるまで待つ（子は自分の時間切れで終わるので、kill せず孤児にもしない）
pub fn wait_children() {
    loop {
        if LIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub fn exit_code(st: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match st.code() {
        Some(c) => c,
        None => -st.signal().unwrap_or(0),
    }
}

/// 出力の 1 行目の `id: <id>`（Python 版の re.search(r"\bid: (\S+)", 1 行目)）
pub fn first_line_id(stdout: &str) -> Option<String> {
    static RX: OnceLock<Regex> = OnceLock::new();
    let rx = RX.get_or_init(|| Regex::new(r"\bid: (\S+)").expect("regex"));
    let first = stdout.split('\n').next().unwrap_or("");
    let m = rx.captures(first)?;
    let id = m.get(1)?.as_str();
    if is_id(id) {
        Some(id.to_string())
    } else {
        None
    }
}

pub fn read_meta(base: &Path, rid: &str) -> Option<Map<String, Value>> {
    let b = std::fs::read(base.join("runs").join(format!("{}.meta.json", rid))).ok()?;
    match serde_json::from_slice::<Value>(&b).ok()? {
        Value::Object(m) if meta_sane(base, &m) => Some(m),
        Value::Object(_) => {
            crate::util::say_err(&format!("WARN: {} の記録（meta）の場所・コミットがおかしいので使わない", rid));
            None
        }
        _ => None,
    }
}

/// 記録の中身を信用しすぎない：書かせる実行（write）の場所は記録の置き場の中の worktree だけ（書ける場所として箱に入るので）、
/// コミットは 16 進の id だけ（git の引数に入るので）
fn meta_sane(base: &Path, m: &Map<String, Value>) -> bool {
    let commit_ok = match m.get("commit") {
        None | Some(Value::Null) => true,
        Some(Value::String(c)) => (c.len() == 40 || c.len() == 64) && c.bytes().all(|b| b.is_ascii_hexdigit()),
        _ => false,
    };
    let write_ok = m.get("mode").and_then(|v| v.as_str()) != Some("write")
        || (matches!(m.get("usedir"), None | Some(Value::Null))
            && m.get("dir").and_then(|v| v.as_str()).is_some_and(|d| {
                crate::util::realpath(Path::new(d)).starts_with(crate::util::realpath(&base.join("wt")))
            }));
    commit_ok && write_ok
}

pub struct ChildRes {
    pub rc: i32,
    pub stdout: String,
    pub sec: u64,
    pub ok: bool,
    pub rid: Option<String>,
    pub meta: Option<Map<String, Value>>,
    pub text: String,
}

impl ChildRes {
    /// 子を動かせなかったときの結果
    pub fn failed() -> ChildRes {
        ChildRes { rc: 1, stdout: String::new(), sec: 0, ok: false, rid: None, meta: None, text: String::new() }
    }
}

/// 自分自身を read の子として動かし、id・meta・全文を拾う
pub fn child_call(spec: &str, prompt: &str, base: &Path, extra: &[String]) -> ChildRes {
    let mut a: Vec<String> = vec![spec.to_string(), "read".to_string(), prompt.to_string()];
    a.extend(extra.iter().cloned());
    let t0 = Instant::now();
    let (rc, stdout) = run_self(&a);
    let mut res = ChildRes { rc, stdout, sec: t0.elapsed().as_secs(), ok: false, rid: None, meta: None, text: String::new() };
    if let Some(rid) = first_line_id(&res.stdout) {
        res.meta = read_meta(base, &rid);
        if res.meta.is_some() {
            if let Ok(b) = std::fs::read(base.join("runs").join(format!("{}.md", rid))) {
                res.text = String::from_utf8_lossy(&b).into_owned();
            }
        }
        res.rid = Some(rid);
    }
    res.ok = rc == 0 && res.rid.is_some();
    res
}

/// jobs を同時に limit 本まで動かし、結果を jobs と同じ順で返す（ThreadPoolExecutor.map 相当）
pub fn par_map<T: Sync, R: Send>(jobs: &[T], limit: usize, f: &(dyn Fn(&T) -> R + Sync)) -> Vec<Option<R>> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<R>>> = Mutex::new((0..jobs.len()).map(|_| None).collect());
    let workers = limit.max(1).min(jobs.len().max(1));
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= jobs.len() {
                    break;
                }
                let r = f(&jobs[i]);
                out.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
            });
        }
    });
    out.into_inner().unwrap_or_else(|e| e.into_inner())
}
