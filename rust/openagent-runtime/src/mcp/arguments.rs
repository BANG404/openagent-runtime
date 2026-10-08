//! arguments responsibilities for MCP connections and tool composition.

use super::*;

pub(super) fn schema_type_matches(value: &serde_json::Value, schema_type: &str) -> bool {
    match schema_type {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "null" => value.is_null(),
        _ => true,
    }
}

pub(super) fn schema_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Validate the JSON subset used by MCP tool schemas before dispatching it to
/// a remote server. MCP schemas are model-facing data, so a serde decode alone
/// cannot reject unknown fields or provide a useful path to a malformed value.
pub(super) fn validate_schema_value(
    schema: &serde_json::Value,
    value: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    if let Some(expected) = schema.get("enum").and_then(serde_json::Value::as_array) {
        if !expected.iter().any(|candidate| candidate == value) {
            return Err(format!("{path} must be one of {expected:?}"));
        }
    }
    if let Some(expected) = schema.get("const") {
        if expected != value {
            return Err(format!("{path} must equal {expected}"));
        }
    }

    for keyword in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(keyword).and_then(serde_json::Value::as_array) {
            if !variants
                .iter()
                .any(|variant| validate_schema_value(variant, value, path).is_ok())
            {
                return Err(format!("{path} does not match any allowed schema variant"));
            }
        }
    }
    if let Some(variants) = schema.get("allOf").and_then(serde_json::Value::as_array) {
        for variant in variants {
            validate_schema_value(variant, value, path)?;
        }
    }

    if let Some(expected) = schema.get("type") {
        let matches = match expected {
            serde_json::Value::String(expected) => schema_type_matches(value, expected),
            serde_json::Value::Array(expected) => expected
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|expected| schema_type_matches(value, expected)),
            _ => true,
        };
        if !matches {
            return Err(format!(
                "{path} must be {}, got {}",
                expected,
                schema_type_name(value)
            ));
        }
    }

    if let Some(properties) = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
    {
        let object = value
            .as_object()
            .ok_or_else(|| format!("{path} must be an object"))?;
        if let Some(required) = schema.get("required").and_then(serde_json::Value::as_array) {
            for name in required.iter().filter_map(serde_json::Value::as_str) {
                if !object.contains_key(name) {
                    return Err(format!("{path}.{name} is required"));
                }
            }
        }
        let additional = schema.get("additionalProperties");
        for (name, child) in object {
            let child_path = format!("{path}.{name}");
            if let Some(child_schema) = properties.get(name) {
                validate_schema_value(child_schema, child, &child_path)?;
            } else if additional == Some(&serde_json::Value::Bool(false)) {
                return Err(format!("{child_path} is not a recognized argument"));
            } else if let Some(child_schema) = additional.filter(|value| value.is_object()) {
                validate_schema_value(child_schema, child, &child_path)?;
            }
        }
        for (name, child_schema) in properties {
            if let Some(child) = object.get(name) {
                validate_schema_value(child_schema, child, &format!("{path}.{name}"))?;
            }
        }
    }

    if let Some(items) = schema.get("items") {
        let array = value
            .as_array()
            .ok_or_else(|| format!("{path} must be an array"))?;
        for (index, child) in array.iter().enumerate() {
            validate_schema_value(items, child, &format!("{path}[{index}]"))?;
        }
    }

    if let Some(string) = value.as_str() {
        if let Some(minimum) = schema.get("minLength").and_then(serde_json::Value::as_u64) {
            if string.chars().count() < minimum as usize {
                return Err(format!("{path} must contain at least {minimum} characters"));
            }
        }
        if let Some(maximum) = schema.get("maxLength").and_then(serde_json::Value::as_u64) {
            if string.chars().count() > maximum as usize {
                return Err(format!("{path} must contain at most {maximum} characters"));
            }
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(minimum) = schema.get("minimum").and_then(serde_json::Value::as_f64) {
            if number < minimum {
                return Err(format!("{path} must be at least {minimum}"));
            }
        }
        if let Some(maximum) = schema.get("maximum").and_then(serde_json::Value::as_f64) {
            if number > maximum {
                return Err(format!("{path} must be at most {maximum}"));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_tool_arguments(
    schema: &serde_json::Value,
    arguments: &serde_json::Value,
) -> Result<(), ToolExecutionError> {
    validate_schema_value(schema, arguments, "arguments").map_err(ToolExecutionError::invalid_args)
}
