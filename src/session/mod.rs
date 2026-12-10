//! 场次模块：管理顶层任务会话、成员槽位与纯净可见对话账本。

pub mod model;
pub mod transcript;

pub use model::{Member, Session, WorkspaceMode, slot_binding_key};
pub use transcript::TranscriptTurn;
