//! agy-run — 公式の agy（Antigravity CLI）を改造せずに呼ぶ共通の入口（Rust 版・前半）
//!
//! agy-run の本体（以前は Python 版 scripts/agy-run.py と同じ動きにしていた。Python 版は 1.14.14 で消した）。
//! batch・debate・verify は自分自身を子として呼ぶ（Python 版の child_call と同じ形）。review は Rust 版だけの追加。

mod advise;
mod agy;
mod batch;
mod budget;
mod bundle;
mod child;
mod clean;
mod config;
mod debate;
mod deny;
mod fix;
mod guard;
mod handoff;
mod quota;
mod record;
mod review;
mod route;
mod run;
mod sandbox;
mod scan;
mod util;
mod verify;

use std::path::PathBuf;

use config::{cfg, usage_for, USAGE};
use run::{git, git_ok, Env};
use util::*;

fn expanduser(p: &str) -> PathBuf {
    if p == "~" {
        return cfg().home.clone();
    }
    if let Some(r) = p.strip_prefix("~/") {
        return cfg().home.join(r);
    }
    PathBuf::from(p)
}

fn fail(msg: &str) -> ! {
    say_err(&format!("ERROR: {}", msg));
    guard::cleanup_all();
    std::process::exit(1)
}

fn real_main(argv: Vec<String>) -> i32 {
    // --help・-h: 何も作らずに、そのサブコマンドの使い方を出す
    if argv.iter().skip(1).any(|a| a == "--help" || a == "-h") || matches!(argv.first().map(|x| x.as_str()), Some("--help" | "-h")) {
        use std::io::Write;
        let sub = argv.first().map(|x| x.as_str()).unwrap_or("");
        let _ = std::io::stdout().write_all(usage_for(sub).as_bytes());
        return 0;
    }
    match argv.first().map(|x| x.as_str()) {
        Some("budget") => return budget::do_budget(&argv[1..]),
        Some("statusline") => return quota::do_statusline(),
        Some("quota") => return quota::do_quota(&argv[1..]),
        Some("route") => return route::do_route(&argv[1..]),
        _ => {}
    }
    let in_git = git_ok(&["rev-parse", "--show-toplevel"], None);
    let root = if in_git {
        match git(&["rev-parse", "--show-toplevel"], None, true) {
            Ok(r) => PathBuf::from(r),
            Err(e) => fail(&e),
        }
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    };
    let c = cfg();
    let base = if c.agy_home.is_empty() { root.join(".agy") } else { realpath(&expanduser(&c.agy_home)) };
    if base == root.join(".agy") {
        // リポジトリに入っている .agy（記録・会話の写し）は、他人が仕込めるので使わない
        let linked = std::fs::symlink_metadata(&base).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        let tracked = in_git && git(&["ls-files", "--", ".agy"], Some(&root), false).map(|o| !o.trim().is_empty()).unwrap_or(false);
        if linked || tracked {
            fail("ERROR: このリポジトリの .agy/ がリンクか git の管理下にある（他人が仕込んだ記録の恐れ）。消すか AGY_HOME で別の場所を指定する");
        }
    }
    let log = match record::open_log(&base) {
        Ok(l) => l,
        Err(e) => fail(&os_err(&e, &s(&base))),
    };
    if in_git && base == root.join(".agy") {
        // .agy を git の管理対象から外す（コミットに混ざらないように）
        let ex = match git(&["rev-parse", "--git-common-dir"], Some(&root), true) {
            Ok(x) => PathBuf::from(x),
            Err(e) => fail(&e),
        };
        let ex = if ex.is_absolute() { ex } else { root.join(ex) }.join("info").join("exclude");
        let cur = std::fs::read_to_string(&ex).unwrap_or_default();
        if !cur.lines().any(|l| l == ".agy/") {
            use std::io::Write;
            let r = ex
                .parent()
                .map(std::fs::create_dir_all)
                .unwrap_or(Ok(()))
                .and_then(|_| std::fs::OpenOptions::new().append(true).create(true).open(&ex))
                .and_then(|mut f| f.write_all(b".agy/\n"));
            if let Err(e) = r {
                fail(&os_err(&e, &s(&ex)));
            }
        }
    }
    let env = Env { in_git, root, base, log };

    match argv.first().map(|x| x.as_str()) {
        Some("stats") => {
            say(&budget::summary_line());
            record::stats(&env.log);
            record::stats_outcomes(&env.log);
            record::stats_advice(&env.base);
            return 0;
        }
        Some("clean") => return clean::do_clean(&env, &argv[1..]),
        Some("debate") => return debate::do_debate(&env, &argv[1..]),
        Some("verify") => return verify::do_verify(&env, &argv[1..]),
        Some("advise") => return advise::do_advise(&env, &argv[1..]),
        Some("review") => return review::do_review(&env, &argv[1..]),
        Some("handoff") => return handoff::do_handoff(&env, &argv[1..]),
        Some("batch") => {
            let json = argv.len() == 3 && argv[2] == "--json";
            if argv.len() != 2 && !json {
                die("使い方: agy-run.sh batch <tasks.json> [--json]", 2);
            }
            return batch::run_batch(&env, &argv[1], json);
        }
        _ => {}
    }
    if argv.len() < 3 {
        use std::io::Write;
        let _ = std::io::stdout().write_all(USAGE.as_bytes());
        return 2;
    }
    let argv = run::normalize_argv(&argv);
    fix::run_with_test(&env, &argv)
}

fn main() {
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let code = real_main(argv);
    std::process::exit(code);
}
