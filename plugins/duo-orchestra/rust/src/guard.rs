//! 失敗したときに片付ける道具。
//!
//! 作ったもの（束・一時 worktree・agy/<id> ブランチ・一時ディレクトリ）を Guard に登録しておくと、
//! 途中で戻る・die で終わる・エラーで終わるどの道でも消える（Drop と、終了前の cleanup_all）。
//! 正常に進んで残すものは、残すと決めた時点で disarm する。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub enum Item {
    /// ディレクトリ（束・agy-state.*・agy-debate.*）
    Dir(PathBuf),
    /// 一時 worktree（write なら branch も）
    Worktree { root: PathBuf, dir: PathBuf, branch: Option<String> },
}

static REG: Mutex<Vec<(u64, Item)>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

fn take(id: Option<u64>) -> Vec<Item> {
    let mut g = REG.lock().unwrap_or_else(|e| e.into_inner());
    match id {
        Some(i) => match g.iter().position(|(k, _)| *k == i) {
            Some(p) => vec![g.remove(p).1],
            None => Vec::new(),
        },
        None => g.drain(..).rev().map(|(_, it)| it).collect(),
    }
}

fn clean(it: Item) {
    match it {
        Item::Dir(p) => {
            let _ = std::fs::remove_dir_all(&p);
        }
        Item::Worktree { root, dir, branch } => {
            let d = dir.to_string_lossy().into_owned();
            let _ = crate::run::git(&["worktree", "remove", "--force", &d], Some(&root), false);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
                let _ = crate::run::git(&["worktree", "prune"], Some(&root), false);
            }
            if let Some(b) = branch {
                let _ = crate::run::git(&["branch", "-D", &b], Some(&root), false);
            }
        }
    }
}

pub struct Guard(u64);

impl Guard {
    pub fn new(it: Item) -> Guard {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        REG.lock().unwrap_or_else(|e| e.into_inner()).push((id, it));
        Guard(id)
    }

    pub fn dir(p: &Path) -> Guard {
        Guard::new(Item::Dir(p.to_path_buf()))
    }

    /// 片付けない（残すと決めた）
    pub fn disarm(&self) {
        take(Some(self.0));
    }

    /// 今すぐ片付ける
    pub fn clean_now(&self) {
        for it in take(Some(self.0)) {
            clean(it);
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.clean_now();
    }
}

/// 終了の前に、まだ登録されているものを全部片付ける（die・fail_exit から呼ぶ）
pub fn cleanup_all() {
    crate::child::wait_children(); // 子が束などを使っているうちは片付けない・孤児にもしない
    for it in take(None) {
        clean(it);
    }
}
