//! 会话级 `#seq` 共享白板（`board.jsonl`）：
//! 单人或未发帖时保持 100% 懒创建（零磁盘写入），仅在首次 `append_post` 时生成文件；
//! 支持防邮箱/代码块误判的 `@mention`（含 `@all` 与防自唤醒去重）与紧凑只读上下文摘要。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::engine::runner::truncate_chars;
use crate::infra::paths::{now_epoch_secs, validate_safe_id};

const MAX_DIGEST_POST_CHARS: usize = 500;

/// 共享白板 `board.jsonl` 中的单条顺序消息记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPost {
    pub seq: u64,
    pub timestamp_epoch_secs: u64,
    pub author: String,
    pub mentions: Vec<String>,
    pub body: String,
}

/// 从消息正文中提取有效的 `@<member>` 提及列表：
/// - 跳过围栏代码块与任意反引号长度的内联代码片段；
/// - 要求 `@` 位于文本开头或空白/标点之后，免疫 `a@b.com` 等邮箱与 URL 用户名；
/// - `@all` 按 `valid_members` 顺序展开为除发帖人以外的所有合法成员；
/// - 按首次提及顺序去重，并严格排除 `author` 自身（彻底杜绝自唤醒死循环）。
pub fn parse_mentions(body: &str, valid_members: &[String], author: &str) -> Vec<String> {
    let masked = mask_code_spans(body);
    let mut mentions = Vec::new();
    let mut prev_ch: Option<char> = None;
    let mut idx = 0;

    while idx < masked.len() {
        let Some(ch) = masked[idx..].chars().next() else {
            break;
        };
        if ch != '@' {
            prev_ch = Some(ch);
            idx += ch.len_utf8();
            continue;
        }

        let at_boundary = prev_ch.is_none_or(is_valid_mention_prefix);
        let rest = &masked[idx + 1..];
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();

        if at_boundary && token_len > 0 {
            let token = &rest[..token_len];
            if token == "all" {
                for member in valid_members {
                    if member != author && !mentions.contains(member) {
                        mentions.push(member.clone());
                    }
                }
            } else if token != author && valid_members.iter().any(|m| m == token) {
                if !mentions.iter().any(|m| m == token) {
                    mentions.push(token.to_string());
                }
            }
        }

        if token_len > 0 {
            prev_ch = rest[..token_len].chars().last();
            idx += 1 + token_len;
        } else {
            prev_ch = Some('@');
            idx += 1;
        }
    }

    mentions
}

/// 向 `board.jsonl` 懒创建并追加一条白板消息，序号从 `1` 起严格单调递增。
pub fn append_post(
    board_path: &Path,
    author: &str,
    body: &str,
    valid_members: &[String],
) -> Result<BoardPost, String> {
    if author != "user" {
        validate_safe_id(author, "author")?;
    }
    if body.trim().is_empty() {
        return Err("board post body cannot be empty".to_string());
    }

    let existing = read_posts_since(board_path, 0)?;
    let next_seq = existing
        .iter()
        .map(|p| p.seq)
        .max()
        .map_or(1, |max_seq| max_seq + 1);
    let mentions = parse_mentions(body, valid_members, author);

    let post = BoardPost {
        seq: next_seq,
        timestamp_epoch_secs: now_epoch_secs(),
        author: author.to_string(),
        mentions,
        body: body.to_string(),
    };

    if let Some(parent) = board_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create board directory {}: {e}",
                parent.display()
            )
        })?;
    }

    let json_line =
        serde_json::to_string(&post).map_err(|e| format!("failed to serialize board post: {e}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(board_path)
        .map_err(|e| format!("failed to open board {}: {e}", board_path.display()))?;
    writeln!(file, "{json_line}")
        .map_err(|e| format!("failed to append board {}: {e}", board_path.display()))?;

    Ok(post)
}

/// 读取 `after_seq` 之后的白板消息；若 `board.jsonl` 尚未创建则直接返回空列表（绝不触盘创建）。
pub fn read_posts_since(board_path: &Path, after_seq: u64) -> Result<Vec<BoardPost>, String> {
    if !board_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(board_path)
        .map_err(|e| format!("failed to read board {}: {e}", board_path.display()))?;
    let mut posts = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let post: BoardPost = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid board JSONL at {} line {}: {e}",
                board_path.display(),
                idx + 1
            )
        })?;
        if post.seq > after_seq {
            posts.push(post);
        }
    }
    Ok(posts)
}

/// 将未读白板消息格式化为供目标成员通过 `system_context` 消费的紧凑只读 Markdown 摘要。
pub fn format_board_context(posts: &[BoardPost], for_member: &str) -> Option<String> {
    if posts.is_empty() {
        return None;
    }
    let mut out = format!("[Shared Board Updates for {for_member}]");
    for post in posts {
        let compact = collapse_inline_whitespace(post.body.trim());
        let clipped = truncate_chars(&compact, MAX_DIGEST_POST_CHARS);
        out.push_str(&format!("\n- #{} @{}: {}", post.seq, post.author, clipped));
    }
    Some(out)
}

fn is_valid_mention_prefix(prev: char) -> bool {
    !(prev.is_ascii_alphanumeric() || matches!(prev, '_' | '-' | '+' | '@'))
}

fn collapse_inline_whitespace(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 将围栏代码块与内联反引号代码段替换为空格，保持外侧文本边界且彻底屏蔽代码内的 `@token`。
fn mask_code_spans(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut line_start = true;
    let mut leading_spaces = 0usize;

    while i < bytes.len() {
        if line_start && leading_spaces <= 3 && (bytes[i] == b'`' || bytes[i] == b'~') {
            let fence_ch = bytes[i];
            let fence_len = count_run(bytes, i, fence_ch);
            if fence_len >= 3 {
                let line_end = find_byte(bytes, i + fence_len, b'\n').unwrap_or(bytes.len());
                let info = &bytes[i + fence_len..line_end];
                if fence_ch == b'~' || (!info.contains(&b'`') && line_end < bytes.len()) {
                    out.push(' ');
                    i = skip_fenced_block(bytes, line_end + 1, fence_ch, fence_len);
                    line_start = true;
                    leading_spaces = 0;
                    continue;
                }
            }
        }

        if bytes[i] == b'`' {
            let tick_len = count_run(bytes, i, b'`');
            if let Some(close_pos) = find_exact_backtick_run(bytes, i + tick_len, tick_len) {
                out.push(' ');
                i = close_pos + tick_len;
                line_start = false;
                continue;
            }
            out.push_str(&input[i..i + tick_len]);
            i += tick_len;
            line_start = false;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
        if ch == '\n' {
            line_start = true;
            leading_spaces = 0;
        } else if line_start && ch == ' ' {
            leading_spaces += 1;
        } else {
            line_start = false;
        }
    }

    out
}

fn count_run(bytes: &[u8], start: usize, target: u8) -> usize {
    bytes[start..]
        .iter()
        .take_while(|&&b| b == target)
        .count()
}

fn find_byte(bytes: &[u8], start: usize, needle: u8) -> Option<usize> {
    bytes
        .get(start..)?
        .iter()
        .position(|&b| b == needle)
        .map(|off| start + off)
}

fn find_exact_backtick_run(bytes: &[u8], mut pos: usize, tick_len: usize) -> Option<usize> {
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let run = count_run(bytes, pos, b'`');
            if run == tick_len {
                return Some(pos);
            }
            pos += run;
        } else {
            pos += 1;
        }
    }
    None
}

fn skip_fenced_block(bytes: &[u8], mut pos: usize, fence_ch: u8, min_len: usize) -> usize {
    while pos < bytes.len() {
        let line_end = find_byte(bytes, pos, b'\n').unwrap_or(bytes.len());
        let line = &bytes[pos..line_end];
        let spaces = line.iter().take_while(|&&b| b == b' ').count();
        if spaces <= 3 {
            let rest = &line[spaces..];
            let run = rest.iter().take_while(|&&b| b == fence_ch).count();
            if run >= min_len
                && rest[run..]
                    .iter()
                    .all(|&b| b == b' ' || b == b'\t' || b == b'\r')
            {
                return (line_end + 1).min(bytes.len());
            }
        }
        if line_end == bytes.len() {
            break;
        }
        pos = line_end + 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mention_parser_handles_all_self_emails_and_code_spans() {
        let members = vec![
            "coder".to_string(),
            "reviewer".to_string(),
            "tester".to_string(),
        ];
        let body = "Contact dev@reviewer.io or `skip @tester` and ```@reviewer```;\n\
                    ping @reviewer, @all, @coder, and @reviewer!";
        let got = parse_mentions(body, &members, "coder");
        assert_eq!(got, vec!["reviewer".to_string(), "tester".to_string()]);
    }
}
