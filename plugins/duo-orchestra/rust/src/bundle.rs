//! 資料の束（--files）

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use regex::bytes::Regex;

use crate::config::{cfg, is_skip_dir, SCAN_MAX_FILES, SKIP_DIRS};
use crate::scan::secret_name;
use crate::util::{abspath, die, os_walk, realpath, rel, s, under};

pub fn resolve_files(items: &[String], root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let rr = realpath(root);
    let mut sel = Vec::new();
    for it in items {
        let p = abspath(Path::new(it));
        let r = match p.strip_prefix(&rr) {
            Ok(r) => r.to_path_buf(),
            Err(_) => die(
                &format!(
                    "ERROR: --files のパスがリポジトリ（{}）の外: {}\n資料の束のディレクトリに cd してから呼ぶか、--dir を使う",
                    s(&rr),
                    it
                ),
                2,
            ),
        };
        let parts: Vec<&OsStr> = r.components().filter_map(|c| if let Component::Normal(n) = c { Some(n) } else { None }).collect();
        if parts.iter().any(|x| x.to_string_lossy() == ".agy") {
            die(
                &format!(
                    "ERROR: --files に渡せない場所（.agy/ の中）: {}\n.agy/ は前の実行の出力・作業場所なので渡さない。docs/ などにコピーしてから渡す",
                    it
                ),
                2,
            );
        }
        if parts.iter().any(|x| is_skip_dir(&x.to_string_lossy())) {
            die(&format!("ERROR: --files に渡せない場所（{} の中）: {}", SKIP_DIRS.join("/"), it), 2);
        }
        if std::fs::symlink_metadata(&p).is_err() {
            die(&format!("ERROR: --files のパスが無い: {}", it), 2);
        }
        // 途中のディレクトリにリンクがあると、書いた名前と実際の場所が食い違う（例: docs -> .git）。中を指すものも断る
        let mut cur = rr.clone();
        if parts.len() > 1 {
            for part in &parts[..parts.len() - 1] {
                cur = cur.join(part);
                if cur.is_symlink() {
                    die(
                        &format!(
                            "ERROR: --files のパスの途中にリンクがある（{}）。リンクの先のパスで指定する: {}",
                            rel(&cur, &rr),
                            it
                        ),
                        2,
                    );
                }
            }
        }
        // p == rr（--files .）は親がリポジトリの外で当然
        if p != rr && !p.parent().map(|pp| under(&realpath(pp), &rr)).unwrap_or(false) {
            die(&format!("ERROR: --files のパスの途中に外を指すリンクがある: {}", it), 2);
        }
        sel.push((p, r));
    }
    sel
}

struct Bundle<'a> {
    rr: &'a Path,
    dest: &'a Path,
    hits: Vec<String>,
    nfiles: usize,
    nskip: usize,
}

impl Bundle<'_> {
    fn put(&mut self, src: &Path, relp: &Path) {
        let dst = self.dest.join(relp);
        if dst.exists() || self.nfiles >= SCAN_MAX_FILES {
            if self.nfiles >= SCAN_MAX_FILES {
                self.hits.push(format!("ファイルが {} 個を超えた（絞る）", SCAN_MAX_FILES));
            }
            return;
        }
        let f = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(src) {
            Ok(f) => f,
            Err(_) => {
                self.hits.push(format!("{}: 読めない", s(relp)));
                return;
            }
        };
        let is_reg = f.metadata().map(|m| m.file_type().is_file()).unwrap_or(false);
        if !is_reg {
            self.hits.push(format!("{}: 普通のファイルでないもの", s(relp)));
            return;
        }
        let mut f = f;
        if let Some(par) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(par) {
                die(&format!("ERROR: 束を作れない: {}", e), 1);
            }
        }
        match std::fs::File::create(&dst) {
            Ok(mut o) => {
                if let Err(e) = std::io::copy(&mut f, &mut o) {
                    die(&format!("ERROR: 束に写せない: {}", e), 1);
                }
            }
            Err(e) => die(&format!("ERROR: 束に写せない: {}", e), 1),
        }
        self.nfiles += 1;
    }

    fn link(&mut self, src: &Path, relp: &Path) {
        let t = realpath(src);
        if !under(&t, self.rr) {
            self.hits.push(format!("{}: 外（{}）を指すリンク", s(relp), s(&t)));
            return;
        }
        let tr = t.strip_prefix(self.rr).map(|x| x.to_path_buf()).unwrap_or_default();
        let bad_dir = tr.components().any(|c| matches!(c, Component::Normal(n) if is_skip_dir(&n.to_string_lossy())));
        if bad_dir || secret_name(&s(&tr)) {
            self.hits.push(format!("{}: 渡せない場所・秘密情報の名前（{}）を指すリンク", s(relp), s(&tr)));
        } else if !t.is_file() {
            self.hits.push(format!("{}: ディレクトリ等を指すリンク", s(relp)));
        } else {
            self.put(&t, relp);
        }
    }
}

/// 戻り値: (写したファイル数, 止める理由, 除外したディレクトリ数)。リンクは辿らない
pub fn build_bundle(sel: &[(PathBuf, PathBuf)], rr: &Path, dest: &Path) -> (usize, Vec<String>, usize) {
    let mut b = Bundle { rr, dest, hits: Vec::new(), nfiles: 0, nskip: 0 };
    for (p, r) in sel {
        if p.is_symlink() {
            b.link(p, r);
        } else if p.is_dir() {
            let pp = p.clone();
            os_walk(&pp, &mut |cur, dirs, names| {
                let mut keep = Vec::new();
                for x in dirs.iter() {
                    let q = cur.join(x);
                    if q.is_symlink() {
                        let rp = q.strip_prefix(rr).map(|v| v.to_path_buf()).unwrap_or_else(|_| q.clone());
                        b.link(&q, &rp);
                    } else if is_skip_dir(&x.to_string_lossy()) {
                        b.nskip += 1;
                    } else {
                        keep.push(x.clone());
                    }
                }
                *dirs = keep;
                for n in names {
                    let q = cur.join(n);
                    if n == OsStr::new(".git") {
                        b.nskip += 1;
                        continue;
                    }
                    let rp = q.strip_prefix(rr).map(|v| v.to_path_buf()).unwrap_or_else(|_| q.clone());
                    if q.is_symlink() {
                        b.link(&q, &rp);
                    } else {
                        b.put(&q, &rp);
                    }
                }
                true
            });
        } else {
            b.put(p, r);
        }
    }
    (b.nfiles, b.hits, b.nskip)
}

fn find_sub(data: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || data.len() < needle.len() || from > data.len() - needle.len() {
        return None;
    }
    data[from..].windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

/// ホームのディレクトリ名・ログイン名（3 文字以上）。パスの伏せ字とユーザー名の警告に使う
fn user_names() -> BTreeSet<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(n) = cfg().home.file_name() {
        names.insert(n.to_string_lossy().into_owned());
    }
    // SAFETY: getlogin は静的な領域を返す（無ければ NULL）
    let login = unsafe {
        let p = libc::getlogin();
        if p.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    };
    if let Some(l) = login {
        names.insert(l);
    }
    names.into_iter().filter(|n| n.chars().count() >= 3).collect()
}

/// $HOME と、途中にユーザー名の段がある絶対パス（/data/<名前>/… など）の、名前までを ~ に置き換える。
/// 戻り値: (置き換えたあと, か所数)
pub fn redact_user_paths(data: &[u8]) -> (Vec<u8>, usize) {
    let home = cfg().home.as_os_str().as_bytes().to_vec();
    let mut data = data.to_vec();
    let mut total = 0usize;
    let seg_end = |c: Option<&u8>| !matches!(c, Some(c) if c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-' || *c == b'.');
    if home.len() > 1 {
        let mut out = Vec::with_capacity(data.len());
        let (mut pos, mut at, mut k) = (0usize, 0usize, 0usize);
        while let Some(i) = find_sub(&data, &home, at) {
            let e = i + home.len();
            if seg_end(data.get(e)) {
                out.extend_from_slice(&data[pos..i]);
                out.push(b'~');
                pos = e;
                at = e;
                k += 1;
            } else {
                at = i + 1;
            }
        }
        if k > 0 {
            out.extend_from_slice(&data[pos..]);
            data = out;
            total += k;
        }
    }
    let names = user_names();
    if !names.is_empty() {
        let alt: Vec<String> = names.iter().map(|n| regex::escape(n)).collect();
        // 一番短い（名前の段で終わる）絶対パス。名前の直後が段の続きなら置き換えない
        if let Ok(re) = regex::bytes::Regex::new(&format!(r"(?-u)/(?:[A-Za-z0-9._-]+/)*?(?:{})", alt.join("|"))) {
            let mut out = Vec::with_capacity(data.len());
            let (mut pos, mut k) = (0usize, 0usize);
            for m in re.find_iter(&data) {
                // 直前が '/'（https://github.com/<名前>/… の 2 つ目の '/'）なら URL の中なので置き換えない（https:/~/… に壊れていた）
                let before_ok = m.start() == 0 || !matches!(data[m.start() - 1], c if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.' || c == b'~' || c == b'/');
                if before_ok && seg_end(data.get(m.end())) {
                    out.extend_from_slice(&data[pos..m.start()]);
                    out.push(b'~');
                    pos = m.end();
                    k += 1;
                }
            }
            if k > 0 {
                out.extend_from_slice(&data[pos..]);
                data = out;
                total += k;
            }
        }
    }
    (data, total)
}

/// 写しの中の $HOME・ユーザー名の段がある絶対パスを ~ に。ユーザー名が残るファイルは警告（止めない）。戻り値: 表示する行
pub fn bundle_privacy(dest: &Path) -> Vec<String> {
    let names = user_names();
    let name_re = if names.is_empty() {
        None
    } else {
        let alt: Vec<String> = names.iter().map(|n| regex::escape(n)).collect();
        Regex::new(&format!(r"(?-u)\b(?:{})\b", alt.join("|"))).ok()
    };
    let mut total = 0usize;
    let mut left: Vec<String> = Vec::new();
    os_walk(dest, &mut |cur, _dirs, fnames| {
        for n in fnames {
            let q = cur.join(n);
            let md = match std::fs::symlink_metadata(&q) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if md.file_type().is_symlink() {
                continue;
            }
            match std::fs::metadata(&q) {
                Ok(m) if m.len() <= 20_000_000 => {}
                _ => continue,
            }
            let mut data = Vec::new();
            match std::fs::File::open(&q).and_then(|mut f| f.read_to_end(&mut data)) {
                Ok(_) => {}
                Err(_) => continue,
            }
            if data[..data.len().min(8000)].contains(&0) {
                continue;
            }
            let (red, k) = redact_user_paths(&data);
            if k > 0 {
                total += k;
                data = red;
                if std::fs::write(&q, &data).is_err() {
                    continue;
                }
            }
            if let Some(re) = &name_re {
                if re.is_match(&data) {
                    left.push(rel(&q, dest));
                }
            }
        }
        true
    });
    let mut lines = Vec::new();
    if total > 0 {
        lines.push(format!("（ホームのパスを ~ に置き換えた: {} か所）", total));
    }
    if !left.is_empty() {
        left.sort();
        let nm: Vec<&str> = names.iter().map(|x| x.as_str()).collect();
        let mut l = format!("WARN: ユーザー名（{}）がまだ残っているファイル: {}", nm.join(", "), left.iter().take(5).cloned().collect::<Vec<_>>().join(", "));
        if left.len() > 5 {
            l += &format!(" ほか {} 個", left.len() - 5);
        }
        lines.push(l);
    }
    lines
}

// ---- 置き換え表（--redact-map） ----------------------------------------------
pub struct RedactMap {
    re: Regex,
    to: std::collections::HashMap<Vec<u8>, Vec<u8>>,
    /// 表ファイル自体の実体のパス（束に写っていたら除く）
    table: PathBuf,
}

/// 表（各行「元<TAB>置き換え」。# で始まる行と空行は無視）を読む。誤りは ERROR（終了コード 2）
pub fn load_redact_map(path: &str) -> RedactMap {
    let p = abspath(Path::new(path));
    let data = match std::fs::read(&p) {
        Ok(d) => d,
        Err(e) => die(&format!("ERROR: --redact-map を読めない: {}（{}）", path, e), 2),
    };
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (k, line) in data.split(|b| *b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let tab = match line.iter().position(|b| *b == b'\t') {
            Some(t) => t,
            None => die(&format!("ERROR: --redact-map の {} 行目に TAB が無い（元の文字列<TAB>置き換え）", k + 1), 2),
        };
        if tab == 0 {
            die(&format!("ERROR: --redact-map の {} 行目の元の文字列が空", k + 1), 2);
        }
        pairs.push((line[..tab].to_vec(), line[tab + 1..].to_vec()));
    }
    let mut to = std::collections::HashMap::new();
    for (a, b) in &pairs {
        to.entry(a.clone()).or_insert_with(|| b.clone());
    }
    let mut keys: Vec<Vec<u8>> = to.keys().cloned().collect();
    keys.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    let alt: Vec<String> = keys.iter().map(|k| k.iter().map(|b| format!("\\x{:02x}", b)).collect::<String>()).collect();
    let re = match Regex::new(&format!("(?-u:{})", if alt.is_empty() { "\\b\\B".to_string() } else { alt.join("|") })) {
        Ok(r) => r,
        Err(e) => die(&format!("ERROR: --redact-map の表が大きすぎる: {}", e), 2),
    };
    RedactMap { re, to, table: realpath(&p) }
}

impl RedactMap {
    fn apply(&self, data: &[u8], n: &mut usize) -> Vec<u8> {
        self.re
            .replace_all(data, |c: &regex::bytes::Captures| {
                *n += 1;
                self.to.get(&c[0]).cloned().unwrap_or_default()
            })
            .into_owned()
    }
}

/// 束の中の普通のテキストファイル（NUL を含まない）の中身とファイル名・ディレクトリ名に表を当てる。
/// 表ファイル自体が束に写っていたら先に除く。戻り値: 表示する行
pub fn apply_redact(dest: &Path, rr: &Path, m: &RedactMap) -> String {
    if let Ok(r) = m.table.strip_prefix(rr) {
        let _ = std::fs::remove_file(dest.join(r));
    }
    let (mut n, mut nfiles) = (0usize, 0usize);
    redact_dir(dest, m, &mut n, &mut nfiles);
    format!("置き換え: {} 件（{} ファイル）", n, nfiles)
}

fn redact_name(m: &RedactMap, cur: &Path, name: &OsStr, n: &mut usize) -> bool {
    let mut k = 0;
    let new = m.apply(name.as_bytes(), &mut k);
    if k == 0 {
        return false;
    }
    if new.is_empty() || new.contains(&b'/') || new == b"." || new == b".." || new.contains(&0) {
        die(&format!("ERROR: --redact-map の置き換えでファイル名が使えない形になる: {}", name.to_string_lossy()), 2);
    }
    let to = cur.join(OsStr::from_bytes(&new));
    if to.exists() {
        die(&format!("ERROR: --redact-map の置き換え後の名前が重なる: {}", rel(&to, cur)), 2);
    }
    if let Err(e) = std::fs::rename(cur.join(name), &to) {
        die(&format!("ERROR: 束の名前を置き換えられない: {}", e), 1);
    }
    *n += k;
    true
}

fn redact_dir(dir: &Path, m: &RedactMap, n: &mut usize, nfiles: &mut usize) {
    let mut names: Vec<std::ffi::OsString> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect(),
        Err(_) => return,
    };
    names.sort();
    for name in names {
        let q = dir.join(&name);
        let md = match std::fs::symlink_metadata(&q) {
            Ok(x) => x,
            Err(_) => continue,
        };
        if md.is_dir() {
            redact_dir(&q, m, n, nfiles);
            redact_name(m, dir, &name, n);
        } else if md.is_file() {
            let data = match std::fs::read(&q) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if data.contains(&0) {
                continue;
            }
            let mut k = 0;
            let new = m.apply(&data, &mut k);
            if k > 0 {
                if let Err(e) = std::fs::write(&q, &new) {
                    die(&format!("ERROR: 束に書けない: {}", e), 1);
                }
                *n += k;
            }
            let renamed = redact_name(m, dir, &name, n);
            if k > 0 || renamed {
                *nfiles += 1;
            }
        }
    }
}


/// 束（--files）の中身を行番号つきで依頼文に載せる形にする。テキストだけで、合計が max バイト以下のときだけ。
/// 実測（2026-12-03、hydrogen:medium・同じ依頼で各 2〜3 本）: 75 行で 46〜54 秒 → 38〜40 秒・入力 2 万＋キャッシュ 2.1 万 → 1.2 万。
/// 1600 行で時間は同じ（約 100 秒）・入力 4.9〜6.5 万＋キャッシュ 8.6〜13.4 万 → 4.7 万＋0。見つけた不具合の数は同じ
pub fn inline_bundle(dir: &Path, max: usize) -> Option<(String, usize)> {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total = 0usize;
    let mut too_big = false;
    os_walk(dir, &mut |cur, _dirs, fnames| {
        for n in fnames {
            let q = cur.join(n);
            let md = match std::fs::symlink_metadata(&q) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !md.file_type().is_file() {
                continue;
            }
            total += md.len() as usize;
            if total > max {
                too_big = true;
                return false;
            }
            let data = match std::fs::read(&q) {
                Ok(d) => d,
                Err(_) => {
                    too_big = true;
                    return false;
                }
            };
            if data[..data.len().min(8000)].contains(&0) || std::str::from_utf8(&data).is_err() {
                too_big = true; // バイナリ・UTF-8 でないものがあれば載せない（読みに行かせる）
                return false;
            }
            files.push((rel(&q, dir), data));
        }
        true
    });
    if too_big || files.is_empty() {
        return None;
    }
    files.sort();
    let mut out = String::from("\n\n資料（見せた場所の全ファイル）は下にすべて載せた（行番号つき。path:line はこの番号で書く）。ファイルを読みに行かなくてよい。\n");
    for (name, data) in &files {
        let text = String::from_utf8_lossy(data);
        out.push_str(&format!("\n--- {} ---\n", name));
        for (i, l) in text.lines().enumerate() {
            out.push_str(&format!("{:4}| {}\n", i + 1, l));
        }
    }
    Some((out, files.len()))
}
