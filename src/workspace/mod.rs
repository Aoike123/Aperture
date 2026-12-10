//! 场地模块：管理项目公共继承基座与独占 Worktree 租约。

pub mod shared;
pub mod worktree;

pub use shared::{DirtyPolicy, InheritanceSpec, SharedWorkspace};
pub use worktree::{AllocateOptions, WorktreeLease};
