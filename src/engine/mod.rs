//! 引擎与出征模块：负责槽位切换选路、统一启动契约、原生 CLI 适配与轨迹化轮换调度。

pub mod agy;
pub mod claude;
pub mod codex;
pub mod event;
pub mod launch;
pub mod pi;
pub mod rotate;
mod rotate_trace;
pub mod runner;
pub mod switcher;

pub use agy::{run_agy_turn, run_agy_turn_with_hook};
pub use claude::{run_claude_turn, run_claude_turn_with_hook};
pub use codex::{run_codex_turn, run_codex_turn_with_hook};
pub use event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
pub use launch::{LaunchContext, prepare_launch};
pub use pi::{run_pi_turn, run_pi_turn_with_hook};
pub use rotate::{
    AttemptRecord, RotationOptions, RotationResult, run_member_turn, run_member_turn_with_hook,
};
pub use runner::{run_engine_turn, run_engine_turn_with_hook};
pub use switcher::{
    ApertureConfig, EngineKind, EngineProfile, EngineSlot, EngineSwitcher, EngineTarget,
    RouteRequest, StaticSwitcher,
};
