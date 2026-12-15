//! 导演红笔批注（Director Red-Pen Annotation）：纯本地会话目录落盘、零依赖 Base64 PNG 快照解码与直达续聊提示生成。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::infra::paths::{
    AperturePaths, now_epoch_secs, strip_verbatim_prefix, validate_relative_subpath,
    validate_safe_id,
};

const MAX_BASIS_POINTS: u32 = 10_000;
const MAX_SNAPSHOT_PNG_BYTES: usize = 8 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

static NEXT_ANN_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 归一化矩形框选区域（单位：万分比基点 `0..=10_000`，对应 `0.0%..=100.0%`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedRegion {
    pub x_bp: u32,
    pub y_bp: u32,
    pub w_bp: u32,
    pub h_bp: u32,
}

impl NormalizedRegion {
    pub fn validate(self) -> Result<(), String> {
        if self.x_bp > MAX_BASIS_POINTS
            || self.y_bp > MAX_BASIS_POINTS
            || self.w_bp > MAX_BASIS_POINTS
            || self.h_bp > MAX_BASIS_POINTS
        {
            return Err(format!(
                "region_bp values ({}, {}, {}, {}) must each be <= {MAX_BASIS_POINTS}",
                self.x_bp, self.y_bp, self.w_bp, self.h_bp
            ));
        }
        Ok(())
    }
}

/// 持久化在 `~/.aperture/sessions/<session_id>/annotations/annotations.jsonl` 的单条导演红笔批注。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorAnnotation {
    pub seq: u64,
    pub timestamp_epoch_secs: u64,
    pub member: String,
    pub target_path: String,
    pub media_time_ms: Option<u64>,
    pub line_number: Option<u32>,
    pub region_bp: Option<NormalizedRegion>,
    pub snapshot_file: Option<PathBuf>,
    pub note: String,
}

/// 新增导演红笔批注的输入载荷（可选附带画布合成后的 PNG Base64 帧快照）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewAnnotation {
    pub member: String,
    pub target_path: String,
    #[serde(default)]
    pub media_time_ms: Option<u64>,
    #[serde(default)]
    pub line_number: Option<u32>,
    #[serde(default)]
    pub region_bp: Option<NormalizedRegion>,
    #[serde(default)]
    pub snapshot_png_base64: Option<String>,
    pub note: String,
}

/// 校验并记录一条导演红笔批注：
/// 所有快照 PNG（`frame-<seq>.png`）与账本（`annotations.jsonl`）均保存在 `~/.aperture/sessions/<id>/annotations/`，
/// 绝不污染用户的业务代码仓库。
pub fn record_annotation(
    paths: &AperturePaths,
    session_id: &str,
    input: NewAnnotation,
) -> Result<DirectorAnnotation, String> {
    validate_safe_id(session_id, "session_id")?;
    let member = input.member.trim();
    validate_safe_id(member, "member")?;

    let target_path = normalize_rel_subpath(&input.target_path)?;
    if let Some(line) = input.line_number
        && line == 0
    {
        return Err("annotation line_number must be >= 1".to_string());
    }
    if let Some(region) = input.region_bp {
        region.validate()?;
    }

    let note = input.note.trim().to_string();
    if note.is_empty() {
        return Err("annotation note cannot be empty".to_string());
    }

    let decoded_png = match input.snapshot_png_base64.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw_b64) => Some(decode_validated_png_base64(raw_b64)?),
    };

    let existing = list_annotations(paths, session_id)?;
    let seq = existing.last().map(|a| a.seq + 1).unwrap_or(1);
    let ann_dir = annotations_dir(paths, session_id);
    fs::create_dir_all(&ann_dir)
        .map_err(|e| format!("failed to create annotations dir {}: {e}", ann_dir.display()))?;

    let snapshot_file = if let Some(png_bytes) = decoded_png {
        let png_path = strip_verbatim_prefix(&ann_dir.join(format!("frame-{seq}.png")));
        atomic_write_bytes(&png_path, &png_bytes)?;
        Some(png_path)
    } else {
        None
    };

    let record = DirectorAnnotation {
        seq,
        timestamp_epoch_secs: now_epoch_secs(),
        member: member.to_string(),
        target_path,
        media_time_ms: input.media_time_ms,
        line_number: input.line_number,
        region_bp: input.region_bp,
        snapshot_file,
        note,
    };

    let mut line = serde_json::to_string(&record)
        .map_err(|e| format!("failed to serialize annotation #{seq}: {e}"))?;
    line.push('\n');

    let jsonl_path = annotations_jsonl_file(paths, session_id);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&jsonl_path)
        .map_err(|e| format!("failed to open {}: {e}", jsonl_path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed to append {}: {e}", jsonl_path.display()))?;

    Ok(record)
}

/// 按序号升序读取指定会话已保存的所有导演批注；若尚无批注文件则返回空列表（不创建空目录）。
pub fn list_annotations(
    paths: &AperturePaths,
    session_id: &str,
) -> Result<Vec<DirectorAnnotation>, String> {
    validate_safe_id(session_id, "session_id")?;
    let jsonl_path = annotations_jsonl_file(paths, session_id);
    if !jsonl_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&jsonl_path)
        .map_err(|e| format!("failed to read {}: {e}", jsonl_path.display()))?;

    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut item: DirectorAnnotation = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid annotation JSON at {}:{}: {e}",
                jsonl_path.display(),
                idx + 1
            )
        })?;
        item.snapshot_file = item.snapshot_file.map(|p| strip_verbatim_prefix(&p));
        out.push(item);
    }
    Ok(out)
}

/// 将导演红笔批注格式化为发送给对应 `@member` 原生 CLI 的清爽续聊提示。
pub fn format_annotation_prompt(ann: &DirectorAnnotation) -> String {
    let mut anchors = Vec::new();
    if let Some(ms) = ann.media_time_ms {
        anchors.push(format_media_timestamp(ms));
    }
    if let Some(line) = ann.line_number {
        anchors.push(format!("L{line}"));
    }

    let mut out = format!("[Director Annotation #{} for @{}]\n", ann.seq, ann.member);
    if anchors.is_empty() {
        out.push_str(&format!("Target: {}\n", ann.target_path));
    } else {
        out.push_str(&format!(
            "Target: {} ({})\n",
            ann.target_path,
            anchors.join(", ")
        ));
    }

    if let Some(r) = ann.region_bp {
        out.push_str(&format!(
            "Region: x={:.1}%, y={:.1}%, w={:.1}%, h={:.1}%\n",
            f64::from(r.x_bp) / 100.0,
            f64::from(r.y_bp) / 100.0,
            f64::from(r.w_bp) / 100.0,
            f64::from(r.h_bp) / 100.0
        ));
    }
    if let Some(snap) = &ann.snapshot_file {
        out.push_str(&format!(
            "Annotated Frame Snapshot: {}\n",
            strip_verbatim_prefix(snap).display()
        ));
    }
    out.push_str("Feedback:\n");
    out.push_str(&ann.note);
    out
}

fn annotations_dir(paths: &AperturePaths, session_id: &str) -> PathBuf {
    paths.session_dir(session_id).join("annotations")
}

fn annotations_jsonl_file(paths: &AperturePaths, session_id: &str) -> PathBuf {
    annotations_dir(paths, session_id).join("annotations.jsonl")
}

fn format_media_timestamp(ms: u64) -> String {
    let minutes = ms / 60_000;
    let seconds = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{minutes:02}:{seconds:02}.{millis:03}")
}

fn decode_validated_png_base64(raw: &str) -> Result<Vec<u8>, String> {
    let payload = strip_png_data_url_prefix(raw.trim());
    let max_b64_chars = (MAX_SNAPSHOT_PNG_BYTES / 3 + 2) * 4;
    let bytes = decode_base64(payload, max_b64_chars)?;
    if bytes.len() > MAX_SNAPSHOT_PNG_BYTES {
        return Err(format!(
            "snapshot PNG size {} exceeds 8 MiB limit",
            bytes.len()
        ));
    }
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err("snapshot data does not have a valid 8-byte PNG signature".to_string());
    }
    Ok(bytes)
}

fn strip_png_data_url_prefix(s: &str) -> &str {
    if let Some((header, rest)) = s.split_once(',')
        && header.trim().eq_ignore_ascii_case("data:image/png;base64")
    {
        return rest.trim();
    }
    s
}

fn decode_base64(input: &str, max_clean_chars: usize) -> Result<Vec<u8>, String> {
    let mut clean = Vec::with_capacity(input.len().min(max_clean_chars));
    for b in input.bytes() {
        if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
            continue;
        }
        if clean.len() >= max_clean_chars {
            return Err("snapshot base64 payload exceeds 8 MiB limit".to_string());
        }
        clean.push(b);
    }
    if clean.is_empty() {
        return Err("snapshot base64 payload is empty".to_string());
    }

    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let mut i = 0;
    while i < clean.len() {
        let rem = clean.len() - i;
        if rem == 1 {
            return Err("invalid base64 length (dangling single character)".to_string());
        }
        let a = b64_val(clean[i])?;
        let b = b64_val(clean[i + 1])?;
        out.push((a << 2) | (b >> 4));

        if rem == 2 || (rem >= 4 && clean[i + 2] == b'=') {
            if rem >= 4 && (clean[i + 3] != b'=' || i + 4 != clean.len()) {
                return Err("invalid base64 `=` padding".to_string());
            }
            break;
        }
        let c = b64_val(clean[i + 2])?;
        out.push((b << 4) | (c >> 2));

        if rem == 3 || clean[i + 3] == b'=' {
            if rem >= 4 && i + 4 != clean.len() {
                return Err("invalid base64 trailing characters after `=` padding".to_string());
            }
            break;
        }
        let d = b64_val(clean[i + 3])?;
        out.push((c << 6) | d);
        i += 4;
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' | b'-' => Ok(62),
        b'/' | b'_' => Ok(63),
        _ => Err(format!("invalid base64 byte 0x{b:02x}")),
    }
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = NEXT_ANN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("frame.png");
    let tmp = parent.join(format!(".{name}.tmp-{pid}-{nanos}-{seq}"));

    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write temp PNG {}: {e}", tmp.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to move temp PNG to {}: {err}", path.display()));
    }
    Ok(())
}

fn normalize_rel_subpath(rel: &str) -> Result<String, String> {
    validate_relative_subpath(rel)?;
    let clean = validate_relative_subpath(&rel.trim().replace('\\', "/"))?;
    let mut parts = Vec::new();
    for comp in clean.components() {
        if let Component::Normal(os) = comp {
            let s = os
                .to_str()
                .ok_or_else(|| format!("subpath `{rel}` is not valid UTF-8"))?;
            parts.push(s);
        }
    }
    if parts.is_empty() {
        return Err(format!("subpath `{rel}` resolves to empty path"));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_data_url_png_and_rejects_non_png_or_bad_regions() {
        // 最小 16 字节合法 PNG 头样本：\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR
        let b64 = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==";
        let bytes = decode_validated_png_base64(b64).unwrap();
        assert_eq!(&bytes[..8], PNG_SIGNATURE);
        assert_eq!(&bytes[12..16], b"IHDR");

        assert!(decode_validated_png_base64("aGVsbG8gd29ybGQ=").is_err());
        assert!(
            NormalizedRegion {
                x_bp: 1000,
                y_bp: 2000,
                w_bp: 10_001,
                h_bp: 500,
            }
            .validate()
            .is_err()
        );
    }
}
