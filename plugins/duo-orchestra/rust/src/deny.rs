//! 送る前に指定した語で止める（--deny・AGY_DENY_WORDS・deny-words ファイル）。語そのものは出力に書かない

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use regex::bytes::RegexSet;

use crate::config::cfg;
use crate::scan::Files;
use crate::util::{die, os_err, realpath, s, say_err};

/// deny-words ファイルのパス（$XDG_CONFIG_HOME/agy-run/deny-words、無ければ ~/.config/agy-run/deny-words）
fn config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("agy-run").join("deny-words"));
        }
    }
    let c = cfg();
    if c.home_ok {
        Some(c.home.join(".config").join("agy-run").join("deny-words"))
    } else {
        None
    }
}

/// 止める語と、その出どころ（表示用。例: 「deny-words の 3 行目」）
pub struct Word {
    pub text: String,
    pub origin: String,
}

/// --deny の語・AGY_DENY_WORDS（カンマか改行区切り）・ファイル（1 行 1 語、# 始まりと空行は無視）を合わせる。
/// 重複は最初の出どころだけ残す。ファイルの行番号は空行・コメント行も数えた実際の行番号
pub fn collect(cli: &[String]) -> Vec<Word> {
    let mut v: Vec<Word> = Vec::new();
    let mut add = |w: &str, origin: String| {
        let w = w.trim();
        if !w.is_empty() && !v.iter().any(|x| x.text == w) {
            v.push(Word { text: w.to_string(), origin });
        }
    };
    for (i, w) in cli.iter().enumerate() {
        add(w, format!("--deny の {} つ目", i + 1));
    }
    if let Some(e) = std::env::var_os("AGY_DENY_WORDS") {
        let mut n = 0;
        for w in e.to_string_lossy().split(|c| c == ',' || c == '\n' || c == '\r') {
            if w.trim().is_empty() {
                continue;
            }
            n += 1;
            add(w, format!("AGY_DENY_WORDS の {} つ目", n));
        }
    }
    if let Some(p) = config_path() {
        match std::fs::read(&p) {
            Ok(b) => {
                // BOM つき・UTF-8 として不正だと、1 行目の語や文字化けした語が黙って効かなくなるので止める
                if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
                    die(&format!("ERROR: {} の先頭に BOM がある。BOM なしの UTF-8 で保存し直す（止める語が効かなくなるため止める）", s(&p)), 2);
                }
                let text = match String::from_utf8(b) {
                    Ok(t) => t,
                    Err(_) => die(&format!("ERROR: {} が UTF-8 として不正。UTF-8 で保存し直す（止める語が効かなくなるため止める）", s(&p)), 2),
                };
                for (i, l) in text.lines().enumerate() {
                    if !l.trim_start().starts_with('#') {
                        add(l, format!("deny-words の {} 行目", i + 1));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => die(&format!("ERROR: {}: {}", s(&p), os_err(&e, &s(&p))), 1),
        }
    }
    if v.is_empty() {
        say_err("WARN: 止める語が 0 個（--deny・AGY_DENY_WORDS・deny-words のどれも無い）。語による止めは働かない");
    }
    v
}

fn read_all(path: &Path) -> Option<Vec<u8>> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut v = Vec::new();
    (&f).read_to_end(&mut v).ok()?;
    Some(v)
}

/// 語を含むファイル（中身かパス）と依頼文を調べる。大文字小文字は区別しない（ASCII。日本語はそのまま一致）。
/// 戻り値は「<パス>: <出どころ>」の行（語の全文は書かない）
pub fn check(words: &[Word], files: &Files, task: &str) -> Vec<String> {
    if words.is_empty() {
        return Vec::new();
    }
    let pats: Vec<String> = words
        .iter()
        .map(|w| {
            let mut p = String::from("(?-u)");
            for b in w.text.to_ascii_lowercase().bytes() {
                p.push_str(&format!("\\x{:02x}", b));
            }
            p
        })
        .collect();
    let set = match RegexSet::new(&pats) {
        Ok(x) => x,
        Err(e) => die(&format!("ERROR: 止める語を扱えない: {}", e), 2),
    };
    let label = |i: usize| {
        words[i].origin.clone()
    };
    let mut out: Vec<String> = Vec::new();
    for i in set.matches(&task.as_bytes().to_ascii_lowercase()).iter() {
        out.push(format!("依頼文: {}", label(i)));
    }
    for (name, path) in files {
        let mut m: std::collections::BTreeSet<usize> = set.matches(&name.as_bytes().to_ascii_lowercase()).iter().collect();
        let mut data = read_all(path);
        if data.is_none() && path.is_symlink() {
            data = read_all(&realpath(path));
        }
        match data {
            Some(d) => m.extend(set.matches(&d.to_ascii_lowercase()).iter()),
            // 読めないものは調べられないので止める側に倒す（--allow-secrets でも飛ばせない）
            None => out.push(format!("{}: 読めないので語を調べられない", name)),
        }
        for i in m {
            out.push(format!("{}: {}", name, label(i)));
        }
    }
    out
}
