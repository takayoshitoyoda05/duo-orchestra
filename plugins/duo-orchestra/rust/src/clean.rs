//! 掃除（clean）

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::run::{git, kv_get, porcelain_blocks, Env};
use crate::util::*;

fn tree_size(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if !md.is_dir() {
        return md.len();
    }
    let mut tot = 0u64;
    os_walk(p, &mut |cur, dirs, names| {
        for n in dirs.iter().chain(names.iter()) {
            if let Ok(m) = std::fs::symlink_metadata(cur.join(n)) {
                tot += m.size();
            }
        }
        true
    });
    tot
}

fn remove_path(p: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() {
        std::fs::remove_dir_all(p) // 中のリンクは辿らず、リンク自身を消す
    } else {
        std::fs::remove_file(p)
    }
}

pub fn do_clean(env: &Env, args: &[String]) -> i32 {
    let usage = "使い方: agy-run.sh clean [--days N] [--all]";
    let (mut days, mut everything, mut i) = (7u64, false, 0usize);
    while i < args.len() {
        if args[i] == "--all" {
            everything = true;
        } else if args[i] == "--days" && i + 1 < args.len() && !args[i + 1].is_empty() && args[i + 1].bytes().all(|b| b.is_ascii_digit()) {
            days = args[i + 1].parse().unwrap_or(7);
            i += 1;
        } else {
            die(usage, 2);
        }
        i += 1;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let cutoff = now - (days as f64) * 86400.0;
    for sub in ["runs", "conv", "bundles"] {
        let d = env.base.join(sub);
        let (mut n, mut size) = (0, 0u64);
        if d.is_dir() && !d.is_symlink() {
            let mut names: Vec<std::ffi::OsString> =
                std::fs::read_dir(&d).map(|r| r.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
            names.sort();
            for name in names {
                let pth = d.join(&name);
                let mt = match std::fs::symlink_metadata(&pth).and_then(|m| m.modified()) {
                    Ok(t) => t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0),
                    Err(_) => continue,
                };
                if everything || mt <= cutoff {
                    let sz = tree_size(&pth);
                    if let Err(e) = remove_path(&pth) {
                        say(&format!("WARN: 消せない: {}: {}", s(&pth), os_err(&e, &s(&pth))));
                        continue;
                    }
                    n += 1;
                    size += sz;
                }
            }
        }
        say(&format!("{}: {} 個を削除（{} bytes 解放）", sub, n, size));
    }
    // 以前の場所の uv キャッシュ（<AGY_HOME>/uv-cache。1.14.16 から $XDG_CACHE_HOME/agy-run/uv-cache で共通）
    let old_uv = env.base.join("uv-cache");
    if old_uv.is_dir() && !old_uv.is_symlink() {
        let sz = tree_size(&old_uv);
        if remove_path(&old_uv).is_ok() {
            say(&format!("以前の場所の uv キャッシュを削除（{} bytes 解放）", sz));
        }
    }
    // リポジトリごとの uv キャッシュ（$XDG_CACHE_HOME/agy-run/uv-cache/<印>）。使うたびに印の場所の時刻を更新するので、
    // 30 日（--days がそれより長ければその日数）使っていないものを消す。--all は全部
    if let Some(root) = crate::quota::cache_dir().map(|d| d.join("uv-cache")) {
        let uv_cut = now - (days.max(30) as f64) * 86400.0;
        let (mut n, mut size) = (0u64, 0u64);
        for e in std::fs::read_dir(&root).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
            if !md.is_dir() {
                continue;
            }
            let mt = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(now);
            if everything || mt <= uv_cut {
                let sz = tree_size(&e.path());
                if remove_path(&e.path()).is_ok() {
                    n += 1;
                    size += sz;
                }
            }
        }
        if n > 0 {
            say(&format!("uv キャッシュ: {} 個を削除（{} bytes 解放）", n, size));
        }
    }
    // 強制終了で残るもの：一時の agy 状態（ログイン情報の写し。自分のもので 3 時間より古いものだけ。動いている実行のは
    // 新しいので消さない）と、終わった実行の「動いている」印
    {
        use std::os::unix::fs::MetadataExt;
        let tmp = std::env::temp_dir();
        let uid = unsafe { libc::getuid() };
        let (mut n, old) = (0, now - 3.0 * 3600.0);
        for e in std::fs::read_dir(&tmp).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
            let mt = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(now);
            if name.starts_with("agy-state.") && md.is_dir() && md.uid() == uid && mt <= old && remove_path(&e.path()).is_ok() {
                n += 1;
            }
        }
        say(&format!("一時の agy 状態（{}/agy-state.*・3 時間より古いもの）: {} 個を削除", s(&tmp), n));
        if let Some(dir) = crate::quota::state_dir().map(|d| d.join("active")) {
            let mut m = 0;
            for e in std::fs::read_dir(&dir).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
                let pid = e.file_name().to_string_lossy().trim().parse::<i32>().unwrap_or(0);
                if pid > 0 && !crate::quota::pid_alive(pid) && std::fs::remove_file(e.path()).is_ok() {
                    m += 1;
                }
            }
            if m > 0 {
                say(&format!("終わった実行の印（active）: {} 個を削除", m));
            }
        }
    }
    if env.in_git {
        let root = Some(env.root.as_path());
        // 基準の実行（元のコミットのテスト）の作業場所が強制終了で残ったもの（wt/<id>-base・3 時間より古いもの）
        let wtb = env.base.join("wt");
        for e in std::fs::read_dir(&wtb).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let name = e.file_name().to_string_lossy().into_owned();
            let mt = std::fs::symlink_metadata(e.path()).and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(now);
            if name.ends_with("-base") && crate::config::is_id(name.trim_end_matches("-base")) && mt <= now - 3.0 * 3600.0 {
                let p = s(&e.path());
                let _ = git(&["worktree", "remove", "--force", &p], root, false);
                if e.path().exists() {
                    let _ = remove_path(&e.path());
                }
                say(&format!("残った基準の作業場所を削除: {}", p));
            }
        }
        let _ = git(&["worktree", "prune"], root, false); // 実体が無い worktree の登録を消す
        let wt = env.base.join("wt");
        let wtr = if wt.exists() { realpath(&wt) } else { wt.clone() };
        let mut left: Vec<(String, String)> = Vec::new();
        let lst = git(&["worktree", "list", "--porcelain"], root, false).unwrap_or_default();
        for kv in porcelain_blocks(&lst) {
            if let Some(w) = kv_get(&kv, "worktree") {
                if !w.is_empty() && under(Path::new(w), &wtr) && Path::new(w) != wt {
                    let b = kv_get(&kv, "branch").unwrap_or("");
                    left.push((w.to_string(), b.strip_prefix("refs/heads/").unwrap_or(b).to_string()));
                }
            }
        }
        let brs: Vec<String> = git(&["branch", "--list", "agy/*"], root, false)
            .unwrap_or_default()
            .lines()
            .map(|b| b.trim().trim_start_matches(['+', '*', ' ']).to_string())
            .collect();
        if !left.is_empty() || !brs.is_empty() {
            say("残っている worktree・ブランチ（write の成果や未判断の変更があるかもしれないので消していない）:");
            for (w, b) in &left {
                say(&format!("  git worktree remove --force {}{}", w, if b.is_empty() { String::new() } else { format!(" && git branch -D {}", b) }));
            }
            let listed: Vec<&String> = left.iter().map(|(_, b)| b).collect();
            for b in &brs {
                if !b.is_empty() && !listed.contains(&b) {
                    say(&format!("  git branch -D {}", b));
                }
            }
        }
    }
    0
}
