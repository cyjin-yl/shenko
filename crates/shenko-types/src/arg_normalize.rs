//! 仅修正声明能唯一确定的编码。最终准入仍由完整的封存 schema 决定。
use serde_json::Value;

/// 可空并不引入第二种非空解释。联合类型有多种解释时保留原值。
fn concrete(schema: &Value) -> &Value {
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        let mut choices = branches.iter().filter(|s| s["type"] != "null");
        if let Some(only) = choices.next() && choices.next().is_none() {
            return only;
        }
    }
    schema
}

fn kind(schema: &Value) -> Option<&str> {
    match &schema["type"] {
        Value::String(s) => Some(s),
        Value::Array(types) => {
            let mut names = types.iter().filter(|t| *t != "null");
            let first = names.next()?.as_str()?;
            names.next().is_none().then_some(first)
        }
        _ => None,
    }
}

fn accepts_scalar(schema: &Value, value: &Value) -> bool {
    match kind(schema) {
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("number") => value.is_number(),
        Some("integer") => value.is_i64() || value.is_u64(),
        _ => schema.get("anyOf").and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(|s| accepts_scalar(s, value))),
    }
}

fn envelope(value: &mut Value, schema: &Value) {
    let (Some(input), Some(fields)) = (value.as_object(), schema["properties"].as_object()) else { return };
    if input.is_empty() || input.keys().any(|key| fields.contains_key(key)) { return; }
    if input.len() == 1 && let Some((key, inner)) = input.iter().next()
        && matches!(key.as_str(), "arguments" | "input")
        && inner.as_object().is_some_and(|obj| obj.keys().all(|k| fields.contains_key(k)))
    {
        let key = key.clone();
        *value = value[&key].take();
        return;
    }
    let mut candidates = fields.iter().filter(|(_, child)| {
        let child = concrete(child);
        kind(child) == Some("object")
            && child["required"].as_array().is_some_and(|keys| !keys.is_empty()
                && keys.iter().all(|key| key.as_str().is_some_and(|k| input.contains_key(k))))
            && child["properties"].as_object().is_some_and(|props| input.keys().all(|k| props.contains_key(k)))
    });
    if let Some((name, _)) = candidates.next() && candidates.next().is_none() {
        *value = Value::Object([(name.clone(), value.take())].into_iter().collect());
    }
}

pub(crate) fn normalize(value: &mut Value, schema: &Value) {
    visit(value, concrete(schema), 0);
}

fn visit(value: &mut Value, schema: &Value, depth: usize) {
    if depth >= 64 || value.is_null() { return; }
    let ty = kind(schema);
    if let Some(text) = value.as_str() {
        match ty {
            Some("object" | "array") => {
                if let Ok(parsed) = serde_json::from_str::<Value>(text)
                    && ((ty == Some("object") && parsed.is_object()) || (ty == Some("array") && parsed.is_array()))
                {
                    *value = parsed;
                }
            }
            // 部分提供方把布尔参数序列化为 "True" / "False"。只接受明确的
            // 布尔字面量，不推断数字、开关词或允许字符串的联合类型。
            Some("boolean") if text.eq_ignore_ascii_case("true") => *value = Value::Bool(true),
            Some("boolean") if text.eq_ignore_ascii_case("false") => *value = Value::Bool(false),
            Some("integer" | "number") => {
                if let Ok(Value::Number(n)) = serde_json::from_str(text.trim())
                    && (n.is_u64() || n.is_i64() || (ty == Some("number") && text.contains(['.', 'e', 'E'])))
                {
                    *value = Value::Number(n);
                }
            }
            _ => {}
        }
    }
    if ty == Some("array") && accepts_scalar(&schema["items"], value) {
        *value = Value::Array(vec![value.take()]);
    }
    if depth == 0 && ty == Some("object") { envelope(value, schema); }
    match value {
        Value::Object(obj) => {
            for (key, item) in obj {
                if let Some(child) = schema["properties"].get(key) {
                    visit(item, concrete(child), depth + 1);
                }
            }
        }
        Value::Array(items) if schema["items"].is_object() => {
            for item in items { visit(item, concrete(&schema["items"]), depth + 1); }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unique_encodings_preserve_fields_and_precision() {
        let unit = json!({"type":"object","required":["id"],"properties":{
            "id":{"type":"integer"},"score":{"type":["null","number"]},
            "quiet":{"type":"boolean"},"enabled":{"type":["null","boolean"]},
            "literal":{"type":["boolean","string"]},
            "tags":{"type":"array","items":{"anyOf":[{"type":"string"},{"type":"integer"}]}}
        }});
        let schema = json!({"type":"object","properties":{"unit":unit}});
        let mut flat = json!({"id":" 18446744073709551615 ","score":"1.25","tags":"0.1.0"});
        normalize(&mut flat, &schema);
        assert_eq!(flat, json!({"unit":{"id":u64::MAX,"score":1.25,"tags":["0.1.0"]}}));
        for key in ["arguments", "input"] {
            let mut wrapped = json!({(key):{"unit":json!({"id":"20","tags":"[1,2]"}).to_string()}});
            normalize(&mut wrapped, &schema);
            assert_eq!(wrapped, json!({"unit":{"id":20,"tags":[1,2]}}));
        }
        let mut flags = json!({"quiet":"True","enabled":"false","literal":"True"});
        normalize(&mut flags, &unit);
        assert_eq!(flags, json!({"quiet":true,"enabled":false,"literal":"True"}));
        let mut ambiguous = json!({"id":"20"});
        normalize(&mut ambiguous, &json!({"type":"object","properties":{"a":unit,"b":unit}}));
        assert_eq!(ambiguous, json!({"id":"20"}));
        for original in [json!({"id":"18446744073709551616"}), json!({"id":"1.2"}), json!({"id":"01"}),
            json!({"quiet":"1","enabled":"yes"}), json!({"input":{"unknown":true}}),json!({"id":3,"tags":false})] {
            let mut actual = original.clone();
            normalize(&mut actual, &unit);
            assert_eq!(actual, original);
        }
    }
}
