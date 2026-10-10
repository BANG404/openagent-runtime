//! Validated package presentation metadata. Locale changes never rewrite package state.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub use openagent_protocol::PluginI18n as AgentPluginI18n;

fn locale(value: &str) -> Result<String, String> {
    if value.len() > 128 || value.trim() != value {
        return Err("invalid BCP 47 locale".into());
    }
    let tag = language_tags::LanguageTag::parse(value).map_err(|_| "invalid BCP 47 locale")?;
    let mut variants = BTreeSet::new();
    let mut extensions = BTreeSet::new();
    if tag
        .variant_subtags()
        .any(|part| !variants.insert(part.to_ascii_lowercase()))
        || tag
            .extension_subtags()
            .any(|(part, _)| !extensions.insert(part))
    {
        return Err("duplicate locale subtag".into());
    }
    Ok(tag.into_string().to_ascii_lowercase())
}

pub fn parse_manifest_i18n(manifest: &Value) -> Result<Option<AgentPluginI18n>, String> {
    let Some(value) = manifest.pointer("/extensions/openagent/i18n") else {
        return Ok(None);
    };
    let mut i18n: AgentPluginI18n = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid plugin i18n: {error}"))?;
    if i18n.supported_locales.is_empty() || i18n.supported_locales.len() > 32 {
        return Err("plugin i18n requires 1 through 32 supported locales".into());
    }
    let mut supported = BTreeSet::new();
    for tag in &mut i18n.supported_locales {
        *tag = locale(tag)?;
        if !supported.insert(tag.clone()) {
            return Err("duplicate plugin i18n locale".into());
        }
    }
    i18n.default_locale = locale(&i18n.default_locale)?;
    if !supported.contains(&i18n.default_locale) {
        return Err("plugin i18n default locale is not supported".into());
    }
    let mut translations = BTreeMap::new();
    for (tag, messages) in i18n.translations {
        if translations.insert(locale(&tag)?, messages).is_some() {
            return Err("duplicate plugin translation locale".into());
        }
    }
    if translations.keys().cloned().collect::<BTreeSet<_>>() != supported {
        return Err("plugin translations must exactly match supported locales".into());
    }
    let mut required = BTreeSet::from(["display_name".to_string()]);
    if manifest.get("description").is_some() {
        required.insert("description".into());
    }
    for (component, fields) in [
        ("commands", &["label", "description"][..]),
        ("sidebar", &["title"][..]),
    ] {
        if let Some(entries) = manifest
            .pointer(&format!("/extensions/openagent/{component}"))
            .and_then(Value::as_array)
        {
            for entry in entries {
                if let Some(id) = entry.get("id").and_then(Value::as_str) {
                    for field in fields {
                        required.insert(format!("{component}.{id}.{field}"));
                    }
                }
            }
        }
    }
    if let Some(fields) = manifest
        .pointer("/extensions/openagent/configuration/fields")
        .and_then(Value::as_array)
    {
        for field in fields {
            if let Some(key) = field.get("key").and_then(Value::as_str) {
                required.insert(format!("configuration.{key}.label"));
                if field
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                {
                    required.insert(format!("configuration.{key}.description"));
                }
            }
        }
    }
    let mut keys = None;
    let mut parameters = None;
    let placeholders = regex::Regex::new(r"\{([A-Za-z0-9_]+)\}").expect("constant pattern");
    for messages in translations.values() {
        let current = messages.keys().cloned().collect::<BTreeSet<_>>();
        if messages.len() > 256
            || !required.is_subset(&current)
            || current.iter().any(|key| {
                !required.contains(key)
                    && !(key.starts_with("notice.") && key.len() <= 128 && key.len() > 7)
            })
            || messages
                .values()
                .any(|text| text.trim().is_empty() || text.len() > 4096)
            || keys.as_ref().is_some_and(|previous| previous != &current)
        {
            return Err(
                "plugin i18n translations require complete, matching non-empty keys".into(),
            );
        }
        keys = Some(current);
        let current_parameters = messages
            .iter()
            .map(|(key, text)| {
                let mut fields = placeholders
                    .captures_iter(text)
                    .map(|capture| capture[1].to_string())
                    .collect::<Vec<_>>();
                fields.sort();
                (key.clone(), fields)
            })
            .collect::<BTreeMap<_, _>>();
        if parameters
            .as_ref()
            .is_some_and(|previous| previous != &current_parameters)
        {
            return Err("plugin translation placeholders must match".into());
        }
        parameters = Some(current_parameters);
    }
    i18n.translations = translations;
    Ok(Some(i18n))
}

pub fn resolve_locale<'a>(i18n: &'a AgentPluginI18n, requested: &str) -> &'a str {
    let requested = requested.to_ascii_lowercase();
    i18n.supported_locales
        .iter()
        .find(|tag| **tag == requested)
        .or_else(|| {
            i18n.supported_locales
                .iter()
                .find(|tag| tag.as_str() == requested.split('-').next().unwrap_or(""))
        })
        .map(String::as_str)
        .unwrap_or(&i18n.default_locale)
}
pub fn text<'a>(i18n: &'a AgentPluginI18n, requested: &str, key: &str) -> Option<&'a str> {
    i18n.translations
        .get(resolve_locale(i18n, requested))?
        .get(key)
        .map(String::as_str)
}

/// Match the product's resolved system-language policy for process requests.
pub fn application_locale(language: &str) -> String {
    match language {
        "zh" | "en" => language.into(),
        _ => if sys_locale::get_locale()
            .unwrap_or_else(|| "zh".into())
            .to_ascii_lowercase()
            .starts_with("zh")
        {
            "zh"
        } else {
            "en"
        }
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> Value {
        serde_json::json!({"description":"base", "extensions":{"openagent":{"i18n":{
        "supported_locales":["en", "ZH"],"default_locale":"en","translations":{
            "en":{"display_name":"Board","description":"Messages","notice.busy":"Busy"},
            "zh":{"display_name":"留言板","description":"消息","notice.busy":"忙碌"}}}}}})
    }
    #[test]
    fn resolves_exact_base_and_declared_default() {
        let i18n = parse_manifest_i18n(&manifest()).unwrap().unwrap();
        assert_eq!(i18n.supported_locales, ["en", "zh"]);
        assert_eq!(text(&i18n, "zh-CN", "description"), Some("消息"));
        assert_eq!(resolve_locale(&i18n, "fr"), "en");
        assert!(parse_manifest_i18n(&serde_json::json!({}))
            .unwrap()
            .is_none());
    }
    #[test]
    fn rejects_incomplete_or_misleading_declarations() {
        for (pointer, value) in [
            (
                "/extensions/openagent/i18n/supported_locales",
                serde_json::json!(["en", "EN"]),
            ),
            (
                "/extensions/openagent/i18n/default_locale",
                serde_json::json!("fr"),
            ),
            (
                "/extensions/openagent/i18n/supported_locales",
                serde_json::json!(["en_US"]),
            ),
            (
                "/extensions/openagent/i18n/translations/zh/description",
                serde_json::json!(" "),
            ),
        ] {
            let mut input = manifest();
            *input.pointer_mut(pointer).unwrap() = value;
            assert!(parse_manifest_i18n(&input).is_err(), "{pointer}");
        }
        let mut input = manifest();
        input
            .pointer_mut("/extensions/openagent/i18n/translations/zh")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("notice.busy");
        assert!(parse_manifest_i18n(&input).is_err());
        let mut input = manifest();
        input["extensions"]["openagent"]["commands"] = serde_json::json!([{"id":"run"}]);
        assert!(parse_manifest_i18n(&input).is_err());
    }

    #[test]
    fn language_tags_and_notice_parameters_match_package_validation() {
        for tag in [
            "zh-Hans-CN",
            "en-u-ca-gregory",
            "en-abcde-u-abcde",
            "x-private",
            "i-klingon",
        ] {
            assert_eq!(locale(tag).unwrap(), tag.to_ascii_lowercase());
        }
        for tag in ["en_US", "en-abcde-abcde", "en-u-ca-gregory-u-hc-h12", " en"] {
            assert!(locale(tag).is_err(), "{tag}");
        }
        let mut input = manifest();
        input["extensions"]["openagent"]["i18n"]["translations"]["en"]["notice.busy"] =
            serde_json::json!("Busy {id}");
        input["extensions"]["openagent"]["i18n"]["translations"]["zh"]["notice.busy"] =
            serde_json::json!("忙碌 {other}");
        assert!(parse_manifest_i18n(&input).is_err());
        input["extensions"]["openagent"]["i18n"]["translations"]["zh"]["notice.busy"] =
            serde_json::json!("{id} 忙碌");
        assert!(parse_manifest_i18n(&input).is_ok());
    }
}
