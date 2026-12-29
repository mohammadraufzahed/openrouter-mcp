use serde_json::Value;

use crate::error::{ErrCode, Res, ToolError};

/// Minimal JSON-Schema validator covering the subset used by the tool schemas.
/// Applies `default` values into `args` in place.
pub fn apply_defaults(schema: &Value, args: &mut Value) {
    if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
        if let Some(obj) = args.as_object_mut() {
            for (name, subschema) in props {
                if let Some(def) = subschema.get("default") {
                    obj.entry(name.clone()).or_insert_with(|| def.clone());
                }
            }
        }
    }
}

fn type_matches(v: &Value, t: &str) -> bool {
    match t {
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        "boolean" => v.is_boolean(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "null" => v.is_null(),
        _ => true,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate(schema: &Value, value: &Value, path: &str) -> Res<()> {
    // anyOf / oneOf: try each
    for key in ["anyOf", "oneOf"] {
        if let Some(alts) = schema.get(key).and_then(|a| a.as_array()) {
            let mut last_err = None;
            let mut ok = false;
            for alt in alts {
                match validate(alt, value, path) {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if !ok {
                return Err(last_err.unwrap_or_else(|| {
                    ToolError::new(ErrCode::InvalidInput, format!("{path}: does not match any allowed shape"))
                }));
            }
            return Ok(());
        }
    }
    if let Some(all) = schema.get("allOf").and_then(|a| a.as_array()) {
        for sub in all {
            validate(sub, value, path)?;
        }
    }
    if let Some(t) = schema.get("type") {
        let types: Vec<&str> = match t {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect(),
            _ => vec![],
        };
        if !types.is_empty() && !types.iter().any(|tt| type_matches(value, tt)) {
            return Err(ToolError::new(
                ErrCode::InvalidInput,
                format!("{path}: expected {}, got {}", types.join(" or "), type_name(value)),
            ));
        }
    }
    if let Some(c) = schema.get("const") {
        if value != c {
            return Err(ToolError::new(
                ErrCode::InvalidInput,
                format!("{path}: must equal {}", c),
            ));
        }
    }
    if let Some(e) = schema.get("enum").and_then(|e| e.as_array()) {
        if !e.iter().any(|x| x == value) {
            return Err(ToolError::new(
                ErrCode::InvalidInput,
                format!("{path}: must be one of {}", serde_json::to_string(e).unwrap_or_default()),
            ));
        }
    }
    if let Some(s) = value.as_str() {
        if let Some(min) = schema.get("minLength").and_then(|n| n.as_u64()) {
            if (s.chars().count() as u64) < min {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: shorter than {min} characters"),
                ));
            }
        }
        if let Some(max) = schema.get("maxLength").and_then(|n| n.as_u64()) {
            if (s.chars().count() as u64) > max {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: longer than {max} characters"),
                ));
            }
        }
        if let Some(pat) = schema.get("pattern").and_then(|p| p.as_str()) {
            if let Ok(re) = regex::Regex::new(pat) {
                if !re.is_match(s) {
                    return Err(ToolError::new(
                        ErrCode::InvalidInput,
                        format!("{path}: does not match pattern {pat}"),
                    ));
                }
            }
        }
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(|x| x.as_f64()) {
            if n < min {
                return Err(ToolError::new(ErrCode::InvalidInput, format!("{path}: below minimum {min}")));
            }
        }
        if let Some(max) = schema.get("maximum").and_then(|x| x.as_f64()) {
            if n > max {
                return Err(ToolError::new(ErrCode::InvalidInput, format!("{path}: above maximum {max}")));
            }
        }
        if let Some(mul) = schema.get("multipleOf").and_then(|x| x.as_f64()) {
            if mul > 0.0 && (n / mul - (n / mul).round()).abs() > 1e-9 {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: must be a multiple of {mul}"),
                ));
            }
        }
    }
    if let Some(arr) = value.as_array() {
        if let Some(min) = schema.get("minItems").and_then(|n| n.as_u64()) {
            if (arr.len() as u64) < min {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: fewer than {min} items"),
                ));
            }
        }
        if let Some(max) = schema.get("maxItems").and_then(|n| n.as_u64()) {
            if (arr.len() as u64) > max {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: more than {max} items"),
                ));
            }
        }
        if schema.get("uniqueItems").and_then(|u| u.as_bool()).unwrap_or(false) {
            for i in 0..arr.len() {
                for j in i + 1..arr.len() {
                    if arr[i] == arr[j] {
                        return Err(ToolError::new(
                            ErrCode::InvalidInput,
                            format!("{path}: items must be unique"),
                        ));
                    }
                }
            }
        }
        if let Some(items) = schema.get("items") {
            for (i, item) in arr.iter().enumerate() {
                validate(items, item, &format!("{path}[{i}]"))?;
            }
        }
        if let Some(prefix) = schema.get("prefixItems").and_then(|p| p.as_array()) {
            for (i, sub) in prefix.iter().enumerate() {
                if let Some(item) = arr.get(i) {
                    validate(sub, item, &format!("{path}[{i}]"))?;
                }
            }
        }
    }
    if let Some(obj) = value.as_object() {
        if let Some(req) = schema.get("required").and_then(|r| r.as_array()) {
            for r in req.iter().filter_map(|x| x.as_str()) {
                if !obj.contains_key(r) {
                    return Err(ToolError::new(
                        ErrCode::InvalidInput,
                        format!("{path}: missing required field '{r}'"),
                    ));
                }
            }
        }
        if let Some(min) = schema.get("minProperties").and_then(|n| n.as_u64()) {
            if (obj.len() as u64) < min {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: fewer than {min} properties"),
                ));
            }
        }
        if let Some(max) = schema.get("maxProperties").and_then(|n| n.as_u64()) {
            if (obj.len() as u64) > max {
                return Err(ToolError::new(
                    ErrCode::InvalidInput,
                    format!("{path}: more than {max} properties"),
                ));
            }
        }
        let props = schema.get("properties").and_then(|p| p.as_object());
        let additional = schema.get("additionalProperties");
        for (k, v) in obj {
            let sub = props.and_then(|p| p.get(k));
            match sub {
                Some(subschema) => validate(subschema, v, &format!("{path}.{k}"))?,
                None => {
                    if let Some(add) = additional {
                        match add {
                            Value::Bool(false) => {
                                return Err(ToolError::new(
                                    ErrCode::InvalidInput,
                                    format!("{path}: unexpected field '{k}'"),
                                ));
                            }
                            Value::Object(subschema) => {
                                let sv = Value::Object(subschema.clone());
                                validate(&sv, v, &format!("{path}.{k}"))?
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        // dependentRequired
        if let Some(dep) = schema.get("dependentRequired").and_then(|d| d.as_object()) {
            for (key, deps) in dep {
                if obj.contains_key(key) {
                    if let Some(arr) = deps.as_array() {
                        for d in arr.iter().filter_map(|x| x.as_str()) {
                            if !obj.contains_key(d) {
                                return Err(ToolError::new(
                                    ErrCode::InvalidInput,
                                    format!("{path}: '{d}' is required when '{key}' is present"),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}


/// Validate arguments against a tool's inputSchema; applies defaults first.
pub fn validate_args(schema: &Value, args: &mut Value) -> Res<()> {
    apply_defaults(schema, args);
    // schema-level defaults at top level only apply to object properties (done above)
    validate(schema, args, "arguments")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn applies_defaults() {
        let schema = json!({
            "type": "object",
            "properties": {
                "model": { "type": "string", "default": "openai/gpt-4o" },
                "limit": { "type": "integer", "default": 10 }
            }
        });
        let mut args = json!({});
        validate_args(&schema, &mut args).unwrap();
        assert_eq!(args["model"], "openai/gpt-4o");
        assert_eq!(args["limit"], 10);
    }

    #[test]
    fn required_and_enum() {
        let schema = json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string" },
                "endpoint": { "type": "string", "enum": ["auto", "chat", "images"] }
            },
            "required": ["prompt"]
        });
        let mut args = json!({ "endpoint": "auto" });
        assert!(validate_args(&schema, &mut args).is_err());
        let mut args = json!({ "prompt": "hi", "endpoint": "bogus" });
        assert!(validate_args(&schema, &mut args).is_err());
        let mut args = json!({ "prompt": "hi", "endpoint": "chat" });
        assert!(validate_args(&schema, &mut args).is_ok());
    }

    #[test]
    fn nested_anyof() {
        let schema = json!({
            "type": "object",
            "properties": {
                "input": {
                    "anyOf": [
                        { "type": "string", "minLength": 1 },
                        { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 3 }
                    ]
                }
            },
            "required": ["input"]
        });
        let mut a = json!({ "input": "one" });
        assert!(validate_args(&schema, &mut a).is_ok());
        let mut b = json!({ "input": ["a", "b"] });
        assert!(validate_args(&schema, &mut b).is_ok());
        let mut c = json!({ "input": [] });
        assert!(validate_args(&schema, &mut c).is_err());
        let mut d = json!({ "input": ["a","b","c","d"] });
        assert!(validate_args(&schema, &mut d).is_err());
    }

    #[test]
    fn numeric_bounds() {
        let schema = json!({
            "type": "object",
            "properties": {
                "n": { "type": "integer", "minimum": 1, "maximum": 10 }
            }
        });
        let mut ok = json!({ "n": 5 });
        assert!(validate_args(&schema, &mut ok).is_ok());
        let mut bad = json!({ "n": 0 });
        assert!(validate_args(&schema, &mut bad).is_err());
        let mut bad2 = json!({ "n": 11 });
        assert!(validate_args(&schema, &mut bad2).is_err());
    }
}
