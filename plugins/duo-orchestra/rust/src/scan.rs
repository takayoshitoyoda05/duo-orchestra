//! 渡す前の点検（秘密情報らしいもの）。取りこぼしは止める側に倒す

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::bytes::Regex;

use crate::config::{cfg, is_skip_dir, SCAN_CHUNK, SCAN_MAX_FILES, SCAN_OVERLAP};
use crate::sandbox::box_hidden;
use crate::util::{os_walk, realpath, rel, s, under};

/// 名前（リポジトリ内の相対パス）が秘密情報らしいか。Python の $（末尾の改行の前でも合う）に合わせ \n?\z
pub fn secret_name(name: &str) -> bool {
    static N: OnceLock<Regex> = OnceLock::new();
    static A: OnceLock<Regex> = OnceLock::new();
    let n = N.get_or_init(|| {
        Regex::new(
            r"(?i-u)(^|/)(\.env(\..*)?|\.envrc|[^/]+\.env|.*\.pem|.*\.key|.*\.p12|.*\.pfx|.*\.jks|.*\.keystore|id_(rsa|dsa|ecdsa|ed25519)|\.netrc|\.pgpass|\.npmrc|\.pypirc|\.git-credentials|credentials(\.json)?|service[-_]account.*\.json|terraform\.tfstate(\.backup)?|kubeconfig|\.?kube/config)\n?\z",
        )
        .expect("regex")
    });
    let a = A.get_or_init(|| Regex::new(r"(?-u)(^|/)\.env\.(example|sample|template)\n?\z").expect("regex"));
    n.is_match(name.as_bytes()) && !a.is_match(name.as_bytes())
}

pub fn secret_text() -> &'static [(&'static str, Regex)] {
    static T: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    T.get_or_init(|| {
        let mk = |p: &str| Regex::new(&format!("(?-u){}", p)).expect("regex");
        vec![
            ("秘密鍵", mk(r"-----BEGIN [A-Z ]*PRIVATE KEY( BLOCK)?-----")),
            ("AWS キー", mk(r"AKIA[0-9A-Z]{16}")),
            ("Google API キー", mk(r"AIza[0-9A-Za-z_\-]{35}")),
            ("GitHub トークン", mk(r"gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{20,}")),
            ("Slack トークン", mk(r"xox[abposr]-[A-Za-z0-9-]{10,}")),
            ("API キー（sk-）", mk(r"sk-(ant-)?[A-Za-z0-9_\-]{20,}")),
            ("Stripe キー", mk(r"[sr]k_live_[A-Za-z0-9]{20,}")),
            ("GitLab トークン", mk(r"glpat-[A-Za-z0-9_\-]{20,}")),
            ("Hugging Face トークン", mk(r"hf_[A-Za-z0-9]{30,}")),
            ("npm トークン", mk(r"npm_[A-Za-z0-9]{36}")),
            ("Google OAuth の秘密", mk(r"GOCSPX-[A-Za-z0-9_\-]{20,}|1//0[A-Za-z0-9_\-]{40,}")),
            ("JWT", mk(r"eyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}")),
            ("URL に埋め込んだ認証情報", mk(r#"[a-z][a-z0-9+.-]{0,31}://[^/\s:@'"]+:[^/\s@'"]+@[^\s'"]+"#)),
        ]
    })
}

/// 開いた fd が普通のファイルのときだけ読む（リンクは辿らない・FIFO で止まらない）。
/// 大きいファイルは先頭と末尾だけ
/// 文字列の中に秘密情報らしいものがあれば、そのラベル（重複なし・値は返さない）
pub fn secret_labels(data: &[u8]) -> Vec<&'static str> {
    secret_text().iter().filter(|(_, pat)| pat.is_match(data)).map(|(l, _)| *l).collect()
}

pub fn read_for_scan(path: &Path) -> Option<Vec<u8>> {
    read_for_scan_head(path).map(|x| x.0)
}

/// 中身と、「先頭からこの長さまでは元のファイルの先頭からの連続」（大きいファイルは先頭だけ。小さいファイルは全部）
fn read_for_scan_head(path: &Path) -> Option<(Vec<u8>, usize)> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let md = f.metadata().ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    let size = md.len();
    let mut f = f;
    // 64MB までは全部読む（中ほどの見落としをなくす）。それより大きいものだけ先頭と末尾
    if size <= 64 * SCAN_CHUNK {
        let mut v = Vec::new();
        f.read_to_end(&mut v).ok()?;
        let n = v.len();
        return Some((v, n));
    }
    use std::io::{Seek, SeekFrom};
    let n = SCAN_CHUNK + SCAN_OVERLAP;
    let mut head = Vec::new();
    (&mut f).take(n).read_to_end(&mut head).ok()?;
    f.seek(SeekFrom::Start(std::cmp::max(n, size.saturating_sub(n)))).ok()?;
    let mut tail = Vec::new();
    (&mut f).take(n).read_to_end(&mut tail).ok()?;
    let hl = head.len();
    head.push(b'\n');
    head.extend_from_slice(&tail);
    Some((head, hl))
}

/// バイト位置の行番号（1 始まり）
pub fn line_of(data: &[u8], pos: usize) -> usize {
    data[..pos.min(data.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

pub type Files = Vec<(String, PathBuf)>;

pub fn scan_secrets(files: &Files) -> Vec<String> {
    let mut hits = Vec::new();
    for (name, path) in files {
        if secret_name(name) {
            hits.push(format!("{}: 名前が秘密情報のファイル", name));
            continue;
        }
        let mut data = read_for_scan_head(path);
        if data.is_none() && path.is_symlink() {
            // 内側へ向かうリンク。O_NOFOLLOW では読めないので、先を点検する（先が点検の対象外の .agy 等でも）。
            // それでも読めなければ中身が分からないので止める側に倒す
            data = read_for_scan_head(&realpath(path));
            if data.is_none() {
                hits.push(format!("{}: リンクの先を点検できない", name));
                continue;
            }
        }
        let (data, head_len) = match data {
            Some(d) => d,
            None => continue,
        };
        // NUL を含むもの：UTF-16 のテキストなら変換して調べる。それ以外の 2 進もバイトのまま調べる（飛ばさない）
        let data = if data[..data.len().min(8000)].contains(&0) {
            // 元のバイトの後ろに UTF-16 として読んだものを足す（どちらかで当たれば止める）
            match utf16_text(&data) {
                Some(u) => {
                    let mut v = data;
                    v.push(b'\n');
                    v.extend_from_slice(u.as_bytes());
                    v
                }
                None => data,
            }
        } else {
            data
        };
        let head_len = head_len.min(data.len());
        for (label, pat) in secret_text() {
            if let Some(m) = pat.find(&data) {
                // 行番号（大きいファイルの末尾側の当たりは、元の行が分からないので付けない）
                if m.start() < head_len {
                    hits.push(format!("{}:{}: {}らしい文字列", name, line_of(&data, m.start()), label));
                } else {
                    hits.push(format!("{}: {}らしい文字列（大きいファイルの後ろの方）", name, label));
                }
                break;
            }
        }
    }
    hits
}

/// リンクでない普通の小さいファイルで、中身が 'gitdir: …' 1 行だけのときだけ true
pub fn is_gitdir_pointer(p: &Path) -> bool {
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if !md.file_type().is_file() || md.len() > 4096 {
        return false;
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r"(?-u)\Agitdir: [^\n]+\n?\z").expect("regex"));
    match std::fs::read(p) {
        Ok(d) => r.is_match(&d),
        Err(_) => false,
    }
}

/// --allow-secrets でも飛ばせない所見（点検しきれていない：上限で止まった・外を指すリンク・読めないもの）。
/// ここに入るファイルは止める語（deny）の点検の対象にも入らないので、利用者の許しで通してはいけない
pub fn is_hard_hit(h: &str) -> bool {
    h.contains("を指すリンク") || h.contains("個を超え、点検しきれない") || h.contains("個を超えた（絞る）") || h.contains("リンクの先を点検できない") || h.contains("普通のファイルでないもの")
}

/// 渡す範囲の所見で止めるか。--allow-secrets は「秘密らしいもの」の所見だけ飛ばせる（点検しきれていない所見は飛ばせない）
pub fn must_block(hits: &[String], allow_secrets: bool) -> bool {
    !hits.is_empty() && (!allow_secrets || hits.iter().any(|h| is_hard_hit(h)))
}

/// 戻り値: (点検するファイル, 隠すディレクトリ, 点検で止める理由)。
/// 外を指すリンク：箱の中で先が隠れるなら読めないので見ない。先が見える（箱が無い・/etc 等）なら止める
pub fn walk(d: &Path, boxed: bool, cover: &[PathBuf]) -> (Files, Vec<PathBuf>, Vec<String>) {
    let mut files: Files = Vec::new();
    let mut skipped: Vec<PathBuf> = Vec::new();
    let mut issues: Vec<String> = Vec::new();
    let real = realpath(d);
    let outside = |p: &Path| -> Option<PathBuf> {
        let t = realpath(p);
        if under(&t, &real) {
            None
        } else {
            Some(t)
        }
    };
    os_walk(d, &mut |cur, dirs, names| {
        let mut keep = Vec::new();
        for x in dirs.iter() {
            let p = cur.join(x);
            if p.is_symlink() {
                if let Some(t) = outside(&p) {
                    if !(boxed && box_hidden(&t, cover)) {
                        issues.push(format!("{}: 外のディレクトリ（{}）を指すリンク", rel(&p, d), s(&t)));
                    }
                }
            } else if is_skip_dir(&x.to_string_lossy()) {
                skipped.push(p);
            } else {
                keep.push(x.clone());
            }
        }
        *dirs = keep;
        for n in names {
            let p = cur.join(n);
            if n == OsStr::new(".git") && is_gitdir_pointer(&p) {
                // submodule・worktree の .git ファイル（行き先の印だけ）：隠す
                skipped.push(p);
                continue;
            }
            if p.is_symlink() {
                if let Some(t) = outside(&p) {
                    if !(boxed && box_hidden(&t, cover)) {
                        // 先が見える：名前や中身では判断しきれないので止める
                        issues.push(format!("{}: 外のファイル（{}）を指すリンク", rel(&p, d), s(&t)));
                    }
                    continue; // 先が隠れる：箱の中では読めない
                }
            }
            let md = match std::fs::metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !md.file_type().is_file() {
                // 装置・FIFO 等は読まない（点検が止まらないように）
                if !md.file_type().is_dir() {
                    issues.push(format!("{}: 普通のファイルでないもの", rel(&p, d)));
                }
                continue;
            }
            if files.len() >= SCAN_MAX_FILES {
                // ちょうど SCAN_MAX_FILES 個までは許す
                issues.push(format!("ファイルが {} 個を超え、点検しきれない（--dir で絞る）", SCAN_MAX_FILES));
                return false;
            }
            files.push((rel(&p, d), p));
        }
        true
    });
    (files, skipped, issues)
}

/// 渡す前の点検（main と debate で共通）。戻り値: (点検したファイル, 点検しなかったディレクトリ, 止める理由)
pub fn inspect_dir(d: &Path, boxed: bool, cover: &[PathBuf], pre_hits: &[String]) -> (Files, Vec<PathBuf>, Vec<String>) {
    let (files, skipped, whits) = walk(d, boxed, cover);
    let mut hits: Vec<String> = pre_hits.to_vec();
    hits.extend(whits);
    hits.extend(scan_secrets(&files));
    let home = &cfg().home;
    if d == home.as_path() || home.ancestors().skip(1).any(|a| a == d) {
        hits.insert(0, format!("{}: ホームディレクトリ（またはそれを含む場所）を丸ごと渡そうとしている", s(d)));
    }
    if !boxed {
        // 箱が無いと隠せないので、入れ子の .git の設定も調べる
        for p in &skipped {
            if p.file_name() == Some(OsStr::new(".git")) && p.is_dir() {
                hits.extend(git_config_creds(p, d));
            }
        }
        // .agy はこのスクリプトの記録。.git ファイルは行き先の印だけ
        let unseen: Vec<&PathBuf> =
            skipped.iter().filter(|p| p.file_name() != Some(OsStr::new(".agy")) && !p.is_file()).collect();
        if !unseen.is_empty() {
            let list: Vec<String> = unseen.iter().take(5).map(|p| rel(p, d)).collect();
            hits.push(format!(
                "bwrap が無いため点検しなかったディレクトリ（{}{}）も見えてしまう",
                list.join(", "),
                if unseen.len() > 5 { " …" } else { "" }
            ));
        }
    }
    (files, skipped, hits)
}

fn git_config_creds(gitdir: &Path, d: &Path) -> Vec<String> {
    let txt = match std::fs::read(gitdir.join("config")) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let last = &secret_text()[secret_text().len() - 1].1;
    if let Some(m) = last.find(&txt) {
        vec![format!("{}/config:{}: remote の URL に認証情報", rel(gitdir, d), line_of(&txt, m.start()))]
    } else {
        Vec::new()
    }
}

/// UTF-16（BOM つき、または 1 バイトおきに 0 が並ぶ）のテキストなら UTF-8 にする
fn utf16_text(d: &[u8]) -> Option<String> {
    let (le, body) = match d {
        [0xFF, 0xFE, rest @ ..] => (true, rest),
        [0xFE, 0xFF, rest @ ..] => (false, rest),
        _ => {
            let n = d.len().min(400) / 2 * 2;
            if n < 4 {
                return None;
            }
            let odd0 = d[..n].iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
            let even0 = d[..n].iter().step_by(2).filter(|&&b| b == 0).count();
            if odd0 * 10 >= n / 2 * 8 {
                (true, d)
            } else if even0 * 10 >= n / 2 * 8 {
                (false, d)
            } else {
                return None;
            }
        }
    };
    let u: Vec<u16> = body
        .chunks_exact(2)
        .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
        .collect();
    Some(String::from_utf16_lossy(&u))
}
