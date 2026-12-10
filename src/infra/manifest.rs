//! 零依赖的极简 TOML 子集读写器（用于持久化工作空间、租约与会话配置）。
//!
//! 支持顶层标量（`"字符串"`、`true`/`false`、无符号整数、`["字符串数组"]`）以及 `[分段]` 键值表。

use std::collections::BTreeMap;

/// 配置文件支持的四种基础值类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Bool(bool),
    U64(u64),
    StrArray(Vec<String>),
}

/// 解析或序列化 TOML 清单文件时使用的内存结构。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// 顶层键值对（不属于任何 `[section]` 的字段）。
    pub scalars: BTreeMap<String, Value>,
    /// 分段键值对，外层键为段名（如 `shared_env`、`member.worker-a`）。
    pub sections: BTreeMap<String, BTreeMap<String, Value>>,
}

impl Manifest {
    pub fn set_str(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.scalars.insert(key.into(), Value::Str(value.into()));
    }

    pub fn set_bool(&mut self, key: impl Into<String>, value: bool) {
        self.scalars.insert(key.into(), Value::Bool(value));
    }

    pub fn set_u64(&mut self, key: impl Into<String>, value: u64) {
        self.scalars.insert(key.into(), Value::U64(value));
    }

    pub fn set_str_array(&mut self, key: impl Into<String>, values: Vec<String>) {
        self.scalars.insert(key.into(), Value::StrArray(values));
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.scalars.get(key) {
            Some(Value::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn require_str(&self, key: &str) -> Result<String, String> {
        self.get_str(key)
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("manifest missing string field `{key}`"))
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.scalars.get(key) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        match self.scalars.get(key) {
            Some(Value::U64(n)) => Some(*n),
            _ => None,
        }
    }

    pub fn get_str_array(&self, key: &str) -> Option<&[String]> {
        match self.scalars.get(key) {
            Some(Value::StrArray(arr)) => Some(arr.as_slice()),
            _ => None,
        }
    }

    pub fn set_section_value(
        &mut self,
        section: impl Into<String>,
        key: impl Into<String>,
        value: Value,
    ) {
        self.sections
            .entry(section.into())
            .or_default()
            .insert(key.into(), value);
    }

    pub fn set_section_str(
        &mut self,
        section: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
    ) {
        self.set_section_value(section, key, Value::Str(value.into()));
    }

    pub fn section(&self, section: &str) -> Option<&BTreeMap<String, Value>> {
        self.sections.get(section)
    }

    /// 序列化为整洁的 UTF-8 TOML 文本（自动处理反斜杠和引号转义）。
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.scalars {
            write_kv(&mut out, k, v);
        }
        for (sec, table) in &self.sections {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push('[');
            out.push_str(sec);
            out.push_str("]\n");
            for (k, v) in table {
                write_kv(&mut out, k, v);
            }
        }
        out
    }

    /// 从 TOML 子集文本解析出 `Manifest` 结构体。
    pub fn from_toml(input: &str) -> Result<Self, String> {
        let mut manifest = Manifest::default();
        let mut current_section: Option<String> = None;
        let lines: Vec<&str> = input.lines().collect();
        let mut idx = 0;

        while idx < lines.len() {
            let line_no = idx + 1;
            let trimmed = strip_inline_comment(lines[idx]).trim();
            idx += 1;

            if trimmed.is_empty() {
                continue;
            }

            if trimmed.starts_with('[') && trimmed.ends_with(']') && !trimmed.contains('=') {
                let name = trimmed[1..trimmed.len() - 1].trim();
                if name.is_empty() {
                    return Err(format!("line {line_no}: empty section header"));
                }
                manifest.sections.entry(name.to_string()).or_default();
                current_section = Some(name.to_string());
                continue;
            }

            let (key, rest) = parse_key_eq(trimmed)
                .map_err(|e| format!("line {line_no}: {e}"))?;

            // 支持多行数组：若 `[` 与 `]` 尚未配对闭合，继续向后拼接后续行。
            let mut raw_val = rest.to_string();
            if raw_val.trim_start().starts_with('[') && !array_brackets_balanced(&raw_val) {
                while idx < lines.len() && !array_brackets_balanced(&raw_val) {
                    let next_clean = strip_inline_comment(lines[idx]).trim();
                    raw_val.push(' ');
                    raw_val.push_str(next_clean);
                    idx += 1;
                }
            }

            let value = parse_value(raw_val.trim())
                .map_err(|e| format!("line {line_no}: key `{key}`: {e}"))?;

            if let Some(sec) = &current_section {
                manifest.set_section_value(sec.clone(), key, value);
            } else {
                manifest.scalars.insert(key, value);
            }
        }

        Ok(manifest)
    }
}

fn write_kv(out: &mut String, key: &str, value: &Value) {
    if is_bare_key(key) {
        out.push_str(key);
    } else {
        push_escaped_str(out, key);
    }
    out.push_str(" = ");
    match value {
        Value::Str(s) => push_escaped_str(out, s),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::U64(n) => out.push_str(&n.to_string()),
        Value::StrArray(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                push_escaped_str(out, item);
            }
            out.push(']');
        }
    }
    out.push('\n');
}

fn is_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn push_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// 去掉字符串引号外部的行内 `#` 注释，保留引号内部包含 `#` 的合法值。
fn strip_inline_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn array_brackets_balanced(s: &str) -> bool {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut depth = 0i32;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
    }
    depth <= 0 && !in_quotes
}

fn parse_key_eq(line: &str) -> Result<(String, &str), String> {
    let trimmed = line.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let (key, rest) = parse_quoted_prefix(after_open)?;
        let eq_rest = rest
            .trim_start()
            .strip_prefix('=')
            .ok_or_else(|| "expected `=` after quoted key".to_string())?;
        return Ok((key, eq_rest.trim()));
    }

    let eq_pos = trimmed
        .find('=')
        .ok_or_else(|| "expected `key = value` assignment".to_string())?;
    let key = trimmed[..eq_pos].trim();
    if !is_bare_key(key) {
        return Err(format!("invalid key `{key}`"));
    }
    Ok((key.to_string(), trimmed[eq_pos + 1..].trim()))
}

fn parse_value(raw: &str) -> Result<Value, String> {
    if raw == "true" {
        return Ok(Value::Bool(true));
    }
    if raw == "false" {
        return Ok(Value::Bool(false));
    }
    if let Some(after_open) = raw.strip_prefix('"') {
        let (s, rest) = parse_quoted_prefix(after_open)?;
        if !rest.trim().is_empty() {
            return Err(format!("unexpected trailing characters `{rest}`"));
        }
        return Ok(Value::Str(s));
    }
    if raw.starts_with('[') {
        return parse_str_array(raw).map(Value::StrArray);
    }
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        let num = raw
            .parse::<u64>()
            .map_err(|e| format!("invalid integer `{raw}`: {e}"))?;
        return Ok(Value::U64(num));
    }
    Err(format!("unsupported value `{raw}`"))
}

fn parse_str_array(raw: &str) -> Result<Vec<String>, String> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| "unclosed string array".to_string())?;
    let mut items = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let after_open = rest
            .strip_prefix('"')
            .ok_or_else(|| format!("expected quoted string in array near `{rest}`"))?;
        let (item, tail) = parse_quoted_prefix(after_open)?;
        items.push(item);
        rest = tail.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix(',')
            .ok_or_else(|| format!("expected `,` between array items near `{rest}`"))?
            .trim_start();
    }
    Ok(items)
}

fn parse_quoted_prefix(after_open: &str) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut chars = after_open.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &after_open[idx + 1..])),
            '\\' => {
                let (_, esc) = chars
                    .next()
                    .ok_or_else(|| "unterminated escape sequence".to_string())?;
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => return Err(format!("unsupported escape `\\{other}`")),
                }
            }
            c => out.push(c),
        }
    }
    Err("unterminated string literal".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_windows_paths_arrays_and_sections() {
        let mut m = Manifest::default();
        m.set_str("project_root", r#"D:\Code\Agent\My "App""#);
        m.set_bool("included_dirty", true);
        m.set_u64("created_at", 1_796_880_000);
        m.set_str_array("junction_dirs", vec!["node_modules".into(), ".venv".into()]);
        m.set_str_array("empty", vec![]);
        m.set_section_str("shared_env", "CARGO_TARGET_DIR", r"D:\Code\Agent\target");
        m.set_section_str("shared_env", "CUSTOM.KEY", "val # not a comment");
        m.set_section_str("member.worker-a", "mode", "share");

        let serialized = m.to_toml();
        let parsed = Manifest::from_toml(&serialized).expect("manifest should parse");
        assert_eq!(parsed, m);
    }

    #[test]
    fn parses_comments_and_multiline_arrays() {
        let doc = r#"
            # 顶层注释
            name = "demo" # 行尾注释
            items = [
                "alpha",
                "beta", # 允许尾逗号
            ]
        "#;
        let m = Manifest::from_toml(doc).expect("should parse comments and multiline arrays");
        assert_eq!(m.get_str("name"), Some("demo"));
        assert_eq!(
            m.get_str_array("items"),
            Some(&["alpha".to_string(), "beta".to_string()][..])
        );
    }
}
