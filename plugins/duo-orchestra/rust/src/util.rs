//! 共通の小さな道具（パス操作・終了・Python 風の整形）

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// 標準出力に 1 行（端が閉じていても落ちない）
pub fn say(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.write_all(b"\n");
    let _ = o.flush();
}

pub fn say_err(s: &str) {
    let mut o = std::io::stderr().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.write_all(b"\n");
}

/// メッセージを標準出力に出して終了（Python 版の die と同じ）
pub fn die(msg: &str, code: i32) -> ! {
    say(msg);
    crate::guard::cleanup_all();
    std::process::exit(code)
}

pub fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

pub fn path_from_bytes(b: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(b.to_vec()))
}

/// os.path.abspath 相当（リンクは辿らず、. と .. を字面で畳む）
pub fn abspath(p: &Path) -> PathBuf {
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
    };
    let mut out = PathBuf::from("/");
    for c in full.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

/// os.path.realpath 相当（存在しない部分はそのまま。リンクの輪は 40 回で諦める）
pub fn realpath(p: &Path) -> PathBuf {
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
    };
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for c in full.components() {
        match c {
            Component::Normal(n) => queue.push_back(n.to_os_string()),
            Component::ParentDir => queue.push_back(OsString::from("..")),
            _ => {}
        }
    }
    let mut result = PathBuf::from("/");
    let mut links = 0;
    while let Some(c) = queue.pop_front() {
        if c == OsStr::new("..") {
            result.pop();
            continue;
        }
        let next = result.join(&c);
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    result = next;
                    continue;
                }
                match std::fs::read_link(&next) {
                    Ok(t) => {
                        if t.is_absolute() {
                            result = PathBuf::from("/");
                        }
                        let mut front: Vec<OsString> = Vec::new();
                        for tc in t.components() {
                            match tc {
                                Component::Normal(n) => front.push(n.to_os_string()),
                                Component::ParentDir => front.push(OsString::from("..")),
                                _ => {}
                            }
                        }
                        for f in front.into_iter().rev() {
                            queue.push_front(f);
                        }
                    }
                    Err(_) => result = next,
                }
            }
            _ => result = next,
        }
    }
    result
}

/// t が base と同じか、その中か
pub fn under(t: &Path, base: &Path) -> bool {
    t.starts_with(base)
}

/// root からの相対（外なら元のまま）
pub fn rel(p: &Path, root: &Path) -> String {
    match p.strip_prefix(root) {
        Ok(r) if r.as_os_str().is_empty() => ".".to_string(),
        Ok(r) => s(r),
        Err(_) => s(p),
    }
}

/// os.walk(top) 相当（topdown・リンクの先には入らない・読めない場所は黙って飛ばす）。
/// f(cur, dirs, names) が false を返すと止める。dirs を書き換えると下りる先を絞れる。
/// dirs にはリンク先がディレクトリのリンクも入る（os.walk と同じ。入りはしない）
pub fn os_walk(top: &Path, f: &mut dyn FnMut(&Path, &mut Vec<OsString>, &[OsString]) -> bool) -> bool {
    let rd = match std::fs::read_dir(top) {
        Ok(r) => r,
        Err(_) => return true,
    };
    let mut dirs: Vec<OsString> = Vec::new();
    let mut names: Vec<OsString> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name();
        let isdir = match e.file_type() {
            Ok(t) if t.is_dir() => true,
            Ok(t) if t.is_symlink() => e.path().is_dir(),
            _ => false,
        };
        if isdir {
            dirs.push(name);
        } else {
            names.push(name);
        }
    }
    if !f(top, &mut dirs, &names) {
        return false;
    }
    for d in dirs {
        let p = top.join(&d);
        let is_link = std::fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if !is_link && !os_walk(&p, f) {
            return false;
        }
    }
    true
}

/// Python の str() に近い表示（None・True・False・文字列はそのまま）
pub fn pyfmt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::String(x)) => x.clone(),
        Some(o) => o.to_string(),
    }
}

/// Python の `x or ...` で真になる文字列だけ取り出す
pub fn truthy_str(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(x)) if !x.is_empty() => Some(x),
        _ => None,
    }
}

/// json.dumps（ensure_ascii=True・既定の区切り）用の文字列
pub fn py_json_str(x: &str) -> String {
    let mut o = String::from("\"");
    for c in x.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e && (c as u32) != 0x7f => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    o.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// indent=1 の JSON（json.dumps(..., ensure_ascii=False, indent=1) 相当）
pub fn json_indent1(v: &Value) -> String {
    use serde::ser::Serialize;
    let mut buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    if v.serialize(&mut ser).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// str.splitlines()（Python の区切り: \n \r \r\n \v \f \x1c-\x1e \x85    ）
pub fn splitlines(t: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = t.chars().peekable();
    let mut pending = false;
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push(std::mem::take(&mut cur));
                pending = false;
            }
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                out.push(std::mem::take(&mut cur));
                pending = false;
            }
            c => {
                cur.push(c);
                pending = true;
            }
        }
    }
    if pending {
        out.push(cur);
    }
    out
}

/// shlex.split(posix) 相当。閉じていない引用符は Err（Python の ValueError の文）
pub fn shlex_split(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match it.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match it.next() {
                        Some('"') => break,
                        Some('\\') => match it.next() {
                            Some(n) if n == '"' || n == '\\' => cur.push(n),
                            Some(n) => {
                                cur.push('\\');
                                cur.push(n);
                            }
                            None => return Err("No closing quotation".into()),
                        },
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '\\' => {
                have = true;
                match it.next() {
                    Some(n) => cur.push(n),
                    None => return Err("No escaped character".into()),
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// shutil.which 相当
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    for d in std::env::split_paths(&path) {
        let c = d.join(name);
        if let Ok(m) = std::fs::metadata(&c) {
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                return Some(c);
            }
        }
    }
    None
}

/// Python の OSError の str に近い文（[Errno N] 説明: 'パス'）
pub fn os_err(e: &std::io::Error, what: &str) -> String {
    match e.raw_os_error() {
        Some(n) => {
            // SAFETY: strerror は静的な文字列を返す
            let msg = unsafe { std::ffi::CStr::from_ptr(libc::strerror(n)) }.to_string_lossy().into_owned();
            if what.is_empty() {
                format!("[Errno {}] {}", n, msg)
            } else {
                format!("[Errno {}] {}: '{}'", n, msg, what)
            }
        }
        None => e.to_string(),
    }
}

/// 時刻の ISO 表記（秒まで・ローカルのオフセット付き）
pub fn iso_now() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// tempfile.mkdtemp(prefix=...) 相当（0700）
pub fn mkdtemp(prefix: &str) -> std::io::Result<PathBuf> {
    let tmp = std::env::temp_dir();
    let tpl = format!("{}/{}XXXXXX", tmp.display(), prefix);
    let mut b = std::ffi::CString::new(tpl)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?
        .into_bytes_with_nul();
    // SAFETY: NUL 終端の書き込み可能なバッファを渡す
    let r = unsafe { libc::mkdtemp(b.as_mut_ptr() as *mut libc::c_char) };
    if r.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    b.pop();
    Ok(path_from_bytes(&b))
}

/// 同じ場所に一時ファイルを書いてから rename する（途中で止められても、半端なファイルが残らない）
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!("{}.tmp{}", name, std::process::id()));
    let r = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// meta.json を原子的に書く
pub fn write_meta_file(path: &Path, m: &serde_json::Map<String, Value>) -> std::io::Result<()> {
    write_atomic(path, (json_indent1(&Value::Object(m.clone())) + "\n").as_bytes())
}

/// 出力（stdout と stderr）を 1 本に混ぜる管: (読む側, 書く側, 書く側の複製)
pub fn merged_pipe() -> std::io::Result<(std::fs::File, std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 は 2 つの fd を書き込む。O_CLOEXEC：並列に起こす他の子に書き口が漏れると、その子が終わるまで EOF にならない
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe が返した fd をそれぞれ 1 度だけ所有する
    let (r, w) = unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) };
    let w2 = w.try_clone()?;
    Ok((r, w, w2))
}

/// 自分自身を子として動かす Command（batch・debate・verify が 1 回分の実行を呼ぶ入口）。
/// Python 版の [sys.executable, __file__, *argv] に当たる
pub fn self_command(args: &[String]) -> std::io::Result<std::process::Command> {
    // 実行中にバイナリが mv で置き換えられても、今動いている実体を起こせるよう /proc/self/exe を使う
    let exe = if cfg!(target_os = "linux") && std::path::Path::new("/proc/self/exe").exists() {
        std::path::PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe()?
    };
    let mut c = std::process::Command::new(exe);
    c.args(args);
    Ok(c)
}
