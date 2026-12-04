//! 助言役（アドバイザー）：詰まったときに Fable（Claude）か Carbon（Gemini）へ短い見立てを聞く。
//! 作業はさせない（道具なし・コードは書かせない・15 行まで）。自動で呼ぶのは詰まったときだけ
//! （--test の直しが 1 回失敗したとき・handoff の前）。相手は残り枠で選び、片側に寄りきらない（もう一方にも 4 回に 1 回）。

use crate::child::child_call;
use crate::guard::Guard;
use crate::quota::Decision;
use crate::record::append_row;
use crate::run::Env;
use crate::util::*;

const ADVISOR_PROMPT: &str = "あなたは助言役。作業者（別のモデル）が下の作業で詰まっている。あなたは作業しない：ファイルを読みに行かず、コードも書かない。\
下の材料だけから、作業者が次の 1 手で何をすべきかを短く助言する。\n\
形式（全体で 15 行まで。それより長いと 20 行で切る）:\n\
## 見立て\n（失敗の原因として一番ありそうなもの。根拠になる材料の箇所を挙げる。確かでないなら確かでないと書く）\n\
## 次にすること\n（具体的に 1〜3 点。どのファイルのどこを・どう変えるか、または何を確かめるか）\n\
## 避けること\n（同じ失敗を繰り返しそうな直し方があれば 1 点）\n\n";

const MAX_MATERIAL: usize = 60_000;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Who {
    Fable,
    Carbon,
}

impl Who {
    pub fn name(self) -> &'static str {
        match self {
            Who::Fable => "fable",
            Who::Carbon => "carbon",
        }
    }
}

/// 自動の助言の上限。出過ぎないように（1 依頼あたり 1〜2 回）
/// - 1 つの作業（最初の write の worktree の id。直し・handoff・--from の続きも同じ）で AGY_ADVISOR_PER_TASK 回（既定 2）
/// - 全体で直近 1 時間に AGY_ADVISOR_PER_HOUR 回（既定 6。batch・devaccel の並列で一斉に詰まったときに束で呼ばない）
fn limit(name: &str, def: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(def)
}

fn task_log(env: &Env, task: &str) -> std::path::PathBuf {
    env.base.join("runs").join(format!("{}.advice", task))
}

fn hour_log() -> Option<std::path::PathBuf> {
    crate::quota::state_dir().map(|d| d.join("advise-calls.log"))
}

/// 自動で聞いてよいか。だめなら理由
pub fn allowed(env: &Env, task: &str) -> Result<(), String> {
    allowed_opt(env, Some(task))
}

/// task が None（作業に結びつかない手動の問い）なら 1 時間の上限だけ
pub fn allowed_opt(env: &Env, task: Option<&str>) -> Result<(), String> {
    if let Some(task) = task {
        let per_task = limit("AGY_ADVISOR_PER_TASK", 2);
        let n_task = std::fs::read_to_string(task_log(env, task)).map(|s| s.lines().count()).unwrap_or(0);
        if n_task >= per_task {
            return Err(format!("この作業ではもう {} 回聞いた（AGY_ADVISOR_PER_TASK={}）", n_task, per_task));
        }
    }
    let per_hour = limit("AGY_ADVISOR_PER_HOUR", 6);
    if let Some(p) = hour_log() {
        let now = crate::quota::now_utc_secs();
        let n = std::fs::read_to_string(&p)
            .map(|s| s.lines().filter_map(|l| l.split_whitespace().next()?.parse::<i64>().ok()).filter(|t| now - *t < 3600).count())
            .unwrap_or(0);
        if n >= per_hour {
            return Err(format!("直近 1 時間に全体で {} 回聞いた（AGY_ADVISOR_PER_HOUR={}）", n, per_hour));
        }
    }
    Ok(())
}

/// 聞いた回数を残す（作業ごと・全体）
fn note_call(env: &Env, task: Option<&str>, who: Who) {
    use std::io::Write as _;
    let now = crate::quota::now_utc_secs();
    if let Some(t) = task {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(task_log(env, t)) {
            let _ = writeln!(f, "{} {}", now, who.name());
        }
    }
    if let Some(p) = hour_log() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        // 古い行は落とす（1 時間より前）。並列で書いても 1 行ずつの追記なので壊れない
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
            let _ = writeln!(f, "{} {}", now, who.name());
        }
        if let Ok(s) = std::fs::read_to_string(&p) {
            if s.lines().count() > 200 {
                let keep: Vec<&str> = s.lines().filter(|l| l.split_whitespace().next().and_then(|x| x.parse::<i64>().ok()).map(|t| now - t < 3600).unwrap_or(false)).collect();
                let _ = std::fs::write(&p, keep.join("\n") + "\n");
            }
        }
    }
}

/// 作業の id（最初の write の worktree の id）
/// handoff の --from の続きは別の worktree になるので、meta の from を根までたどる（同じ作業として数える）
pub fn task_id(env: &Env, id: &str) -> String {
    let mut cur = id.to_string();
    for _ in 0..20 {
        let Some(m) = crate::child::read_meta(&env.base, &cur) else { break };
        let wt = m.get("wt_rid").and_then(|x| x.as_str()).unwrap_or(&cur).to_string();
        let wm = if wt != cur { crate::child::read_meta(&env.base, &wt) } else { Some(m.clone()) };
        let from = wm.as_ref().and_then(|x| x.get("from").and_then(|v| v.as_str()).map(String::from))
            .or_else(|| m.get("from").and_then(|v| v.as_str()).map(String::from));
        match from {
            Some(f) if f != cur && f != wt => cur = f,
            _ => return wt,
        }
    }
    cur
}

fn advice_log(env: &Env, task: &str) -> std::path::PathBuf {
    env.base.join("runs").join(format!("{}.advice.md", task))
}

/// 助言を自動で使ってよいか（AGY_ADVISOR=0 で切る）
pub fn auto_enabled() -> bool {
    std::env::var("AGY_ADVISOR").map(|v| v.trim() != "0").unwrap_or(true)
}

/// 相手を選ぶ。AGY_ADVISOR=fable|carbon で固定。そうでなければ残り枠で：Claude を節約 → Carbon、Gemini を節約 → Fable、
/// 釣り合い → Fable（1 回 1 分ほどで速い）。枠切れの側は使わない。どちらでもない回の 4 回に 1 回はもう一方へ（寄りきらない）
pub fn pick() -> (Option<Who>, String) {
    match std::env::var("AGY_ADVISOR").as_deref().map(str::trim) {
        Ok("fable") => return (Some(Who::Fable), "AGY_ADVISOR".into()),
        Ok("carbon") => return (Some(Who::Carbon), "AGY_ADVISOR".into()),
        Ok("0") => return (None, "AGY_ADVISOR=0".into()),
        _ => {}
    }
    let (b, _) = crate::budget::resolve();
    let (target, g_exh, c_exh) = match b {
        crate::budget::Budget::Claude => (Decision::Claude, false, false),
        crate::budget::Budget::Gemini => (Decision::Gemini, false, false),
        _ => {
            if crate::quota::quota_disabled() {
                (Decision::Balanced, false, false)
            } else {
                let d = crate::quota::evaluate_auto(false, false);
                (d.target, d.gemini_exhausted, d.claude_exhausted)
            }
        }
    };
    if g_exh && c_exh {
        return (None, "両方の枠切れ".into());
    }
    if g_exh {
        return (Some(Who::Fable), "Gemini の枠切れ".into());
    }
    if c_exh {
        return (Some(Who::Carbon), "Claude の枠切れ".into());
    }
    let pref = if target == Decision::Claude { Who::Carbon } else { Who::Fable };
    let other = if pref == Who::Fable { Who::Carbon } else { Who::Fable };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    if (nanos / 1000) % 4 == 0 {
        (Some(other), "寄りきらないための混ぜ".into())
    } else {
        (Some(pref), format!("配分 {}", crate::budget::target_label(target).0))
    }
}

/// 材料を渡して助言をもらう。秘密情報らしいものがあれば送らない。失敗したら None（作業は止めない）
/// deny_cli: --deny の語（AGY_DENY_WORDS・deny-words ファイルの語も合わせて調べる）
pub fn ask(env: &Env, who: Who, material: &str, label: &str, deny_cli: &[String], task: Option<&str>) -> Option<String> {
    ask_inner(env, who, material, label, deny_cli, task, true)
}

fn exhausted(who: Who) -> bool {
    if crate::quota::quota_disabled() {
        return false;
    }
    let d = crate::quota::evaluate_auto(false, false);
    match who {
        Who::Fable => d.claude_exhausted,
        Who::Carbon => d.gemini_exhausted,
    }
}

fn ask_inner(env: &Env, who: Who, material: &str, label: &str, deny_cli: &[String], task: Option<&str>, fallback: bool) -> Option<String> {
    let mut m: String = material.to_string();
    if m.len() > MAX_MATERIAL {
        let mut cut = MAX_MATERIAL;
        while !m.is_char_boundary(cut) {
            cut -= 1;
        }
        m.truncate(cut);
        m.push_str("\n…（以下略）\n");
    }
    let labels = crate::scan::secret_labels(m.as_bytes());
    if !labels.is_empty() {
        say(&format!("WARN: 助言役に送る材料に秘密情報らしいもの（{}）があるので、助言は聞かない", labels.join("・")));
        return None;
    }
    // 止める語（--deny・AGY_DENY_WORDS・deny-words）も、ほかの送信と同じく効かせる
    let words = crate::deny::collect(deny_cli);
    if !crate::deny::check(&words, &Vec::new(), &m).is_empty() {
        say("WARN: 助言役に送る材料に止める語（deny）があるので、助言は聞かない");
        return None;
    }
    // 運用側の送信前の検査（AGY_PRESEND_CMD）も、ほかの送信と同じく通す
    if !crate::config::cfg().presend_cmd.is_empty() {
        let d = crate::util::mkdtemp("agy-advise-check.").ok()?;
        let r = std::fs::write(d.join("material.md"), &m)
            .map_err(|e| ("書けない".to_string(), e.to_string()))
            .and_then(|_| crate::run::presend(&d, &env.root));
        let _ = std::fs::remove_dir_all(&d);
        if let Err((pc, _)) = r {
            say(&format!("WARN: 送信前の検査（AGY_PRESEND_CMD）が助言役への材料を止めた（終了コード {}）ので、助言は聞かない", pc));
            return None;
        }
    }
    let prompt = format!("{}{}", ADVISOR_PROMPT, m);
    if fallback {
        note_call(env, task, who); // 1 回の相談として数える（もう一方へ回した分は数えない）
    }
    // 待ち時間は短く（実測 14〜20 秒）。詰まった流れを長く止めない
    let tmo: i64 = std::env::var("AGY_ADVISOR_TIMEOUT").ok().and_then(|v| v.trim().parse().ok()).filter(|v: &i64| *v > 0).unwrap_or(120);
    say(&format!("--- 助言（{}・{}） ---", who.name(), label));
    let t0 = std::time::Instant::now();
    let text = match who {
        Who::Fable => {
            let cwd = crate::util::mkdtemp("agy-advise.").ok()?;
            let _g = Guard::dir(&cwd);
            let model = std::env::var("AGY_ADVISOR_FABLE_MODEL").unwrap_or_else(|_| "claude-fable-5-2".into());
            let r = crate::debate::fable_call_t(&model, &crate::debate::uuid4(), false, &prompt, &cwd, tmo);
            let opt = |v: &Option<serde_json::Value>| match v {
                None | Some(serde_json::Value::Null) => String::new(),
                Some(x) => pyfmt(Some(x)),
            };
            let row = vec![
                iso_now(),
                format!("advise-{}", std::process::id()),
                "fable".to_string(),
                model.clone(),
                "advise".to_string(),
                "0".to_string(),
                if r.ok { "ok" } else { "fail" }.to_string(),
                r.sec.to_string(),
                crate::config::cfg().session.clone(),
                opt(&r.in_tok),
                opt(&r.out_tok),
                String::new(),
                opt(&r.cache),
            ];
            if let Ok(log) = crate::record::open_log(&env.base) {
                let _ = append_row(&log, &row);
            }
            if !r.ok {
                say(&format!("WARN: 助言（fable）が失敗: {}", r.err));
                return fall(env, who, &m, label, deny_cli, task, fallback);
            }
            r.text
        }
        Who::Carbon => {
            let d = crate::util::mkdtemp("agy-advise.").ok()?;
            let _g = Guard::dir(&d);
            let effort = std::env::var("AGY_ADVISOR_CARBON").unwrap_or_else(|_| "low".into());
            // 子の時間切れを助言用に短くする（子は環境変数を受け継ぐ。終わったら戻す）
            let prev_t = std::env::var_os("AGY_TIMEOUT");
            std::env::set_var("AGY_TIMEOUT", tmo.to_string());
            let r = child_call(&format!("carbon:{}", effort), &prompt, &env.base, &["--dir".to_string(), s(&d)]);
            match prev_t {
                Some(v) => std::env::set_var("AGY_TIMEOUT", v),
                None => std::env::remove_var("AGY_TIMEOUT"),
            }
            if !r.ok {
                say(&format!("WARN: 助言（carbon）が失敗（終了コード {}）", r.rc));
                return fall(env, who, &m, label, deny_cli, task, fallback);
            }
            crate::verify::strip_summary(&r.text)
        }
    };
    let lines: Vec<&str> = text.trim().lines().take(20).collect();
    let out = lines.join("\n");
    if out.trim().is_empty() {
        return None;
    }
    say(&format!("（{}s）\n{}", t0.elapsed().as_secs(), out));
    // 次に聞くとき「前に聞いた助言（効かなかった）」として材料に足す
    if let Some(tk) = task {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(advice_log(env, tk)) {
            let _ = writeln!(f, "### {}（{}）\n{}\n", who.name(), label, out);
        }
    }
    Some(out)
}

/// 失敗したら、もう一方へ 1 回だけ回す（枠切れなら回さない）
fn fall(env: &Env, who: Who, m: &str, label: &str, deny_cli: &[String], task: Option<&str>, fallback: bool) -> Option<String> {
    if !fallback || std::env::var("AGY_ADVISOR").map(|v| v.trim() == "fable" || v.trim() == "carbon").unwrap_or(false) {
        return None;
    }
    let other = if who == Who::Fable { Who::Carbon } else { Who::Fable };
    if exhausted(other) {
        return None;
    }
    say(&format!("（もう一方の助言役 {} に回す）", other.name()));
    ask_inner(env, other, m, label, deny_cli, task, false)
}

/// agy-run.sh advise "<問い>" [--from <write の id>] [--to fable|carbon]
/// 司令塔が詰まったとき（debug で原因が絞れない等）に呼ぶ。--from なら元の依頼・差分・最後のテストの出力を材料に足す
pub fn do_advise(env: &Env, args: &[String]) -> i32 {
    let mut q: Option<String> = None;
    let mut from: Option<String> = None;
    let mut to: Option<Who> = None;
    let mut deny: Vec<String> = Vec::new();
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--from" if i + 1 < args.len() => {
                from = Some(args[i + 1].clone());
                i += 1;
            }
            "--force" => force = true,
            "--deny" if i + 1 < args.len() => {
                deny.push(args[i + 1].clone());
                i += 1;
            }
            "--to" if i + 1 < args.len() => {
                to = match args[i + 1].as_str() {
                    "fable" => Some(Who::Fable),
                    "carbon" => Some(Who::Carbon),
                    _ => die("ERROR: --to は fable|carbon", 2),
                };
                i += 1;
            }
            a if q.is_none() && !a.starts_with("--") => q = Some(a.to_string()),
            a => die(&format!("ERROR: 知らない引数: {}", a), 2),
        }
        i += 1;
    }
    let q = q.unwrap_or_else(|| die("使い方: agy-run.sh advise \"<問い>\" [--from <write の id>] [--to fable|carbon] [--deny <語>] [--force]", 2));
    let mut material = format!("## 作業者の問い\n{}\n", q);
    if let Some(id) = &from {
        match from_material(env, id, None) {
            Some(m) => material.push_str(&m),
            None => die(&format!("ERROR: {} の記録が読めない", id), 1),
        }
    }
    let who = match to {
        Some(w) => w,
        None => match pick() {
            (Some(w), why) => {
                say(&format!("（助言役: {}・{}）", w.name(), why));
                w
            }
            (None, why) => die(&format!("ERROR: 助言役を使えない（{}）", why), 1),
        },
    };
    let tid = from.as_ref().map(|f| task_id(env, f));
    // 手で呼ぶときも上限を通す（Carbon・Fable は詰まったときだけ。超えて聞くなら --force：フックが利用者に確認する）
    if !force {
        if let Err(why) = allowed_opt(env, tid.as_deref()) {
            die(&format!("ERROR: 助言役の上限（{}）。それでも聞くなら --force（利用者の確認が要る）", why), 3);
        }
    }
    if to.is_some() {
        std::env::set_var("AGY_ADVISOR", who.name()); // --to で固定したときは、失敗してももう一方へ回さない
    }
    match ask(env, who, &material, "手動", &deny, tid.as_deref()) {
        Some(_) => 0, // 助言は ask が表示済み
        None => 1,
    }
}

/// write の記録から材料を作る：元の依頼・元のコミット（--from も根までたどる）からの差分・最後のテストの出力の末尾・前に聞いた助言。
/// test_log: 今のテストの出力（fix から。無ければ記録の連鎖から探す）
pub fn from_material(env: &Env, id: &str, test_log: Option<&std::path::Path>) -> Option<String> {
    let src = crate::handoff::load_source(env, id).ok()?;
    let task = src.task().unwrap_or_default();
    let mut m = format!("\n## 元の依頼\n{}\n", task);
    if let Some(commit) = crate::handoff::base_commit(env, &src) {
        if let Some(d) = safe_diff(env, &commit, &format!("refs/heads/{}", src.branch)) {
            m.push_str(&format!("\n## 作業者のここまでの変更（元のコミットからの差分）\n```diff\n{}\n```\n", d));
        }
    }
    let tail: Vec<String> = match test_log {
        Some(p) => {
            let data = std::fs::read(p).unwrap_or_default();
            let lines: Vec<String> = crate::fix::tail_pub(&data).lines().map(String::from).collect();
            crate::handoff::scrub(&lines)
        }
        None => crate::handoff::last_test(env, &src).1,
    };
    if !tail.is_empty() {
        m.push_str(&format!("\n## 最後のテストの出力（末尾。秘密情報らしい行は省いた）\n```\n{}\n```\n", tail.join("\n")));
    }
    if let Ok(prev) = std::fs::read_to_string(advice_log(env, &task_id(env, id))) {
        if !prev.trim().is_empty() {
            m.push_str(&format!("\n## 前に聞いた助言（これに従った直しでも通らなかった。別の見立てを考える）\n{}\n", prev.trim()));
        }
    }
    Some(m)
}

/// 元のコミットから tip までの差分。名前が秘密情報のファイルは外す（改名も別々に数える --no-renames）。
/// 関数ごと（-W）で 40KB を超えるなら普通の差分。名前が分からなければ送らない（閉じる側に倒す）
fn safe_diff(env: &Env, commit: &str, tip: &str) -> Option<String> {
    // 名前は -z（NUL 区切り・引用なし）で受け取る。行で分けると、特殊な文字の名前が "…" で引用されて除外がすり抜ける
    let names = crate::run::git(&["-c", "core.quotePath=false", "diff", "--no-renames", "--name-only", "-z", commit, tip], Some(&env.root), true).ok()?;
    if names.contains('\u{FFFD}') {
        return None; // UTF-8 でない名前は除外の指定に正しく書けない
    }
    let mut ex: Vec<String> = Vec::new();
    for n in names.split('\0').filter(|x| !x.is_empty()) {
        let base = n.rsplit('/').next().unwrap_or(n);
        if crate::scan::secret_name(base) {
            ex.push(format!(":(exclude,literal){}", n));
        }
    }
    let run = |w: bool| -> Option<String> {
        let mut a: Vec<String> = vec!["diff".into(), "--no-ext-diff".into(), "--no-textconv".into(), "--no-renames".into()];
        if w {
            a.push("-W".into());
        }
        a.extend([commit.to_string(), tip.to_string(), "--".into(), ".".into()]);
        a.extend(ex.iter().cloned());
        let av: Vec<&str> = a.iter().map(|x| x.as_str()).collect();
        crate::run::git(&av, Some(&env.root), true).ok()
    };
    let d = match run(true) {
        Some(d) if d.len() <= 40_000 => d,
        _ => run(false)?,
    };
    if d.trim().is_empty() {
        None
    } else {
        Some(d)
    }
}
