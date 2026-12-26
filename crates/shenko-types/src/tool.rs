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

/// S0、S1 和任务绑定共享同一解析规则。别名只适用于已提供的 Native 实现。
pub fn resolve_tool<'a>(offered: &'a [OfferedTool], name: &str) -> Result<&'a OfferedTool, Vec<&'a OfferedTool>> {
    if let Some(exact) = offered.iter().find(|t| t.name == name) { return Ok(exact); }
    let matches: Vec<_> = offered.iter().filter(|tool| {
        let ToolExecutor::Native { kind, definition_version, .. } = &tool.executor else { return false };
        let slug = tool_slug(kind);
        name == kind || name == slug || name == format!("{slug}_{definition_version}")
            || tool.name.split_once('_').is_some_and(|(prefix, suffix)| {
                suffix == name && tool.name == provider_tool_name(prefix, kind, *definition_version)
            })
    }).collect();
    match matches.as_slice() {
        [only] => Ok(only),
        _ => Err(matches),
    }
}

pub fn tool_slug(kind: &str) -> String {
    kind.bytes().map(|b| if b.is_ascii_alphanumeric() { b as char } else { '_' }).collect()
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
        // 保留符合封存契约的原值，形状和标量只在同一处规整。两条路径都要检查字符串边界。
        if !validator.is_valid(&value) {
            crate::arg_normalize::normalize(&mut value, &self.parameters);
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
    let mut slug = tool_slug(kind);
    slug.truncate(33);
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
        assert_eq!(tool.arguments(&normal).unwrap(), json!({"query":"rust news","max_results":5}));
        let out_of_range = json!({"query":"rust news","max_results":"11"}).to_string();
        let normal_err = tool.arguments(&out_of_range).unwrap_err();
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

        // 先按封存声明解包，再处理严格布尔字段。有效原串和解包后的值都不能漏过 XML 检查。
        let wrapped = json!({"arguments":{"query":"hello", "include_retired":"True"}});
        assert_eq!(tool.arguments(&wrapped.to_string()).unwrap(), json!({"query":"hello", "include_retired":true}));
        let leaked = json!({"input":{"query":"text</parameter><parameter=note>value", "include_retired":"false"}});
        assert!(tool.arguments(&leaked.to_string()).unwrap_err().contains("</parameter>"));
        let nested = OfferedTool { parameters: json!({
            "type":"object", "required":["filter"], "additionalProperties":false,
            "properties":{"filter":{"type":"object", "required":["active"], "properties":{
                "active":{"type":["null","boolean"]}, "label":{"type":["boolean","string"]}
            }}}
        }), ..tool.clone() };
        let flat = json!({"active":"false", "label":"true"});
        assert_eq!(nested.arguments(&flat.to_string()).unwrap(), json!({"filter":{"active":false,"label":"true"}}));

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
