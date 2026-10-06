//! skills ownership for installed Agent Plugins.

use super::*;

pub(super) fn skill_frontmatter(content: &str) -> Result<PortableSkillFrontmatter, String> {
    let normalized = content.trim_start_matches('\u{feff}').trim_start();
    let mut lines = normalized.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("SKILL.md must begin with YAML frontmatter".to_string());
    }
    let mut yaml = String::new();
    for line in lines {
        if matches!(line.trim(), "---" | "...") {
            return serde_yaml::from_str(&yaml)
                .map_err(|error| format!("invalid SKILL.md frontmatter: {error}"));
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    Err("SKILL.md frontmatter is not closed".to_string())
}

pub(super) fn is_skill_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("--")
}

/// Returns the Agent Skills rule a discovered Skill violates, or `None` when the
/// Skill may be loaded. Each message names the offending rule so an installed
/// plugin card reports an actionable reason instead of a generic specification
/// error.
pub(super) fn skill_violation(
    dir_name: &str,
    frontmatter: &PortableSkillFrontmatter,
) -> Option<String> {
    let name = frontmatter.name.trim();
    if !is_skill_name(name) {
        return Some(format!(
            "name '{name}' must be 1-64 lowercase letters, digits, or single hyphens"
        ));
    }
    if name != dir_name {
        return Some(format!(
            "name '{name}' must match its directory name '{dir_name}'"
        ));
    }
    let description_length = frontmatter.description.trim().chars().count();
    if !(1..=1024).contains(&description_length) {
        return Some(format!(
            "description must be 1-1024 characters but is {description_length}"
        ));
    }
    if let Some(compatibility) = frontmatter.compatibility.as_ref() {
        let compatibility_length = compatibility.trim().chars().count();
        if !(1..=500).contains(&compatibility_length) {
            return Some(format!(
                "compatibility must be 1-500 characters but is {compatibility_length}"
            ));
        }
    }
    None
}

pub(super) fn discover_skills(
    root: &Path,
    plugin_name: &str,
    warnings: &mut Vec<String>,
) -> Vec<SkillMetadata> {
    let skills_path = root.join("skills");
    if !skills_path.exists() {
        return Vec::new();
    }
    let resolved = match contained_existing(root, &skills_path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) => path,
        Ok(_) => {
            warnings.push("Disabled skills because 'skills/' is not a directory".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled skills: {error}"));
            return Vec::new();
        }
    };
    let mut skills = Vec::new();
    let entries = match std::fs::read_dir(&resolved) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("Disabled skills: failed to read skills/: {error}"));
            return skills;
        }
    };
    for entry in entries.flatten() {
        let directory_name = entry.file_name().to_string_lossy().into_owned();
        if !std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let skill_md = entry.path().join("SKILL.md");
        let resolved_skill = match contained_existing(root, &skill_md) {
            Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
            Ok(_) => continue,
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
        };
        let content = match std::fs::read_to_string(&resolved_skill) {
            Ok(content) => content,
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
        };
        let frontmatter = match skill_frontmatter(&content) {
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
            Ok(frontmatter) => {
                if let Some(violation) = skill_violation(&directory_name, &frontmatter) {
                    warnings.push(format!("Skipped skill '{directory_name}': {violation}"));
                    continue;
                }
                frontmatter
            }
        };
        skills.push(SkillMetadata {
            name: frontmatter.name,
            description: frontmatter.description,
            category: None,
            dir_name: directory_name,
            path: entry.path().to_string_lossy().into_owned(),
            scope: format!("plugin:{plugin_name}"),
        });
    }
    skills.sort_by(|left, right| left.name.cmp(&right.name));
    skills
}
