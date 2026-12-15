//! 同级多成员轻量协作层（`collab`）：
//! 提供 100% 按需懒创建的 `#seq` 共享白板（`board.jsonl`）、便携 Markdown 技能解析器，
//! 以及带确定性硬熔断上限的扁平同级 `@mention` 唤醒调度器（严禁嵌套子代理派发工具）。

pub mod board;
pub mod skills;
pub mod wakeup;

pub use board::{
    BoardPost, append_post, format_board_context, parse_mentions, read_posts_since,
};
pub use skills::{list_skills, resolve_skill_path, skills_dir};
pub use wakeup::{WakeupConfig, WakeupReport, WakeupStep, dispatch_board_wakeups};
