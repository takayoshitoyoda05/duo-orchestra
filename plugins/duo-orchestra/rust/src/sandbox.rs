//! 箱（bwrap）

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::config::{cfg, HOME_RO_DEFAULT};
use crate::util::{realpath, under};

/// agy の認証の置き場。agy の箱にだけ戻す（テスト用の箱には戻さない）
const AGY_AUTH_DIRS: [&str; 2] = [".config/antigravity", ".gemini/config"];

fn ro_dirs(for_agy: bool) -> Vec<PathBuf> {
    let c = cfg();
    HOME_RO_DEFAULT
        .iter()
        .filter(|x| for_agy || !AGY_AUTH_DIRS.contains(x))
        .map(|x| x.to_string())
        .chain(c.sandbox_ro_extra.iter().cloned())
        .map(|p| if Path::new(&p).is_absolute() { PathBuf::from(p) } else { c.home.join(p) })
        .collect()
}

/// 箱に渡す環境変数の名前（完全一致）。agy もテストも要るもの
const ENV_BASE: [&str; 7] = ["PATH", "HOME", "LANG", "TERM", "TZ", "USER", "LOGNAME"];
/// agy にだけ渡すもの。agy の認証・設定・通信に要る（~/.gemini/antigravity-cli・~/.config/antigravity は
/// ファイルなので環境変数は不要だが、agy のバイナリが読む名前を残す）。テストには渡さない
const ENV_AGY: [&str; 13] = [
    "GEMINI_API_KEY", "AGY_ADC_AUTH", "AGY_ACCOUNT", "GOOGLE_GEMINI_BASE_URL", "GOOGLE_GENAI_USE_ENTERPRISE",
    "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// 箱の中に渡す (名前, 値)。LC_*・小文字のプロキシ名・AGY_PASS_ENV の名前も含む。値が無いものは渡さない
/// 箱（bwrap）を起こす Command の環境を、渡してよいものだけにする
pub fn box_env(c: &mut std::process::Command, for_agy: bool) {
    c.env_clear().envs(passed_env(for_agy));
}

pub fn passed_env(for_agy: bool) -> Vec<(String, OsString)> {
    let extra = &cfg().pass_env;
    let lower = ["http_proxy", "https_proxy", "no_proxy"];
    let mut v: Vec<(String, OsString)> = Vec::new();
    for (k, val) in std::env::vars_os() {
        let k = match k.into_string() {
            Ok(k) => k,
            Err(_) => continue,
        };
        let ok = ENV_BASE.contains(&k.as_str())
            || k.starts_with("LC_")
            || extra.iter().any(|x| *x == k)
            || (for_agy
                && (ENV_AGY.contains(&k.as_str())
                    || lower.contains(&k.as_str())
                    || k.starts_with("AGY_FAKE_"))); // AGY_FAKE_ はテストの偽の agy 用
        if ok && !k.contains(['=', '\0']) && !val.as_encoded_bytes().contains(&0) {
            v.push((k, val));
        }
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// 箱の中でその場所が隠れて読めないか（build_box と同じ並び：隠す場所の中でも戻した場所は見える）
pub fn box_hidden(t: &Path, cover: &[PathBuf]) -> bool {
    let home = &cfg().home;
    let mut back = ro_dirs(true);
    back.push(home.join(".gemini").join("antigravity-cli")); // build_box が agy の状態の写しを同じ場所に bind する
    if back.iter().any(|b| b.exists() && under(t, &realpath(b))) {
        return false;
    }
    let mut hidden: Vec<PathBuf> =
        ["/home", "/mnt", "/media", "/srv", "/tmp", "/run"].iter().map(PathBuf::from).collect();
    hidden.push(home.clone());
    hidden.extend(cover.iter().cloned());
    hidden.iter().any(|h| under(t, &realpath(h)))
}

/// システムの場所（/usr /etc など）は読み取り専用で見せ、人のデータがある場所は空にして要るものだけ戻す。
/// 書けるのは worktree（write のみ）と agy の状態の使い捨ての写しだけ。ネットは agy に要るので残す
/// （残る穴：抽象名前空間の UNIX ソケットは --unshare-net でないと塞げない。agy 自身が箱の中から Gemini と通信するので
/// agy の箱には付けられない。テストの箱（fix.rs）は --unshare-net を付けている。認証の置き場はテストの箱には戻さない）
pub fn build_box(
    mode: &str,
    dir: &Path,
    cover: &[PathBuf],
    hide: &[PathBuf],
    state: Option<&Path>,
    for_agy: bool,
) -> Vec<OsString> {
    let home = &cfg().home;
    let mut b: Vec<OsString> = Vec::new();
    let mut add = |xs: &[&str]| {
        for x in xs {
            b.push(OsString::from(x));
        }
    };
    add(&[
        "bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--tmpfs", "/run",
        // /run: 他の Claude セッション・ssh-agent・dbus・WSL の Windows 連携
        "--new-session", "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--die-with-parent",
    ]);
    // 環境変数は bwrap を起こす側（box_env）で空にして要るものだけ渡す。--clearenv は箱の中の子にしか効かず、
    // 箱の PID 1（bwrap 自身）の /proc/1/environ から呼び出し元の全部が読めた。--setenv は ps に値が出る
    // 人のデータがある場所を空に：全員のホーム・Windows のドライブ（/mnt/c 等）・外付け・/srv、と cover（リポジトリ本体など）
    let mut tops: Vec<PathBuf> = ["/home", "/mnt", "/media", "/srv"].iter().map(PathBuf::from).collect();
    tops.push(home.clone());
    tops.extend(cover.iter().cloned());
    for d in &tops {
        if d.is_dir() {
            b.push("--tmpfs".into());
            b.push(d.as_os_str().to_os_string());
        }
    }
    // 道具の置き場だけ読み取り専用で戻す
    for src in ro_dirs(for_agy) {
        if src.exists() {
            b.push("--ro-bind".into());
            b.push(src.as_os_str().to_os_string());
            b.push(src.as_os_str().to_os_string());
        }
    }
    // agy の状態は使い捨ての写し（中で書いた設定・プラグイン・記憶は本物に残らない）
    if let Some(st) = state {
        b.push("--bind".into());
        b.push(st.as_os_str().to_os_string());
        b.push(home.join(".gemini").join("antigravity-cli").into_os_string());
    }
    b.push(if mode == "write" { "--bind" } else { "--ro-bind" }.into());
    b.push(dir.as_os_str().to_os_string());
    b.push(dir.as_os_str().to_os_string());
    // 見せる場所の中で隠すもの（.git・点検しなかったディレクトリ）
    for h in hide {
        if h.is_file() {
            b.push("--ro-bind".into());
            b.push("/dev/null".into());
            b.push(h.as_os_str().to_os_string());
        } else {
            b.push("--tmpfs".into());
            b.push(h.as_os_str().to_os_string());
        }
    }
    b.push("--chdir".into());
    b.push(dir.as_os_str().to_os_string());
    b
}
