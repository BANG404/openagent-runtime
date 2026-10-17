use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPluginType {
    #[default]
    Agent,
    Theme,
    Integration,
}

/// Declarative custom properties and contained font files, never executable CSS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPluginTheme {
    pub version: u32,
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    #[serde(default)]
    pub light: BTreeMap<String, String>,
    #[serde(default)]
    pub dark: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fonts: Vec<AgentPluginThemeFont>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPluginThemeFont {
    pub family: String,
    pub entry: String,
    #[serde(default = "normal")]
    pub weight: String,
    #[serde(default = "normal")]
    pub style: String,
}

fn normal() -> String {
    "normal".into()
}

pub(super) const MAX_FONT_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn font_mime(entry: &str, bytes: &[u8]) -> Result<&'static str, String> {
    let valid = match Path::new(entry).extension().and_then(|v| v.to_str()) {
        Some("woff2") if bytes.starts_with(b"wOF2") => Some("font/woff2"),
        Some("woff") if bytes.starts_with(b"wOFF") => Some("font/woff"),
        Some("ttf") if bytes.starts_with(&[0, 1, 0, 0]) => Some("font/ttf"),
        Some("otf") if bytes.starts_with(b"OTTO") => Some("font/otf"),
        _ => None,
    };
    valid.ok_or_else(|| format!("invalid theme font format: {entry}"))
}

pub(super) fn read_font(root: &Path, entry: &str) -> Result<Vec<u8>, String> {
    if !component_path(entry) {
        return Err("theme font entry must be package-relative".into());
    }
    let resolved = contained_existing(root, &root.join(entry))?;
    let file = std::fs::File::open(resolved).map_err(|e| format!("theme font unavailable: {e}"))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_FONT_BYTES {
        return Err("theme font must be a regular file of at most 8 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FONT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FONT_BYTES {
        return Err("theme font exceeds 8 MiB".into());
    }
    font_mime(entry, &bytes)?;
    Ok(bytes)
}

pub(super) fn validate_fonts(
    root: &Path,
    manifest: &Value,
    theme: &AgentPluginTheme,
) -> Result<(), String> {
    if theme.fonts.is_empty() {
        return Ok(());
    }
    if !manifest
        .pointer("/extensions/openagent/compatibility/features")
        .and_then(Value::as_array)
        .is_some_and(|features| features.iter().any(|f| f == "theme-fonts-v1"))
    {
        return Err("theme.fonts requires compatibility.features: theme-fonts-v1".into());
    }
    if theme.fonts.len() > 16 {
        return Err("theme.fonts accepts at most 16 faces".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0;
    for font in &theme.fonts {
        let weights: Vec<_> = font.weight.split(' ').collect();
        let numeric: Option<Vec<u16>> = weights
            .iter()
            .map(|w| {
                if w.is_empty() || !w.bytes().all(|c| c.is_ascii_digit()) {
                    None
                } else {
                    w.parse().ok()
                }
            })
            .collect();
        let weight_valid = matches!(font.weight.as_str(), "normal" | "bold")
            || numeric.is_some_and(|v| {
                (1..=2).contains(&v.len())
                    && v.iter().all(|w| (1..=1000).contains(w))
                    && (v.len() == 1 || v[0] <= v[1])
            });
        if font.family.trim().is_empty()
            || font.family.len() > 100
            || !font
                .family
                .chars()
                .all(|c| c.is_alphanumeric() || " _-".contains(c))
            || !weight_valid
            || !matches!(font.style.as_str(), "normal" | "italic" | "oblique")
            || !seen.insert((&font.family, &font.weight, &font.style))
        {
            return Err("invalid or duplicate theme font descriptor".into());
        }
        total += read_font(root, &font.entry)?.len();
        if total > 32 * 1024 * 1024 {
            return Err("theme fonts exceed 32 MiB".into());
        }
    }
    Ok(())
}

pub(super) fn parse_presentation(
    manifest: &Value,
) -> Result<(AgentPluginType, Option<AgentPluginTheme>), String> {
    let kind = manifest
        .pointer("/extensions/openagent/type")
        .map(|value| serde_json::from_value::<AgentPluginType>(value.clone()))
        .transpose()
        .map_err(|_| "extensions.openagent.type must be 'agent', 'theme' or 'integration'")?
        .unwrap_or_default();
    let theme = manifest.pointer("/extensions/openagent/theme");
    if kind != AgentPluginType::Theme {
        if theme.is_some() {
            return Err("extensions.openagent.theme requires type 'theme'".into());
        }
        return Ok((kind, None));
    }
    let theme: AgentPluginTheme = serde_json::from_value(
        theme
            .ok_or("type 'theme' requires extensions.openagent.theme")?
            .clone(),
    )
    .map_err(|error| format!("invalid extensions.openagent.theme: {error}"))?;
    if theme.version != 1 {
        return Err("extensions.openagent.theme.version must be 1".into());
    }
    let count = theme.tokens.len() + theme.light.len() + theme.dark.len();
    if !(1..=256).contains(&count) {
        return Err("extensions.openagent.theme requires 1..256 tokens".into());
    }
    for (name, value) in theme.tokens.iter().chain(&theme.light).chain(&theme.dark) {
        let valid_name = name.strip_prefix("--").is_some_and(|name| {
            !name.is_empty()
                && name.len() <= 80
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        });
        let lower = value.to_ascii_lowercase();
        if !valid_name
            || value.trim().is_empty()
            || value.len() > 512
            || value
                .chars()
                .any(|c| c.is_control() || ";{}<>@\\".contains(c))
            || lower.contains("url(")
            || lower.contains("expression(")
            || lower.contains("/*")
            || lower.contains("!important")
        {
            return Err(format!("invalid extensions.openagent.theme token '{name}'"));
        }
    }
    Ok((kind, Some(theme)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn package_fonts_require_feature_and_contained_bounded_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        std::fs::write(root.join("probe.woff2"), b"wOF2synthetic").unwrap();
        let manifest = json!({"extensions":{"openagent":{
            "type":"theme", "compatibility":{"plugin_protocol":{"min":1,"max":1},"features":["theme-v1","theme-fonts-v1"]},
            "theme":{"version":1,"tokens":{"--font-sans":"Probe, sans-serif"},
                "fonts":[{"family":"Probe","entry":"probe.woff2","weight":"100 900"}]}
        }}});
        let validate = |value: &Value| {
            let (_, theme) = parse_presentation(value)?;
            validate_fonts(&root, value, &theme.unwrap())
        };
        validate(&manifest).unwrap();
        for (key, value) in [
            ("entry", "../probe.woff2"),
            ("entry", "missing.woff2"),
            ("entry", "https://example.com/probe.woff2"),
            ("family", "Probe; red"),
            ("weight", "900 100"),
            ("weight", "+100"),
            ("weight", "1001"),
            ("style", "url(secret)"),
        ] {
            let mut invalid = manifest.clone();
            invalid["extensions"]["openagent"]["theme"]["fonts"][0][key] = json!(value);
            assert!(validate(&invalid).is_err(), "{key}: {value}");
        }
        let mut invalid = manifest.clone();
        invalid["extensions"]["openagent"]["compatibility"]["features"] = json!(["theme-v1"]);
        assert!(validate(&invalid).unwrap_err().contains("theme-fonts-v1"));
        let mut invalid = manifest.clone();
        let face = invalid["extensions"]["openagent"]["theme"]["fonts"][0].clone();
        invalid["extensions"]["openagent"]["theme"]["fonts"] = json!([face, face]);
        assert!(validate(&invalid).is_err());
        std::fs::write(root.join("probe.woff2"), b"not-a-font").unwrap();
        assert!(validate(&manifest).is_err());
        let file = std::fs::File::create(root.join("probe.woff2")).unwrap();
        file.set_len(MAX_FONT_BYTES + 1).unwrap();
        assert!(validate(&manifest).unwrap_err().contains("8 MiB"));
    }

    #[tokio::test]
    async fn package_font_asset_is_base64_and_cannot_escape_root() {
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir(root.join("probe")).unwrap();
        std::fs::write(root.join("probe/font.woff2"), b"wOF2synthetic").unwrap();
        std::fs::write(root.join("font.woff2"), b"wOF2outside").unwrap();
        let asset = read_plugin_asset(root.to_path_buf(), "probe".into(), "font.woff2".into())
            .await
            .unwrap();
        assert_eq!(asset.encoding.as_deref(), Some("base64"));
        assert_eq!(asset.mime, "font/woff2");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(asset.content)
                .unwrap(),
            b"wOF2synthetic"
        );
        assert!(
            read_plugin_asset(root.to_path_buf(), "probe".into(), "../font.woff2".into())
                .await
                .is_err()
        );
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(root, root.join("probe/escape")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root, root.join("probe/escape")).unwrap();
        assert!(read_plugin_asset(
            root.to_path_buf(),
            "probe".into(),
            "escape/font.woff2".into()
        )
        .await
        .is_err());
    }

    #[test]
    fn presentation_contract_validates_types_and_theme_boundaries() {
        let manifest = |extension| json!({"extensions":{"openagent":extension}});
        assert_eq!(
            parse_presentation(&json!({})).unwrap().0,
            AgentPluginType::Agent
        );
        assert_eq!(
            parse_presentation(&manifest(json!({"type":"integration"})))
                .unwrap()
                .0,
            AgentPluginType::Integration
        );
        let (_, theme) = parse_presentation(&manifest(json!({"type":"theme", "theme":{
            "version":1, "tokens":{"--app-radius":"20px"},
            "light":{"--primary":"#663399"}, "dark":{"--primary":"#cc99ff"}
        }})))
        .unwrap();
        assert_eq!(theme.unwrap().dark["--primary"], "#cc99ff");
        for extension in [
            json!({"type":"unknown"}),
            json!({"type":null}),
            json!({"type":"theme"}),
            json!({"theme":{"version":1}}),
            json!({"type":"theme","theme":{"version":2,"tokens":{"--bg":"red"}}}),
            json!({"type":"theme","theme":{"version":1}}),
            json!({"type":"theme","theme":{"version":1,"typo":{},"tokens":{"--bg":"red"}}}),
        ] {
            assert!(parse_presentation(&manifest(extension)).is_err());
        }
        for (key, value) in [
            ("background", "red"),
            ("--bg", "red;display:none"),
            ("--bg", "url(https://example.com/image)"),
            ("--bg", "URL(file:///secret)"),
            ("--bg", "red!important"),
            ("--bg", "/*hidden*/red"),
            ("--bg", "\\75rl(secret)"),
            ("--bg", ""),
            ("--bg", "red\n"),
        ] {
            let extension = json!({"type":"theme","theme":{"version":1,"tokens":{key:value}}});
            assert!(
                parse_presentation(&manifest(extension)).is_err(),
                "{key}: {value}"
            );
        }
        let tokens: BTreeMap<_, _> = (0..257).map(|i| (format!("--token-{i}"), "red")).collect();
        assert!(parse_presentation(&manifest(
            json!({"type":"theme","theme":{"version":1,"tokens":tokens}})
        ))
        .is_err());
    }
}
