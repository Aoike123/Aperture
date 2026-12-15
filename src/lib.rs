//! Aperture 薄确定性物理核（`aperture-core`）。

pub mod collab;
pub mod economy;
pub mod engine;
pub mod infra;
pub mod projection;
pub mod server;
pub mod session;
pub mod stage;
pub mod workspace;

pub const APP_NAME: &str = "aperture";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 返回 Aperture 运行时的最小状态问候语。
pub fn greeting() -> String {
    format!("{APP_NAME} v{APP_VERSION} — thin-core multi-engine runtime ready")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_contains_name_and_version() {
        let msg = greeting();
        assert!(msg.contains(APP_NAME));
        assert!(msg.contains(APP_VERSION));
    }
}
