//! Shared install-time schema and invocation-time form validation.
use serde_json::{Map, Value};

pub fn validate_schema(schema: &Value) -> Result<(), String> {
    let fields = schema
        .as_object()
        .ok_or("Action settings must describe a form as a dict")?;
    if fields.len() > 24 || schema.to_string().len() > 32768 {
        return Err("Action forms support at most 24 fields and 32 KB".into());
    }
    for (name, field) in fields {
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err("Form field names must use 1–64 letters, digits or underscores".into());
        }
        let field = field
            .as_object()
            .ok_or_else(|| format!("Form field {name} must be a dict"))?;
        if field
            .keys()
            .any(|key| !["type", "label", "default", "required", "options"].contains(&key.as_str()))
        {
            return Err(format!("Unknown property in form field {name}"));
        }
        let kind = field
            .get("type")
            .and_then(Value::as_str)
            .ok_or("Form fields require a type")?;
        if !["text", "textarea", "boolean", "select", "project", "provider"].contains(&kind) {
            return Err(format!("Unsupported form field type {kind}"));
        }
        if !field
            .get("label")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && s.len() <= 128)
        {
            return Err(format!("Form field {name} needs a label up to 128 bytes"));
        }
        if field.get("required").is_some_and(|v| !v.is_boolean()) {
            return Err(format!("Form field {name} required must be boolean"));
        }
        if kind == "select" {
            let options = field
                .get("options")
                .and_then(Value::as_array)
                .ok_or("Select fields need options")?;
            if options.is_empty()
                || options.len() > 64
                || options
                    .iter()
                    .any(|v| !v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256))
            {
                return Err("Select fields need 1–64 nonempty string options".into());
            }
        } else if field.contains_key("options") {
            return Err("Only select fields accept options".into());
        }
        if let Some(default) = field.get("default") {
            validate_value(name, field, default)?;
        }
    }
    Ok(())
}
fn validate_value(name: &str, field: &Map<String, Value>, value: &Value) -> Result<(), String> {
    if field["type"] == "boolean" {
        if !value.is_boolean() {
            return Err(format!("{name} must be boolean"));
        }
    } else {
        let text = value.as_str().ok_or_else(|| format!("{name} must be text"))?;
        if text.len() > 16384 {
            return Err(format!("{name} exceeds 16 KB"));
        }
        if field["type"] == "select" && !field["options"].as_array().unwrap().contains(value) {
            return Err(format!("{name} is not a declared option"));
        }
    }
    Ok(())
}
pub fn parameters(schema: &Value, input: &Value) -> Result<Value, String> {
    validate_schema(schema)?;
    let fields = schema.as_object().unwrap();
    let input = input.as_object().ok_or("Action settings must be a dict")?;
    if input.keys().any(|key| !fields.contains_key(key))
        || input.len() > 24
        || Value::Object(input.clone()).to_string().len() > 65536
    {
        return Err("Unknown or oversized action form values".into());
    }
    let mut values = Map::new();
    for (name, field) in fields {
        let value = input
            .get(name)
            .or_else(|| field.get("default"))
            .cloned()
            .unwrap_or_else(|| {
                if field["type"] == "boolean" {
                    Value::Bool(false)
                } else {
                    Value::String(String::new())
                }
            });
        validate_value(name, field.as_object().unwrap(), &value)?;
        if field["required"] == true && (value.as_str().is_some_and(|s| s.trim().is_empty()) || value == false) {
            return Err(format!("{} is required", field["label"].as_str().unwrap()));
        }
        values.insert(name.clone(), value);
    }
    Ok(Value::Object(values))
}
