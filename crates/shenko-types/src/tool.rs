//! 随请求封存的工具声明。线上参数和本地执行绑定来自同一份注册记录。
use crate::{generation::SealedGenerationBinding, object::Digest, task::ImplementationRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolExecutor {
    Subject { artifact: Digest },
    Channel {
        channel: String,
        account: String,
        descriptor: Digest,
        binding: Option<Box<SealedGenerationBinding>>,
        artifact: Digest,
    },
    Native { kind: String, definition_version: u32, implementation: ImplementationRef },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfferedTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub executor: ToolExecutor,
}

impl ToolExecutor {
    /// 对注册目录取得的同一个句柄验明账号、描述和安装代际。
    pub fn channel(handle: &crate::channel::InstalledChannel, artifact: &Digest) -> Result<Self, String> {
        handle.ensure_bound().map_err(|e| e.to_string())?;
        Ok(Self::Channel { channel: handle.channel_id().into(), account: handle.account_scope(),
            descriptor: crate::channel::channel_descriptor_digest(handle.plugin()).map_err(|e| e.to_string())?,
            binding: handle.binding().cloned().map(Box::new), artifact: artifact.clone() })
    }
}

impl OfferedTool {
    pub fn declaration(&self) -> Value {
        json!({"type":"function", "function":{
            "name":self.name, "description":self.description, "parameters":self.parameters
        }})
    }

    pub fn arguments(&self, original: &str) -> Result<Value, String> {
        let mut value: Value = serde_json::from_str(original).map_err(|error| {
            let message = error.to_string();
            if contains_xml_param_markup(original) {
                self.xml_leak_diagnostic(&message)
            } else {
                message
            }
        })?;
        let validator = jsonschema::validator_for(&self.parameters).map_err(|error| error.to_string())?;
        // 已经符合契约的原值必须原样保留，尤其是允许字符串的联合类型。
        if !validator.is_valid(&value) {
            normalize_schema_booleans(&mut value, &self.parameters);
            if let Err(error) = validator.validate(&value) {
                let message = error.to_string();
                if any_string(&value, contains_xml_param_markup) {
                    return Err(self.xml_leak_diagnostic(&message));
                }
                return Err(message);
            }
        }
        if any_string(&value, contains_in_string_xml_param_leak) {
            return Err(self.xml_leak_diagnostic(
                "tool argument string contains leaked XML parameter tags",
            ));
        }
        Ok(value)
    }

    fn xml_leak_diagnostic(&self, base_error: &str) -> String {
        let keys: Vec<&str> = self
            .parameters
            .get("properties")
            .and_then(Value::as_object)
            .map(|props| props.keys().map(String::as_str).collect())
            .unwrap_or_default();
        if keys.is_empty() {
            format!(
                "{base_error}（检测到参数值混入了未闭合的 XML 工具调用标记 </parameter>/<parameter=...>；请核对参数名后用合法 JSON 重新调用）"
            )
        } else {
            format!(
                "{base_error}（检测到参数值混入了未闭合的 XML 工具调用标记 </parameter>/<parameter=...>；请用独立的 JSON 字段重新调用。本工具接受的顶层参数为：{}）",
                keys.join(", ")
            )
        }
    }
}

fn schema_expects_only_boolean(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "boolean",
        Some(Value::Array(kinds)) => kinds.iter().any(|k| k == "boolean")
            && kinds.iter().all(|k| k == "boolean" || k == "null"),
        _ => false,
    }
}

fn normalize_schema_booleans(value: &mut Value, schema: &Value) {
    match value {
        Value::String(text) if schema_expects_only_boolean(schema) => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("true") {
                *value = Value::Bool(true);
            } else if trimmed.eq_ignore_ascii_case("false") {
                *value = Value::Bool(false);
            }
        }
        Value::Object(map) => {
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (key, item) in map.iter_mut() {
                    if let Some(prop_schema) = props.get(key) {
                        normalize_schema_booleans(item, prop_schema);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items.iter_mut() {
                    normalize_schema_booleans(item, item_schema);
                }
            }
        }
        _ => {}
    }
}

fn contains_xml_param_markup(text: &str) -> bool {
    text.contains("</parameter>") || text.contains("<parameter=")
}

/// 只有相邻的参数边界可以证明发生了串行，单独提到标签仍是合法文本。
fn contains_in_string_xml_param_leak(text: &str) -> bool {
    text.split("</parameter>").skip(1).any(|rest| {
        let next = rest.trim_start();
        next.starts_with("<parameter=") || next.starts_with("</function>")
    })
}

fn any_string(value: &Value, predicate: fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => predicate(text),
        Value::Array(items) => items.iter().any(|item| any_string(item, predicate)),
        Value::Object(map) => map.values().any(|item| any_string(item, predicate)),
        _ => false,
    }
}

/// 名称须符合各家函数工具的共同字符集；完整注册身份永久保存在 executor。
/// 长名字保留可读前缀，摘要使点号、下划线等归一化后的名字仍可区分。
pub fn provider_tool_name(prefix: &str, kind: &str, version: u32) -> String {
    let slug: String = kind.bytes().take(33).map(|b| if b.is_ascii_alphanumeric() { b as char } else { '_' }).collect();
    let digest = Digest::blake3(kind.as_bytes());
    format!("{prefix}_{slug}_{version}_{}", &digest.hex()[..10])
}

/// The canonical offered-tool name of one channel's send surface.
pub fn channel_send_tool_name(channel_id: &str, account: &str) -> String {
    provider_tool_name("send", &format!("{channel_id}_{account}"), 1)
}

/// The canonical offered-tool name of one channel's management surface.
///
/// The catalog and the decode agree on this name, so a provider call is
/// routed to the management parser by its name alone.
pub fn channel_op_tool_name(channel_id: &str, account: &str) -> String {
    provider_tool_name("op", &format!("{channel_id}_{account}"), 1)
}

pub fn parameters_for<T: schemars::JsonSchema>() -> Value {
    let mut settings = schemars::generate::SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let mut schema = settings.into_generator().into_root_schema_for::<T>().to_value();
    if let Some(fields) = schema.as_object_mut() {
        fields.remove("$schema");
        fields.remove("title");
        fields.remove("description");
    }
    // 部分原生 provider 从顶层 properties 读取参数类型。闭合对象分支的
    // 字段并集是其逻辑推论；原 oneOf/anyOf 继续验证每个分支的必填项和取值。
    if schema.get("properties").is_none()
        && let Some(branches) = schema.get("oneOf").or_else(|| schema.get("anyOf")).and_then(Value::as_array)
        && !branches.is_empty()
        && branches.iter().all(|b| b["type"] == "object" && b["additionalProperties"] == false && b["properties"].is_object())
    {
        let mut types = std::collections::BTreeMap::<&str, std::collections::BTreeSet<&str>>::new();
        let mut unspecified = std::collections::BTreeSet::new();
        for properties in branches.iter().filter_map(|branch| branch["properties"].as_object()) {
            for (name, property) in properties {
                let values = types.entry(name).or_default();
                match &property["type"] {
                    Value::String(t) => { values.insert(t.as_str()); }
                    Value::Array(ts) if ts.iter().all(Value::is_string) => values.extend(ts.iter().filter_map(Value::as_str)),
                    _ => { unspecified.insert(name.as_str()); }
                }
            }
        }
        let mut properties = serde_json::Map::new();
        for (name, variants) in types {
            let hint = if unspecified.contains(name) { json!({}) }
                else if variants.len() == 1 { json!({"type": variants.first()}) }
                else { json!({"type": variants}) };
            properties.insert(name.to_owned(), hint);
        }
        schema["type"] = "object".into();
        schema["properties"] = Value::Object(properties);
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_appends_xml_leak_diagnostic_only_on_invalid_xml_tainted_calls() {
        let tool = OfferedTool {
            name: "task_web_search_2_deadbeef00".into(),
            description: "web search".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": 10}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            executor: ToolExecutor::Subject {
                artifact: Digest::blake3(b"test"),
            },
        };

        let leaked = json!({
            "query": "rust news",
            "max_results": "5\n</parameter>\n<parameter=period>d"
        })
        .to_string();
        let err = tool.arguments(&leaked).unwrap_err();
        assert!(err.contains("</parameter>"), "{err}");
        assert!(err.contains("max_results") && err.contains("query"), "{err}");

        let normal = json!({"query": "rust news", "max_results": "5"}).to_string();
        let normal_err = tool.arguments(&normal).unwrap_err();
        assert!(!normal_err.contains("</parameter>"), "{normal_err}");

        // Valid string content discussing XML markup is never rejected.
        let valid = json!({"query": "what is </parameter> in xml?"}).to_string();
        assert!(tool.arguments(&valid).is_ok());
    }

    #[test]
    fn arguments_normalize_schema_booleans_and_reject_in_string_xml_leaks() {
        let tool = OfferedTool {
            name: "task_memory_query_1_deadbeef00".into(),
            description: "memory query".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "include_retired": {"type": "boolean"},
                    "note": {"type": "string"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            executor: ToolExecutor::Subject {
                artifact: Digest::blake3(b"test"),
            },
        };

        // Stringified booleans ("True"/"false") normalize cleanly on boolean fields.
        let coerced = tool
            .arguments(&json!({"query": "hello", "include_retired": "True", "note": "true"}).to_string())
            .expect("stringified boolean should coerce");
        assert_eq!(coerced["include_retired"], json!(true));
        // String fields stay strings and are never coerced.
        assert_eq!(coerced["note"], json!("true"));

        let coerced_false = tool
            .arguments(&json!({"query": "hello", "include_retired": " false "}).to_string())
            .expect("false string should coerce");
        assert_eq!(coerced_false["include_retired"], json!(false));

        // Ambiguous strings still fail strict schema validation.
        assert!(
            tool.arguments(&json!({"query": "hello", "include_retired": "yes"}).to_string())
                .is_err()
        );

        // Schema-valid strings carrying leaked XML parameter boundaries are rejected.
        let in_string_leak = json!({
            "query": "follow up task\n</parameter>\n<parameter=knowledge_kind>\nnote"
        })
        .to_string();
        let err = tool.arguments(&in_string_leak).unwrap_err();
        assert!(err.contains("</parameter>"), "{err}");
        assert!(err.contains("include_retired") && err.contains("query"), "{err}");

        let fn_leak = json!({"query": "bad</parameter></function>"}).to_string();
        assert!(tool.arguments(&fn_leak).unwrap_err().contains("</parameter>"));

        // Ordinary prose mentioning one tag without a parameter boundary remains valid.
        let prose = json!({"query": "explain </parameter> handling"}).to_string();
        assert!(tool.arguments(&prose).is_ok());
    }
}
