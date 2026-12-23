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
        let value: Value = serde_json::from_str(original).map_err(|error| error.to_string())?;
        let validator = jsonschema::validator_for(&self.parameters).map_err(|error| error.to_string())?;
        validator.validate(&value).map_err(|error| error.to_string())?;
        Ok(value)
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
