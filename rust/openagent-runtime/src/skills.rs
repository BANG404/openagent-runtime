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
const DEFAULT_TERMINAL_FILE_TOOLS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../static/skills/terminal-file-tools/SKILL.md"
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
    for (name, content) in [
        ("find-skills", DEFAULT_FIND_SKILLS),
        ("terminal-file-tools", DEFAULT_TERMINAL_FILE_TOOLS),
    ] {
        let skill_dir = root.join(name);
        let skill_path = skill_dir.join("SKILL.md");
        if skill_path.exists() {
            continue;
        }
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(skill_path, content)?;
    }
    Ok(())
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

// Discovery needs only the standard name and description fields.
fn parse_frontmatter(content: &str) -> (String, String) {
    let Some(yaml) = frontmatter_yaml(content) else {
        return (String::new(), String::new());
    };
    let Ok(frontmatter) = serde_yaml::from_str::<SkillFrontmatter>(&yaml) else {
        return (String::new(), String::new());
    };
    (
        frontmatter.name.trim().to_string(),
        frontmatter.description.trim().to_string(),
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
        let (name, description) = parse_frontmatter(&content);
        if !name.is_empty() {
            skills.push(SkillMetadata {
                name,
                description,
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

pub async fn write_skill_content(path: &Path, content: &str) -> Result<(), String> {
    let _guard = skill_file_write_lock().lock().await;
    fs::write(path, content)
        .await
        .map_err(|error| error.to_string())
}

/// Shell-readable paths must not expose Windows verbatim prefixes as wildcards.
fn prompt_directory(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_string()
    }
}

pub fn format_skills_for_prompt(
    skills: &[SkillMetadata],
    workspace: Option<&str>,
    language: &str,
) -> String {
    let is_en = language == "en";
    let mut directories = BTreeMap::<(String, String), Vec<&SkillMetadata>>::new();
    directories.insert(
        (
            GLOBAL_SKILL_SCOPE.to_string(),
            prompt_directory(&global_skills_dir()),
        ),
        Vec::new(),
    );
    if let Some(workspace) = workspace {
        directories.insert(
            (
                LOCAL_SKILL_SCOPE.to_string(),
                prompt_directory(&local_skills_dir(workspace)),
            ),
            Vec::new(),
        );
    }
    for skill in skills {
        let directory = match skill.scope.as_str() {
            GLOBAL_SKILL_SCOPE => prompt_directory(&global_skills_dir()),
            LOCAL_SKILL_SCOPE => workspace
                .map(local_skills_dir)
                .map(|directory| prompt_directory(&directory))
                .unwrap_or_else(|| {
                    prompt_directory(Path::new(&skill.path).parent().unwrap_or(Path::new(".")))
                }),
            _ => prompt_directory(Path::new(&skill.path).parent().unwrap_or(Path::new("."))),
        };
        directories
            .entry((skill.scope.clone(), directory))
            .or_default()
            .push(skill);
    }
    let mut sections = Vec::new();
    for ((scope, directory), mut entries) in directories {
        entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.dir_name.cmp(&b.dir_name)));
        let label = match (scope.as_str(), is_en) {
            (GLOBAL_SKILL_SCOPE, true) => "Global skills",
            (GLOBAL_SKILL_SCOPE, false) => "全局技能",
            (LOCAL_SKILL_SCOPE, true) => "Project skills",
            (LOCAL_SKILL_SCOPE, false) => "项目技能",
            _ => &scope,
        };
        let names = entries
            .iter()
            .map(|skill| {
                if skill.name == skill.dir_name {
                    format!("- {}", skill.name)
                } else if is_en {
                    format!("- {} (directory: {})", skill.name, skill.dir_name)
                } else {
                    format!("- {}（子目录：{}）", skill.name, skill.dir_name)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let heading = if is_en {
            format!(
                "### {label}\n\nDirectory: {directory}\nAvailable skills: {}",
                entries.len()
            )
        } else {
            format!(
                "### {label}\n\n目录：{directory}\n可用技能数：{}",
                entries.len()
            )
        };
        sections.push(if names.is_empty() {
            heading
        } else {
            format!("{heading}\n{names}")
        });
    }
    let discovery = if !skills.iter().any(|skill| skill.name == "find-skills") {
        ""
    } else if is_en {
        "\n\nFor a material capability or workflow gap in specialized, complex, or deep work, inspect `find-skills` and proactively search for a suitable skill. Prefer project scope for repository-specific skills and global scope for reusable capabilities; review third-party content and obtain installation consent unless already authorized."
    } else {
        "\n\n专业、复杂或深入任务存在实质性的能力或工作流缺口时，查看 `find-skills` 并主动寻找合适技能。仓库专用技能优先安装到项目作用域，可复用能力可安装到全局作用域；审查第三方内容，用户尚未授权时征得安装同意。"
    };
    let instructions = if is_en {
        "## Available Skills\n\nThe directories below list the names and counts of skills available to this conversation. Discover them progressively: choose candidates by name, use `exec_command` to inspect only their SKILL.md frontmatter for descriptions, then read the complete instructions of relevant skills and only the referenced resources needed for the task. Each skill is at <directory>/<skill subdirectory>/SKILL.md; the subdirectory equals its name unless indicated. Use only listed skills; counts reflect the active role's visibility. Quote paths for the current shell and read files with `bat --paging=never`."
    } else {
        "## 可用 Skills\n\n以下目录列出本对话可用技能的名称和数量。请渐进式了解：先根据名称选择候选，用 `exec_command` 只查看候选 SKILL.md 的 YAML 头部以了解描述，再读取相关技能的完整指令，仅按任务需要查看引用资源。技能文件位于 <目录>/<技能子目录>/SKILL.md，未特别注明时子目录与名称相同。仅使用列出的技能，数量已按当前角色的可见范围计算。按当前终端语法为路径加引号，使用 `bat --paging=never` 查看文件。"
    };
    format!("{instructions}{discovery}\n\n{}", sections.join("\n\n"))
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
        ensure_default_skills_in, format_skills_for_prompt, global_skills_dir_from,
        parse_frontmatter, prompt_directory, retain_role_skills, SkillMetadata,
        DEFAULT_FIND_SKILLS, DEFAULT_TERMINAL_FILE_TOOLS,
    };
    use std::path::Path;

    fn skill(dir_name: &str, scope: &str) -> SkillMetadata {
        SkillMetadata {
            name: dir_name.to_string(),
            description: format!("{dir_name} description"),
            dir_name: dir_name.to_string(),
            path: format!("{scope}/{dir_name}"),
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
    fn defaults_fill_missing_skills_without_overwriting_user_content() {
        let root = tempfile::tempdir().unwrap();
        let find_path = root.path().join("find-skills").join("SKILL.md");
        let terminal_path = root.path().join("terminal-file-tools").join("SKILL.md");
        std::fs::create_dir_all(find_path.parent().unwrap()).unwrap();
        std::fs::write(&find_path, "user customized find skill").unwrap();

        ensure_default_skills_in(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&find_path).unwrap(),
            "user customized find skill"
        );
        assert_eq!(
            std::fs::read_to_string(&terminal_path).unwrap(),
            DEFAULT_TERMINAL_FILE_TOOLS
        );

        std::fs::write(&terminal_path, "user customized terminal skill").unwrap();
        ensure_default_skills_in(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&find_path).unwrap(),
            "user customized find skill"
        );
        assert_eq!(
            std::fs::read_to_string(&terminal_path).unwrap(),
            "user customized terminal skill"
        );
    }

    #[tokio::test]
    async fn fresh_defaults_are_discoverable_as_global_skills() {
        let root = tempfile::tempdir().unwrap();
        ensure_default_skills_in(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("find-skills/SKILL.md")).unwrap(),
            DEFAULT_FIND_SKILLS
        );
        let skills = super::discover_skills(root.path(), super::GLOBAL_SKILL_SCOPE).await;
        assert_eq!(skills.len(), 2);
        for name in ["find-skills", "terminal-file-tools"] {
            let skill = skills.iter().find(|skill| skill.name == name).unwrap();
            assert_eq!(skill.dir_name, name);
            assert_eq!(skill.scope, super::GLOBAL_SKILL_SCOPE);
            assert!(!skill.description.is_empty());
        }
    }

    #[test]
    fn discovery_ignores_category_extensions() {
        for extension in [
            "category: web",
            "metadata:\n  category: productivity",
            "metadata: arbitrary-extension",
        ] {
            let content =
                format!("---\nname: documents\ndescription: Create documents.\n{extension}\n---\n");
            assert_eq!(
                parse_frontmatter(&content),
                ("documents".into(), "Create documents.".into())
            );
        }
    }

    #[test]
    fn prompt_discloses_directories_counts_and_names_without_descriptions() {
        let skills = vec![
            skill("find-skills", "global"),
            skill("documents", "global"),
            skill("custom", "local"),
            skill("chat-groups", "plugin:chat-groups"),
        ];
        for language in ["en", "zh-CN"] {
            let prompt = format_skills_for_prompt(&skills, Some("project"), language);
            assert!(prompt.contains(&super::global_skills_dir().to_string_lossy().to_string()));
            assert!(prompt.contains(
                &Path::new("project")
                    .join(".agents")
                    .join("skills")
                    .to_string_lossy()
                    .to_string()
            ));
            assert!(prompt.contains("- documents\n- find-skills"));
            assert!(prompt.contains("- custom"));
            assert!(prompt.contains("plugin:chat-groups"));
            assert!(prompt.contains("- chat-groups"));
            assert!(prompt.contains(if language == "en" {
                "Available skills: 2"
            } else {
                "可用技能数：2"
            }));
            assert!(!prompt.contains("documents description"));
            assert!(!prompt.contains("get_skill_descriptions"));
            assert!(prompt.contains("bat --paging=never"));
            assert!(!prompt.contains("Get-Content"));
        }
    }

    #[test]
    fn empty_and_role_filtered_directories_have_accurate_counts() {
        let mut skills = vec![skill("browser", "global"), skill("custom", "local")];
        super::retain_role_skills(&mut skills, Some(&[]));
        let prompt = format_skills_for_prompt(&skills, Some("project"), "en");
        assert!(prompt.contains("### Global skills"));
        assert!(prompt.contains("Available skills: 0"));
        assert!(prompt.contains("Available skills: 1"));
        assert!(!prompt.contains("- browser"));
        let empty = format_skills_for_prompt(&[], None, "en");
        assert!(empty.contains("Available skills: 0"));
        assert!(!empty.contains("Project skills"));
    }

    #[test]
    fn prompt_preserves_skill_directory_when_name_differs() {
        let mut skill = skill("browser-tools", "global");
        skill.name = "Browser Tools".into();
        assert!(format_skills_for_prompt(&[skill], None, "en")
            .contains("Browser Tools (directory: browser-tools)"));
    }

    #[test]
    fn prompt_paths_remove_windows_verbatim_prefix_without_losing_unc_host() {
        assert_eq!(
            prompt_directory(Path::new(r"\\?\C:\Users\person\skills")),
            r"C:\Users\person\skills"
        );
        assert_eq!(
            prompt_directory(Path::new(r"\\?\UNC\server\share\skills")),
            r"\\server\share\skills"
        );
    }
}
