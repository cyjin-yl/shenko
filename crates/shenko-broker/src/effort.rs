//! Provider-owned effort semantics, distinct from quota prices and token limits.
//!
//! The installed runtime resolves a named request to this typed wire contract.
//! Unknown names and runtimes without a mapping remain unsupported. No model
//! default, cost estimate or quality ordering is inferred here.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A missing owner and an explicitly unsupported semantic request are
/// different facts. Neither supplies a default effort or dispatch authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EffortResolutionError {
    #[error("no installed runtime matches the exact effort binding")]
    ProviderUnavailable,
    #[error("bound provider has no native mapping for the requested effort")]
    Unsupported,
}

/// Explicit Messages API values for `output_config.effort`.
/// Source: https://platform.claude.com/docs/en/build-with-claude/effort
/// Effort is a behavioral signal; it is not a hard output-token budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicEffort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl AnthropicEffort {
    /// Only the provider's exact native names are accepted. Logical aliases
    /// such as `standard` or `deep` have no implicit translation.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Explicit OpenAI-compatible effort levels for bindings that explicitly
/// declare reasoning effort support via [`crate::compat::OpenAiCompletionsCompat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiEffort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
}

impl OpenAiEffort {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }
}

/// A provider-native semantic choice, frozen with a request. Another provider
/// must declare its own mapping; matching a model name or backend family grants
/// no support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderEffort {
    AnthropicMessages {
        level: AnthropicEffort,
    },
    OpenAiCompletions {
        format: crate::compat::ThinkingFormat,
        level: OpenAiEffort,
    },
}

impl ProviderEffort {
    /// Add the declared native field without replacing an existing conflicting
    /// choice or losing unrelated configuration.
    pub fn apply(self, options: &mut BTreeMap<String, serde_json::Value>) -> anyhow::Result<()> {
        match self {
            Self::AnthropicMessages { level } => {
                let output = options
                    .entry("output_config".into())
                    .or_insert_with(|| serde_json::json!({}));
                let object = output
                    .as_object_mut()
                    .ok_or_else(|| anyhow::anyhow!("effort requires an object output_config"))?;
                if let Some(existing) = object.get("effort") {
                    anyhow::ensure!(
                        existing.as_str() == Some(level.as_str()),
                        "native output_config.effort conflicts with the selected effort"
                    );
                } else {
                    object.insert(
                        "effort".into(),
                        serde_json::Value::String(level.as_str().into()),
                    );
                }
                Ok(())
            }
            Self::OpenAiCompletions { format, level } => {
                apply_openai_effort(format, level, options)
            }
        }
    }

    /// Recovery validates the frozen projection without consulting the current
    /// provider installation or translating the original request again.
    pub fn matches_native_options(self, options: &BTreeMap<String, serde_json::Value>) -> bool {
        match self {
            Self::AnthropicMessages { level } => {
                options
                    .get("output_config")
                    .and_then(|value| value.get("effort"))
                    .and_then(serde_json::Value::as_str)
                    == Some(level.as_str())
            }
            Self::OpenAiCompletions { format, level } => {
                matches_openai_effort(format, level, options)
            }
        }
    }
}

fn ensure_string_field(
    options: &mut BTreeMap<String, serde_json::Value>,
    key: &str,
    expected: &str,
) -> anyhow::Result<()> {
    if let Some(existing) = options.get(key) {
        anyhow::ensure!(
            existing.as_str() == Some(expected),
            "native {key} conflicts with the selected effort"
        );
    } else {
        options.insert(key.into(), serde_json::Value::String(expected.into()));
    }
    Ok(())
}

fn ensure_nested_field(
    options: &mut BTreeMap<String, serde_json::Value>,
    outer: &str,
    inner: &str,
    expected: serde_json::Value,
) -> anyhow::Result<()> {
    let entry = options
        .entry(outer.into())
        .or_insert_with(|| serde_json::json!({}));
    let object = entry
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("effort requires an object {outer}"))?;
    if let Some(existing) = object.get(inner) {
        anyhow::ensure!(
            *existing == expected,
            "native {outer}.{inner} conflicts with the selected effort"
        );
    } else {
        object.insert(inner.into(), expected);
    }
    Ok(())
}

fn apply_openai_effort(
    format: crate::compat::ThinkingFormat,
    level: OpenAiEffort,
    options: &mut BTreeMap<String, serde_json::Value>,
) -> anyhow::Result<()> {
    use crate::compat::ThinkingFormat;
    match format {
        ThinkingFormat::OpenAi => ensure_string_field(options, "reasoning_effort", level.as_str()),
        ThinkingFormat::OpenRouter | ThinkingFormat::AntLing => ensure_nested_field(
            options,
            "reasoning",
            "effort",
            serde_json::Value::String(level.as_str().into()),
        ),
        ThinkingFormat::DeepSeek => {
            ensure_nested_field(
                options,
                "thinking",
                "type",
                serde_json::Value::String("enabled".into()),
            )?;
            ensure_string_field(options, "reasoning_effort", level.as_str())
        }
        ThinkingFormat::Zai => {
            ensure_nested_field(
                options,
                "thinking",
                "type",
                serde_json::Value::String("enabled".into()),
            )?;
            ensure_nested_field(
                options,
                "thinking",
                "clear_thinking",
                serde_json::Value::Bool(false),
            )?;
            ensure_string_field(options, "reasoning_effort", level.as_str())
        }
        ThinkingFormat::Together => {
            ensure_nested_field(options, "reasoning", "enabled", serde_json::Value::Bool(true))?;
            ensure_string_field(options, "reasoning_effort", level.as_str())
        }
        ThinkingFormat::Qwen => {
            if let Some(existing) = options.get("enable_thinking") {
                anyhow::ensure!(
                    existing.as_bool() == Some(true),
                    "native enable_thinking conflicts with the selected effort"
                );
            } else {
                options.insert("enable_thinking".into(), serde_json::Value::Bool(true));
            }
            ensure_string_field(options, "reasoning_effort", level.as_str())
        }
        ThinkingFormat::QwenChatTemplate => {
            ensure_nested_field(
                options,
                "chat_template_kwargs",
                "enable_thinking",
                serde_json::Value::Bool(true),
            )?;
            ensure_nested_field(
                options,
                "chat_template_kwargs",
                "preserve_thinking",
                serde_json::Value::Bool(true),
            )
        }
        ThinkingFormat::StringThinking => ensure_string_field(options, "thinking", level.as_str()),
        ThinkingFormat::ChatTemplate | ThinkingFormat::Baseten => {
            anyhow::bail!("template-based thinking format requires explicit compat projection")
        }
    }
}

fn matches_openai_effort(
    format: crate::compat::ThinkingFormat,
    level: OpenAiEffort,
    options: &BTreeMap<String, serde_json::Value>,
) -> bool {
    use crate::compat::ThinkingFormat;
    match format {
        ThinkingFormat::OpenAi => {
            options.get("reasoning_effort").and_then(serde_json::Value::as_str)
                == Some(level.as_str())
        }
        ThinkingFormat::OpenRouter | ThinkingFormat::AntLing => {
            options
                .get("reasoning")
                .and_then(|v| v.get("effort"))
                .and_then(serde_json::Value::as_str)
                == Some(level.as_str())
        }
        ThinkingFormat::DeepSeek => {
            options
                .get("thinking")
                .and_then(|v| v.get("type"))
                .and_then(serde_json::Value::as_str)
                == Some("enabled")
                && options
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
                    == Some(level.as_str())
        }
        ThinkingFormat::Zai => {
            options
                .get("thinking")
                .and_then(|v| v.get("type"))
                .and_then(serde_json::Value::as_str)
                == Some("enabled")
                && options
                    .get("thinking")
                    .and_then(|v| v.get("clear_thinking"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(false)
                && options
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
                    == Some(level.as_str())
        }
        ThinkingFormat::Together => {
            options
                .get("reasoning")
                .and_then(|v| v.get("enabled"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && options
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
                    == Some(level.as_str())
        }
        ThinkingFormat::Qwen => {
            options
                .get("enable_thinking")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && options
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
                    == Some(level.as_str())
        }
        ThinkingFormat::QwenChatTemplate => {
            options
                .get("chat_template_kwargs")
                .and_then(|v| v.get("enable_thinking"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && options
                    .get("chat_template_kwargs")
                    .and_then(|v| v.get("preserve_thinking"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
        }
        ThinkingFormat::StringThinking => {
            options.get("thinking").and_then(serde_json::Value::as_str) == Some(level.as_str())
        }
        ThinkingFormat::ChatTemplate | ThinkingFormat::Baseten => false,
    }
}
