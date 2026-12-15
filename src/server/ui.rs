//! 内嵌离线 D65 暗房前端静态资产路由表：
//! 直接编译期打包顶层 `ui/{index.html,styles.css,popovers.js,app.js,stage.js}`，
//! 零 npm 构建链、零外部 CDN 依赖，供 `aperture serve` 与 `aperture-desktop` WebView2 离线直出。

pub const INDEX_HTML: &str = include_str!("../../ui/index.html");
pub const STYLES_CSS: &str = include_str!("../../ui/styles.css");
pub const POPOVERS_JS: &str = include_str!("../../ui/popovers.js");
pub const APP_JS: &str = include_str!("../../ui/app.js");
pub const STAGE_JS: &str = include_str!("../../ui/stage.js");

/// 兼容单页 HTML 常量别名。
pub const WORKBENCH_HTML: &str = INDEX_HTML;

/// 根据请求 URL 路径分段匹配内嵌静态资产，返回 `(Content-Type, UTF-8 文本内容)`。
pub fn resolve_static_asset(segments: &[&str]) -> Option<(&'static str, &'static str)> {
    match segments {
        [] | ["index.html"] => Some(("text/html; charset=utf-8", INDEX_HTML)),
        ["assets", "styles.css"] => Some(("text/css; charset=utf-8", STYLES_CSS)),
        ["assets", "popovers.js"] => Some(("application/javascript; charset=utf-8", POPOVERS_JS)),
        ["assets", "app.js"] => Some(("application/javascript; charset=utf-8", APP_JS)),
        ["assets", "stage.js"] => Some(("application/javascript; charset=utf-8", STAGE_JS)),
        _ => None,
    }
}
