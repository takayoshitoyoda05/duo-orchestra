//! Claude・Gemini の残り枠の取得・キャッシュ・自動配分判定・台帳（quota.csv）・statusline・route

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::budget::{self, Budget};
use crate::config::cfg;
use crate::util::{die, iso_now, say};

const CACHE_FRESH_SECS: i64 = 120;
/// これより新しいキャッシュなら、取り直しを待たずに使う（取り直しは裏で）
const STALE_OK_SECS: i64 = 900;
const STATUSLINE_STALE_SECS: i64 = 1800; // 30 分
const CLAUDE_MAX_AGE_SECS: i64 = 6 * 3600; // 6 時間
const GEMINI_CACHE_MAX_AGE_SECS: i64 = 6 * 3600; // 取得に失敗したとき使ってよい古さの上限
const CLAUDE_UNLIMITED_GRACE_SECS: i64 = 1800; // 制限つきの保存からこの間は unlimited で上書きしない

/// AGY_CLAUDE_PLAN: Some(true)=ultra・Some(false)=max・None=自動
fn claude_plan() -> Option<bool> {
    match std::env::var("AGY_CLAUDE_PLAN").ok()?.trim().to_ascii_lowercase().as_str() {
        "ultra" => Some(true),
        "max" => Some(false),
        _ => None,
    }
}
const FIVE_HOUR_SECS: f64 = 5.0 * 3600.0;
const WEEKLY_SECS: f64 = 7.0 * 86400.0;
const AGY_USAGE_TIMEOUT_SECS: u64 = 20;

const QUOTA_CSV_HDR: &str = "time,id,model,effort,mode,status,seconds,tokens,concurrent,w_before,w_after,h_before,h_after,in_tok,out_tok,think_tok,cache_tok";
// 13 列目までが従来。in・out・think・cache（--continue では今回の分）は後ろに足した列で、無い古い行も読む

#[derive(Clone, Copy)]
pub struct WindowQuota {
    pub remaining_fraction: f64,
    pub reset_at: i64,
}

#[derive(Clone)]
pub struct SideQuota {
    pub five_hour: Option<WindowQuota>,
    pub weekly: Option<WindowQuota>,
    pub timestamp: i64,
    pub stale_minutes: Option<i64>,
    /// Claude が Ultra（使用量の上限なし）
    pub unlimited: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Claude,
    Gemini,
    Balanced,
}

impl Decision {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Balanced => "balanced",
        }
    }
}

pub struct AutoDecision {
    pub target: Decision,
    pub gemini_exhausted: bool,
    pub claude_exhausted: bool,
    pub reason: String,
    pub claude: Option<SideQuota>,
    pub gemini: Option<SideQuota>,
}

pub fn quota_disabled() -> bool {
    std::env::var_os("AGY_QUOTA").as_deref() == Some(std::ffi::OsStr::new("0"))
}

fn xdg_subdir(env_key: &str, fallback_parts: &[&str]) -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os(env_key) {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("agy-run"));
        }
    }
    let c = cfg();
    if c.home_ok {
        let mut p = c.home.clone();
        for part in fallback_parts {
            p.push(part);
        }
        p.push("agy-run");
        Some(p)
    } else {
        None
    }
}

pub fn cache_dir() -> Option<PathBuf> {
    xdg_subdir("XDG_CACHE_HOME", &[".cache"])
}

pub fn state_dir() -> Option<PathBuf> {
    xdg_subdir("XDG_STATE_HOME", &[".local", "state"])
}

pub fn now_utc_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 数値（UNIX 秒）または ISO 8601 文字列から UNIX 秒を返す
fn parse_reset_ts(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() {
            return Some(f.round() as i64);
        }
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp());
        }
        if let Ok(i) = s.parse::<i64>() {
            return Some(i);
        }
    }
    None
}

fn write_json_atomic(path: &Path, val: &Value) {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let text = match serde_json::to_string(val) {
        Ok(s) => s,
        Err(_) => return,
    };
    if std::fs::write(&tmp, format!("{}\n", text)).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

// ---- Gemini ($AGY_BIN usage --json) ---------------------------------------

pub fn fetch_gemini() -> Option<SideQuota> {
    if quota_disabled() {
        return None;
    }
    // agy usage は 1 回 5 秒・RSS 250MB ほどかかり、呼ぶたびに agy のログが 1 本増える。並列の実行が同時に取りに行かないよう
    // 1 本ずつにし、待っている間にほかが取った結果（待ち始めより後に取ったもの）があればそれを使う
    let t0 = now_utc_secs();
    let _lock = usage_lock();
    if let Some(c) = read_gemini_cache() {
        if c.timestamp > t0 {
            return Some(c);
        }
    }
    fetch_gemini_now()
}

/// usage の取得の排他（state_dir/usage.lock の flock。取れなければ最長 25 秒待って、取れないまま進む）
fn usage_lock() -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let dir = state_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let f = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(dir.join("usage.lock")).ok()?;
    let end = Instant::now() + Duration::from_secs(25);
    loop {
        // SAFETY: 開いたファイルの fd に flock を掛けるだけ
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(f);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn fetch_gemini_now() -> Option<SideQuota> {
    let mut child = Command::new(&cfg().agy_bin)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(AGY_USAGE_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.map(|s| s.success()).unwrap_or(false) {
        return None;
    }
    let v: Value = serde_json::from_slice(&out).ok()?;
    let groups = v
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;
    let gemini_group = groups
        .iter()
        .find(|g| g.get("name").and_then(|n| n.as_str()) == Some("Gemini Models"))?;
    let buckets = gemini_group.get("buckets").and_then(|b| b.as_array())?;

    let mut five_hour = None;
    let mut weekly = None;
    for b in buckets {
        let win = b.get("window").and_then(|w| w.as_str()).unwrap_or("");
        let rem = match b.get("remaining_fraction").and_then(|r| r.as_f64()) {
            Some(r) if r.is_finite() => r.clamp(0.0, 1.0),
            _ => continue,
        };
        let reset_at = match parse_reset_ts(b.get("reset_time")) {
            Some(t) => t,
            None => continue,
        };
        let wq = WindowQuota {
            remaining_fraction: rem,
            reset_at,
        };
        let id = b.get("id").and_then(|w| w.as_str()).unwrap_or("");
        if win == "5h" || win == "five_hour" || id.ends_with("-5h") {
            five_hour = Some(wq);
        } else if win == "weekly" || id.ends_with("-weekly") {
            weekly = Some(wq);
        }
    }
    if five_hour.is_none() && weekly.is_none() {
        return None;
    }
    let now = now_utc_secs();
    let sq = SideQuota {
        five_hour,
        weekly,
        timestamp: now,
        stale_minutes: None,
        unlimited: false,
    };
    if let Some(dir) = cache_dir() {
        let w_to_json = |w: Option<WindowQuota>| -> Value {
            match w {
                Some(q) => json!({ "remaining_fraction": q.remaining_fraction, "reset_at": q.reset_at }),
                None => Value::Null,
            }
        };
        let cached = json!({
            "fetched_at": now,
            "five_hour": w_to_json(five_hour),
            "weekly": w_to_json(weekly),
        });
        write_json_atomic(&dir.join("gemini-usage.json"), &cached);
    }
    Some(sq)
}

fn read_gemini_cache() -> Option<SideQuota> {
    let path = cache_dir()?.join("gemini-usage.json");
    let data = std::fs::read(&path).ok()?;
    let v: Value = serde_json::from_slice(&data).ok()?;
    let fetched_at = v.get("fetched_at").and_then(|x| x.as_i64())?;
    let parse_w = |k: &str| -> Option<WindowQuota> {
        let o = v.get(k)?.as_object()?;
        let rem = o.get("remaining_fraction")?.as_f64()?;
        let reset_at = parse_reset_ts(o.get("reset_at"))?;
        if !rem.is_finite() {
            return None;
        }
        Some(WindowQuota {
            remaining_fraction: rem.clamp(0.0, 1.0),
            reset_at,
        })
    };
    let five_hour = parse_w("five_hour");
    let weekly = parse_w("weekly");
    if five_hour.is_none() && weekly.is_none() {
        return None;
    }
    Some(SideQuota {
        five_hour,
        weekly,
        timestamp: fetched_at,
        stale_minutes: None,
        unlimited: false,
    })
}

pub fn load_gemini(refresh: bool, allow_fetch: bool) -> Option<SideQuota> {
    let now = now_utc_secs();
    let cached = read_gemini_cache();
    if !refresh {
        if let Some(ref c) = cached {
            if now - c.timestamp <= CACHE_FRESH_SECS {
                return Some(c.clone());
            }
            // 少し古い（15 分以内）なら待たずにそれで答え、取り直しは切り離した子に任せる（route が 5 秒待たないように）
            if allow_fetch && !quota_disabled() && now - c.timestamp <= STALE_OK_SECS {
                spawn_refresh_detached();
                let mut c = c.clone();
                c.stale_minutes = Some((now - c.timestamp).max(0) / 60);
                return Some(c);
            }
        }
    }
    if allow_fetch && !quota_disabled() {
        if let Some(fresh) = fetch_gemini() {
            return Some(fresh);
        }
    }
    cached.filter(|c| now - c.timestamp <= GEMINI_CACHE_MAX_AGE_SECS).map(|mut c| {
        let age = (now - c.timestamp).max(0);
        if age > CACHE_FRESH_SECS || refresh {
            c.stale_minutes = Some(age / 60);
        }
        c
    })
}

// ---- Claude (statusline JSON -> claude-limits.json) ----------------------

fn parse_claude_window(obj: Option<&Value>) -> Option<WindowQuota> {
    let m = obj?.as_object()?;
    let used = m.get("used_percentage")?.as_f64()?;
    if !used.is_finite() {
        return None;
    }
    let reset_at = parse_reset_ts(m.get("resets_at"))?;
    Some(WindowQuota {
        remaining_fraction: (1.0 - used / 100.0).clamp(0.0, 1.0),
        reset_at,
    })
}

pub fn save_claude_from_stdin_json(raw: &str) {
    let v: Value = match serde_json::from_str(raw) {
        Ok(x) => x,
        Err(_) => return,
    };
    let rl = match v.get("rate_limits").and_then(|x| x.as_object()) {
        Some(m) => m,
        None => {
            // rate_limits が無い・null（Ultra）: 制限なしを保存する。
            // ただし制限つきの保存が 30 分以内なら、一時的に来なかっただけとみて上書きしない
            if v.is_object() && claude_plan() != Some(false) {
                if let Some(dir) = cache_dir() {
                    let path = dir.join("claude-limits.json");
                    let now = now_utc_secs();
                    let recent_limited = claude_plan() != Some(true)
                        && std::fs::read(&path)
                            .ok()
                            .and_then(|d| serde_json::from_slice::<Value>(&d).ok())
                            .map(|o| {
                                o.get("unlimited").and_then(|x| x.as_bool()) != Some(true)
                                    && o.get("saved_at").and_then(|x| x.as_i64()).map(|t| now - t < CLAUDE_UNLIMITED_GRACE_SECS).unwrap_or(false)
                            })
                            .unwrap_or(false);
                    if !recent_limited {
                        write_json_atomic(&path, &json!({ "unlimited": true, "saved_at": now }));
                    }
                }
            }
            return;
        }
    };
    let five_hour = parse_claude_window(rl.get("five_hour"));
    let weekly = parse_claude_window(rl.get("seven_day"));
    if five_hour.is_none() && weekly.is_none() {
        return;
    }
    let now = now_utc_secs();
    if let Some(dir) = cache_dir() {
        let w_to_json = |w: Option<WindowQuota>| -> Value {
            match w {
                Some(q) => json!({ "remaining_fraction": q.remaining_fraction, "reset_at": q.reset_at }),
                None => Value::Null,
            }
        };
        let obj = json!({
            "saved_at": now,
            "five_hour": w_to_json(five_hour),
            "seven_day": w_to_json(weekly),
        });
        write_json_atomic(&dir.join("claude-limits.json"), &obj);
    }
}

pub fn load_claude() -> Option<SideQuota> {
    let plan = claude_plan();
    if plan == Some(true) {
        return Some(SideQuota { five_hour: None, weekly: None, timestamp: now_utc_secs(), stale_minutes: None, unlimited: true });
    }
    let path = cache_dir()?.join("claude-limits.json");
    let data = std::fs::read(&path).ok()?;
    let v: Value = serde_json::from_slice(&data).ok()?;
    let saved_at = v.get("saved_at").and_then(|x| x.as_i64())?;
    let now = now_utc_secs();
    if now - saved_at > CLAUDE_MAX_AGE_SECS {
        return None;
    }
    if v.get("unlimited").and_then(|x| x.as_bool()) == Some(true) {
        if plan == Some(false) {
            return None;
        }
        return Some(SideQuota { five_hour: None, weekly: None, timestamp: saved_at, stale_minutes: None, unlimited: true });
    }
    let parse_w = |k: &str| -> Option<WindowQuota> {
        let o = v.get(k)?.as_object()?;
        let rem = o.get("remaining_fraction")?.as_f64()?;
        let reset_at = parse_reset_ts(o.get("reset_at"))?;
        if !rem.is_finite() {
            return None;
        }
        Some(WindowQuota {
            remaining_fraction: rem.clamp(0.0, 1.0),
            reset_at,
        })
    };
    let five_hour = parse_w("five_hour");
    let weekly = parse_w("seven_day");
    if five_hour.is_none() && weekly.is_none() {
        return None;
    }
    Some(SideQuota {
        five_hour,
        weekly,
        timestamp: saved_at,
        stale_minutes: None,
        unlimited: false,
    })
}

// ---- 判定 (auto) ---------------------------------------------------------

fn window_slack(w: WindowQuota, now: i64, window_secs: f64) -> f64 {
    let f = ((w.reset_at - now) as f64 / window_secs).clamp(0.02, 1.0);
    w.remaining_fraction / f
}

fn side_exhausted(sq: Option<&SideQuota>) -> bool {
    let Some(s) = sq else {
        return false;
    };
    if s.unlimited {
        return false;
    }
    let h_exh = s.five_hour.map(|w| w.remaining_fraction < 0.10).unwrap_or(false);
    let w_exh = s.weekly.map(|w| w.remaining_fraction < 0.05).unwrap_or(false);
    h_exh || w_exh
}

pub fn side_slack(sq: Option<&SideQuota>, now: i64) -> f64 {
    let Some(s) = sq else {
        return 1.0;
    };
    // Ultra（制限なし）でも Claude を安く見積もらない（ユーザーは両方の節約を望む）。どちらにも寄せない 1.0
    if s.unlimited {
        return 1.0;
    }
    let s_w = s.weekly.map(|w| window_slack(w, now, WEEKLY_SECS));
    let s_h = s.five_hour.map(|w| window_slack(w, now, FIVE_HOUR_SECS));
    match (s_w, s_h, s.five_hour) {
        (Some(sw), Some(sh), Some(fh)) if fh.remaining_fraction < 0.5 => sw.min(sh),
        (Some(sw), _, _) => sw,
        (None, Some(sh), _) => sh,
        (None, None, _) => 1.0,
    }
}

fn format_remaining_time(reset_at: i64, now: i64) -> String {
    let secs = (reset_at - now).max(0) as f64;
    if secs >= 86400.0 {
        format!("あと {:.1} 日", secs / 86400.0)
    } else if secs >= 3600.0 {
        format!("あと {:.1} 時間", secs / 3600.0)
    } else {
        format!("あと {} 分", (secs / 60.0).round() as i64)
    }
}

fn format_side_reason(name: &str, sq: Option<&SideQuota>, s_val: f64, now: i64, detailed: bool) -> String {
    let Some(sq) = sq else {
        return format!("{} 不明", name);
    };
    if sq.unlimited {
        return format!("{} 制限なし", name);
    }
    let stale_suffix = match sq.stale_minutes {
        Some(m) => format!("・{} 分前", m),
        None => String::new(),
    };
    if !detailed && sq.stale_minutes.is_none() {
        return format!("{} ゆとり {:.2}", name, s_val);
    }
    // どちらの窓を主に表示するか（5h が枠切れ、または 5h < 50% かつ 5h の方が厳しいとき 5h、それ以外は週）
    let h_exh = sq.five_hour.map(|w| w.remaining_fraction < 0.10).unwrap_or(false);
    let w_exh = sq.weekly.map(|w| w.remaining_fraction < 0.05).unwrap_or(false);
    let use_5h = match (sq.weekly, sq.five_hour) {
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (Some(wk), Some(fh)) => {
            if h_exh && !w_exh {
                true
            } else if w_exh {
                false
            } else {
                let sw = window_slack(wk, now, WEEKLY_SECS);
                let sh = window_slack(fh, now, FIVE_HOUR_SECS);
                fh.remaining_fraction < 0.5 && sh < sw
            }
        }
        (None, None) => return format!("{} 不明", name),
    };
    if use_5h {
        if let Some(fh) = sq.five_hour {
            let pct = (fh.remaining_fraction * 100.0).round() as i64;
            let rem_t = format_remaining_time(fh.reset_at, now);
            return format!("{} 5h 残り {}%・{}（ゆとり {:.2}{}）", name, pct, rem_t, s_val, stale_suffix);
        }
    }
    if let Some(wk) = sq.weekly {
        let pct = (wk.remaining_fraction * 100.0).round() as i64;
        let rem_t = format_remaining_time(wk.reset_at, now);
        return format!("{} 週 残り {}%・{}（ゆとり {:.2}{}）", name, pct, rem_t, s_val, stale_suffix);
    }
    format!("{} ゆとり {:.2}", name, s_val)
}

pub fn decide_at(now: i64, claude: Option<SideQuota>, gemini: Option<SideQuota>) -> AutoDecision {
    let c_exh = side_exhausted(claude.as_ref());
    let g_exh = side_exhausted(gemini.as_ref());
    let s_c = side_slack(claude.as_ref(), now);
    let s_g = side_slack(gemini.as_ref(), now);

    let (target, gemini_exhausted, claude_exhausted) = if g_exh && c_exh {
        // 両方枠切れ：どちらも枠切れとして返す（route は Claude の候補に「枠が戻るまで待つ」を添え、外部の単位は Gemini に配らない）
        (Decision::Balanced, true, true)
    } else if g_exh && !c_exh {
        (Decision::Gemini, true, false)
    } else if c_exh && !g_exh {
        (Decision::Claude, false, true)
    } else if s_g >= 1.5 && s_g >= 1.5 * s_c {
        (Decision::Claude, false, false)
    } else if s_c >= 1.5 && s_c >= 1.5 * s_g {
        (Decision::Gemini, false, false)
    } else if s_c < 1.0 && s_c < 0.8 * s_g {
        (Decision::Claude, false, false)
    } else if s_g < 1.0 && s_g < 0.8 * s_c {
        (Decision::Gemini, false, false)
    } else {
        (Decision::Balanced, false, false)
    };

    let c_detailed = s_c < s_g || c_exh || target == Decision::Claude;
    let g_detailed = s_g < s_c || g_exh || target == Decision::Gemini || gemini.as_ref().and_then(|g| g.stale_minutes).is_some();
    let c_part = format_side_reason("Claude", claude.as_ref(), s_c, now, c_detailed);
    let g_part = format_side_reason("Gemini", gemini.as_ref(), s_g, now, g_detailed);
    let reason = format!("{}、{}", c_part, g_part);

    AutoDecision {
        target,
        gemini_exhausted,
        claude_exhausted,
        reason,
        claude,
        gemini,
    }
}

pub fn evaluate_auto(refresh: bool, allow_fetch: bool) -> AutoDecision {
    let claude = load_claude();
    let gemini = load_gemini(refresh, allow_fetch);
    decide_at(now_utc_secs(), claude, gemini)
}

// ---- statusline ----------------------------------------------------------

fn fmt_used_pct(w: Option<WindowQuota>) -> String {
    match w {
        Some(q) => format!("{}%", ((1.0 - q.remaining_fraction) * 100.0).round() as i64),
        None => "?".to_string(),
    }
}

/// ステータスライン用：使った割合と、戻るまでの時間（例「38%（5.2日）」「4%（2.1時間）」「60%（35分）」）
fn fmt_used_reset(w: Option<WindowQuota>, now: i64) -> String {
    match w {
        Some(q) if q.reset_at > now => {
            // 「1日5時間」「3時間20分」「35分」。上の単位 2 つまで
            let mins = ((q.reset_at - now) + 59) / 60;
            let (d, h, m) = (mins / 1440, mins % 1440 / 60, mins % 60);
            let left = if d > 0 {
                if h > 0 { format!("{}日{}時間", d, h) } else { format!("{}日", d) }
            } else if h > 0 {
                if m > 0 { format!("{}時間{}分", h, m) } else { format!("{}時間", h) }
            } else {
                format!("{}分", m)
            };
            format!("{}（{}）", fmt_used_pct(w), left)
        }
        _ => fmt_used_pct(w),
    }
}

pub fn do_statusline() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    if !input.trim().is_empty() {
        save_claude_from_stdin_json(&input);
    }

    let now = now_utc_secs();
    let claude = load_claude();
    // statusline は agy を絶対に呼ばない（キャッシュだけ読む）
    let gemini = read_gemini_cache();

    let c_str = match claude {
        Some(ref c) if c.unlimited => "Claude 制限なし".to_string(),
        Some(ref c) => format!("Claude 5h {}・週 {}", fmt_used_reset(c.five_hour, now), fmt_used_reset(c.weekly, now)),
        None => "Claude 5h ?・週 ?".to_string(),
    };
    let g_str = match gemini {
        Some(ref g) => {
            let stale = if now - g.timestamp > STATUSLINE_STALE_SECS { "(古)" } else { "" };
            format!("Gemini 5h {}・週 {}{}", fmt_used_reset(g.five_hour, now), fmt_used_reset(g.weekly, now), stale)
        }
        None => "Gemini 5h ?・週 ?".to_string(),
    };

    let (b, _) = budget::resolve();
    // 「gemini」だけだと向きが分からないので、どちらに多く振るか（どちらを節約するか）で書く
    let lean = |n: &str| match n {
        "claude" => "Gemini優先（Claude節約）",
        "gemini" => "Claude優先（Gemini節約）",
        _ => "均等",
    };
    let alloc_str = if b == Budget::Auto {
        let dec = decide_at(now, claude, gemini);
        format!("配分 自動:{}", lean(dec.target.name()))
    } else {
        format!("配分 手動:{}", lean(b.name()))
    };

    say(&format!("{} │ {} │ {}", c_str, g_str, alloc_str));
    0
}

// ---- 台帳 (quota.csv & active/<pid>) -------------------------------------

pub struct ActiveGuard {
    path: Option<PathBuf>,
}

impl ActiveGuard {
    pub fn acquire() -> Self {
        if quota_disabled() {
            return Self { path: None };
        }
        let Some(dir) = state_dir().map(|d| d.join("active")) else {
            return Self { path: None };
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return Self { path: None };
        }
        let p = dir.join(std::process::id().to_string());
        if std::fs::write(&p, format!("{}\n", std::process::id())).is_ok() {
            Self { path: Some(p) }
        } else {
            Self { path: None }
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) はシグナルを送らず存在確認だけを行う
    let r = unsafe { libc::kill(pid, 0) };
    if r == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn count_concurrent() -> usize {
    let Some(dir) = state_dir().map(|d| d.join("active")) else {
        return 0;
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let self_pid = std::process::id() as i32;
    let mut n = 0;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_string_lossy().trim().parse::<i32>().ok() else {
            continue;
        };
        if pid != self_pid && pid_alive(pid) {
            n += 1;
        }
    }
    n
}

pub enum BeforeQuota {
    Ready(String, String),
    Pending(std::thread::JoinHandle<Option<SideQuota>>),
}

impl BeforeQuota {
    pub fn finish(self) -> (String, String) {
        match self {
            BeforeQuota::Ready(w, h) => (w, h),
            // 取得がまだ終わっていなければ待たない（短い実行を遅らせない）。その回の台帳の「前」は空になる
            BeforeQuota::Pending(jh) if !jh.is_finished() => (String::new(), String::new()),
            BeforeQuota::Pending(jh) => match jh.join() {
                Ok(Some(s)) => (
                    s.weekly.map(|w| format!("{:.6}", w.remaining_fraction)).unwrap_or_default(),
                    s.five_hour.map(|w| format!("{:.6}", w.remaining_fraction)).unwrap_or_default(),
                ),
                _ => (String::new(), String::new()),
            },
        }
    }
}

pub fn before_quota_for_run() -> BeforeQuota {
    if quota_disabled() {
        return BeforeQuota::Ready(String::new(), String::new());
    }
    let now = now_utc_secs();
    match read_gemini_cache() {
        Some(c) if now - c.timestamp <= CACHE_FRESH_SECS => BeforeQuota::Ready(
            c.weekly.map(|w| format!("{:.6}", w.remaining_fraction)).unwrap_or_default(),
            c.five_hour.map(|w| format!("{:.6}", w.remaining_fraction)).unwrap_or_default(),
        ),
        _ => BeforeQuota::Pending(std::thread::spawn(fetch_gemini)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_record_detached(
    rid: &str,
    model: &str,
    effort: &str,
    mode: &str,
    status: &str,
    seconds: u64,
    tokens: i64,
    w_before: &str,
    h_before: &str,
    concurrent: usize,
    tok4: &[String; 4],
) {
    if quota_disabled() {
        return;
    }
    let exe = if Path::new("/proc/self/exe").exists() {
        PathBuf::from("/proc/self/exe")
    } else if let Ok(p) = std::env::current_exe() {
        p
    } else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.args([
        "quota",
        "--record",
        rid,
        model,
        effort,
        mode,
        status,
        &seconds.to_string(),
        &tokens.to_string(),
        w_before,
        h_before,
        &concurrent.to_string(),
        &tok4[0],
        &tok4[1],
        &tok4[2],
        &tok4[3],
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    // SAFETY: setsid() で親から切り離す
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

/// キャッシュの取り直しを、切り離した子（agy-run quota --refresh）にさせる。出力は捨てる
fn spawn_refresh_detached() {
    let exe = if Path::new("/proc/self/exe").exists() { PathBuf::from("/proc/self/exe") } else if let Ok(p) = std::env::current_exe() { p } else { return };
    let mut cmd = Command::new(exe);
    cmd.args(["quota", "--refresh"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid() で親から切り離す
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

fn quota_csv_path() -> Option<PathBuf> {
    state_dir().map(|d| d.join("quota.csv"))
}

fn do_record(args: &[String]) -> i32 {
    // 10 個（古い呼び方）または 14 個（in・out・think・cache が付く）
    if args.len() != 10 && args.len() != 14 {
        return 2;
    }
    if quota_disabled() {
        return 0;
    }
    let rid = &args[0];
    let model = &args[1];
    let effort = &args[2];
    let mode = &args[3];
    let status = &args[4];
    let seconds = &args[5];
    let tokens = &args[6];
    let w_before = &args[7];
    let h_before = &args[8];
    let concurrent = &args[9];
    let tok4: Vec<String> = (10..14).map(|i| args.get(i).cloned().unwrap_or_default()).collect();

    // 同時に動いていた実行がある行は、差分が自分のぶんだけにならないので統計で捨てる。取り直しの費用をかけない
    let after = if concurrent.trim() == "0" { fetch_gemini() } else { None };
    let w_after = after
        .as_ref()
        .and_then(|s| s.weekly)
        .map(|w| format!("{:.6}", w.remaining_fraction))
        .unwrap_or_default();
    let h_after = after
        .as_ref()
        .and_then(|s| s.five_hour)
        .map(|w| format!("{:.6}", w.remaining_fraction))
        .unwrap_or_default();

    let Some(path) = quota_csv_path() else {
        return 0;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let need_hdr = !path.exists() || std::fs::metadata(&path).map(|m| m.len() == 0).unwrap_or(true);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        if need_hdr {
            let _ = writeln!(f, "{}", QUOTA_CSV_HDR);
        }
        let row = [
            iso_now(),
            rid.clone(),
            model.clone(),
            effort.clone(),
            mode.clone(),
            status.clone(),
            seconds.clone(),
            tokens.clone(),
            concurrent.clone(),
            w_before.clone(),
            w_after,
            h_before.clone(),
            h_after,
        ];
        let row: Vec<String> = row.into_iter().chain(tok4).collect();
        let _ = writeln!(f, "{}", row.join(","));
    }
    0
}

pub struct LedgerStat {
    pub count: usize,
    pub h_pct_med: f64,
    pub w_pct_med: f64,
    pub sec_med: f64,
}

pub fn median(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = vals.len();
    if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) / 2.0
    }
}

pub fn read_ledger_stats() -> BTreeMap<(String, String, String), LedgerStat> {
    let mut out = BTreeMap::new();
    let Some(path) = quota_csv_path() else {
        return out;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return out;
    };
    let mut groups: BTreeMap<(String, String, String), (Vec<f64>, Vec<f64>, Vec<f64>)> = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        if idx == 0 && line.starts_with("time,") {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 13 {
            continue;
        }
        let conc: i64 = match cols[8].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if conc != 0 {
            continue;
        }
        let (Ok(wb), Ok(wa), Ok(hb), Ok(ha)) = (
            cols[9].trim().parse::<f64>(),
            cols[10].trim().parse::<f64>(),
            cols[11].trim().parse::<f64>(),
            cols[12].trim().parse::<f64>(),
        ) else {
            continue;
        };
        if wb < wa || hb < ha {
            continue;
        }
        let sec: f64 = cols[6].trim().parse().unwrap_or(0.0);
        let key = (cols[2].trim().to_string(), cols[3].trim().to_string(), cols[4].trim().to_string());
        let entry = groups.entry(key).or_insert_with(|| (Vec::new(), Vec::new(), Vec::new()));
        entry.0.push((hb - ha) * 100.0);
        entry.1.push((wb - wa) * 100.0);
        entry.2.push(sec);
    }
    for (k, (mut hs, mut ws, mut secs)) in groups {
        let count = hs.len();
        out.insert(
            k,
            LedgerStat {
                count,
                h_pct_med: median(&mut hs),
                w_pct_med: median(&mut ws),
                sec_med: median(&mut secs),
            },
        );
    }
    out
}

// ---- quota サブコマンド --------------------------------------------------

fn print_side_windows(label: &str, sq: Option<&SideQuota>, now: i64) {
    let Some(sq) = sq else {
        say(&format!("{}: 不明", label));
        return;
    };
    let stale = sq
        .stale_minutes
        .map(|m| format!("（キャッシュ {} 分前）", m))
        .unwrap_or_default();
    if sq.unlimited {
        say(&format!("{}: 制限なし", label));
        return;
    }
    say(&format!("{}{}:", label, stale));
    if let Some(fh) = sq.five_hour {
        let pct = (fh.remaining_fraction * 100.0).round() as i64;
        let rem_t = format_remaining_time(fh.reset_at, now);
        let s = window_slack(fh, now, FIVE_HOUR_SECS);
        say(&format!("  5h: 残り {}%・{}・ゆとり {:.2}", pct, rem_t, s));
    } else {
        say("  5h: 不明");
    }
    if let Some(wk) = sq.weekly {
        let pct = (wk.remaining_fraction * 100.0).round() as i64;
        let rem_t = format_remaining_time(wk.reset_at, now);
        let s = window_slack(wk, now, WEEKLY_SECS);
        say(&format!("  週: 残り {}%・{}・ゆとり {:.2}", pct, rem_t, s));
    } else {
        say("  週: 不明");
    }
}

pub fn do_quota(args: &[String]) -> i32 {
    if args.first().map(|s| s.as_str()) == Some("--record") {
        return do_record(&args[1..]);
    }
    let mut refresh = false;
    for a in args {
        if a == "--refresh" {
            refresh = true;
        } else {
            die("ERROR: 使い方: agy-run.sh quota [--refresh]", 2);
        }
    }
    let now = now_utc_secs();
    let dec = evaluate_auto(refresh, true);
    print_side_windows("Claude", dec.claude.as_ref(), now);
    print_side_windows("Gemini", dec.gemini.as_ref(), now);
    say(&format!("判定: {}（{}）", dec.target.name(), dec.reason));

    say("");
    say("Gemini 1 回あたり（concurrent=0 の記録の中央値）:");
    let stats = read_ledger_stats();
    if stats.is_empty() {
        say("（記録なし）");
    } else {
        say("model:effort:mode\t回数\t5h枠%\t週%\t秒");
        for ((m, e, md), st) in &stats {
            say(&format!(
                "{}:{}:{}\t{}\t{:.1}%\t{:.1}%\t{:.0}",
                m, e, md, st.count, st.h_pct_med, st.w_pct_med, st.sec_med
            ));
        }
    }
    0
}

