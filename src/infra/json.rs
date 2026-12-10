//! 零依赖的 RFC 8259 JSON 解析器（专门用于逐行解析 CLI 输出的 JSONL 事件流）。

use std::collections::BTreeMap;

const MAX_DEPTH: usize = 128;

/// JSON 值通用内存表示。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) if n.is_finite() && *n >= 0.0 && *n <= u64::MAX as f64 => {
                if n.fract() == 0.0 {
                    Some(*n as u64)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(arr) => Some(arr.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(obj) => Some(obj),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?.get(key)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.as_u64()
    }

    /// 转为紧凑单行文本摘要（主要用于工具参数或返回值预览）。
    pub fn to_compact_string(&self) -> String {
        match self {
            Self::Null => "null".to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.fract() == 0.0 && *n >= i64::MIN as f64 && *n <= i64::MAX as f64 {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                }
            }
            Self::Str(s) => format!("\"{}\"", escape_json_str(s)),
            Self::Array(arr) => {
                let parts: Vec<String> = arr.iter().map(Self::to_compact_string).collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Object(obj) => {
                let parts: Vec<String> = obj
                    .iter()
                    .map(|(k, v)| format!("\"{}\": {}", escape_json_str(k), v.to_compact_string()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

fn escape_json_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// 解析一条完整的 JSON 文本。
pub fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = Parser {
        src: input,
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing characters at byte offset {}", parser.pos));
    }
    Ok(val)
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(other) => Err(format!(
                "expected `{}` at byte {}, got `{}`",
                expected as char, self.pos, other as char
            )),
            None => Err(format!(
                "unexpected EOF while expecting `{}`",
                expected as char
            )),
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_DEPTH {
            return Err(format!("JSON nesting exceeds limit ({MAX_DEPTH})"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", JsonValue::Null),
            Some(b't') => self.parse_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonValue::Str),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-') | Some(b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(format!(
                "unexpected byte `{}` at offset {}",
                other as char, self.pos
            )),
            None => Err("unexpected EOF while parsing JSON value".to_string()),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at byte offset {}", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte offset {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("expected digit after decimal point at {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("expected exponent digit at {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = &self.src[start..self.pos];
        let num = slice
            .parse::<f64>()
            .map_err(|e| format!("failed to parse number `{slice}`: {e}"))?;
        if !num.is_finite() {
            return Err(format!("non-finite number `{slice}`"));
        }
        Ok(JsonValue::Number(num))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                let esc = self.read_escape_char()?;
                out.push(esc);
                chunk_start = self.pos;
                continue;
            }
            if b < 0x20 {
                return Err(format!(
                    "unescaped control byte 0x{b:02x} in string at offset {}",
                    self.pos
                ));
            }
            self.pos += 1;
        }
        Err("unterminated JSON string".to_string())
    }

    fn read_escape_char(&mut self) -> Result<char, String> {
        let esc = self
            .bytes
            .get(self.pos)
            .copied()
            .ok_or_else(|| "unterminated escape sequence".to_string())?;
        self.pos += 1;
        match esc {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'b' => Ok('\u{0008}'),
            b'f' => Ok('\u{000C}'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'u' => self.read_unicode_escape(),
            other => Err(format!("invalid JSON escape `\\{}`", other as char)),
        }
    }

    fn read_unicode_escape(&mut self) -> Result<char, String> {
        let code1 = self.read_hex4()?;
        if (0xD800..=0xDBFF).contains(&code1) {
            // UTF-16 高代理项后必须紧跟 `\uXXXX` 低代理项，还原为完整 Unicode 字符。
            if !self.bytes[self.pos..].starts_with(b"\\u") {
                return Err("unpaired high UTF-16 surrogate".to_string());
            }
            self.pos += 2;
            let code2 = self.read_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&code2) {
                return Err("invalid low UTF-16 surrogate".to_string());
            }
            let combined = 0x10000 + (((u32::from(code1) - 0xD800) << 10) | (u32::from(code2) - 0xDC00));
            return char::from_u32(combined).ok_or_else(|| "invalid Unicode codepoint".to_string());
        }
        if (0xDC00..=0xDFFF).contains(&code1) {
            return Err("unexpected low UTF-16 surrogate".to_string());
        }
        char::from_u32(u32::from(code1)).ok_or_else(|| "invalid Unicode scalar".to_string())
    }

    fn read_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape".to_string());
        }
        let hex = &self.src[self.pos..self.pos + 4];
        let val = u16::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid hex digits `{hex}` in \\u escape"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.expect_byte(b'[')?;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` in array at {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.expect_byte(b'{')?;
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key string at {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("expected `,` or `}}` in object at {}", self.pos)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_utf8_and_surrogate_pairs() {
        let raw = r#"{"type":"message_update","text":"你好\n世界\uD83D\uDE80","n":-42.5,"ok":true,"arr":[1,null]}"#;
        let val = parse_json(raw).expect("valid JSON should parse");
        assert_eq!(val.get_str("type"), Some("message_update"));
        assert_eq!(val.get_str("text"), Some("你好\n世界🚀"));
        assert_eq!(val.get("n").and_then(JsonValue::as_f64), Some(-42.5));
        assert_eq!(val.get_bool("ok"), Some(true));
        let arr = val.get("arr").and_then(JsonValue::as_array).unwrap();
        assert_eq!(arr[0].as_u64(), Some(1));
        assert_eq!(arr[1], JsonValue::Null);
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(parse_json("{bad}").is_err());
        assert!(parse_json(r#""unterminated"#).is_err());
        assert!(parse_json("[1, 2,]").is_err());
        assert!(parse_json("123 trailing").is_err());
    }
}
