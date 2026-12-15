//! 便携 Markdown 技能解析器（`~/.aperture/skills/*.md`）：
//! 坚持零锁定资产格式——技能即普通 `.md` 文件，可跨 `pi` / `codex` / `agy` / `claude` 按需挂载。

use std::fs;
use std::path::{Path, PathBuf};

use crate::infra::paths::{AperturePaths, normalize_path, validate_safe_id};

/// 返回全局便携技能目录路径（`~/.aperture/skills`）。
pub fn skills_dir(paths: &AperturePaths) -> PathBuf {
    paths.root().join("skills")
}

/// 列出 `~/.aperture/skills/` 下全部 `*.md` 技能词干名（按字典序排序；目录不存在时返回空列表）。
pub fn list_skills(paths: &AperturePaths) -> Result<Vec<String>, String> {
    let dir = skills_dir(paths);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)
        .map_err(|e| format!("failed to list skills directory {}: {e}", dir.display()))?
    {
        let entry = entry.map_err(|e| format!("failed reading skill entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        if !is_md {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if validate_safe_id(stem, "skill").is_ok() {
                names.push(stem.to_string());
            }
        }
    }

    names.sort();
    names.dedup();
    Ok(names)
}

/// 解析便携技能路径：
/// - 若 `name_or_path` 已指向磁盘上的现存文件，直接返回规范化路径；
/// - 否则校验安全技能 ID 词干（兼容附带 `.md` 后缀），定位 `~/.aperture/skills/<stem>.md`。
pub fn resolve_skill_path(paths: &AperturePaths, name_or_path: &str) -> Result<PathBuf, String> {
    let trimmed = name_or_path.trim();
    if trimmed.is_empty() {
        return Err("skill name or path cannot be empty".to_string());
    }

    let direct = Path::new(trimmed);
    if direct.is_file() {
        return Ok(normalize_path(direct));
    }

    let stem = strip_md_extension(trimmed);
    validate_safe_id(stem, "skill")?;
    let candidate = skills_dir(paths).join(format!("{stem}.md"));
    if candidate.is_file() {
        Ok(normalize_path(&candidate))
    } else {
        Err(format!(
            "skill `{stem}` not found at {}",
            candidate.display()
        ))
    }
}

fn strip_md_extension(raw: &str) -> &str {
    if raw.len() > 3 && raw[raw.len() - 3..].eq_ignore_ascii_case(".md") {
        &raw[..raw.len() - 3]
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn skill_listing_is_lazy_and_resolves_named_or_explicit_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-skills-unit-{nanos}"));
        let paths = AperturePaths::from_root(&root);

        assert!(list_skills(&paths).unwrap().is_empty());
        assert!(!skills_dir(&paths).exists());

        fs::create_dir_all(skills_dir(&paths)).unwrap();
        fs::write(skills_dir(&paths).join("zeta-review.md"), "# Zeta\n").unwrap();
        fs::write(skills_dir(&paths).join("alpha_audit.md"), "# Alpha\n").unwrap();
        fs::write(skills_dir(&paths).join("ignore.txt"), "not markdown").unwrap();

        assert_eq!(
            list_skills(&paths).unwrap(),
            vec!["alpha_audit".to_string(), "zeta-review".to_string()]
        );
        let resolved = resolve_skill_path(&paths, "alpha_audit").unwrap();
        assert!(resolved.ends_with(Path::new("skills/alpha_audit.md")));
        assert!(resolve_skill_path(&paths, "../escape").is_err());
        assert!(resolve_skill_path(&paths, "missing-skill").is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
