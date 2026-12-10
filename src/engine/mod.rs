//! 引擎与出征模块：负责多 CLI 切换选路与统一启动契约组装。

pub mod launch;
pub mod switcher;

pub use launch::{LaunchContext, prepare_launch};
pub use switcher::{
    EngineKind, EngineProfile, EngineSwitcher, EngineTarget, RouteRequest, StaticSwitcher,
};
