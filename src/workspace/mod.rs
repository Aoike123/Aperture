//! 场地模块：管理项目公共继承基座、独占 Worktree 租约与回合后安全预检合流。

pub mod merge;
pub mod shared;
pub mod worktree;

pub use merge::{
    MergeOutcome, MergePreflight, ScopeViolation, WorktreeDiffSummary, inspect_worktree_diff,
    merge_worktree_to_root, preflight_merge, verify_allowed_paths,
};
pub use shared::{DirtyPolicy, InheritanceSpec, SharedWorkspace};
pub use worktree::{AllocateOptions, WorktreeLease};
