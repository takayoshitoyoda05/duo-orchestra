//! 環境変数と定数

use std::path::PathBuf;
use std::sync::OnceLock;

pub struct Config {
    pub agy_bin: String,
    pub session: String,
    pub write_commands_env: Option<String>,
    pub sandbox: String,
    pub sandbox_ro_extra: Vec<String>,
    pub timeout_env: String,
    /// 出力がこの秒数増えなければ打ち切る（0 で無効）
    pub stall_secs: i64,
    pub full_lines: usize,
    /// read で渡すファイルがこれを超えたら WARN（AGY_WARN_FILES・既定 80）
    pub warn_files: usize,
    pub agy_home: String,
    pub presend_cmd: String,
    /// 箱に追加で渡す環境変数の名前（AGY_PASS_ENV="A,B"）
    pub pass_env: Vec<String>,
    pub home: PathBuf,
    /// ホームが決まったか（HOME か passwd）。決まらないと箱（bwrap）を使う実行は止める
    pub home_ok: bool,
    // 後半（batch・debate・verify）用
    pub claude_bin: String,
    pub fable_timeout: i64,
    pub debate_max_bytes: i64,
    pub parallel: usize,
}

fn env(k: &str) -> Option<String> {
    std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
}

fn int_env(k: &str, default: i64) -> i64 {
    match env(k) {
        Some(v) if !v.is_empty() => v.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

/// HOME（無い・空・"/" ならだめ）→ passwd のホーム（Python 版の Path.home() と同じ順）
fn resolve_home() -> Option<PathBuf> {
    let good = |h: &str| !h.is_empty() && h != "/" && h.starts_with('/');
    if let Some(h) = env("HOME").filter(|h| good(h)) {
        return Some(PathBuf::from(h));
    }
    if env("AGY_TEST_NO_PASSWD").is_some() {
        return None; // テスト用: passwd を引かない
    }
    passwd_home().filter(|h| good(h)).map(PathBuf::from)
}

fn passwd_home() -> Option<String> {
    use std::ffi::CStr;
    let mut buf = vec![0u8; 16384];
    // SAFETY: 0 初期化した passwd と、十分な大きさの buf を渡す。成功時だけ pw_dir を読む
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(libc::getuid(), &mut pwd, buf.as_mut_ptr() as *mut libc::c_char, buf.len(), &mut res);
        if rc != 0 || res.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        Some(CStr::from_ptr(pwd.pw_dir).to_string_lossy().into_owned())
    }
}

/// AGY_SANDBOX_RO を空白・`,`・`:` で区切る。存在しないパスは WARN を 1 行出して無視
fn ro_extra(home: &std::path::Path) -> Vec<String> {
    let raw = env("AGY_SANDBOX_RO").unwrap_or_default();
    let mut out = Vec::new();
    for p in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ':').filter(|x| !x.is_empty()) {
        let full = if std::path::Path::new(p).is_absolute() { PathBuf::from(p) } else { home.join(p) };
        if full.exists() {
            out.push(p.to_string());
        } else {
            eprintln!("WARN: AGY_SANDBOX_RO: {} が無いので無視する", p);
        }
    }
    out
}

pub fn cfg() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let session = match env("CLAUDE_SESSION_ID") {
            Some(v) if !v.is_empty() => v,
            _ => chrono::Local::now().format("%Y%m%d").to_string(),
        };
        let (home, home_ok) = match resolve_home() {
            Some(h) => (h, true),
            None => (PathBuf::from("/"), false),
        };
        Config {
            agy_bin: env("AGY_BIN").unwrap_or_else(|| "agy".into()),
            session,
            write_commands_env: env("AGY_WRITE_COMMANDS"),
            sandbox: env("AGY_SANDBOX").unwrap_or_else(|| "auto".into()),
            sandbox_ro_extra: ro_extra(&home),
            timeout_env: env("AGY_TIMEOUT").unwrap_or_default(),
            stall_secs: int_env("AGY_STALL_SECS", 600).max(0),
            full_lines: int_env("AGY_FULL_LINES", 40).max(0) as usize,
            warn_files: int_env("AGY_WARN_FILES", 80).max(0) as usize,
            agy_home: env("AGY_HOME").unwrap_or_default(),
            presend_cmd: env("AGY_PRESEND_CMD").unwrap_or_default(),
            pass_env: env("AGY_PASS_ENV")
                .unwrap_or_default()
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            home,
            home_ok,
            claude_bin: env("AGY_CLAUDE_BIN").unwrap_or_else(|| "claude".into()),
            fable_timeout: match int_env("AGY_FABLE_TIMEOUT", 600) {
                0 => 600,
                n => n,
            },
            debate_max_bytes: match int_env("AGY_DEBATE_MAX_BYTES", 300000) {
                0 => 300000,
                n => n,
            },
            parallel: int_env("AGY_PARALLEL", 3).max(1) as usize,
        }
    })
}

pub const WRITE_COMMANDS_DEFAULT: &str = "ls cat grep find python3 pytest uv";

/// 道具の置き場（存在しないものは箱に足さない）。.rustup が無いと箱の中の cargo が「rustup could not choose a version」で落ちる
pub const HOME_RO_DEFAULT: [&str; 13] = [
    ".local/bin",
    ".local/lib",
    ".local/share/uv",
    ".local/share/mise",
    ".cargo/bin",
    ".rustup",
    ".nvm",
    ".pyenv",
    ".rbenv",
    ".volta",
    ".local/share/fnm",
    ".config/antigravity",
    ".gemini/config",
];

pub fn efforts(model: &str) -> Option<&'static [&'static str]> {
    match model {
        "hydrogen" | "neon" => Some(&["low", "medium", "high", "xhigh"]),
        "carbon" => Some(&["low", "medium", "high"]),
        _ => None,
    }
}

pub fn default_effort(model: &str) -> &'static str {
    match model {
        "carbon" => "medium",
        _ => "high",
    }
}

pub fn default_timeout(model: &str) -> i64 {
    match model {
        "hydrogen" => 900,
        "neon" => 1800,
        _ => 3600,
    }
}

pub const HDR: [&str; 14] = [
    "time", "id", "model", "effort", "mode", "auto", "status", "seconds", "session", "in_tok", "out_tok", "think_tok",
    "cache_tok", "turns",
];

/// 箱に写す agy の状態（~/.gemini/antigravity-cli）から除くもの。ログ・全プロジェクトの会話と要約・履歴・作業の記憶は
/// agy が動くのに要らない（実測 2026-12-04：除いても read・write・--continue が動いた）。--continue の会話は .agy/conv から入れる
pub const STATE_SKIP: [&str; 13] = [
    "log",
    "conversations",
    "brain",
    "history.jsonl",
    "crashes",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "jetbox_summaries_proto.pb",
    "implicit",
    "persistent_terminals",
    "presence",
    "cli.log",
];

/// --test の最初の write に足す一文（{cmd} はテストのコマンド）
pub const TEST_NOTE: &str = "\n\nテストについて: 作業のあとに agy-run が `{cmd}` を箱の中（ネットなし）で流し、落ちたら出力を返す。自分で何度も走らせなくてよい（確かめるなら最後に 1 回まで）。";

pub const SUMMARY_RULE: &str = "

---
作業の最後に、必ず次の見出しで結果をまとめること:
## 要約
（5行以内・各行は短く。質問への答え・結論そのものをここに書く（「答えました」だけにしない）。変更したファイルがあれば列挙。未解決の点があれば明記）
ファイルを示すときは、作業ディレクトリからの相対パスと行番号で書く（例: src/a.py:120）。file:// のリンクや絶対パスにしない。";

/// write の結果をコミットするときの git add。検証で動かしたときに機械が作るもの（__pycache__・*.pyc・各種キャッシュ・
/// .venv）はプロジェクトの .gitignore に無くても入れない（Gemini が確かめに python で import すると .pyc が混ざっていた）
pub const COMMIT_ADD: [&str; 11] = [
    "add",
    "-A",
    "--ignore-errors",
    "--",
    ".",
    ":(exclude,glob)**/__pycache__/**",
    ":(exclude,glob)**/*.py[co]",
    ":(exclude,glob)**/.pytest_cache/**",
    ":(exclude,glob)**/.ruff_cache/**",
    ":(exclude,glob)**/.mypy_cache/**",
    ":(exclude,glob)**/.venv/**",
];

/// 点検しない（中身が多い・機械が作る）ディレクトリ（ASCII 順）
pub const SKIP_DIRS: [&str; 8] =
    [".agy", ".git", ".mypy_cache", ".pytest_cache", ".venv", "__pycache__", "node_modules", "venv"];
pub const SCAN_MAX_FILES: usize = 20000;
pub const SCAN_CHUNK: u64 = 1_000_000;
pub const SCAN_OVERLAP: u64 = 4096;

pub fn is_skip_dir(n: &str) -> bool {
    SKIP_DIRS.contains(&n)
}

/// ^[A-Za-z0-9_-]{1,128}$（会話 id・実行 id）
pub fn is_id(x: &str) -> bool {
    !x.is_empty() && x.len() <= 128 && x.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub const USAGE: &str = include_str!("usage.txt");

/// usage.txt のうち、サブコマンド `sub` の使い方の部分（見出しの行とその続き・「sub:」の説明）。無ければ全体
pub fn usage_for(sub: &str) -> String {
    let sub_names = ["advise", "batch", "budget", "clean", "debate", "handoff", "quota", "review", "route", "stats", "statusline", "verify"];
    if !sub_names.contains(&sub) {
        return USAGE.to_string();
    }
    let head = format!("  agy-run.sh {} ", sub);
    let extra: [String; 2] = [format!("  {}:", sub), format!("  {} の", sub)];
    let mut out = String::from("使い方:\n");
    let lines: Vec<&str> = USAGE.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with(&head) || l.trim_end() == head.trim_end() || extra.iter().any(|e| l.starts_with(e.as_str())) {
            out.push_str(l);
            out.push('\n');
            while i + 1 < lines.len() && lines[i + 1].starts_with("    ") {
                i += 1;
                out.push_str(lines[i]);
                out.push('\n');
            }
        }
        i += 1;
    }
    out
}
