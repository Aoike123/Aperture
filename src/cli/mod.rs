//! 命令行子模块：按「管理型命令」、「多引擎流式执行」与「轨迹看板查看」分离，保持入口简洁易读。

pub mod manage;
pub mod ops;
pub mod run;
pub mod setup;
pub mod trace;

use std::env;
use std::path::PathBuf;

use aperture_core::workspace::worktree::AllocateOptions;

pub(crate) fn parse_repo_flag(args: &[String]) -> Result<PathBuf, String> {
    let mut repo = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }
    resolve_repo_or_cwd(repo)
}

pub(crate) fn parse_wt_alloc_flags(args: &[String]) -> Result<(PathBuf, AllocateOptions), String> {
    let mut repo = None;
    let mut opts = AllocateOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--id" => opts.lease_id = Some(next_val(args, &mut i, "--id")?.to_string()),
            "--include-dirty" => opts.include_dirty = Some(true),
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }
    Ok((resolve_repo_or_cwd(repo)?, opts))
}

pub(crate) fn resolve_repo_or_cwd(repo: Option<PathBuf>) -> Result<PathBuf, String> {
    match repo {
        Some(p) => Ok(p),
        None => env::current_dir().map_err(|e| format!("failed to read cwd: {e}")),
    }
}

pub(crate) fn next_val<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}
