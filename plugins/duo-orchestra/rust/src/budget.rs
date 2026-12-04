//! どちらの枠（Claude / Gemini）を節約するかの配分設定（budget）

use std::path::PathBuf;

use crate::config::cfg;
use crate::util::{die, os_err, s, say};

pub const ERR_MSG: &str = "ERROR: budget は auto|claude|gemini|balanced";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    Auto,
    Claude,
    Gemini,
    Balanced,
}

impl Budget {
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "auto" => Some(Self::Auto),
            "claude" => Some(Self::Claude),
            "gemini" => Some(Self::Gemini),
            "balanced" => Some(Self::Balanced),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Balanced => "balanced",
        }
    }

    pub fn meaning(self) -> &'static str {
        match self {
            Self::Auto => "残り枠と戻るまでの時間から自動で決める",
            Self::Claude => "Claude の枠を節約し Gemini に寄せる",
            Self::Gemini => "Gemini の枠を節約し Claude（Sonnet）に寄せる",
            Self::Balanced => "速さと品質で選ぶ",
        }
    }
}

/// auto の判定結果の読める名前（短い形と、補足）。budget・stats・route で共通に使う
pub fn target_label(d: crate::quota::Decision) -> (&'static str, &'static str) {
    match d.name() {
        "claude" => ("Claude の枠を節約", "Gemini に多めに振る"),
        "gemini" => ("Gemini の枠を節約", "Claude に多めに振る"),
        _ => ("均等", "速さと品質で選ぶ"),
    }
}

/// 設定ファイルのパス（$XDG_CONFIG_HOME/agy-run/budget、無ければ ~/.config/agy-run/budget）
fn config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("agy-run").join("budget"));
        }
    }
    let c = cfg();
    if c.home_ok {
        Some(c.home.join(".config").join("agy-run").join("budget"))
    } else {
        None
    }
}

/// resolve と同じ順で読むが、不正・読めないときは None（警告だけの用途で止めないため）
fn try_resolve() -> Option<Budget> {
    if let Some(v) = std::env::var_os("AGY_BUDGET") {
        let vs = v.to_string_lossy();
        if !vs.is_empty() {
            return Budget::parse(vs.trim());
        }
    }
    if let Some(path) = config_path() {
        match std::fs::read_to_string(&path) {
            Ok(content) => return Budget::parse(content.trim()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(Budget::Auto)
}

/// 今の配分と、どこから決まったかを返す（AGY_BUDGET / 設定ファイルのパス / 既定）
pub fn resolve() -> (Budget, String) {
    if let Some(v) = std::env::var_os("AGY_BUDGET") {
        let vs = v.to_string_lossy();
        if !vs.is_empty() {
            let b = Budget::parse(vs.trim()).unwrap_or_else(|| die(ERR_MSG, 2));
            return (b, "AGY_BUDGET".to_string());
        }
    }
    if let Some(path) = config_path() {
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let b = Budget::parse(content.trim()).unwrap_or_else(|| die(ERR_MSG, 2));
                return (b, s(&path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => die(&format!("ERROR: {}: {}", s(&path), os_err(&e, &s(&path))), 1),
        }
    }
    (Budget::Auto, "既定".to_string())
}

/// stats の 1 行目「配分: <val>（<source>）」または「配分: auto→<target>（<reason>）」を返す
pub fn summary_line() -> String {
    let (b, src) = resolve();
    if b == Budget::Auto {
        let dec = crate::quota::evaluate_auto(false, true);
        format!("配分: auto→{}（{}）", target_label(dec.target).0, dec.reason)
    } else {
        format!("配分: {}（{}）", b.name(), src)
    }
}

/// neon・carbon を呼ぶ前の注意（止めない）。配分が Gemini を節約する向きのときだけ 1 行。
/// auto は取得で待たずキャッシュだけ見る（データが無ければ何も言わない）
pub fn saving_warn() -> Option<String> {
    let b = try_resolve()?;
    let why = match b {
        Budget::Gemini => "budget が gemini".to_string(),
        Budget::Auto => {
            let dec = crate::quota::evaluate_auto(false, false);
            if dec.claude.is_none() && dec.gemini.is_none() {
                return None;
            }
            if dec.target.name() != "gemini" {
                return None;
            }
            dec.reason
        }
        _ => return None,
    };
    Some(format!(
        "WARN: 今は Gemini の枠を節約中（{}）。軽い作業なら hydrogen か Claude の部下へ（route で確認）",
        why
    ))
}

pub fn do_budget(args: &[String]) -> i32 {
    if args.len() > 1 {
        die(ERR_MSG, 2);
    }
    if let Some(val) = args.first() {
        let b = Budget::parse(val.as_str()).unwrap_or_else(|| die(ERR_MSG, 2));
        let path = config_path().unwrap_or_else(|| {
            die("ERROR: ホームディレクトリが決まらない（HOME または XDG_CONFIG_HOME を設定する）", 1)
        });
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                die(&format!("ERROR: {}: {}", s(parent), os_err(&e, &s(parent))), 1);
            }
        }
        if let Err(e) = std::fs::write(&path, format!("{}\n", b.name())) {
            die(&format!("ERROR: {}: {}", s(&path), os_err(&e, &s(&path))), 1);
        }
    }
    let (b, src) = resolve();
    say(&format!("配分: {}（{}）", b.name(), src));
    if b == Budget::Auto {
        let dec = crate::quota::evaluate_auto(false, true);
        let (lab, hint) = target_label(dec.target);
        say(&format!("→ {}（{}）（{}）", lab, hint, dec.reason));
    }
    say(b.meaning());
    0
}
