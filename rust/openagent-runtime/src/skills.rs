use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::fs;
use tokio::sync::Mutex;

const DEFAULT_FIND_SKILLS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../static/skills/find-skills/SKILL.md"
));

/// Scope of user-installed Skills under `~/.agents/skills`. Workspace Skills
/// use [`LOCAL_SKILL_SCOPE`]; both are part of a Skill's composite id.
pub const GLOBAL_SKILL_SCOPE: &str = "global";

/// Scope of workspace Skills under `<workspace>/.agents/skills`.
pub const LOCAL_SKILL_SCOPE: &str = "local";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub category: Option<String>,
    pub dir_name: String,
    pub path: String,
    pub scope: String,
}

static SKILL_FILE_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn skill_file_write_lock() -> &'static Mutex<()> {
    SKILL_FILE_WRITE_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn global_skills_dir() -> PathBuf {
    let home = dirs::home_dir()
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    global_skills_dir_from(&home)
}

fn global_skills_dir_from(home: &Path) -> PathBuf {
    home.join(".agents").join("skills")
}

pub fn ensure_default_skills() -> std::io::Result<()> {
    ensure_default_skills_in(&global_skills_dir())
}

fn ensure_default_skills_in(root: &Path) -> std::io::Result<()> {
    let skill_dir = root.join("find-skills");
    let skill_path = skill_dir.join("SKILL.md");
    if skill_path.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(skill_path, DEFAULT_FIND_SKILLS)
}

pub fn local_skills_dir(workspace: &str) -> PathBuf {
    Path::new(workspace).join(".agents").join("skills")
}

#[derive(Debug, Default, Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    /// Compatibility with existing skills that use a top-level extension.
    #[serde(default)]
    category: Option<String>,
    /// The Agent Skills specification reserves this map for client extensions.
    #[serde(default)]
    metadata: BTreeMap<String, serde_yaml::Value>,
}

fn normalized_category(category: Option<String>) -> Option<String> {
    category
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn frontmatter_yaml(content: &str) -> Option<String> {
    let normalized = content.trim_start_matches('\u{feff}').trim_start();
    let mut lines = normalized.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut yaml = String::new();
    for line in lines {
        if matches!(line.trim(), "---" | "...") {
            return Some(yaml);
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    None
}

// Returns (name, description, category) parsed from YAML frontmatter.
fn parse_frontmatter(content: &str) -> (String, String, Option<String>) {
    let Some(yaml) = frontmatter_yaml(content) else {
        return (String::new(), String::new(), None);
    };
    let Ok(frontmatter) = serde_yaml::from_str::<SkillFrontmatter>(&yaml) else {
        return (String::new(), String::new(), None);
    };
    let metadata_category = frontmatter
        .metadata
        .get("category")
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_string);
    (
        frontmatter.name.trim().to_string(),
        frontmatter.description.trim().to_string(),
        normalized_category(metadata_category)
            .or_else(|| normalized_category(frontmatter.category)),
    )
}

pub async fn discover_skills(root: &Path, scope: &str) -> Vec<SkillMetadata> {
    let mut skills = Vec::new();
    let mut dir = match fs::read_dir(root).await {
        Ok(d) => d,
        Err(_) => return skills,
    };
    while let Ok(Some(entry)) = dir.next_entry().await {
        let ft = match entry.file_type().await {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !ft.is_dir() {
            continue;
        }
        let skill_md = entry.path().join("SKILL.md");
        if !skill_md.exists() {
            continue;
        }
        let content = match fs::read_to_string(&skill_md).await {
            Ok(c) => c,
            Err(_) => continue,
        };
        let (name, description, category) = parse_frontmatter(&content);
        if !name.is_empty() {
            skills.push(SkillMetadata {
                name,
                description,
                category,
                dir_name: entry.file_name().to_string_lossy().to_string(),
                path: entry.path().to_string_lossy().to_string(),
                scope: scope.to_string(),
            });
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

pub async fn load_all_skills(workspace: Option<&str>) -> Vec<SkillMetadata> {
    let mut all = discover_skills(&global_skills_dir(), GLOBAL_SKILL_SCOPE).await;
    if let Some(wp) = workspace {
        all.extend(discover_skills(&local_skills_dir(wp), LOCAL_SKILL_SCOPE).await);
    }
    all
}

/// Narrow a loaded Skill catalog to the Skills an active role associates.
///
/// The role's `skill_ids` are an allowlist, and an empty allowlist means the
/// role has no Skills: an Agent Role selects its global Skills explicitly, so
/// an unassociated role must not inherit the user's whole global catalog.
/// Workspace Skills are contextual resources of the conversation rather than a
/// role selection — an Agent Role can only associate global Skills — so every
/// role keeps them, like plugin-owned MCP servers.
///
/// `None` means no role is active, which keeps the full catalog.
pub fn retain_role_skills(skills: &mut Vec<SkillMetadata>, role_skill_ids: Option<&[String]>) {
    let Some(role_skill_ids) = role_skill_ids else {
        return;
    };
    skills.retain(|skill| {
        skill.scope != GLOBAL_SKILL_SCOPE
            || role_skill_ids
                .iter()
                .any(|id| id == &format!("{}:{}", skill.scope, skill.dir_name))
    });
}

pub async fn load_all_skills_with_plugins(
    workspace: Option<&str>,
    plugin_roots: Option<&crate::agent_plugins::AgentPluginRoots>,
    enabled_plugins: Option<&BTreeMap<String, bool>>,
) -> Vec<SkillMetadata> {
    let mut skills = load_all_skills(workspace).await;
    if let Some(roots) = plugin_roots {
        for plugin in
            crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await
        {
            if !enabled_plugins
                .and_then(|enabled| enabled.get(&plugin.summary.id).copied())
                .unwrap_or(true)
            {
                continue;
            }
            skills.extend(plugin.skills);
        }
        skills.sort_by(|left, right| left.name.cmp(&right.name));
    }
    skills
}

fn frontmatter_bounds(content: &str) -> Option<(usize, usize)> {
    let mut lines = content.split_inclusive('\n');
    let first = lines.next()?;
    if !matches!(first.trim(), "---" | "...") {
        return None;
    }

    let mut offset = first.len();
    for line in lines {
        if matches!(line.trim(), "---" | "...") {
            return Some((first.len(), offset));
        }
        offset += line.len();
    }
    None
}

fn yaml_string(value: &str) -> Result<String, String> {
    serde_yaml::to_string(value)
        .map(|value| value.trim_end().to_string())
        .map_err(|error| format!("failed to serialize skill category: {error}"))
}

fn content_with_metadata_category(content: &str, category: &str) -> Result<Option<String>, String> {
    if parse_frontmatter(content).2.is_some() {
        return Ok(None);
    }
    let (yaml_start, closing_start) = frontmatter_bounds(content)
        .ok_or_else(|| "SKILL.md does not contain valid YAML frontmatter".to_string())?;
    let yaml = &content[yaml_start..closing_start];
    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let serialized_category = yaml_string(category)?;
    let metadata_key = serde_yaml::Value::String("metadata".to_string());
    let category_key = serde_yaml::Value::String("category".to_string());
    let metadata_has_category = serde_yaml::from_str::<serde_yaml::Mapping>(yaml)
        .ok()
        .and_then(|root| root.get(&metadata_key)?.as_mapping().cloned())
        .is_some_and(|metadata| metadata.contains_key(&category_key));

    let mut relative_offset = 0;
    for line in yaml.split_inclusive('\n') {
        let without_ending = line.trim_end_matches(['\r', '\n']);
        let trimmed = without_ending.trim_start();
        let is_top_level = trimmed.len() == without_ending.len();
        let metadata_block = trimmed
            .strip_prefix("metadata:")
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'));
        if is_top_level && metadata_block && !metadata_has_category {
            let insert_at = yaml_start + relative_offset + line.len();
            let prefix = if line.ends_with('\n') {
                ""
            } else {
                line_ending
            };
            let insertion = format!("{prefix}  category: {serialized_category}{line_ending}");
            let mut updated = String::with_capacity(content.len() + insertion.len());
            updated.push_str(&content[..insert_at]);
            updated.push_str(&insertion);
            updated.push_str(&content[insert_at..]);
            return Ok(Some(updated));
        }
        relative_offset += line.len();
    }

    if !yaml.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.len() == line.len() && trimmed.starts_with("metadata:")
    }) {
        let prefix = if yaml.is_empty() || yaml.ends_with('\n') {
            ""
        } else {
            line_ending
        };
        let insertion =
            format!("{prefix}metadata:{line_ending}  category: {serialized_category}{line_ending}");
        let mut updated = String::with_capacity(content.len() + insertion.len());
        updated.push_str(&content[..closing_start]);
        updated.push_str(&insertion);
        updated.push_str(&content[closing_start..]);
        return Ok(Some(updated));
    }

    // Inline metadata maps are valid YAML but cannot be extended textually without
    // changing their value. Rewrite only the frontmatter in this uncommon case.
    let mut root = serde_yaml::from_str::<serde_yaml::Mapping>(yaml)
        .map_err(|error| format!("failed to parse skill frontmatter: {error}"))?;
    let metadata = root
        .get_mut(&metadata_key)
        .and_then(serde_yaml::Value::as_mapping_mut)
        .ok_or_else(|| "skill metadata must be a YAML map".to_string())?;
    metadata.insert(
        category_key,
        serde_yaml::Value::String(category.to_string()),
    );
    let updated_yaml = serde_yaml::to_string(&root)
        .map_err(|error| format!("failed to serialize skill frontmatter: {error}"))?;
    let mut updated = String::with_capacity(content.len() + updated_yaml.len());
    updated.push_str(&content[..yaml_start]);
    updated.push_str(&updated_yaml.replace('\n', line_ending));
    updated.push_str(&content[closing_start..]);
    Ok(Some(updated))
}

pub async fn write_skill_content(path: &Path, content: &str) -> Result<(), String> {
    let _guard = skill_file_write_lock().lock().await;
    fs::write(path, content)
        .await
        .map_err(|error| error.to_string())
}

pub async fn persist_skill_categories(skills: &[SkillMetadata]) -> Result<usize, String> {
    let _guard = skill_file_write_lock().lock().await;
    let mut updated_count = 0;
    for skill in skills {
        let Some(category) = skill.category.as_deref() else {
            continue;
        };
        let skill_path = Path::new(&skill.path).join("SKILL.md");
        let current = fs::read_to_string(&skill_path)
            .await
            .map_err(|error| format!("failed to read {}: {error}", skill_path.display()))?;
        let Some(updated) = content_with_metadata_category(&current, category)? else {
            continue;
        };
        fs::write(&skill_path, updated)
            .await
            .map_err(|error| format!("failed to write {}: {error}", skill_path.display()))?;
        updated_count += 1;
    }
    Ok(updated_count)
}

pub async fn load_skills_for_lookup(workspace: Option<&str>) -> Vec<SkillMetadata> {
    load_all_skills(workspace).await
}

pub fn format_skills_for_prompt(skills: &[SkillMetadata], language: &str) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let is_en = language == "en";
    let has_find_skills = skills.iter().any(|skill| skill.name == "find-skills");
    let mut categorized = BTreeMap::<String, Vec<&SkillMetadata>>::new();
    let mut uncategorized = Vec::new();
    for skill in skills {
        if let Some(category) = skill
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            categorized
                .entry(category.to_string())
                .or_default()
                .push(skill);
        } else {
            uncategorized.push(skill);
        }
    }
    for grouped_skills in categorized.values_mut() {
        grouped_skills.sort_by(|a, b| a.name.cmp(&b.name).then(a.scope.cmp(&b.scope)));
    }

    let grouped_list = categorized
        .iter()
        .map(|(category, grouped_skills)| {
            let names = grouped_skills
                .iter()
                .map(|skill| {
                    let scope_tag = if skill.scope == "local" {
                        if is_en {
                            " [project]"
                        } else {
                            " [项目]"
                        }
                    } else {
                        ""
                    };
                    format!("  - {}{}", skill.name, scope_tag)
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("- **{category}**\n{names}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let detailed_list = uncategorized
        .iter()
        .map(|s| {
            if is_en {
                let scope_tag = if s.scope == "local" { " [project]" } else { "" };
                format!(
                    "- **{}**{}: {}\n  Path: {}/SKILL.md",
                    s.name, scope_tag, s.description, s.path
                )
            } else {
                let scope_tag = if s.scope == "local" { " [项目]" } else { "" };
                format!(
                    "- **{}**{}: {}\n  路径: {}/SKILL.md",
                    s.name, scope_tag, s.description, s.path
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut sections = Vec::new();
    if !grouped_list.is_empty() {
        let title = if is_en {
            "### Categories"
        } else {
            "### 技能分组"
        };
        sections.push(format!("{title}\n\n{grouped_list}"));
    }
    if !detailed_list.is_empty() {
        let title = if is_en {
            "### Uncategorized skills"
        } else {
            "### 未分组技能"
        };
        sections.push(format!("{title}\n\n{detailed_list}"));
    }

    let proactive_discovery = if !has_find_skills {
        ""
    } else if is_en {
        "\n\nFor a specialized, complex, or deep task, check whether an available skill fits before substantial execution. If a material capability or workflow is missing, load `find-skills` and proactively search for a suitable skill. Prefer project scope for repository-specific skills and global scope only for capabilities reusable across unrelated workspaces; review third-party content and obtain installation consent unless the user already authorized it."
    } else {
        "\n\n对于专业、复杂或需要深入处理的任务，在开始大量执行前先判断现有技能是否适用。若存在实质性的能力或工作流缺口，请加载 `find-skills` 并主动寻找合适技能。仓库专用技能优先安装到项目作用域，只有可跨无关工作区复用的能力才安装到全局作用域；安装前需审查第三方内容，并在用户尚未授权时征得同意。"
    };

    if is_en {
        format!(
            "## Available Skills\n\nSkills with a category are disclosed compactly by category and name. Call `get_skill_descriptions` with the category and one or more skill names to retrieve their descriptions, scopes, and SKILL.md paths. Uncategorized skills retain their full discovery metadata. A selected skill's complete instructions are available at its SKILL.md path and can be inspected with `exec_command` when needed.{proactive_discovery}\n\n{}",
            sections.join("\n\n")
        )
    } else {
        format!(
            "## 可用 Skills\n\n已分组技能仅按分组和名称展示。需要详细了解时，调用 `get_skill_descriptions`，传入分组和一个或多个技能名称，即可获取描述、作用域与 SKILL.md 路径。未分组技能保留完整发现信息。选定技能的完整指令位于其 SKILL.md 路径，需要时可使用 `exec_command` 查看。{proactive_discovery}\n\n{}",
            sections.join("\n\n")
        )
    }
}

/// Convert a skill name to a safe directory name.
pub fn name_to_dir(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    // Collapse consecutive hyphens and trim
    let parts: Vec<&str> = slug.split('-').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        uuid::Uuid::new_v4().to_string()[..8].to_string()
    } else {
        parts.join("-")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        content_with_metadata_category, ensure_default_skills_in, format_skills_for_prompt,
        global_skills_dir_from, parse_frontmatter, retain_role_skills, SkillMetadata,
        DEFAULT_FIND_SKILLS,
    };
    use std::path::Path;

    fn skill(dir_name: &str, scope: &str) -> SkillMetadata {
        SkillMetadata {
            name: dir_name.to_string(),
            description: format!("{dir_name} description"),
            category: None,
            dir_name: dir_name.to_string(),
            path: format!("{scope}/{dir_name}/SKILL.md"),
            scope: scope.to_string(),
        }
    }

    #[test]
    fn role_skills_are_an_exhaustive_allowlist_for_global_skills() {
        let catalog = || vec![skill("browser", "global"), skill("project-notes", "local")];

        let mut no_role = catalog();
        retain_role_skills(&mut no_role, None);
        assert_eq!(
            no_role
                .iter()
                .map(|skill| skill.dir_name.as_str())
                .collect::<Vec<_>>(),
            vec!["browser", "project-notes"]
        );

        // An empty association list means the role has no global Skills; the
        // workspace Skill stays, because a role cannot select it.
        let mut unassociated = catalog();
        retain_role_skills(&mut unassociated, Some(&[]));
        assert_eq!(
            unassociated
                .iter()
                .map(|skill| skill.dir_name.as_str())
                .collect::<Vec<_>>(),
            vec!["project-notes"]
        );

        let mut selected = catalog();
        retain_role_skills(&mut selected, Some(&["global:browser".to_string()]));
        assert_eq!(
            selected
                .iter()
                .map(|skill| skill.dir_name.as_str())
                .collect::<Vec<_>>(),
            vec!["browser", "project-notes"]
        );

        let mut unmatched = catalog();
        retain_role_skills(&mut unmatched, Some(&["global:missing".to_string()]));
        assert_eq!(
            unmatched
                .iter()
                .map(|skill| skill.dir_name.as_str())
                .collect::<Vec<_>>(),
            vec!["project-notes"]
        );
    }

    #[test]
    fn global_skills_live_under_the_user_agents_directory() {
        assert_eq!(
            global_skills_dir_from(Path::new("user-home")),
            Path::new("user-home").join(".agents").join("skills")
        );
    }

    #[test]
    fn default_find_skills_is_installed_without_overwriting_user_content() {
        let root =
            std::env::temp_dir().join(format!("openagent-default-skills-{}", uuid::Uuid::new_v4()));
        let skill_path = root.join("find-skills").join("SKILL.md");

        ensure_default_skills_in(&root).expect("default skill should be installed");
        assert_eq!(
            std::fs::read_to_string(&skill_path).expect("installed skill should be readable"),
            DEFAULT_FIND_SKILLS
        );

        std::fs::write(&skill_path, "user customized skill")
            .expect("test customization should be written");
        ensure_default_skills_in(&root).expect("existing skill should be preserved");
        assert_eq!(
            std::fs::read_to_string(&skill_path).expect("custom skill should be readable"),
            "user customized skill"
        );

        std::fs::remove_dir_all(&root).expect("test directory should be removable");
    }

    #[test]
    fn parses_standard_metadata_category_and_legacy_top_level_category() {
        let standard = r#"---
name: documents
description: >
  Create and edit documents.
metadata:
  category: productivity
---
"#;
        assert_eq!(
            parse_frontmatter(standard),
            (
                "documents".to_string(),
                "Create and edit documents.\n".trim().to_string(),
                Some("productivity".to_string())
            )
        );

        let legacy = "---\nname: browser\ndescription: Browse pages.\ncategory: web\n---\n";
        assert_eq!(
            parse_frontmatter(legacy),
            (
                "browser".to_string(),
                "Browse pages.".to_string(),
                Some("web".to_string())
            )
        );
    }

    #[test]
    fn prompt_groups_categorized_skills_and_preserves_uncategorized_details() {
        let skills = vec![
            SkillMetadata {
                name: "find-skills".to_string(),
                description: "Discover skills".to_string(),
                category: Some("skill-management".to_string()),
                dir_name: "find-skills".to_string(),
                path: "global/find-skills".to_string(),
                scope: "global".to_string(),
            },
            SkillMetadata {
                name: "documents".to_string(),
                description: "Create documents".to_string(),
                category: Some("productivity".to_string()),
                dir_name: "documents".to_string(),
                path: "global/documents".to_string(),
                scope: "global".to_string(),
            },
            SkillMetadata {
                name: "custom".to_string(),
                description: "A custom workflow".to_string(),
                category: None,
                dir_name: "custom".to_string(),
                path: "project/custom".to_string(),
                scope: "local".to_string(),
            },
        ];

        let prompt = format_skills_for_prompt(&skills, "en");
        assert!(prompt.contains("- **productivity**\n  - documents"));
        assert!(!prompt.contains("documents: Create documents"));
        assert!(prompt.contains("custom** [project]: A custom workflow"));
        assert!(prompt.contains("project/custom/SKILL.md"));
        assert!(prompt.contains("get_skill_descriptions"));
        assert!(prompt.contains("load `find-skills` and proactively search"));
        assert!(prompt.contains("Prefer project scope"));

        let chinese_prompt = format_skills_for_prompt(&skills, "zh-CN");
        assert!(chinese_prompt.contains("加载 `find-skills` 并主动寻找"));
        assert!(chinese_prompt.contains("优先安装到项目作用域"));
    }

    #[test]
    fn persisted_category_adds_standard_metadata_without_rewriting_skill_body() {
        let original =
            "---\nname: browser\ndescription: Browse pages.\n---\n\n# Keep this body unchanged\n";
        let updated = content_with_metadata_category(original, "web")
            .expect("category insertion should succeed")
            .expect("uncategorized skill should change");

        assert!(updated.contains("metadata:\n  category: web\n---"));
        assert!(updated.ends_with("\n# Keep this body unchanged\n"));
        assert_eq!(parse_frontmatter(&updated).2.as_deref(), Some("web"));
    }

    #[test]
    fn persisted_category_extends_existing_metadata_and_keeps_existing_category() {
        let with_metadata =
            "---\nname: browser\ndescription: Browse pages.\nmetadata:\n  owner: team\n---\n";
        let updated = content_with_metadata_category(with_metadata, "web")
            .expect("category insertion should succeed")
            .expect("uncategorized skill should change");
        assert!(updated.contains("metadata:\n  category: web\n  owner: team\n"));

        let already_categorized =
            "---\nname: browser\ndescription: Browse pages.\nmetadata:\n  category: research\n---\n";
        assert_eq!(
            content_with_metadata_category(already_categorized, "web")
                .expect("existing category should be accepted"),
            None
        );
    }

    #[test]
    fn persisted_category_supports_inline_metadata_maps() {
        let original =
            "---\nname: browser\ndescription: Browse pages.\nmetadata: { owner: team }\n---\n";
        let updated = content_with_metadata_category(original, "web")
            .expect("inline metadata should be rewritten")
            .expect("uncategorized skill should change");

        assert_eq!(parse_frontmatter(&updated).2.as_deref(), Some("web"));
        assert!(updated.contains("owner: team"));
    }

    #[test]
    fn persisted_category_replaces_an_empty_metadata_category() {
        let original =
            "---\nname: browser\ndescription: Browse pages.\nmetadata:\n  category: \"\"\n---\n";
        let updated = content_with_metadata_category(original, "web")
            .expect("empty category should be replaced")
            .expect("empty category should change");

        assert_eq!(parse_frontmatter(&updated).2.as_deref(), Some("web"));
        assert_eq!(updated.matches("category:").count(), 1);
    }
}
