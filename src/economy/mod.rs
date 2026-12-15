//! 算力经济账本与无笼脏写重放护栏（`aperture_core::economy`）：
//! - 通过只读健康度评估（`Healthy` / `Cooldown` / `AuthBlocked`）引导发射前槽位选路；
//! - 通过确定性 Git 工作树指纹对比（`WorktreeFingerprint`），防止失败轮次已落盘改文件后盲目在备选槽位重放。

pub mod ledger;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::UNIX_EPOCH;

use crate::infra::git;
use crate::infra::paths::strip_verbatim_prefix;
use crate::infra::process::headless_command;

pub use ledger::{
    EconomyLedger, SlotHealth, SlotQuotaRecord, UsageEntry, economy_dir, economy_state_file,
    economy_usage_file,
};

const SMALL_UNTRACKED_HASH_LIMIT_BYTES: u64 = 65_536;

/// Git 工作树在某一时刻的确定性 64 位 FNV-1a 十六进制状态指纹。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFingerprint(String);

impl WorktreeFingerprint {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorktreeFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 采集 `work_dir` 当前的追踪改动与未跟踪文件指纹；若 `work_dir` 不是有效 Git 工作区则返回 `None`。
pub fn capture_worktree_fingerprint(work_dir: &Path) -> Option<WorktreeFingerprint> {
    if !work_dir.is_dir() {
        return None;
    }
    let clean_dir = strip_verbatim_prefix(work_dir);

    let status_out = run_git_capture(&clean_dir, &["status", "--porcelain=v1", "-z", "-uall"])?;
    if !status_out.status.success() {
        return None;
    }

    let mut hasher = Fnv1a64::new();
    hasher.write(b"status\0");
    hasher.write_u64(status_out.stdout.len() as u64);
    hasher.write(&status_out.stdout);

    match run_git_capture(&clean_dir, &["rev-parse", "--verify", "HEAD"]) {
        Some(head_out) if head_out.status.success() => {
            hasher.write(b"head\0");
            hasher.write_u64(head_out.stdout.len() as u64);
            hasher.write(&head_out.stdout);

            let diff_out = run_git_capture(&clean_dir, &["diff", "--binary", "HEAD", "--"])?;
            if !diff_out.status.success() {
                return None;
            }
            hasher.write(b"diff\0");
            hasher.write_u64(diff_out.stdout.len() as u64);
            hasher.write(&diff_out.stdout);
        }
        _ => {
            // 兼容尚未产生首笔 commit 的新建 Git 仓库。
            hasher.write(b"head:unborn\0");
            if let Some(wt_diff) = run_git_capture(&clean_dir, &["diff", "--binary", "--"]) {
                if wt_diff.status.success() {
                    hasher.write(b"diff-wt\0");
                    hasher.write_u64(wt_diff.stdout.len() as u64);
                    hasher.write(&wt_diff.stdout);
                }
            }
            if let Some(idx_diff) =
                run_git_capture(&clean_dir, &["diff", "--binary", "--cached", "--"])
            {
                if idx_diff.status.success() {
                    hasher.write(b"diff-idx\0");
                    hasher.write_u64(idx_diff.stdout.len() as u64);
                    hasher.write(&idx_diff.stdout);
                }
            }
        }
    }

    let mut untracked_paths = extract_untracked_paths(&status_out.stdout);
    untracked_paths.sort();

    let mut lazy_repo_root: Option<PathBuf> = None;
    for rel_path in untracked_paths {
        hasher.write(b"untracked\0");
        hasher.write_u64(rel_path.len() as u64);
        hasher.write(rel_path.as_bytes());

        let direct = clean_dir.join(&rel_path);
        let resolved = if fs::symlink_metadata(&direct).is_ok() {
            direct
        } else {
            let root = lazy_repo_root
                .get_or_insert_with(|| git::repo_root(&clean_dir).unwrap_or_else(|_| clean_dir.clone()));
            root.join(&rel_path)
        };

        if let Ok(meta) = fs::symlink_metadata(&resolved) {
            hasher.write_u64(meta.len());
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            hasher.write_u128(mtime_nanos);

            if meta.is_file() && meta.len() <= SMALL_UNTRACKED_HASH_LIMIT_BYTES {
                if let Ok(bytes) = fs::read(&resolved) {
                    hasher.write_u64(bytes.len() as u64);
                    hasher.write(&bytes);
                }
            }
        }
    }

    Some(WorktreeFingerprint(hasher.finish_hex()))
}

/// 判断自 `before` 快照以来 `work_dir` 是否发生了任何磁盘脏改动。
/// 仅当 `before` 为 `Some(prev)` 且当前成功采集到不同指纹 `curr` 时返回 `true`。
pub fn has_dirty_mutation(before: Option<&WorktreeFingerprint>, work_dir: &Path) -> bool {
    match (before, capture_worktree_fingerprint(work_dir)) {
        (Some(prev), Some(curr)) => prev != &curr,
        _ => false,
    }
}

fn run_git_capture(clean_dir: &Path, args: &[&str]) -> Option<Output> {
    headless_command("git")
        .arg("-C")
        .arg(clean_dir)
        .args(args)
        .output()
        .ok()
}

fn extract_untracked_paths(porcelain_z: &[u8]) -> Vec<String> {
    let mut untracked = Vec::new();
    let mut fields = porcelain_z.split(|&b| b == 0).filter(|f| !f.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path_bytes = &entry[3..];
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _orig_from_path = fields.next();
        }
        if x == b'?' && y == b'?' {
            untracked.push(String::from_utf8_lossy(path_bytes).into_owned());
        }
    }
    untracked
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn write_u64(&mut self, val: u64) {
        self.write(&val.to_le_bytes());
    }

    fn write_u128(&mut self, val: u128) {
        self.write(&val.to_le_bytes());
    }

    fn finish_hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_is_deterministic_16_char_hex() {
        let mut h1 = Fnv1a64::new();
        h1.write(b"aperture-economy");
        let mut h2 = Fnv1a64::new();
        h2.write(b"aperture-economy");
        let hex = h1.finish_hex();
        assert_eq!(hex.len(), 16);
        assert_eq!(hex, h2.finish_hex());
    }
}
