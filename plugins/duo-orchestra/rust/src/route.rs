//! route サブコマンド: Claude 優先・タスクの中身・実績・トークンの費用で担当を選ぶ。Claude に余裕があるとき、Claude の候補同士は時間で選ぶ

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use crate::budget::{self, Budget};
use crate::config::is_skip_dir;
use crate::quota::{evaluate_auto, now_utc_secs, read_ledger_stats, side_slack, state_dir, Decision};
use crate::util::{die, iso_now};

const KINDS: [&str; 9] = ["impl", "impl-repo", "debug", "perf", "review", "grade", "ask", "read", "handoff"];
const EXECS: [&str; 7] = ["haiku", "sonnet", "opus", "self", "hydrogen", "neon", "review"];
pub const ERR_KIND: &str = "ERROR: route の種類は impl|impl-repo|debug|perf|review|grade|ask|read|handoff";

pub fn is_valid_kind(k: &str) -> bool {
    KINDS.contains(&k)
}
const CSV_HDR: &str = "time,kind,executor,result,seconds,lines,tokens,reason";
/// ng の理由（8 列目）。blocked・infra・quota は担当の腕前と関係がないので成功率の n に入れない
pub const REASONS: [&str; 6] = ["blocked", "infra", "quota", "timeout", "test", "model"];
fn counts_in_rate(result: &str, reason: &str) -> bool {
    result == "ok" || (result == "ng" && !matches!(reason, "blocked" | "infra" | "quota"))
}
/// 起動に失敗した・枠切れ、などの文面から ng の理由を推す（run.rs が使う）。status は ok|fail|timeout|stalled
pub fn classify_fail(status: &str, text: &str) -> &'static str {
    if status == "timeout" || status == "stalled" {
        return "timeout";
    }
    let t = text.to_lowercase();
    if ["resource_exhausted", "quota", "rate limit", "rate_limit", "429", "枠切れ"].iter().any(|k| t.contains(k)) {
        "quota"
    } else if t.contains("応答が届く前に終わった") || t.trim().is_empty() {
        "infra"
    } else {
        "model"
    }
}
const MIN_RECORDS: usize = 4;
const MIN_RATE: f64 = 0.6;
// 成功率は (ok + PRIOR_N×PRIOR_RATE) ÷ (n + PRIOR_N) でならす。記録が無ければ PRIOR_RATE
const PRIOR_RATE: f64 = 0.8;
const PRIOR_N: f64 = 2.0;
// 目安トークンの事前の重み（既定の目安を何件ぶんの記録として扱うか）・使う記録の上限件数と日数
const PRIOR_TOKENS_W: f64 = 3.0;
const TOKEN_RECENT_N: usize = 20;
const TOKEN_DAYS: i64 = 30;
// 目安の秒も同じ形（既定の秒 × PRIOR_TOKENS_W ＋ 記録の合計）÷（PRIOR_TOKENS_W ＋ 件数）。記録の窓も同じ

/// 記録が無いときの目安の秒（行数で伸縮する前）。実測（references/details.md・2026-12 の記録）に合わせた。
/// - haiku impl 100（約 1.7 分）・sonnet impl 45→50・hydrogen medium write 180（2.5〜3 分）・neon medium 300（実測 6 分だが handoff の実測 69〜227 秒と中間を取った）
/// - read 系の hydrogen は 60（小さな質問は 10〜40 秒・要約や下調べで 1 分前後）・ask は小さいので 20〜30
/// - 実測が無い組（debug・grade・Explore の haiku）は、近い実測から重さの比（sonnet÷haiku、opus÷sonnet）で置いた。
///   impl-repo は sonnet の実績（約 6 分）に合わせ、opus は実測が無いので sonnet より速いとは置かない
fn default_secs(kind: &str, c: &Cand) -> f64 {
    let write = c.ledger.map(|l| l.2 == "write").unwrap_or(false);
    match (c.exec, kind) {
        ("haiku", "impl") => 100.0,
        ("haiku", "handoff") => 70.0,
        ("haiku", "grade") => 40.0,
        ("haiku", "ask") => 20.0,
        ("haiku", _) => 60.0,
        ("sonnet", "impl") => 50.0,
        ("sonnet", "impl-repo") => 300.0, // 実績の記録は 114〜1167 秒（中央値 356）
        ("sonnet", "debug") => 90.0,
        ("sonnet", "perf") => 60.0, // 実測 2026-12-04（アルゴリズムの最適化 5 関数）60 秒
        ("neon", "perf") => 600.0,  // 同 neon:high 590 秒
        ("sonnet", "review") => 90.0,
        ("sonnet", "handoff") => 60.0,
        ("sonnet", _) => 40.0,
        ("opus", "impl-repo") => 450.0, // 実測なし。sonnet より速いとは言えないので sonnet の 1.5 倍
        ("opus", _) => 120.0,
        ("hydrogen", _) if write && c.ledger.map(|l| l.1 == "low").unwrap_or(false) => 110.0,
        ("hydrogen", _) if write => 180.0,
        ("hydrogen", "ask") => 30.0,
        ("hydrogen", _) => 60.0,
        ("neon", _) => 300.0,
        // review（hydrogen medium を観点別に並列 → neon が検証）は約 4〜7 分
        ("review", _) => 300.0,
        _ => 30.0,
    }
}
// 降格中の担当でも最後の記録がこれより古ければ降格しない（再挑戦させる）
const RETRY_DAYS: i64 = 7;

#[derive(Clone)]
struct Cand {
    exec: &'static str,
    how: String,
    gemini: bool,
    ledger: Option<(&'static str, &'static str, &'static str)>,
    /// 記録が無いときの目安トークン（行数で伸縮する前）
    tokens: f64,
}

fn is_claude(c: &Cand) -> bool {
    matches!(c.exec, "haiku" | "sonnet" | "opus")
}

fn agent(sub: Option<&str>, model: &str) -> String {
    match sub {
        Some(s) => format!("Agent（subagent_type: {}, model: {}）", s, model),
        None => format!("Agent（model: {}）", model),
    }
}

fn cand(exec: &'static str, how: String, tokens: f64) -> Cand {
    let gemini = matches!(exec, "hydrogen" | "neon" | "review");
    Cand { exec, how, gemini, ledger: None, tokens }
}

fn haiku(t: f64) -> Cand {
    cand("haiku", agent(Some("duo-orchestra:sonnet-worker"), "haiku"), t)
}
fn sonnet(t: f64) -> Cand {
    cand("sonnet", agent(Some("duo-orchestra:sonnet-worker"), "sonnet"), t)
}
fn opus(t: f64) -> Cand {
    cand("opus", agent(None, "opus"), t)
}
fn hydrogen(how: &str, eff: &'static str, mode: &'static str, t: f64) -> Cand {
    let mut c = cand("hydrogen", format!("agy-run.sh hydrogen:{} {}", eff, how), t);
    c.ledger = Some(("hydrogen", eff, mode));
    c
}

fn neon(how: &str, eff: &'static str, mode: &'static str, t: f64) -> Cand {
    let mut c = cand("neon", format!("agy-run.sh neon:{} {}", eff, how), t);
    c.ledger = Some(("neon", eff, mode));
    c
}

fn base_candidates(kind: &str, lines: Option<usize>) -> Vec<Cand> {
    let wt = format!("write \"<依頼>\" --test \"<テスト>\" --kind {}", kind);
    match kind {
        "impl" => {
            let mut v = vec![];
            if lines.map(|n| n <= 3000).unwrap_or(true) {
                v.push(haiku(75000.0));
            }
            v.push(sonnet(52000.0));
            // 仕様が明確な実装は low で medium と同じ結果（実測 2026-12-04・クーポン機能 43/43 が low 3 本・medium 2 本とも、
            // low は 84〜132 秒・出力 1.2〜1.4 万、medium は 152〜170 秒・2.3 万）。不具合探しの修正（debug）は medium のまま
            v.push(hydrogen(&wt, "low", "write", 100000.0)); // 目安トークンは据え置き（Claude との並びを変えない。実測は入出力で約 6〜7 万）
            v
        }
        "impl-repo" => vec![
            sonnet(80000.0),
            opus(90000.0),
            hydrogen(&format!("{}（範囲を絞って）", wt), "medium", "write", 130000.0),
        ],
        // neon は Claude が枠切れのときの Gemini の代替。品質優先で並べ替えないので最後に置く
        "debug" => vec![opus(80000.0), sonnet(70000.0), neon(&format!("read \"<依頼>\" --files … --kind {}", kind), "high", "read", 90000.0)],
        // 止まった作業の続き（handoff）。実測 2026-12-03（クーポン機能・範囲を絞った指示）: haiku 47k〜72k、sonnet 48k〜55k、neon 35k〜109k。全部 43/43
        // 最適化（振る舞いを変えずに速くする）。実測 2026-12-04（5 関数・隠した等価テスト・各 1〜2 本）: どれも正しく 100 倍以上速くした。
        // 最後の速さは neon:high 0.030 秒（590 秒・14 万トークン）、neon:medium 0.058〜0.087、hydrogen 0.072〜0.080、sonnet 0.119（60 秒）。
        // 差は難しい 1 関数（編集距離の絞り込み）で 3 倍。品質で並べ、neon:high を先に置く（ネットの評判・利用者の感覚とも合う）
        "perf" => vec![
            neon(&wt, "high", "write", 140000.0),
            sonnet(45000.0),
            hydrogen(&wt, "medium", "write", 50000.0),
        ],
        "handoff" => vec![
            haiku(60000.0),
            sonnet(50000.0),
            hydrogen(&format!("write \"<元の依頼>\" --from <id> --kind {}", kind), "medium", "write", 70000.0),
            // 実測の記録の担当は neon（35k・109k）。記録が読まれるように候補に入れる
            neon(&format!("write \"<元の依頼>\" --from <id> --kind {}", kind), "medium", "write", 70000.0),
        ],
        "review" => {
            if lines.map(|n| n < 400).unwrap_or(false) {
                vec![
                    hydrogen(&format!("read \"<依頼>\" --files … --kind {} → verify", kind), "medium", "read", 110000.0),
                    sonnet(70000.0),
                    neon(&format!("read \"<依頼>\" --files … --kind {} → verify", kind), "medium", "read", 110000.0),
                ]
            } else {
                let mut r = cand("review", "agy-run.sh review \"<依頼>\" --files …".to_string(), 400000.0);
                r.ledger = Some(("hydrogen", "medium", "read"));
                vec![r, sonnet(70000.0)]
            }
        }
        "grade" => vec![
            haiku(30000.0),
            sonnet(30000.0),
            hydrogen(&format!("read \"<依頼>\" --kind {}", kind), "medium", "read", 40000.0),
        ],
        "ask" => vec![
            haiku(15000.0),
            cand("self", "自分で（数回の道具で済むなら）".to_string(), 8000.0),
            hydrogen(&format!("read \"<依頼>\" --kind {}", kind), "low", "read", 25000.0),
        ],
        _ => vec![
            hydrogen(&format!("read \"<依頼>\" --kind {}（全文は読まず要約だけ読む）", kind), "medium", "read", 80000.0),
            cand("haiku", agent(Some("Explore"), "haiku"), 60000.0),
        ],
    }
}

fn price(exec: &str) -> f64 {
    let def = match exec {
        "haiku" => 1.0,
        "sonnet" => 3.0,
        "opus" => 5.0,
        "hydrogen" => 1.0,
        "neon" => 3.0,
        "review" => 1.0,
        _ => 5.0,
    };
    std::env::var(format!("AGY_PRICE_{}", exec.to_uppercase()))
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(def)
}

fn size_factor(kind: &str, lines: Option<usize>) -> f64 {
    let base = match kind {
        "impl" | "impl-repo" | "perf" => 600.0,
        "review" | "read" | "grade" => 1600.0,
        "ask" => 200.0,
        _ => return 1.0,
    };
    match lines {
        Some(n) => (0.5 + 0.5 * n as f64 / base).clamp(0.5, 4.0),
        None => 1.0,
    }
}

// ---- 対象の行数 ----------------------------------------------------------

fn count_file(p: &Path, total: &mut usize) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if !md.is_file() || md.len() > 20_000_000 {
        return;
    }
    let Ok(data) = std::fs::read(p) else { return };
    if data.iter().take(8192).any(|b| *b == 0) {
        return;
    }
    let nl = data.iter().filter(|b| **b == b'\n').count();
    *total += nl + usize::from(!data.is_empty() && data.last() != Some(&b'\n'));
}

fn count_path(p: &Path, total: &mut usize, found: &mut bool) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    *found = true;
    if md.is_dir() {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() && (is_skip_dir(&name) || name == "target") {
                continue;
            }
            count_path(&e.path(), total, found);
        }
    } else {
        count_file(p, total);
    }
}

fn count_lines(paths: &[String]) -> Option<usize> {
    let mut total = 0;
    let mut found = false;
    for p in paths {
        count_path(Path::new(p), &mut total, &mut found);
    }
    found.then_some(total)
}

// ---- 実績 ----------------------------------------------------------------

#[derive(Default, Clone)]
struct Rec {
    /// 成功率に数える記録（ok と、理由が blocked・infra・quota 以外の ng）
    n: usize,
    ok: usize,
    /// 最後の記録の時刻（UNIX 秒。理由を問わず。読めなければ None）
    last_ts: Option<i64>,
    /// 目安トークンに使う記録（直近 20 件・30 日以内）を行数で正規化したもの
    tokens: Vec<f64>,
    /// 目安の秒に使う記録（窓は tokens と同じ）を行数で正規化したもの
    secs: Vec<f64>,
}

impl Rec {
    /// ならした成功率 (ok + 2×0.8) ÷ (n + 2)。記録が無ければ 0.8
    fn rate(&self) -> f64 {
        (self.ok as f64 + PRIOR_N * PRIOR_RATE) / (self.n as f64 + PRIOR_N)
    }
    /// 降格の条件: n ≥ 4 かつ ならした率 < 0.6。ただし最後の記録が 7 日より古ければ降格しない（再挑戦）
    fn demoted(&self, now: i64) -> bool {
        if self.n < MIN_RECORDS || self.rate() >= MIN_RATE {
            return false;
        }
        !self.last_ts.map(|t| now - t > RETRY_DAYS * 86400).unwrap_or(false)
    }
}

fn routes_path() -> Option<std::path::PathBuf> {
    state_dir().map(|d| d.join("routes.csv"))
}

fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.timestamp())
}

fn read_records(now: i64) -> BTreeMap<(String, String), Rec> {
    // 先に (kind, executor) ごとに行を集め、あとで窓を切る
    type Row = (Option<i64>, Option<f64>);
    let mut tok_rows: BTreeMap<(String, String), Vec<Row>> = BTreeMap::new();
    let mut sec_rows: BTreeMap<(String, String), Vec<Row>> = BTreeMap::new();
    let mut out: BTreeMap<(String, String), Rec> = BTreeMap::new();
    let Some(path) = routes_path() else { return out };
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    for line in text.lines() {
        // 7 列（reason 無し）の古い行も読む
        let c: Vec<&str> = line.split(',').collect();
        if c.len() < 4 || c[0] == "time" {
            continue;
        }
        let key = (c[1].to_string(), c[2].to_string());
        let reason = c.get(7).map(|x| x.trim()).unwrap_or("");
        let ts = parse_ts(c[0]);
        let r = out.entry(key.clone()).or_default();
        if ts.is_some() {
            r.last_ts = ts;
        }
        if !counts_in_rate(c[3], reason) {
            continue;
        }
        r.n += 1;
        if c[3] == "ok" {
            r.ok += 1;
        }
        // 行数があれば size_factor で割って、行数に依らない量にそろえる
        let norm = |t: f64| match c.get(5).and_then(|x| x.trim().parse::<usize>().ok()) {
            Some(l) => t / size_factor(&key.0, Some(l)),
            None => t,
        };
        if let Some(t) = c.get(4).and_then(|x| x.trim().parse::<f64>().ok()) {
            sec_rows.entry(key.clone()).or_default().push((ts, Some(norm(t))));
        }
        if let Some(t) = c.get(6).and_then(|x| x.trim().parse::<f64>().ok()) {
            let v = norm(t);
            tok_rows.entry(key).or_default().push((ts, Some(v)));
        }
    }
    let window = |rows: Vec<Row>| -> Vec<f64> {
        let from = rows.len().saturating_sub(TOKEN_RECENT_N);
        rows[from..]
            .iter()
            .filter(|(ts, _)| ts.map(|t| now - t <= TOKEN_DAYS * 86400).unwrap_or(false))
            .filter_map(|(_, t)| *t)
            .collect()
    };
    for (k, rows) in tok_rows {
        if let Some(r) = out.get_mut(&k) {
            r.tokens = window(rows);
        }
    }
    for (k, rows) in sec_rows {
        if let Some(r) = out.get_mut(&k) {
            r.secs = window(rows);
        }
    }
    out
}

/// 引数から --files / --dir / --seconds / --tokens を取る
struct Opts {
    paths: Vec<String>,
    seconds: Option<String>,
    tokens: Option<String>,
    parallel: Option<usize>,
    reason: Option<String>,
    /// --only gemini|claude：候補をその側だけに絞る（道具が側を決めているとき）
    only: Option<bool>,
}

fn parse_opts(args: &[String], allow_result_opts: bool) -> Opts {
    let mut o = Opts { paths: vec![], seconds: None, tokens: None, parallel: None, reason: None, only: None };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--files" => {
                i += 1;
                while i < args.len() && !args[i].starts_with("--") {
                    o.paths.push(args[i].clone());
                    i += 1;
                }
                continue;
            }
            "--dir" if i + 1 < args.len() => {
                o.paths.push(args[i + 1].clone());
                i += 1;
            }
            "--parallel" if !allow_result_opts && i + 1 < args.len() => {
                match args[i + 1].parse::<usize>() {
                    Ok(n) if n >= 1 => o.parallel = Some(n),
                    _ => die("ERROR: --parallel は 1 以上の整数", 2),
                }
                i += 1;
            }
            "--only" if !allow_result_opts && i + 1 < args.len() => {
                o.only = match args[i + 1].as_str() {
                    "gemini" => Some(true),
                    "claude" => Some(false),
                    _ => die("ERROR: --only は gemini|claude", 2),
                };
                i += 1;
            }
            "--reason" if allow_result_opts && i + 1 < args.len() => {
                if !REASONS.contains(&args[i + 1].as_str()) {
                    die(&format!("ERROR: --reason は {}", REASONS.join("|")), 2);
                }
                o.reason = Some(args[i + 1].clone());
                i += 1;
            }
            "--seconds" | "--tokens" if allow_result_opts && i + 1 < args.len() => {
                let v = args[i + 1].clone();
                if v.parse::<u64>().is_err() {
                    die(&format!("ERROR: {} は 0 以上の整数", args[i]), 2);
                }
                if args[i] == "--seconds" {
                    o.seconds = Some(v);
                } else {
                    o.tokens = Some(v);
                }
                i += 1;
            }
            other => die(&format!("ERROR: route の引数が不正: {}", other), 2),
        }
        i += 1;
    }
    o
}

pub fn append_route_result(
    kind: &str,
    executor: &str,
    result: &str,
    seconds: Option<&str>,
    lines: Option<&str>,
    tokens: Option<&str>,
    reason: Option<&str>,
) -> Result<(), String> {
    let Some(path) = routes_path() else {
        return Err("ホームディレクトリが決まらない（HOME または XDG_STATE_HOME を設定する）".to_string());
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let need_hdr = std::fs::metadata(&path).map(|m| m.len() == 0).unwrap_or(true);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    if need_hdr {
        writeln!(f, "{}", CSV_HDR).map_err(|e| format!("{}: {}", path.display(), e))?;
    }
    writeln!(
        f,
        "{},{},{},{},{},{},{},{}",
        iso_now(),
        kind,
        executor,
        result,
        seconds.unwrap_or_default(),
        lines.unwrap_or_default(),
        tokens.unwrap_or_default(),
        reason.unwrap_or_default()
    )
    .map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(())
}

fn do_result(args: &[String]) -> i32 {
    if args.len() < 3 {
        die("ERROR: 使い方: agy-run.sh route --result <種類> <担当> <ok|ng> [--seconds N] [--tokens N] [--reason R]", 2);
    }
    if !KINDS.contains(&args[0].as_str()) {
        die(ERR_KIND, 2);
    }
    if !EXECS.contains(&args[1].as_str()) {
        die("ERROR: 担当は haiku|sonnet|opus|self|hydrogen|neon|review", 2);
    }
    if args[2] != "ok" && args[2] != "ng" {
        die("ERROR: 結果は ok|ng", 2);
    }
    let o = parse_opts(&args[3..], true);
    if o.reason.is_some() && args[2] != "ng" {
        die("ERROR: --reason は ng のときだけ", 2);
    }
    let lines = count_lines(&o.paths).map(|n| n.to_string()).unwrap_or_default();
    let lines_opt = (!lines.is_empty()).then_some(lines.as_str());
    if let Err(e) = append_route_result(&args[0], &args[1], &args[2], o.seconds.as_deref(), lines_opt, o.tokens.as_deref(), o.reason.as_deref()) {
        die(&format!("ERROR: {}", e), 1);
    }
    0
}

/// 1 件ずつの route が出した 1 位の側（Gemini か）の記録。直近 24 時間・最大 20 件を緩やかな振り分けに使う
fn picks_path() -> Option<std::path::PathBuf> {
    crate::quota::state_dir().map(|d| d.join("route-picks.csv"))
}

fn recent_picks(kind: &str, now: i64) -> Vec<bool> {
    let Some(p) = picks_path() else { return vec![] };
    let text = std::fs::read_to_string(p).unwrap_or_default();
    let mut v: Vec<bool> = text
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(',').collect();
            (f.len() == 3 && f[1] == kind && now - f[0].parse::<i64>().ok()? < 86400).then(|| f[2] == "gemini")
        })
        .collect();
    if v.len() > 20 {
        v.drain(..v.len() - 20);
    }
    v
}

fn record_pick(kind: &str, gemini: bool, now: i64) {
    let Some(p) = picks_path() else { return };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // 古い行は時々捨てる（1000 行を超えたら直近 200 行だけ残す）
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().collect();
    if lines.len() > 1000 {
        lines.drain(..lines.len() - 200);
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!("{},{},{}\n", now, kind, if gemini { "gemini" } else { "claude" }));
    let _ = std::fs::write(&p, out);
}

fn partition(v: Vec<Cand>, first: impl Fn(&Cand) -> bool) -> Vec<Cand> {
    let (a, b): (Vec<Cand>, Vec<Cand>) = v.into_iter().partition(|c| first(c));
    a.into_iter().chain(b).collect()
}

/// Claude に余裕があるか（Ultra で制限なし、または budget の判定で Claude を節約する向きでない）。
/// 余裕があれば Claude の候補同士は費用でなく時間で並べる
fn prefers_time(claude_unlimited: bool, eff: Decision) -> bool {
    claude_unlimited || eff != Decision::Claude
}

fn fmt_time(secs: f64) -> String {
    if secs < 60.0 {
        format!("約 {} 秒", secs.round() as i64)
    } else {
        format!("約 {} 分", ((secs / 60.0).round() as i64).max(1))
    }
}

fn fmt_k(t: f64) -> String {
    format!("{}k", (t / 1000.0).round() as i64)
}

thread_local! {
    static LAST_PARALLEL: std::cell::RefCell<Option<serde_json::Value>> = const { std::cell::RefCell::new(None) };
    static LAST_STATE: std::cell::RefCell<Option<serde_json::Value>> = const { std::cell::RefCell::new(None) };
}

pub fn do_route(args: &[String]) -> i32 {
    if args.first().map(|s| s.as_str()) == Some("--result") {
        return do_result(&args[1..]);
    }
    let Some(kind) = args.first().map(|s| s.as_str()) else { die(ERR_KIND, 2) };
    if !KINDS.contains(&kind) {
        die(ERR_KIND, 2);
    }
    // --json: 他の道具（devaccel など）が読むための 1 行。表示の文言は変わりうるので、こちらを読む
    let json = args.iter().any(|a| a == "--json");
    let rest: Vec<String> = args[1..].iter().filter(|a| *a != "--json").cloned().collect();
    let opts = parse_opts(&rest, false);
    let cands = route_core(kind, &opts, !json);
    if json {
        let mut v = LAST_STATE.with(|l| l.borrow().clone()).unwrap_or_else(|| serde_json::json!({}));
        v["kind"] = kind.into();
        v["ranked"] = cands.iter().filter(|c| c.exec != "self").map(|c| serde_json::json!({"exec": c.exec, "gemini": c.gemini})).collect();
        if let Some(p) = LAST_PARALLEL.with(|l| l.borrow().clone()) {
            v["parallel"] = p;
        }
        crate::util::say(&v.to_string());
    }
    0
}

/// 種類だけで route と同じ順位付けをして、担当の名前を順に返す（何も出さない。handoff が使う）
pub fn ranked_execs(kind: &str) -> Vec<&'static str> {
    let o = Opts { paths: vec![], seconds: None, tokens: None, parallel: None, reason: None, only: None };
    route_core(kind, &o, false).iter().map(|c| c.exec).collect()
}

fn route_core(kind: &str, opts: &Opts, print: bool) -> Vec<Cand> {
    let say = |m: &str| {
        if print {
            crate::util::say(m)
        }
    };
    let lines = count_lines(&opts.paths);

    let (b, src) = budget::resolve();
    let mut w_c = 1.0;
    let mut w_g = 1.0;
    let mut claude_unlimited = false;
    let (eff, gem_exh, cla_exh, alloc_line) = if b == Budget::Auto {
        let dec = evaluate_auto(false, true);
        let now = now_utc_secs();
        claude_unlimited = dec.claude.as_ref().map(|c| c.unlimited).unwrap_or(false);
        w_c = (1.0 / side_slack(dec.claude.as_ref(), now)).clamp(0.5, 3.0);
        w_g = (1.0 / side_slack(dec.gemini.as_ref(), now)).clamp(0.3, 3.0);
        let line = format!("配分: auto→{}（{}）", budget::target_label(dec.target).0, dec.reason);
        (dec.target, dec.gemini_exhausted, dec.claude_exhausted, line)
    } else {
        let target = match b {
            Budget::Claude => Decision::Claude,
            Budget::Gemini => Decision::Gemini,
            _ => Decision::Balanced,
        };
        (target, false, false, format!("配分: {}（{}）", b.name(), src))
    };
    let fixed = matches!(b, Budget::Claude | Budget::Gemini);

    let mut cands = base_candidates(kind, lines);

    // 固定の配分だけ側で並べ替える（auto・balanced は実効費用で並べる）
    if fixed {
        match eff {
            Decision::Claude => {
                if kind == "debug" {
                    cands = vec![sonnet(70000.0), hydrogen(&format!("read \"<依頼>\" --kind {}", kind), "high", "read", 90000.0)];
                } else {
                    cands = partition(cands, |c| c.gemini);
                }
            }
            Decision::Gemini => {
                if kind == "review" {
                    cands = partition(cands, |c| c.exec == "sonnet");
                }
            }
            Decision::Balanced => {}
        }
    }
    // auto で「Gemini の枠を節約」と判定したときの review も、固定の budget gemini と同じく sonnet を先にする
    // （review は子 3 本＋検証で Gemini を一番使う道。節約の判定中に 1 位に出していた。Fable のレビュー）
    if eff == Decision::Gemini && (kind == "perf" || (!fixed && kind == "review")) {
        cands = partition(cands, |c| c.exec == "sonnet");
        if kind == "perf" {
            // 節約中の次点は軽い hydrogen（neon:high は 14 万トークン）
            cands = partition(cands, |c| c.exec != "neon");
        }
    }
    // 枠切れの側は除く
    if gem_exh {
        cands.retain(|c| !c.gemini);
    }
    if let Some(g) = opts.only {
        if opts.parallel.is_some() {
            die("ERROR: --only と --parallel は併用できない", 2);
        }
        cands.retain(|c| if g { c.gemini } else { is_claude(c) });
        if cands.is_empty() {
            die(&format!("ERROR: {} の候補がない（枠切れか、この種類に {} の担当がない）", if g { "gemini" } else { "claude" }, if g { "Gemini" } else { "Claude" }), 2);
        }
    }
    if cands.is_empty() {
        cands.push(cand("self", "自分で".to_string(), 8000.0));
    }

    let now = now_utc_secs();
    let recs = read_records(now);
    let rec_of = |c: &Cand| recs.get(&(kind.to_string(), c.exec.to_string())).cloned().unwrap_or_default();
    // 目安トークン: (既定の目安 × 3 ＋ 正規化した記録の合計) ÷ (3 ＋ 記録の件数) に、今回の行数の係数を掛ける
    let est = |c: &Cand| -> f64 {
        let r = rec_of(c);
        let sum: f64 = r.tokens.iter().sum();
        (c.tokens * PRIOR_TOKENS_W + sum) / (PRIOR_TOKENS_W + r.tokens.len() as f64) * size_factor(kind, lines)
    };
    // 目安の秒: トークンと同じ形。行数の係数も同じ
    let est_sec = |c: &Cand| -> f64 {
        let r = rec_of(c);
        let sum: f64 = r.secs.iter().sum();
        (default_secs(kind, c) * PRIOR_TOKENS_W + sum) / (PRIOR_TOKENS_W + r.secs.len() as f64) * size_factor(kind, lines)
    };
    let side_w = |c: &Cand| if c.gemini { w_g } else if is_claude(c) { w_c } else { 1.0 };
    let cost = |c: &Cand| est(c) * price(c.exec) * side_w(c);
    // 期待費用 = 費用 ÷ ならした成功率（失敗して頼み直す分まで込みの費用）
    let exp_cost = |c: &Cand| cost(c) / rec_of(c).rate();
    // 期待時間 = 秒 ÷ ならした成功率（頼み直す分まで込み）
    let exp_sec = |c: &Cand| est_sec(c) / rec_of(c).rate();
    let low_rate = |c: &Cand| rec_of(c).demoted(now);
    let by_time = prefers_time(claude_unlimited, eff);
    // 実績: 成功率の低い候補を後ろへ
    cands = partition(cands, |c| !low_rate(c));
    // 期待費用の安い順。以前は成功率の差（SAME_RATE=0.15）が大きいときだけ成功率で先に決めていたが、
    // 期待費用が成功率の差を費用に織り込むので、その比較は要らなくなった。
    // debug・review は品質優先で並べ替えない（review は複数モデルの並列が指摘を多く拾った実測による）
    if kind != "debug" && kind != "review" && kind != "perf" {
        // 先に b を a の前に出すか
        let before = |a: &Cand, b: &Cand| -> bool {
            if low_rate(a) != low_rate(b) {
                return low_rate(a);
            }
            if fixed && a.gemini != b.gemini {
                return false;
            }
            exp_cost(b) < exp_cost(a)
        };
        if fixed {
            for side in [true, false] {
                let slots: Vec<usize> = (0..cands.len()).filter(|i| cands[*i].gemini == side).collect();
                let mut items: Vec<Cand> = slots.iter().map(|i| cands[*i].clone()).collect();
                for i in 1..items.len() {
                    let mut j = i;
                    while j > 0 && before(&items[j - 1], &items[j]) {
                        items.swap(j - 1, j);
                        j -= 1;
                    }
                }
                for (k, i) in slots.iter().enumerate() {
                    cands[*i] = items[k].clone();
                }
            }
        } else {
            for i in 1..cands.len() {
                let mut j = i;
                while j > 0 && before(&cands[j - 1], &cands[j]) {
                    cands.swap(j - 1, j);
                    j -= 1;
                }
            }
        }
        // Claude に余裕があるとき、Claude の候補同士は時間の短い順。Claude と Gemini の間は費用のまま（Gemini の枠を
        // 使い分ける意味があるため）。1 つの比較に混ぜると順序が輪になる（sonnet<haiku は時間・haiku<hydrogen と
        // hydrogen<sonnet は費用）ので、費用で並べたあと Claude の候補が占める位置の中だけで並べ直す
        if by_time {
            let slots: Vec<usize> = (0..cands.len()).filter(|i| is_claude(&cands[*i])).collect();
            let mut items: Vec<Cand> = slots.iter().map(|i| cands[*i].clone()).collect();
            for i in 1..items.len() {
                let mut j = i;
                while j > 0 {
                    let (a, b) = (&items[j - 1], &items[j]);
                    let swap = if low_rate(a) != low_rate(b) { low_rate(a) } else { exp_sec(b) < exp_sec(a) };
                    if !swap {
                        break;
                    }
                    items.swap(j - 1, j);
                    j -= 1;
                }
            }
            for (k, i) in slots.iter().enumerate() {
                cands[*i] = items[k].clone();
            }
        }
    }
    // Claude 枠切れ: Claude の候補は後ろへ
    if cla_exh {
        cands = partition(cands, |c| !is_claude(c));
    }
    // 緩やかな振り分け（auto のときだけ）：1 件ずつの route が毎回同じ側に寄りきらないよう、直近の割り当てで
    // もう一方の側が下限（AGY_ROUTE_MIX、既定 0.25）を下回っていたら、今回はその側の最上位を 1 位にする。
    // 枠切れの側・降格中の候補・品質で並べる種類のうち debug・review（perf は混ぜる：sonnet も正しく 100 倍以上速くした）・
    // 利用者が固定した配分（budget claude|gemini）には効かせない
    let mut mix_note: Option<String> = None;
    let mix_floor = std::env::var("AGY_ROUTE_MIX").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.25).clamp(0.0, 0.5);
    let single = print && opts.parallel.is_none();
    if single && !fixed && opts.only.is_none() && !gem_exh && !cla_exh && mix_floor > 0.0 && matches!(kind, "impl" | "impl-repo" | "perf" | "ask" | "read" | "grade") {
        let top_g = cands[0].gemini;
        let picks = recent_picks(kind, now);
        let other = picks.iter().filter(|g| **g != top_g).count();
        if picks.len() >= 3 && (other as f64) / (picks.len() as f64) < mix_floor {
            if let Some(i) = cands.iter().position(|c| c.gemini != top_g && c.exec != "self" && (c.gemini || is_claude(c)) && !low_rate(c)) {
                let c = cands.remove(i);
                mix_note = Some(format!(
                    "片寄りを避けて今回は {}（直近の {} 件中もう一方は {} 件・下限 {:.0}%。AGY_ROUTE_MIX=0 で切る）",
                    c.exec, picks.len(), other, mix_floor * 100.0
                ));
                cands.insert(0, c);
            }
        }
    }
    if single && (cands[0].gemini || is_claude(&cands[0])) {
        record_pick(kind, cands[0].gemini, now);
    }

    let top = &cands[0];
    let timed = by_time && kind != "debug" && kind != "review" && kind != "perf" && cands.iter().filter(|c| is_claude(c)).count() >= 2;
    say(&format!("→ {}: {}", top.exec, top.how));
    if cla_exh && is_claude(top) {
        say("Claude 枠切れ：Claude 以外の候補が無い（Gemini も枠切れか、この種類に Gemini の候補が無い）。枠が戻るまで待つか、作業を小さく分ける");
    }
    match cands.get(1) {
        Some(n) => {
            let mut l = format!("次点: {}: {}", n.exec, n.how);
            if let Some(m) = cands.get(2) {
                l.push_str(&format!(" → {}", m.exec));
            }
            say(&l);
        }
        None => say("次点: なし"),
    }
    say(&alloc_line);
    if let Some(m) = &mix_note {
        say(&format!("配分: {}", m));
    }
    if let Some(n) = lines {
        say(&format!("対象: {} 行", n));
    }
    let hist: Vec<String> = cands
        .iter()
        .filter_map(|c| {
            let r = rec_of(c);
            (r.n > 0).then(|| format!("{} {}/{}", c.exec, r.ok, r.n))
        })
        .collect();
    if !hist.is_empty() {
        say(&format!("実績: {}", hist.join("・")));
    }
    let tl: Vec<String> = cands
        .iter()
        .take(3)
        .enumerate()
        .map(|(i, c)| {
            // 順位と同じ物差し（期待費用 = 費用 ÷ ならした成功率）で出す
            let cs = (exp_cost(c) / 1000.0).round() as i64;
            let cost_s = if c.gemini {
                format!("Gemini {}", cs)
            } else if i == 0 {
                format!("費用 {}", cs)
            } else {
                cs.to_string()
            };
            format!("{} 約 {}・{}（{}）", c.exec, fmt_k(est(c)), fmt_time(est_sec(c)), cost_s)
        })
        .collect();
    say(&format!("目安: {}", tl.join("・")));
    if timed {
        say("順位: Claude に余裕があるので、Claude の候補同士は時間（期待時間）の短い順");
    }

    if let Some(n) = opts.parallel {
        let pool: Vec<&Cand> = cands.iter().filter(|c| c.exec != "self").take(3).collect();
        let pool: Vec<&Cand> = if pool.is_empty() { vec![top] } else { pool };
        let mixed = pool.iter().any(|c| c.gemini) && pool.iter().any(|c| !c.gemini);
        let cap = if mixed { (n as f64 * 0.7).ceil() as usize } else { n };
        // 節約する側（配分の判定・利用者の budget）は 3 割ほどまで（四捨五入。n=1 なら 0）。寄りきらず、もう一方にも回す
        let saved: Option<bool> = match eff {
            Decision::Gemini => Some(true),
            Decision::Claude => Some(false),
            Decision::Balanced => None,
        };
        let cap_of = |g: bool| if mixed && saved == Some(g) { (n as f64 * 0.3).round() as usize } else { cap };
        let mut cnt = vec![0usize; pool.len()];
        for _ in 0..n {
            let side_n = |g: bool| -> usize { pool.iter().zip(&cnt).filter(|(c, _)| c.gemini == g).map(|(_, k)| *k).sum() };
            let mut best: Option<usize> = None;
            for (i, c) in pool.iter().enumerate() {
                if side_n(c.gemini) >= cap_of(c.gemini) {
                    continue;
                }
                let v = (cnt[i] + 1) as f64 * cost(c).max(1e-9);
                if best.map(|b| v < (cnt[b] + 1) as f64 * cost(pool[b]).max(1e-9)).unwrap_or(true) {
                    best = Some(i);
                }
            }
            cnt[best.unwrap_or(0)] += 1;
        }
        let parts: Vec<String> = pool.iter().zip(&cnt).filter(|(_, k)| **k > 0).map(|(c, k)| format!("{} {}", c.exec, k)).collect();
        say(&format!("並列: {}", parts.join("・")));
        let m: serde_json::Map<String, serde_json::Value> =
            pool.iter().zip(&cnt).filter(|(_, k)| **k > 0).map(|(c, k)| (c.exec.to_string(), (*k).into())).collect();
        LAST_PARALLEL.with(|l| *l.borrow_mut() = Some(serde_json::Value::Object(m)));
    }
    LAST_STATE.with(|l| {
        *l.borrow_mut() = Some(serde_json::json!({
            "target": eff.name(), "claude_unlimited": claude_unlimited,
            "claude_exhausted": cla_exh, "gemini_exhausted": gem_exh,
        }))
    });

    if let Some((m, e, md)) = top.ledger {
        if let Some(st) = read_ledger_stats().get(&(m.to_string(), e.to_string(), md.to_string())) {
            say(&format!(
                "Gemini 1 回の目安: 5h 枠 {:.1}%・週 {:.1}%（{} 回の中央値）",
                st.h_pct_med, st.w_pct_med, st.count
            ));
        }
    }
    if is_claude(top) {
        say(&format!("記録: agy-run.sh route --result {} {} ok|ng --seconds S --tokens T", kind, top.exec));
    }
    cands
}
