//! 引擎与出征模块：负责多 CLI 切换选路、统一启动契约组装与事件流执行。

pub mod event;
pub mod launch;
pub mod pi;
pub mod switcher;

pub use event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
pub use launch::{LaunchContext, prepare_launch};
pub use pi::{run_pi_turn, run_pi_turn_with_hook};
pub use switcher::{
    EngineKind, EngineProfile, EngineSwitcher, EngineTarget, RouteRequest, StaticSwitcher,
};
