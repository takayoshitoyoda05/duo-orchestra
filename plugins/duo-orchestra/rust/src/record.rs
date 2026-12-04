//! 記録（usage.csv）と stats

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::HDR;
use crate::util::say;

pub fn open_log(base: &Path) -> std::io::Result<PathBuf> {
    let log = base.join("usage.csv");
    // 記録の置き場の中のリンクは辿らない（仕込まれたリンクで別のファイルを書き換えない）
    for p in [base.to_path_buf(), base.join("runs"), log.clone()] {
        if std::fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Err(std::io::Error::other(format!("{} がリンク（記録の置き場の中のリンクは使わない）", p.display())));
        }
    }
    std::fs::create_dir_all(base.join("runs"))?;
    // 記録には依頼文・会話の写しが残るので、置き場は本人だけが読めるように（中のファイルの権限によらず）
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700));
    }
    let hdr = format!("{}\n", HDR.join(","));
    if !log.exists() {
        std::fs::write(&log, hdr)?;
    } else {
        let data = std::fs::read(&log)?;
        let end = data.iter().position(|&b| b == b'\n').map(|i| i + 1).unwrap_or(data.len());
        if !data.is_empty() && !data[..end].windows(6).any(|w| w == b"in_tok") {
            // 古い記録は見出しだけ足す（古い行の列は空）
            let mut n = hdr.into_bytes();
            n.extend_from_slice(&data[end..]);
            std::fs::write(&log, n)?;
        }
    }
    Ok(log)
}

/// CSV の値を数に。空・壊れた値は None
pub fn num(v: Option<&str>) -> Option<i64> {
    v?.trim().parse::<i64>().ok()
}

/// csv.reader 相当（引用符・引用符の中の改行・"" に対応）
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut f = String::new();
    let mut inq = false;
    let mut started = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if inq {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    it.next();
                    f.push('"');
                } else {
                    inq = false;
                }
            } else {
                f.push(c);
            }
            continue;
        }
        match c {
            '"' if f.is_empty() => {
                inq = true;
                started = true;
            }
            ',' => {
                row.push(std::mem::take(&mut f));
                started = true;
            }
            '\n' | '\r' => {
                if c == '\r' && it.peek() == Some(&'\n') {
                    it.next();
                }
                if started || !f.is_empty() || !row.is_empty() {
                    row.push(std::mem::take(&mut f));
                    rows.push(std::mem::take(&mut row));
                }
                started = false;
            }
            c => {
                f.push(c);
                started = true;
            }
        }
    }
    if started || !f.is_empty() || !row.is_empty() {
        row.push(f);
        rows.push(row);
    }
    rows
}

/// csv.DictReader 相当（足りない列は None）
fn read_dict(log: &Path) -> Vec<HashMap<String, String>> {
    let text = match std::fs::read(log) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(_) => return Vec::new(),
    };
    let rows = parse_csv(&text);
    let mut it = rows.into_iter();
    let head = match it.next() {
        Some(h) => h,
        None => return Vec::new(),
    };
    it.map(|r| head.iter().cloned().zip(r).collect()).collect()
}

fn csv_field(x: &str) -> String {
    if x.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", x.replace('"', "\"\""))
    } else {
        x.to_string()
    }
}

/// usage.csv に 1 行足す（csv.writer・行末 \n 相当）
pub fn append_row(log: &Path, fields: &[String]) -> std::io::Result<()> {
    let line = fields.iter().map(|x| csv_field(x)).collect::<Vec<_>>().join(",") + "\n";
    let mut f = OpenOptions::new().append(true).create(true).open(log)?;
    f.write_all(line.as_bytes())
}

pub const OUTCOME_HDR: [&str; 10] = [
    "time", "verify_id", "target_id", "target_model", "target_effort", "verifier", "real", "wrong", "unsure", "seconds",
];

/// outcomes.csv（verify・review の当たり外れ）に 1 行足す。無ければ見出しから作る
pub fn append_outcome(base: &Path, fields: &[String]) -> std::io::Result<()> {
    let log = base.join("outcomes.csv");
    if !log.exists() {
        std::fs::write(&log, format!("{}\n", OUTCOME_HDR.join(",")))?;
    }
    append_row(&log, fields)
}

fn g<'a>(r: &'a HashMap<String, String>, k: &str) -> Option<&'a str> {
    r.get(k).map(|x| x.as_str())
}

pub fn stats(log: &Path) {
    let since = (chrono::Local::now() - chrono::Duration::hours(24)).format("%Y-%m-%dT%H:%M:%S%:z").to_string();
    let rows = read_dict(log);
    // model ごと: day all auto in out think cache daytok（出てきた順）
    let mut order: Vec<String> = Vec::new();
    let mut agg: HashMap<String, [i64; 8]> = HashMap::new();
    for row in &rows {
        let m = match g(row, "model") {
            Some(x) if !x.is_empty() => x.to_string(),
            _ => "?".to_string(),
        };
        if !agg.contains_key(&m) {
            order.push(m.clone());
        }
        let a = agg.entry(m).or_insert([0; 8]);
        let n = |k: &str| num(g(row, k)).unwrap_or(0);
        let recent = g(row, "time").unwrap_or("") >= since.as_str();
        a[1] += 1;
        if recent {
            a[0] += 1;
        }
        if g(row, "auto") == Some("1") {
            a[2] += 1;
        }
        a[3] += n("in_tok");
        a[4] += n("out_tok");
        a[5] += n("think_tok");
        a[6] += n("cache_tok");
        if recent {
            a[7] += n("in_tok") + n("out_tok"); // think は out に含まれる（agy の total_tokens = in + out）
        }
    }
    say(&format!(
        "{:<9} {:>5} {:>5} {:>5} {:>11} {:>11} {:>11} {:>11} {:>11}",
        "model", "24h", "all", "auto", "in_tok", "out_tok", "think_tok", "cache_tok", "24h_tok"
    ));
    for m in &order {
        let a = &agg[m];
        say(&format!(
            "{:<9} {:>5} {:>5} {:>5} {:>11} {:>11} {:>11} {:>11} {:>11}",
            m, a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]
        ));
    }
    // model:effort 別。runs・ok%・秒は全行、トークンは数が入っている行だけ
    struct R {
        ok: bool,
        sec: f64,
        has: bool,
        tk: i64,
        cache: i64,
    }
    let mut per: HashMap<String, Vec<R>> = HashMap::new();
    for row in &rows {
        let i = num(g(row, "in_tok"));
        let o = num(g(row, "out_tok"));
        let has = i.is_some() || o.is_some();
        let tk = i.unwrap_or(0) + o.unwrap_or(0); // think は out に含まれる
        let sec = match g(row, "seconds") {
            Some(x) if !x.trim().is_empty() => x.trim().parse::<f64>().unwrap_or(0.0),
            _ => 0.0,
        };
        let model = match g(row, "model") {
            Some(x) if !x.is_empty() => x,
            _ => "?",
        };
        let effort = match g(row, "effort") {
            Some(x) if !x.is_empty() => x,
            _ => "?",
        };
        per.entry(format!("{}:{}", model, effort)).or_default().push(R {
            ok: g(row, "status") == Some("ok"),
            sec,
            has,
            tk,
            cache: num(g(row, "cache_tok")).unwrap_or(0),
        });
    }
    say("");
    say(&format!(
        "{:<16} {:>5} {:>7} {:>9} {:>12} {:>12}",
        "model:effort", "runs", "ok%", "avg_sec", "avg_tok", "avg_cache"
    ));
    let mut keys: Vec<&String> = per.keys().collect();
    keys.sort();
    for k in keys {
        let v = &per[k];
        let n = v.len() as f64;
        let t: Vec<&R> = v.iter().filter(|x| x.has).collect();
        let avg = |f: &dyn Fn(&R) -> f64| -> f64 {
            if t.is_empty() {
                0.0
            } else {
                t.iter().map(|x| f(x)).sum::<f64>() / t.len() as f64
            }
        };
        let okp = 100.0 * v.iter().filter(|x| x.ok).count() as f64 / n;
        say(&format!(
            "{:<16} {:>5} {:>6.0}% {:>9.1} {:>12.0} {:>12.0}",
            k,
            v.len(),
            okp,
            v.iter().map(|x| x.sec).sum::<f64>() / n,
            avg(&|x| x.tk as f64),
            avg(&|x| x.cache as f64)
        ));
    }
}

/// stats の最後：指摘の当たり（outcomes.csv）。無ければ出さない。壊れた行・欠けた値は数えない
pub fn stats_outcomes(log: &Path) {
    let oc = match log.parent() {
        Some(p) => p.join("outcomes.csv"),
        None => return,
    };
    if !oc.is_file() {
        return;
    }
    let rows = read_dict(&oc);
    // model:effort ごと [回数, real, wrong, unsure]
    let mut per: HashMap<String, [i64; 4]> = HashMap::new();
    for row in &rows {
        let (r, w, u) = (num(g(row, "real")), num(g(row, "wrong")), num(g(row, "unsure")));
        if r.is_none() && w.is_none() && u.is_none() {
            continue; // 壊れた行
        }
        let nz = |k: &str| match g(row, k) {
            Some(x) if !x.is_empty() => x,
            _ => "?",
        };
        let a = per.entry(format!("{}:{}", nz("target_model"), nz("target_effort"))).or_insert([0; 4]);
        a[0] += 1;
        a[1] += r.unwrap_or(0).max(0);
        a[2] += w.unwrap_or(0).max(0);
        a[3] += u.unwrap_or(0).max(0);
    }
    say("");
    say("指摘の当たり（verify・review）");
    say(&format!(
        "{:<16} {:>5} {:>7} {:>9} {:>11}",
        "model:effort", "runs", "指摘", "本物%", "要判断%"
    ));
    let mut keys: Vec<&String> = per.keys().collect();
    keys.sort();
    for k in keys {
        let a = &per[k];
        let total = a[1] + a[2] + a[3];
        let real = if a[1] + a[2] > 0 { format!("{:.0}%", 100.0 * a[1] as f64 / (a[1] + a[2]) as f64) } else { "-".into() };
        let unsure = if total > 0 { format!("{:.0}%", 100.0 * a[3] as f64 / total as f64) } else { "-".into() };
        say(&format!("{:<16} {:>5} {:>7} {:>9} {:>11}", k, a[0], total, real, unsure));
    }
}

/// 助言役の効き目：自動の助言（--test の直しの前）を聞いた回数と、そのあとテストが通った回数（<記録の場所>/runs の meta から）
pub fn stats_advice(base: &Path) {
    let (mut n, mut ok) = (0usize, 0usize);
    let mut by: HashMap<String, (usize, usize)> = HashMap::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in std::fs::read_dir(base.join("runs")).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".meta.json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let Some(rounds) = v.get("test_rounds").and_then(|x| x.as_array()) else { continue };
        let Some(i) = rounds.iter().position(|r| r.get("advised").and_then(|x| x.as_bool()) == Some(true)) else { continue };
        // 同じ --test の回が最初の write と最後の直しの両方の meta に載るので、助言の回の中身で 1 回に数える
        let key = format!("{}", rounds[..=i].iter().map(|r| r.to_string()).collect::<Vec<_>>().join("|"));
        if !seen.insert(key) {
            continue;
        }
        let who = rounds[i].get("advisor").and_then(|x| x.as_str()).unwrap_or("?").to_string();
        let passed = rounds[i + 1..].iter().any(|r| r.get("rc").and_then(|x| x.as_i64()) == Some(0));
        n += 1;
        let ent = by.entry(who).or_insert((0, 0));
        ent.0 += 1;
        if passed {
            ok += 1;
            ent.1 += 1;
        }
    }
    if n == 0 {
        return;
    }
    let mut parts: Vec<String> = by.iter().map(|(k, (a, b))| format!("{} {}/{}", k, b, a)).collect();
    parts.sort();
    println!("\n助言役（--test の直しの前に聞いた回）: {} 回・そのあと通った {} 回（{}）", n, ok, parts.join("・"));
}
