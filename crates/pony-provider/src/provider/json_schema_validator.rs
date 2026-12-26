//! 零外部依赖的轻量 JSON Schema 校验器与 Repair 提示格式化器（Step 1B）。
//!
//! 覆盖结构化输出核心约束关键字：`type`（区分 `integer` 与 `number`）、`required`、
//! `properties`、`additionalProperties`、`enum`、`const`、`items`、`minLength`/`maxLength`、
//! `minimum`/`maximum`、`anyOf`、`oneOf`，带递归深度硬上限防止栈溢出。

use pony_protocol::structured_output::{SchemaViolation, StructuredOutputSpec};
use serde_json::Value;

const MAX_SCHEMA_DEPTH: usize = 32;
const MAX_VALIDATION_STEPS: usize = 4_096;

/// 校验 `value` 是否满足 `schema`，返回全部违例列表（空列表表示通过）。
#[must_use]
pub fn validate_against_schema(value: &Value, schema: &Value) -> Vec<SchemaViolation> {
    let mut violations = Vec::new();
    let mut remaining_steps = MAX_VALIDATION_STEPS;
    validate_node(value, schema, "$", 0, &mut remaining_steps, &mut violations);
    violations
}

/// 生成供模型原地修复（Repair）的精确 Schema 违例提示词。
#[must_use]
pub fn format_schema_repair_prompt(
    spec: &StructuredOutputSpec,
    violations: &[SchemaViolation],
    previous_raw: &str,
) -> String {
    let mut lines = Vec::with_capacity(violations.len().saturating_add(4));
    lines.push(format!(
        "Your previous structured output for `{}` failed JSON Schema validation:",
        spec.name
    ));
    for violation in violations.iter().take(12) {
        lines.push(format!(
            "- [{}] ({}): {}",
            violation.path, violation.keyword, violation.message
        ));
    }
    if violations.len() > 12 {
        lines.push(format!(
            "- ... and {} more violation(s)",
            violations.len().saturating_sub(12)
        ));
    }
    let preview: String = previous_raw.chars().take(400).collect();
    if !preview.is_empty() {
        lines.push(format!("Previous output preview: {preview}"));
    }
    lines.push(
        "Please fix every violation and emit a valid JSON object matching the schema strictly."
            .to_string(),
    );
    lines.join("\n")
}

fn validate_node(
    value: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
    remaining_steps: &mut usize,
    out: &mut Vec<SchemaViolation>,
) {
    if *remaining_steps == 0 {
        out.push(SchemaViolation {
            path: path.to_string(),
            keyword: "maxSteps".to_string(),
            message: format!("schema validation exceeded step budget {MAX_VALIDATION_STEPS}"),
        });
        return;
    }
    *remaining_steps -= 1;
    if depth >= MAX_SCHEMA_DEPTH {
        out.push(SchemaViolation {
            path: path.to_string(),
            keyword: "maxDepth".to_string(),
            message: format!("schema recursion exceeded depth limit {MAX_SCHEMA_DEPTH}"),
        });
        return;
    }
    if let Some(allowed) = schema.as_bool() {
        if !allowed {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "falseSchema".to_string(),
                message: "value is disallowed by boolean false schema".to_string(),
            });
        }
        return;
    }
    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(type_decl) = obj.get("type") {
        check_type(value, type_decl, path, out);
    }
    if let Some(const_val) = obj.get("const") {
        if value != const_val {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "const".to_string(),
                message: format!("expected constant value {const_val}"),
            });
        }
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        if !enum_vals.iter().any(|candidate| candidate == value) {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "enum".to_string(),
                message: format!("value is not one of allowed enum options ({})", enum_vals.len()),
            });
        }
    }

    check_string_constraints(value, obj, path, out);
    check_number_constraints(value, obj, path, out);
    check_object_constraints(value, obj, path, depth, remaining_steps, out);
    check_array_constraints(value, obj, path, depth, remaining_steps, out);
    check_combinators(value, obj, path, depth, remaining_steps, out);
}

fn check_type(value: &Value, type_decl: &Value, path: &str, out: &mut Vec<SchemaViolation>) {
    let matches = match type_decl {
        Value::String(name) => value_matches_type(value, name),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| value_matches_type(value, name)),
        _ => true,
    };
    if !matches {
        out.push(SchemaViolation {
            path: path.to_string(),
            keyword: "type".to_string(),
            message: format!(
                "expected type {type_decl}, got {}",
                json_type_label(value)
            ),
        });
    }
}

fn value_matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        _ => true,
    }
}

fn json_type_label(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_string_constraints(
    value: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    out: &mut Vec<SchemaViolation>,
) {
    let Some(text) = value.as_str() else {
        return;
    };
    let len = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
    if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
        if len < min {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "minLength".to_string(),
                message: format!("string length {len} is less than minLength {min}"),
            });
        }
    }
    if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
        if len > max {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "maxLength".to_string(),
                message: format!("string length {len} exceeds maxLength {max}"),
            });
        }
    }
}

fn check_number_constraints(
    value: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    out: &mut Vec<SchemaViolation>,
) {
    let Some(num) = value.as_f64() else {
        return;
    };
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
        if num < min {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "minimum".to_string(),
                message: format!("number {num} is less than minimum {min}"),
            });
        }
    }
    if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
        if num > max {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "maximum".to_string(),
                message: format!("number {num} exceeds maximum {max}"),
            });
        }
    }
}

fn check_object_constraints(
    value: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    depth: usize,
    remaining_steps: &mut usize,
    out: &mut Vec<SchemaViolation>,
) {
    let Some(map) = value.as_object() else {
        return;
    };
    if let Some(required) = obj.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(key) {
                out.push(SchemaViolation {
                    path: format!("{path}.{key}"),
                    keyword: "required".to_string(),
                    message: format!("missing required property `{key}`"),
                });
            }
        }
    }
    let props = obj.get("properties").and_then(Value::as_object);
    if let Some(props_map) = props {
        for (key, sub_schema) in props_map {
            if let Some(child_val) = map.get(key) {
                let child_path = format!("{path}.{key}");
                validate_node(child_val, sub_schema, &child_path, depth.saturating_add(1), remaining_steps, out);
            }
        }
    }
    if let Some(additional) = obj.get("additionalProperties") {
        for (key, child_val) in map {
            let is_known = props.is_some_and(|p| p.contains_key(key));
            if is_known {
                continue;
            }
            let child_path = format!("{path}.{key}");
            match additional {
                Value::Bool(false) => out.push(SchemaViolation {
                    path: child_path,
                    keyword: "additionalProperties".to_string(),
                    message: format!("unexpected additional property `{key}`"),
                }),
                Value::Bool(true) => {}
                sub_schema => {
                    validate_node(child_val, sub_schema, &child_path, depth.saturating_add(1), remaining_steps, out);
                }
            }
        }
    }
}

fn check_array_constraints(
    value: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    depth: usize,
    remaining_steps: &mut usize,
    out: &mut Vec<SchemaViolation>,
) {
    let Some(items_val) = value.as_array() else {
        return;
    };
    if let Some(item_schema) = obj.get("items") {
        for (idx, elem) in items_val.iter().enumerate() {
            let elem_path = format!("{path}[{idx}]");
            validate_node(elem, item_schema, &elem_path, depth.saturating_add(1), remaining_steps, out);
        }
    }
}

fn check_combinators(
    value: &Value,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    depth: usize,
    remaining_steps: &mut usize,
    out: &mut Vec<SchemaViolation>,
) {
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let mut matched = false;
        let mut budget_hit = false;
        for branch in any_of {
            if *remaining_steps == 0 {
                budget_hit = true;
                break;
            }
            let mut sub = Vec::new();
            validate_node(value, branch, path, depth.saturating_add(1), remaining_steps, &mut sub);
            if sub.iter().any(|v| v.keyword == "maxSteps") {
                budget_hit = true;
                break;
            }
            if sub.is_empty() {
                matched = true;
                break;
            }
        }
        if budget_hit {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "maxSteps".to_string(),
                message: format!("schema validation exceeded step budget {MAX_VALIDATION_STEPS}"),
            });
        } else if !matched {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "anyOf".to_string(),
                message: format!("value did not match any of {} `anyOf` branches", any_of.len()),
            });
        }
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let mut match_count = 0usize;
        let mut budget_hit = false;
        for branch in one_of {
            if *remaining_steps == 0 {
                budget_hit = true;
                break;
            }
            let mut sub = Vec::new();
            validate_node(value, branch, path, depth.saturating_add(1), remaining_steps, &mut sub);
            if sub.iter().any(|v| v.keyword == "maxSteps") {
                budget_hit = true;
                break;
            }
            if sub.is_empty() {
                match_count += 1;
            }
        }
        if budget_hit {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "maxSteps".to_string(),
                message: format!("schema validation exceeded step budget {MAX_VALIDATION_STEPS}"),
            });
        } else if match_count != 1 {
            out.push(SchemaViolation {
                path: path.to_string(),
                keyword: "oneOf".to_string(),
                message: format!(
                    "value matched {match_count} `oneOf` branches, expected exactly 1"
                ),
            });
        }
    }
}
