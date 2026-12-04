//! agy の実行・途中経過・結果の読み取り・会話の写し

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::config::is_id;
use crate::util::pyfmt;

/// [名前](file:///<d>/a/b.py#L10) → a/b.py:10。残った file:///<d>/ と <d>/ も相対に（読む側のトークンを減らす）
pub fn shorten_paths(text: &str, d: &Path) -> String {
    let ds = d.to_string_lossy();
    let pre = regex::escape(&format!("{}/", ds.trim_end_matches('/')));
    let link = Regex::new(&format!(r"\[([^\]]*)\]\(file://{}([^)#\s]*)(?:#L(\d+)(?:-L?\d+)?)?\)", pre));
    let tail = Regex::new(&format!(r"(?:file://)?{}", pre));
    let (link, tail) = match (link, tail) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return text.to_string(),
    };
    let t = link.replace_all(text, |c: &regex::Captures| {
        let label = c.get(1).map_or("", |m| m.as_str());
        let path = c.get(2).map_or("", |m| m.as_str());
        let reff = match c.get(3) {
            Some(l) if !l.as_str().is_empty() => format!("{}:{}", path, l.as_str()),
            _ => path.to_string(),
        };
        let lab = label.trim_matches('`');
        let base = path.rsplit('/').next().unwrap_or(path);
        if lab == path || lab == base || lab == reff {
            reff
        } else {
            format!("{}（{}）", label, reff)
        }
    });
    tail.replace_all(&t, "").into_owned()
}

fn obj<'a>(v: Option<&'a Value>) -> Option<&'a serde_json::Map<String, Value>> {
    v.and_then(|x| x.as_object())
}

fn progress_line(e: &serde_json::Map<String, Value>, t0: Instant) -> Option<String> {
    let u = obj(e.get("step_update"))?;
    if u.get("state").and_then(|x| x.as_str()) != Some("DONE") {
        return None;
    }
    let t = format!("{:>4}s", t0.elapsed().as_secs());
    match u.get("step_type").and_then(|x| x.as_str()) {
        Some("tool") => {
            let p = obj(obj(u.get("tool_info")).and_then(|ti| ti.get("parameters")));
            let mut arg = String::new();
            if let Some(p) = p {
                match p.get("CommandLine").and_then(|x| x.as_str()) {
                    Some(c) if !c.is_empty() => arg = c.to_string(),
                    _ => {
                        if let Some(v) = p.values().find_map(|v| v.as_str()) {
                            arg = v.to_string();
                        }
                    }
                }
            }
            let a: String = arg.chars().take(120).collect::<String>().replace('\n', " ");
            let name = match u.get("tool_name") {
                Some(Value::String(n)) => n.clone(),
                None => "tool".to_string(),
                v => pyfmt(v),
            };
            Some(format!("{} {} {}", t, name, a))
        }
        Some("agent_response") => {
            let us = obj(u.get("usage"));
            let g = |k: &str| match us.and_then(|m| m.get(k)) {
                Some(v) => pyfmt(Some(v)),
                None => "?".to_string(),
            };
            Some(format!("{} 応答 (out {} / think {})", t, g("output_tokens"), g("thinking_tokens")))
        }
        _ => None,
    }
}

/// 子が（回収はされていなくても）もう終わっているか。wait 済みで見えないときも終わったとみなす
fn child_exited(pid: i32) -> bool {
    // SAFETY: siginfo_t は 0 初期化。WNOWAIT なので回収はしない
    unsafe {
        let mut si: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(libc::P_PID, pid as libc::id_t, &mut si, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        if r != 0 {
            return true; // ECHILD: 回収済み
        }
        si.si_pid() != 0
    }
}

/// 受けたシグナル（0 = 受けていない）。ハンドラは番号を書くだけ（async-signal-safe）。止める処理は見張りのスレッドがする
static SIG: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(n: libc::c_int) {
    SIG.store(n, Ordering::SeqCst);
}

/// SIGTERM・SIGINT・SIGHUP を「受けた印を付ける」だけにする。SA_RESTART は付けない
pub fn install_signals() {
    for sg in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: 0 初期化した sigaction に、番号を書くだけのハンドラを入れる
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(sg, &sa, std::ptr::null_mut());
        }
    }
}

/// シグナルの扱いを元（既定）に戻す
pub fn restore_signals() {
    for sg in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: 既定の扱いに戻すだけ
        unsafe {
            libc::signal(sg, libc::SIG_DFL);
        }
    }
}

/// 受けたシグナルの番号（受けていなければ 0）
pub fn killed_sig() -> i32 {
    SIG.load(Ordering::SeqCst)
}

pub struct AgyRun {
    pub status: String,
    pub result: Option<Value>,
    pub partial: String,
    pub seen_cid: Option<String>,
    /// 出力が増えなかった最長の秒数（正常に終わった実行でも出す。閾値の見直し用）
    pub max_silence: u64,
}

/// agy を動かし、生の出力と途中経過を書く。stderr は stdout に混ぜる（Python 版と同じ）
/// on_start: agy を起動できた直後に 1 度呼ぶ（呼び出し側が「ここから先は残す」と決める）。
/// 起動できなかった（記録ファイルを作れない・spawn 失敗）ときは呼ばずに Err を返す
/// on_cid: 会話の id を初めて見たときに 1 度呼ぶ（強制終了のあとでも --continue できるよう、meta に控えるため）
/// stall: 出力がこの秒数続けて増えなければ止めて status "stalled" にする（0 以下で無効）
/// シグナル（install_signals 済みのとき）を受けたら、agy をプロセスグループごと止めて status "killed" で返す
pub fn run_agy(
    cmd: &[OsString],
    cwd: &Path,
    raw: &Path,
    prog: &Path,
    timeout: i64,
    stall: i64,
    on_start: &dyn Fn(),
    on_cid: &dyn Fn(&str),
) -> Result<AgyRun, String> {
    let mut seen_cid: Option<String> = None;
    let mut result: Option<Value> = None;
    let mut partial: Vec<String> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    let t0 = Instant::now();

    // 記録ファイルは agy を起こす前に作る（作れなければ起動しない）
    let mut fr = File::create(raw).map_err(|e| format!("{}: {}", raw.display(), e))?;
    let mut fp = File::create(prog).map_err(|e| format!("{}: {}", prog.display(), e))?;
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 は 2 つの fd を書き込む。O_CLOEXEC：別スレッドが同時に起こす子（agy usage 等）に書き口が漏れると、
    // その子が終わるまで読み口が EOF にならず待たされる（子の stdout・stderr へは Stdio が dup2 するので影響しない）
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe を作れない: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: pipe が返した fd を、それぞれ 1 度だけ所有する
    let (rfile, wfile) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    let wfile2 = wfile.try_clone().map_err(|e| e.to_string())?;
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(cwd).stdout(Stdio::from(wfile)).stderr(Stdio::from(wfile2));
    if cmd[0] == "bwrap" {
        crate::sandbox::box_env(&mut c, true);
    }
    // SAFETY: setsid と prctl だけを呼ぶ。PDEATHSIG：agy-run が SIGKILL 等で消えたら agy も道連れにする（孤児にしない）
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = c.spawn().map_err(|e| format!("{}: {}", String::from_utf8_lossy(cmd[0].as_bytes()), e))?;
    drop(c); // 親の側の書き込み口を閉じる（EOF が届くように）
    on_start();
    let pid = child.id() as i32;

    // 状態は 1 つの Mutex で決める: 0 = 動いている / 1 = 正常に終わったと確認した / 2 = 時間切れで止めた / 3 = 出力が止まったので止めた
    let state = Arc::new(Mutex::new(0u8));
    let (tx, rx) = mpsc::channel::<()>();
    if timeout > 0 {
        let st = state.clone();
        std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(timeout as u64)) {
                {
                    let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                    if *g != 0 || child_exited(pid) {
                        return; // もう終わっている（終了を確認済み・または wait 済み）。何もしない
                    }
                    *g = 2;
                }
                // SAFETY: プロセスグループへのシグナル。既に無ければ ESRCH で何も起きない
                unsafe {
                    libc::killpg(pid, libc::SIGTERM);
                }
                std::thread::sleep(Duration::from_secs(5));
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
        });
    }

    // 出力が最後に増えた時刻（t0 からのミリ秒）。読み取りのループが書き、無出力の見張りが読む
    let last_out = Arc::new(AtomicU64::new(0));
    let stall_stop = Arc::new(AtomicBool::new(false));
    if stall > 0 {
        let st = state.clone();
        let last_out = last_out.clone();
        let stop = stall_stop.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let silent = (t0.elapsed().as_millis() as u64).saturating_sub(last_out.load(Ordering::SeqCst));
            if silent < stall as u64 * 1000 {
                continue;
            }
            {
                let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                if *g != 0 || child_exited(pid) {
                    return; // もう終わっている・別の理由で止めた
                }
                *g = 3;
            }
            // SAFETY: プロセスグループへのシグナル。既に無ければ ESRCH で何も起きない
            unsafe {
                libc::killpg(pid, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_secs(5));
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            return;
        });
    }

    // シグナルの見張り：受けたら agy のグループを止める（TERM、5 秒待って KILL）
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let stop = stop.clone();
        std::thread::spawn(move || loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if SIG.load(Ordering::SeqCst) != 0 {
                // SAFETY: プロセスグループへのシグナル。既に無ければ ESRCH で何も起きない
                unsafe {
                    libc::killpg(pid, libc::SIGTERM);
                }
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(100));
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                }
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        })
    };

    let mut max_silence_ms: u64 = 0;
    let body = (|| -> Result<(), String> {
        let mut rd = BufReader::new(rfile);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
            let now = t0.elapsed().as_millis() as u64;
            max_silence_ms = max_silence_ms.max(now.saturating_sub(last_out.swap(now, Ordering::SeqCst)));
            let line = String::from_utf8_lossy(&buf).into_owned();
            fr.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            fr.flush().map_err(|e| e.to_string())?;
            let e = match serde_json::from_str::<Value>(&line) {
                Ok(v) => v,
                Err(_) => {
                    if !line.trim().is_empty() {
                        other.push(line.trim_end_matches('\n').to_string());
                    }
                    continue;
                }
            };
            let e = match e {
                Value::Object(m) => m,
                _ => continue,
            };
            let su = obj(e.get("step_update"));
            for cv in [e.get("conversation_id"), su.and_then(|u| u.get("conversation_id"))] {
                if let Some(Value::String(x)) = cv {
                    if is_id(x) && seen_cid.is_none() {
                        seen_cid = Some(x.clone());
                        on_cid(x);
                    }
                }
            }
            if e.get("event").and_then(|x| x.as_str()) == Some("result") {
                result = Some(e.get("result").cloned().unwrap_or(Value::Null));
            } else if e.contains_key("response") {
                // --output-format json の形にも対応
                result = Some(Value::Object(e.clone()));
            }
            if let Some(u) = su {
                if u.get("step_type").and_then(|x| x.as_str()) == Some("agent_response") {
                    if let Some(Value::String(td)) = u.get("text_delta") {
                        if !td.is_empty() {
                            partial.push(td.clone());
                        }
                    }
                }
            }
            if let Some(pl) = progress_line(&e, t0) {
                fp.write_all(pl.as_bytes()).map_err(|e| e.to_string())?;
                fp.write_all(b"\n").map_err(|e| e.to_string())?;
                fp.flush().map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    })();
    stall_stop.store(true, Ordering::SeqCst);
    if let Err(e) = body {
        stop.store(true, Ordering::SeqCst);
        // SAFETY: 失敗したらプロセスグループごと止める
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let _ = child.wait();
        return Err(e);
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    stop.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    if let Some(ms) = std::env::var("AGY_TEST_WAIT_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms)); // テスト用: wait のあとでタイマーが発火する隙間を作る
    }
    // 終了を確認した時点で勝ち。このあとタイマーが発火しても何もしない
    let fin = {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        if *g == 0 {
            *g = 1;
        }
        *g
    };
    drop(tx); // タイマーを止める
    // 最後の出力から終わりまでの黙りも数える（止められた実行ではここが最長になる）
    let end = t0.elapsed().as_millis() as u64;
    max_silence_ms = max_silence_ms.max(end.saturating_sub(last_out.load(Ordering::SeqCst)));
    let status = if fin == 2 {
        "timeout"
    } else if fin == 3 {
        "stalled"
    } else if !st.success() {
        if killed_sig() != 0 {
            "killed"
        } else {
            "fail"
        }
    } else {
        "ok"
    };
    let text = if !partial.is_empty() {
        partial.concat()
    } else if !other.is_empty() {
        other.join("\n") + "\n"
    } else {
        "（応答が届く前に終わった）\n".to_string()
    };
    Ok(AgyRun { status: status.to_string(), result, partial: text, seen_cid, max_silence: max_silence_ms / 1000 })
}

/// 箱の中の会話の写しを控える（箱の中でしか読み込まない。本物の ~/.gemini には入れない）。
/// 箱の中の agy が差し替えうるので、リンクは辿らず、開いた fd が普通のファイルのときだけ読む
pub fn save_conversation(state: Option<&Path>, cid: Option<&str>, base: &Path) -> bool {
    let (state, cid) = match (state, cid) {
        (Some(s), Some(c)) if is_id(c) => (s, c),
        _ => return false,
    };
    let dpath = match std::ffi::CString::new(state.join("conversations").as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return false,
    };
    // SAFETY: 有効な C 文字列を渡す。得た fd は下で必ず閉じる
    let dfd = unsafe { libc::open(dpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) };
    if dfd < 0 {
        return false;
    }
    let ok = (|| -> Option<()> {
        let name = std::ffi::CString::new(format!("{}.db", cid)).ok()?;
        // SAFETY: dfd は開いたディレクトリ。リンクは辿らない
        let fd = unsafe {
            libc::openat(dfd, name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: openat が返した fd を所有する
        let mut f = unsafe { File::from_raw_fd(fd) };
        if !f.metadata().ok()?.file_type().is_file() {
            return None;
        }
        let dst = base.join("conv").join(format!("{}.db", cid));
        std::fs::create_dir_all(dst.parent()?).ok()?;
        let tmp = dst.with_file_name(format!("{}.db.tmp{}", cid, std::process::id()));
        let r = (|| -> std::io::Result<()> {
            let mut o = File::create(&tmp)?;
            std::io::copy(&mut f, &mut o)?;
            std::fs::rename(&tmp, &dst)
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        Some(())
    })()
    .is_some();
    // SAFETY: 上で開いた dfd を閉じる
    unsafe {
        libc::close(dfd);
    }
    ok
}
