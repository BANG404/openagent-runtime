use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPluginType {
    #[default]
    Agent,
    Theme,
    Integration,
}

/// Declarative custom properties, never executable stylesheets or remote assets.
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
