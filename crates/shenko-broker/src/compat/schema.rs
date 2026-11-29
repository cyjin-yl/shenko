//! Provider compatibility schemas and provenance-tracked resolution.
//!
//! Modeled on `pi` (`@earendil-works/pi-ai` `compat-schema.ts` and
//! `openai-completions.ts`), adapted for Shenko's §13.6 / §13.7 invariants:
//!
//! * Wire quirks (`thinking_format`, `thinking_token_budget_field`,
//!   `max_tokens_field`, `supports_developer_role`, `supports_store`,
//!   `requires_reasoning_content_on_assistant_messages`, etc.) are explicit,
//!   typed, and inspectable rather than scattered ad-hoc branches.
//! * Every resolved compat setting carries its exact [`CompatProvenance`]:
//!   [`CompatProvenance::Declared`], [`CompatProvenance::Probed`], or
//!   [`CompatProvenance::HeuristicDefault`].
//! * **Capability honesty invariant (§13.6 / §13.7):** an unprobed
//!   [`CompatProvenance::HeuristicDefault`] NEVER promotes any backend
//!   capability into `Available` or `DeclarationSource::Probe`, and NEVER
//!   fabricates KV residency, prefix-cache, or quota support.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::capability::{
    BackendCapabilitySnapshot, DeclarationSource, DeclaredCapability, OP_STREAMING,
    OperationAvailability,
};
use crate::profile::{BackendFamily, ProviderProfile};

/// Minimum output tokens reserved for the visible answer when reasoning and
/// answer share `max_tokens` (mirrors `pi-ai/src/api/simple-options.ts`).
pub const MIN_ANSWER_TOKENS: u64 = 1024;

/// Default thinking token budgets per logical reasoning level (mirrors
/// `pi-ai/src/api/simple-options.ts`).
pub const DEFAULT_THINKING_BUDGETS: ThinkingBudgets = ThinkingBudgets {
    minimal: Some(1024),
    low: Some(2048),
    medium: Some(8192),
    high: Some(16384),
};

/// Wire API protocol family spoken by a provider binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiProtocol {
    /// OpenAI Chat Completions (`/v1/chat/completions`), also spoken by vLLM,
    /// SGLang, llama.cpp, NInfer, Strata, 1Cat-vLLM, DeepSeek, Qwen/DashScope,
    /// OpenRouter, Together, and z.ai.
    OpenAiCompletions,
    /// OpenAI Responses API (`/v1/responses`), also used for NInfer Responses
    /// continuation (`previous_response_id`).
    OpenAiResponses,
    /// Anthropic Messages API (`/v1/messages`).
    AnthropicMessages,
    /// Google Generative AI (`generateContent` / `streamGenerateContent`).
    GoogleGenerativeAi,
}

impl ApiProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GoogleGenerativeAi => "google-generative-ai",
        }
    }

    /// Default wire protocol inferred from a backend family when the profile
    /// did not pin an explicit [`ApiProtocol`].
    pub fn default_for_family(family: &BackendFamily) -> Self {
        match family {
            BackendFamily::Anthropic => Self::AnthropicMessages,
            BackendFamily::OpenAiCompatible
            | BackendFamily::NInfer
            | BackendFamily::Strata
            | BackendFamily::Vllm
            | BackendFamily::OneCat
            | BackendFamily::Other(_) => Self::OpenAiCompletions,
        }
    }

    /// Resolve the effective wire protocol of a [`ProviderProfile`].
    pub fn from_profile(profile: &ProviderProfile) -> Self {
        profile
            .api_protocol
            .unwrap_or_else(|| Self::default_for_family(&profile.backend_family))
    }

    /// Relative HTTP endpoint path for a blocking or streamed generation call.
    pub fn endpoint_path(self, model: &str, stream: bool) -> String {
        match self {
            Self::OpenAiCompletions => "/v1/chat/completions".to_string(),
            Self::OpenAiResponses => "/v1/responses".to_string(),
            Self::AnthropicMessages => "/v1/messages".to_string(),
            Self::GoogleGenerativeAi => {
                if stream {
                    format!("/v1beta/models/{model}:streamGenerateContent?alt=sse")
                } else {
                    format!("/v1beta/models/{model}:generateContent")
                }
            }
        }
    }
}

/// Where a resolved compatibility setting came from.
///
/// Enforces Shenko's §13.6 / §13.7 honesty ladder: a heuristic guess from a URL
/// or provider name is structurally distinct from an operator/plugin
/// declaration and from live probe evidence, and can never be promoted to a
/// confirmed backend capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatProvenance {
    /// Explicitly configured on the sealed `ProviderProfile` or installed
    /// provider implementation.
    Declared,
    /// Confirmed by live backend probe evidence (e.g. `/v1/models`, `/metrics`,
    /// `/props`, or `/v1/sm70/acceleration`).
    Probed,
    /// Inferred from endpoint URL, backend family, or API protocol defaults.
    /// NEVER treated as probed capability confirmation.
    HeuristicDefault,
}

/// One resolved compatibility value paired with its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatSetting<T> {
    pub value: T,
    pub provenance: CompatProvenance,
}

impl<T> CompatSetting<T> {
    pub const fn declared(value: T) -> Self {
        Self {
            value,
            provenance: CompatProvenance::Declared,
        }
    }

    pub const fn probed(value: T) -> Self {
        Self {
            value,
            provenance: CompatProvenance::Probed,
        }
    }

    pub const fn heuristic(value: T) -> Self {
        Self {
            value,
            provenance: CompatProvenance::HeuristicDefault,
        }
    }

    pub fn is_probed(&self) -> bool {
        self.provenance == CompatProvenance::Probed
    }

    pub fn is_declared(&self) -> bool {
        self.provenance == CompatProvenance::Declared
    }

    pub fn is_heuristic(&self) -> bool {
        self.provenance == CompatProvenance::HeuristicDefault
    }

    /// Apply an explicit override when present, upgrading provenance.
    pub fn apply_override(self, override_value: Option<T>, provenance: CompatProvenance) -> Self {
        match override_value {
            Some(value) => Self { value, provenance },
            None => self,
        }
    }
}

impl CompatSetting<bool> {
    /// Convert a boolean compat setting into a Shenko [`DeclaredCapability`]
    /// while strictly enforcing §13.6 / §13.7 capability honesty:
    ///
    /// * [`CompatProvenance::HeuristicDefault`] ALWAYS yields
    ///   [`DeclaredCapability::UNDECLARED`] — a URL or default heuristic never
    ///   advertises capability support or refusal.
    /// * [`CompatProvenance::Declared`] yields `ProviderImplementation`
    ///   (`Available` if `true`, `Unsupported` if `false`).
    /// * [`CompatProvenance::Probed`] yields `Probe` (`Available` if `true`,
    ///   `Unsupported` if `false`).
    pub const fn as_declared_capability(&self) -> DeclaredCapability {
        match self.provenance {
            CompatProvenance::HeuristicDefault => DeclaredCapability::UNDECLARED,
            CompatProvenance::Declared => DeclaredCapability {
                support: if self.value {
                    OperationAvailability::Available
                } else {
                    OperationAvailability::Unsupported
                },
                source: DeclarationSource::ProviderImplementation,
            },
            CompatProvenance::Probed => DeclaredCapability {
                support: if self.value {
                    OperationAvailability::Available
                } else {
                    OperationAvailability::Unsupported
                },
                source: DeclarationSource::Probe,
            },
        }
    }
}

/// Wire format for reasoning / thinking controls on OpenAI-compatible
/// endpoints (modeled directly on `pi-ai/src/providers/compat-schema.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingFormat {
    /// Standard OpenAI top-level `reasoning_effort`.
    OpenAi,
    /// OpenRouter nested `reasoning: { effort }`.
    OpenRouter,
    /// DeepSeek `thinking: { type: "enabled" | "disabled" }` plus optional
    /// `reasoning_effort` when supported.
    DeepSeek,
    /// Together `reasoning: { enabled: bool }` plus optional
    /// `reasoning_effort` when supported.
    Together,
    /// Baseten configurable `chat_template_args` plus optional
    /// `reasoning_effort` when supported.
    Baseten,
    /// z.ai / GLM `thinking: { type: "enabled", clear_thinking: false }` or
    /// `{ type: "disabled" }` plus optional `reasoning_effort` when supported.
    Zai,
    /// Qwen / DashScope top-level `enable_thinking: bool` plus optional
    /// `reasoning_effort` when supported.
    Qwen,
    /// Qwen via vLLM/SGLang `chat_template_kwargs: { enable_thinking, preserve_thinking: true }`.
    QwenChatTemplate,
    /// Configurable `chat_template_kwargs` with `$var` substitution.
    ChatTemplate,
    /// Top-level string `thinking: "<effort>"` (or `"none"` when off).
    StringThinking,
    /// Ant-Ling `reasoning: { effort }` only when mapped effort is non-null.
    AntLing,
}

/// Top-level request field name used by OpenAI-compatible servers to cap
/// reasoning tokens when reasoning and answer share `max_tokens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingTokenBudgetField {
    /// vLLM (`thinking_token_budget`).
    ThinkingTokenBudget,
    /// Qwen / DashScope / SGLang (`thinking_budget`).
    ThinkingBudget,
    /// llama.cpp (`thinking_budget_tokens`).
    ThinkingBudgetTokens,
}

impl ThinkingTokenBudgetField {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThinkingTokenBudget => "thinking_token_budget",
            Self::ThinkingBudget => "thinking_budget",
            Self::ThinkingBudgetTokens => "thinking_budget_tokens",
        }
    }
}

/// Field name used for the maximum output token limit on OpenAI-compatible
/// chat completions endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

impl MaxTokensField {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

/// Session-affinity HTTP header format (mirrors `SessionAffinityFormatSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAffinityFormat {
    OpenAi,
    OpenAiNosession,
    OpenRouter,
}

/// Dynamic `$var` placeholder inside `chat_template_kwargs` / `chat_template_args`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChatTemplateVar {
    #[serde(rename = "thinking.enabled")]
    ThinkingEnabled,
    #[serde(rename = "thinking.effort")]
    ThinkingEffort,
    #[serde(rename = "thinking.budget")]
    ThinkingBudget,
}

/// Value entry inside `chat_template_kwargs` or `chat_template_args`.
///
/// Mirrors `ChatTemplateKwargValueSchema` from `pi-ai` while retaining `Eq` so
/// compat descriptors participate cleanly in sealed `ProviderProfile` equality.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatTemplateKwargValue {
    Var {
        #[serde(rename = "$var")]
        var: ChatTemplateVar,
        #[serde(default, rename = "omitWhenOff", skip_serializing_if = "std::ops::Not::not")]
        omit_when_off: bool,
    },
    Bool(bool),
    Int(i64),
    String(String),
    Null,
}

/// Cross-provider logical reasoning effort level (mirrors `pi-ai` `ThinkingLevel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Clamp `xhigh` / `max` down to `high` for budget-table lookup (mirrors
    /// `pi-ai` `clampReasoning`).
    pub fn clamp_for_budget(self) -> Option<Self> {
        match self {
            Self::Off => None,
            Self::Minimal => Some(Self::Minimal),
            Self::Low => Some(Self::Low),
            Self::Medium => Some(Self::Medium),
            Self::High | Self::XHigh | Self::Max => Some(Self::High),
        }
    }
}

/// Token budgets for each thinking level (token-based providers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBudgets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u64>,
}

impl ThinkingBudgets {
    /// Resolve the configured or default budget for a thinking level.
    pub fn budget_for(self, level: ThinkingLevel) -> Option<u64> {
        let clamped = level.clamp_for_budget()?;
        match clamped {
            ThinkingLevel::Minimal => self.minimal.or(DEFAULT_THINKING_BUDGETS.minimal),
            ThinkingLevel::Low => self.low.or(DEFAULT_THINKING_BUDGETS.low),
            ThinkingLevel::Medium => self.medium.or(DEFAULT_THINKING_BUDGETS.medium),
            ThinkingLevel::High => self.high.or(DEFAULT_THINKING_BUDGETS.high),
            _ => None,
        }
    }
}

/// Sparse explicit compatibility overrides for OpenAI-compatible Chat
/// Completions endpoints (mirrors `OpenAICompletionsCompatSchema`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiCompletionsCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_store: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_developer_role: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning_effort: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_usage_in_streaming: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_finish_reason: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<MaxTokensField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_tool_result_name: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_assistant_after_tool_result: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_thinking_as_text: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_reasoning_content_on_assistant_messages: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<ThinkingFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_token_budget_field: Option<ThinkingTokenBudgetField>,
    /// Legacy alias for `thinking_token_budget_field: Some(ThinkingTokenBudget)` (vLLM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_thinking_token_budget: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub chat_template_kwargs: BTreeMap<String, ChatTemplateKwargValue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub chat_template_args: BTreeMap<String, ChatTemplateKwargValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_convo_system_messages: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zai_tool_stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vllm_priority: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_session_affinity_headers: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity_format: Option<SessionAffinityFormat>,
    /// Optional explicit mapping from logical thinking level (`"low"`,
    /// `"medium"`, `"high"`, `"off"`, ...) to provider wire value (`None`
    /// explicitly suppresses emitting the field for that level).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_level_map: BTreeMap<String, Option<String>>,
}

impl OpenAiCompletionsCompat {
    /// Explicit declared preset for vLLM OpenAI-compatible serving.
    /// Does not claim live deployment KV/cache operations (those require probes).
    pub fn vllm() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_token_budget_field: Some(ThinkingTokenBudgetField::ThinkingTokenBudget),
            ..Self::default()
        }
    }

    /// Explicit declared preset for SGLang OpenAI-compatible serving.
    pub fn sglang() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_token_budget_field: Some(ThinkingTokenBudgetField::ThinkingBudget),
            ..Self::default()
        }
    }

    /// Explicit declared preset for llama.cpp server (`/v1/chat/completions`).
    pub fn llama_cpp() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_token_budget_field: Some(ThinkingTokenBudgetField::ThinkingBudgetTokens),
            ..Self::default()
        }
    }

    /// Explicit declared preset for Qwen / DashScope top-level `enable_thinking`.
    pub fn qwen() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_format: Some(ThinkingFormat::Qwen),
            thinking_token_budget_field: Some(ThinkingTokenBudgetField::ThinkingBudget),
            ..Self::default()
        }
    }

    /// Explicit declared preset for Qwen served via vLLM/SGLang chat templates.
    pub fn qwen_chat_template() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_format: Some(ThinkingFormat::QwenChatTemplate),
            thinking_token_budget_field: Some(ThinkingTokenBudgetField::ThinkingBudget),
            ..Self::default()
        }
    }

    /// Explicit declared preset for DeepSeek reasoning endpoints.
    pub fn deepseek() -> Self {
        Self {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            requires_reasoning_content_on_assistant_messages: Some(true),
            thinking_format: Some(ThinkingFormat::DeepSeek),
            ..Self::default()
        }
    }

    /// Explicit declared preset for official OpenAI Chat Completions endpoints.
    pub fn openai_official() -> Self {
        Self {
            supports_store: Some(true),
            supports_developer_role: Some(true),
            supports_reasoning_effort: Some(true),
            supports_usage_in_streaming: Some(true),
            supports_finish_reason: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxCompletionTokens),
            thinking_format: Some(ThinkingFormat::OpenAi),
            ..Self::default()
        }
    }
}

/// Sparse explicit compatibility overrides for OpenAI Responses endpoints
/// (mirrors `OpenAIResponsesCompatSchema`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiResponsesCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_developer_role: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_convo_system_messages: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_max_output_tokens: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_long_cache_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_explicit_prompt_cache_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity_format: Option<SessionAffinityFormat>,
}

/// Sparse explicit compatibility overrides for Anthropic Messages endpoints
/// (mirrors `AnthropicMessagesCompatSchema`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicMessagesCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_eager_tool_input_streaming: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_long_cache_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_session_affinity_headers: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_cache_control_on_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_temperature: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_adaptive_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_empty_signature: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_convo_system_messages: Option<bool>,
}

/// Sparse explicit compatibility overrides for Google Generative AI endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleGenerativeAiCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_thinking_config: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_system_instruction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_cached_content: Option<bool>,
}

/// Protocol-tagged explicit compatibility overrides attached to a
/// [`ProviderProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "api", rename_all = "kebab-case")]
pub enum ProviderCompat {
    OpenAiCompletions(OpenAiCompletionsCompat),
    OpenAiResponses(OpenAiResponsesCompat),
    AnthropicMessages(AnthropicMessagesCompat),
    GoogleGenerativeAi(GoogleGenerativeAiCompat),
}

impl ProviderCompat {
    pub const fn protocol(&self) -> ApiProtocol {
        match self {
            Self::OpenAiCompletions(_) => ApiProtocol::OpenAiCompletions,
            Self::OpenAiResponses(_) => ApiProtocol::OpenAiResponses,
            Self::AnthropicMessages(_) => ApiProtocol::AnthropicMessages,
            Self::GoogleGenerativeAi(_) => ApiProtocol::GoogleGenerativeAi,
        }
    }
}

/// Fully resolved OpenAI Completions compatibility settings with per-field
/// [`CompatProvenance`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedOpenAiCompletionsCompat {
    pub supports_store: CompatSetting<bool>,
    pub supports_developer_role: CompatSetting<bool>,
    pub supports_reasoning_effort: CompatSetting<bool>,
    pub supports_usage_in_streaming: CompatSetting<bool>,
    pub supports_finish_reason: CompatSetting<bool>,
    pub max_tokens_field: CompatSetting<MaxTokensField>,
    pub requires_tool_result_name: CompatSetting<bool>,
    pub requires_assistant_after_tool_result: CompatSetting<bool>,
    pub requires_thinking_as_text: CompatSetting<bool>,
    pub requires_reasoning_content_on_assistant_messages: CompatSetting<bool>,
    pub thinking_format: CompatSetting<ThinkingFormat>,
    pub thinking_token_budget_field: CompatSetting<Option<ThinkingTokenBudgetField>>,
    pub chat_template_kwargs: CompatSetting<BTreeMap<String, ChatTemplateKwargValue>>,
    pub chat_template_args: CompatSetting<BTreeMap<String, ChatTemplateKwargValue>>,
    pub supports_mid_convo_system_messages: CompatSetting<bool>,
    pub supports_strict_mode: CompatSetting<bool>,
    pub zai_tool_stream: CompatSetting<bool>,
    pub vllm_priority: CompatSetting<Option<i64>>,
    pub send_session_affinity_headers: CompatSetting<bool>,
    pub session_affinity_format: CompatSetting<SessionAffinityFormat>,
    pub thinking_level_map: BTreeMap<String, Option<String>>,
}

impl ResolvedOpenAiCompletionsCompat {
    /// Whether any setting in this compat profile has been confirmed by a real
    /// backend probe.
    pub fn has_probed_evidence(&self) -> bool {
        self.supports_store.is_probed()
            || self.supports_developer_role.is_probed()
            || self.supports_reasoning_effort.is_probed()
            || self.supports_usage_in_streaming.is_probed()
            || self.supports_finish_reason.is_probed()
            || self.max_tokens_field.is_probed()
            || self.thinking_format.is_probed()
            || self.thinking_token_budget_field.is_probed()
    }

    /// Apply explicit operator/plugin overrides, stamping every explicitly set
    /// field as [`CompatProvenance::Declared`].
    pub fn with_declared(mut self, overrides: &OpenAiCompletionsCompat) -> Self {
        let d = CompatProvenance::Declared;
        self.supports_store = self.supports_store.apply_override(overrides.supports_store, d);
        self.supports_developer_role = self
            .supports_developer_role
            .apply_override(overrides.supports_developer_role, d);
        self.supports_reasoning_effort = self
            .supports_reasoning_effort
            .apply_override(overrides.supports_reasoning_effort, d);
        self.supports_usage_in_streaming = self
            .supports_usage_in_streaming
            .apply_override(overrides.supports_usage_in_streaming, d);
        self.supports_finish_reason = self
            .supports_finish_reason
            .apply_override(overrides.supports_finish_reason, d);
        self.max_tokens_field = self
            .max_tokens_field
            .apply_override(overrides.max_tokens_field, d);
        self.requires_tool_result_name = self
            .requires_tool_result_name
            .apply_override(overrides.requires_tool_result_name, d);
        self.requires_assistant_after_tool_result = self
            .requires_assistant_after_tool_result
            .apply_override(overrides.requires_assistant_after_tool_result, d);
        self.requires_thinking_as_text = self
            .requires_thinking_as_text
            .apply_override(overrides.requires_thinking_as_text, d);
        self.requires_reasoning_content_on_assistant_messages = self
            .requires_reasoning_content_on_assistant_messages
            .apply_override(overrides.requires_reasoning_content_on_assistant_messages, d);
        self.thinking_format = self
            .thinking_format
            .apply_override(overrides.thinking_format, d);

        let budget_field = overrides.thinking_token_budget_field.or_else(|| {
            overrides
                .supports_thinking_token_budget
                .and_then(|enabled| enabled.then_some(ThinkingTokenBudgetField::ThinkingTokenBudget))
        });
        if budget_field.is_some() || overrides.supports_thinking_token_budget == Some(false) {
            self.thinking_token_budget_field = CompatSetting::declared(budget_field);
        }

        if !overrides.chat_template_kwargs.is_empty() {
            self.chat_template_kwargs =
                CompatSetting::declared(overrides.chat_template_kwargs.clone());
        }
        if !overrides.chat_template_args.is_empty() {
            self.chat_template_args = CompatSetting::declared(overrides.chat_template_args.clone());
        }
        self.supports_mid_convo_system_messages = self
            .supports_mid_convo_system_messages
            .apply_override(overrides.supports_mid_convo_system_messages, d);
        self.supports_strict_mode = self
            .supports_strict_mode
            .apply_override(overrides.supports_strict_mode, d);
        self.zai_tool_stream = self
            .zai_tool_stream
            .apply_override(overrides.zai_tool_stream, d);
        if overrides.vllm_priority.is_some() {
            self.vllm_priority = CompatSetting::declared(overrides.vllm_priority);
        }
        self.send_session_affinity_headers = self
            .send_session_affinity_headers
            .apply_override(overrides.send_session_affinity_headers, d);
        self.session_affinity_format = self
            .session_affinity_format
            .apply_override(overrides.session_affinity_format, d);
        if !overrides.thinking_level_map.is_empty() {
            self.thinking_level_map = overrides.thinking_level_map.clone();
        }
        self
    }

    /// Refine resolved settings only where a real [`BackendCapabilitySnapshot`]
    /// carries verbatim evidence (for example, explicit `thinking_token_budget`
    /// or `vllm:` / llama.cpp `/props` / SGLang server metadata).
    ///
    /// Never overwrites an explicit `Declared` choice with a heuristic guess,
    /// and never fabricates support when the probe was silent.
    pub fn apply_probe(mut self, snapshot: &BackendCapabilitySnapshot) -> Self {
        for doc in &snapshot.raw_evidence {
            // llama.cpp `/props` exposes `total_slots` and `default_generation_settings`.
            if doc.get("total_slots").is_some()
                && doc.get("default_generation_settings").is_some()
                && self.max_tokens_field.is_heuristic()
            {
                self.max_tokens_field = CompatSetting::probed(MaxTokensField::MaxTokens);
            }
            // SGLang server info exposes `max_total_num_tokens`.
            if doc.get("max_total_num_tokens").is_some() && self.max_tokens_field.is_heuristic() {
                self.max_tokens_field = CompatSetting::probed(MaxTokensField::MaxTokens);
            }
            // Explicit probe-declared compat object (if a backend exposes one).
            if let Some(compat_obj) = doc.get("compat").and_then(serde_json::Value::as_object) {
                if let Some(v) = compat_obj
                    .get("supports_usage_in_streaming")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.supports_usage_in_streaming = CompatSetting::probed(v);
                }
                if let Some(v) = compat_obj
                    .get("supports_developer_role")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.supports_developer_role = CompatSetting::probed(v);
                }
                if let Some(v) = compat_obj
                    .get("supports_reasoning_effort")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.supports_reasoning_effort = CompatSetting::probed(v);
                }
                if let Some(v) = compat_obj
                    .get("supports_finish_reason")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.supports_finish_reason = CompatSetting::probed(v);
                }
                if let Some(field) = compat_obj
                    .get("thinking_token_budget_field")
                    .and_then(serde_json::Value::as_str)
                {
                    let parsed = match field {
                        "thinking_token_budget" => {
                            Some(ThinkingTokenBudgetField::ThinkingTokenBudget)
                        }
                        "thinking_budget" => Some(ThinkingTokenBudgetField::ThinkingBudget),
                        "thinking_budget_tokens" => {
                            Some(ThinkingTokenBudgetField::ThinkingBudgetTokens)
                        }
                        _ => None,
                    };
                    if let Some(parsed) = parsed {
                        self.thinking_token_budget_field = CompatSetting::probed(Some(parsed));
                    }
                }
            }
        }
        // Streaming availability explicitly reported by the probe refines usage
        // streaming only if the probe explicitly declared streaming unsupported.
        if snapshot.availability(OP_STREAMING) == OperationAvailability::Unsupported {
            self.supports_usage_in_streaming = CompatSetting::probed(false);
        }
        self
    }

    /// Map a logical thinking level through `thinking_level_map` if present.
    /// Returns `Some(None)` when the map explicitly suppresses the level.
    pub fn map_thinking_level(&self, level: ThinkingLevel) -> Option<Option<&str>> {
        self.thinking_level_map
            .get(level.as_str())
            .map(|mapped| mapped.as_deref())
    }
}

/// Fully resolved OpenAI Responses compatibility settings with provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedOpenAiResponsesCompat {
    pub supports_developer_role: CompatSetting<bool>,
    pub supports_mid_convo_system_messages: CompatSetting<bool>,
    pub supports_max_output_tokens: CompatSetting<bool>,
    pub supports_long_cache_retention: CompatSetting<bool>,
    pub supports_strict_mode: CompatSetting<bool>,
    pub supports_explicit_prompt_cache_mode: CompatSetting<bool>,
    pub session_affinity_format: CompatSetting<SessionAffinityFormat>,
}

impl ResolvedOpenAiResponsesCompat {
    pub fn with_declared(mut self, overrides: &OpenAiResponsesCompat) -> Self {
        let d = CompatProvenance::Declared;
        self.supports_developer_role = self
            .supports_developer_role
            .apply_override(overrides.supports_developer_role, d);
        self.supports_mid_convo_system_messages = self
            .supports_mid_convo_system_messages
            .apply_override(overrides.supports_mid_convo_system_messages, d);
        self.supports_max_output_tokens = self
            .supports_max_output_tokens
            .apply_override(overrides.supports_max_output_tokens, d);
        self.supports_long_cache_retention = self
            .supports_long_cache_retention
            .apply_override(overrides.supports_long_cache_retention, d);
        self.supports_strict_mode = self
            .supports_strict_mode
            .apply_override(overrides.supports_strict_mode, d);
        self.supports_explicit_prompt_cache_mode = self
            .supports_explicit_prompt_cache_mode
            .apply_override(overrides.supports_explicit_prompt_cache_mode, d);
        self.session_affinity_format = self
            .session_affinity_format
            .apply_override(overrides.session_affinity_format, d);
        self
    }
}

/// Fully resolved Anthropic Messages compatibility settings with provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAnthropicMessagesCompat {
    pub supports_eager_tool_input_streaming: CompatSetting<bool>,
    pub supports_long_cache_retention: CompatSetting<bool>,
    pub send_session_affinity_headers: CompatSetting<bool>,
    pub supports_cache_control_on_tools: CompatSetting<bool>,
    pub supports_temperature: CompatSetting<bool>,
    pub force_adaptive_thinking: CompatSetting<bool>,
    pub allow_empty_signature: CompatSetting<bool>,
    pub supports_strict_tools: CompatSetting<bool>,
    pub supports_mid_convo_system_messages: CompatSetting<bool>,
}

impl ResolvedAnthropicMessagesCompat {
    pub fn with_declared(mut self, overrides: &AnthropicMessagesCompat) -> Self {
        let d = CompatProvenance::Declared;
        self.supports_eager_tool_input_streaming = self
            .supports_eager_tool_input_streaming
            .apply_override(overrides.supports_eager_tool_input_streaming, d);
        self.supports_long_cache_retention = self
            .supports_long_cache_retention
            .apply_override(overrides.supports_long_cache_retention, d);
        self.send_session_affinity_headers = self
            .send_session_affinity_headers
            .apply_override(overrides.send_session_affinity_headers, d);
        self.supports_cache_control_on_tools = self
            .supports_cache_control_on_tools
            .apply_override(overrides.supports_cache_control_on_tools, d);
        self.supports_temperature = self
            .supports_temperature
            .apply_override(overrides.supports_temperature, d);
        self.force_adaptive_thinking = self
            .force_adaptive_thinking
            .apply_override(overrides.force_adaptive_thinking, d);
        self.allow_empty_signature = self
            .allow_empty_signature
            .apply_override(overrides.allow_empty_signature, d);
        self.supports_strict_tools = self
            .supports_strict_tools
            .apply_override(overrides.supports_strict_tools, d);
        self.supports_mid_convo_system_messages = self
            .supports_mid_convo_system_messages
            .apply_override(overrides.supports_mid_convo_system_messages, d);
        self
    }
}

/// Fully resolved Google Generative AI compatibility settings with provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedGoogleGenerativeAiCompat {
    pub supports_thinking_config: CompatSetting<bool>,
    pub supports_system_instruction: CompatSetting<bool>,
    pub supports_cached_content: CompatSetting<bool>,
}

impl ResolvedGoogleGenerativeAiCompat {
    pub fn with_declared(mut self, overrides: &GoogleGenerativeAiCompat) -> Self {
        let d = CompatProvenance::Declared;
        self.supports_thinking_config = self
            .supports_thinking_config
            .apply_override(overrides.supports_thinking_config, d);
        self.supports_system_instruction = self
            .supports_system_instruction
            .apply_override(overrides.supports_system_instruction, d);
        self.supports_cached_content = self
            .supports_cached_content
            .apply_override(overrides.supports_cached_content, d);
        self
    }
}

/// Resolved protocol-specific compatibility descriptor with provenance on every
/// field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "api", rename_all = "kebab-case")]
pub enum ResolvedProviderCompat {
    OpenAiCompletions(ResolvedOpenAiCompletionsCompat),
    OpenAiResponses(ResolvedOpenAiResponsesCompat),
    AnthropicMessages(ResolvedAnthropicMessagesCompat),
    GoogleGenerativeAi(ResolvedGoogleGenerativeAiCompat),
}

impl ResolvedProviderCompat {
    pub const fn protocol(&self) -> ApiProtocol {
        match self {
            Self::OpenAiCompletions(_) => ApiProtocol::OpenAiCompletions,
            Self::OpenAiResponses(_) => ApiProtocol::OpenAiResponses,
            Self::AnthropicMessages(_) => ApiProtocol::AnthropicMessages,
            Self::GoogleGenerativeAi(_) => ApiProtocol::GoogleGenerativeAi,
        }
    }

    pub fn supports_mid_convo_system_messages(&self) -> bool {
        match self {
            Self::OpenAiCompletions(c) => c.supports_mid_convo_system_messages.value,
            Self::OpenAiResponses(c) => c.supports_mid_convo_system_messages.value,
            Self::AnthropicMessages(c) => c.supports_mid_convo_system_messages.value,
            Self::GoogleGenerativeAi(_) => false,
        }
    }

    pub fn supports_finish_reason(&self) -> bool {
        match self {
            Self::OpenAiCompletions(c) => c.supports_finish_reason.value,
            Self::OpenAiResponses(_)
            | Self::AnthropicMessages(_)
            | Self::GoogleGenerativeAi(_) => true,
        }
    }

    pub fn apply_probe(self, snapshot: &BackendCapabilitySnapshot) -> Self {
        match self {
            Self::OpenAiCompletions(c) => Self::OpenAiCompletions(c.apply_probe(snapshot)),
            other => other,
        }
    }
}

/// Heuristic detection for OpenAI-compatible endpoints, modeled on `pi-ai`'s
/// `detectCompat` while keeping every inferred field explicitly stamped as
/// [`CompatProvenance::HeuristicDefault`].
///
/// Local/self-hosted engines (vLLM, 1Cat-vLLM, NInfer, Strata, SGLang,
/// llama.cpp, generic OpenAI-compatible endpoints) default to conservative,
/// universally-accepted wire shapes (`max_tokens`, `system` role, no `store`,
/// no unconfigured thinking budget field) unless explicitly declared or
/// confirmed by a probe.
pub fn detect_openai_completions_compat(
    profile: &ProviderProfile,
) -> ResolvedOpenAiCompletionsCompat {
    let url = profile.endpoint_origin.to_ascii_lowercase();
    let model_id = profile.model_id.as_str();

    let is_openai_official = url.contains("api.openai.com");
    let is_openrouter = url.contains("openrouter.ai");
    let is_deepseek = url.contains("deepseek.com");
    let is_zai = url.contains("api.z.ai") || url.contains("open.bigmodel.cn");
    let is_together = url.contains("api.together.ai") || url.contains("api.together.xyz");
    let is_moonshot = url.contains("api.moonshot.");
    let is_dashscope = url.contains("dashscope.aliyuncs.com");
    let is_nvidia = url.contains("integrate.api.nvidia.com");
    let is_cerebras = url.contains("cerebras.ai");
    let is_xai = url.contains("api.x.ai");
    let is_chutes = url.contains("chutes.ai");
    let is_cloudflare =
        url.contains("api.cloudflare.com") || url.contains("gateway.ai.cloudflare.com");
    let is_ant_ling = url.contains("api.ant-ling.com");
    let is_opencode = url.contains("opencode.ai");

    let is_openrouter_developer_model =
        is_openrouter && (model_id.starts_with("anthropic/") || model_id.starts_with("openai/"));

    let supports_store = is_openai_official;
    let supports_developer_role = is_openai_official || is_openrouter_developer_model;
    let supports_reasoning_effort = !is_xai
        && !is_zai
        && !is_moonshot
        && !is_together
        && !is_cloudflare
        && !is_nvidia
        && !is_ant_ling
        && !is_dashscope;
    let use_max_completion_tokens = is_openai_official
        && !is_chutes
        && !is_deepseek
        && !is_moonshot
        && !is_together
        && !is_nvidia
        && !is_ant_ling
        && !is_zai
        && !is_cerebras
        && !is_opencode;

    let thinking_format = if is_deepseek {
        ThinkingFormat::DeepSeek
    } else if is_zai {
        ThinkingFormat::Zai
    } else if is_dashscope {
        ThinkingFormat::Qwen
    } else if is_together {
        ThinkingFormat::Together
    } else if is_ant_ling {
        ThinkingFormat::AntLing
    } else if is_openrouter {
        ThinkingFormat::OpenRouter
    } else {
        ThinkingFormat::OpenAi
    };

    ResolvedOpenAiCompletionsCompat {
        supports_store: CompatSetting::heuristic(supports_store),
        supports_developer_role: CompatSetting::heuristic(supports_developer_role),
        supports_reasoning_effort: CompatSetting::heuristic(supports_reasoning_effort),
        supports_usage_in_streaming: CompatSetting::heuristic(true),
        supports_finish_reason: CompatSetting::heuristic(true),
        max_tokens_field: CompatSetting::heuristic(if use_max_completion_tokens {
            MaxTokensField::MaxCompletionTokens
        } else {
            MaxTokensField::MaxTokens
        }),
        requires_tool_result_name: CompatSetting::heuristic(false),
        requires_assistant_after_tool_result: CompatSetting::heuristic(false),
        requires_thinking_as_text: CompatSetting::heuristic(false),
        requires_reasoning_content_on_assistant_messages: CompatSetting::heuristic(is_deepseek),
        thinking_format: CompatSetting::heuristic(thinking_format),
        // Off by default (mirrors pi-ai: never guess a thinking budget field).
        thinking_token_budget_field: CompatSetting::heuristic(None),
        chat_template_kwargs: CompatSetting::heuristic(BTreeMap::new()),
        chat_template_args: CompatSetting::heuristic(BTreeMap::new()),
        supports_mid_convo_system_messages: CompatSetting::heuristic(false),
        supports_strict_mode: CompatSetting::heuristic(false),
        zai_tool_stream: CompatSetting::heuristic(false),
        vllm_priority: CompatSetting::heuristic(None),
        send_session_affinity_headers: CompatSetting::heuristic(is_openrouter),
        session_affinity_format: CompatSetting::heuristic(if is_openrouter {
            SessionAffinityFormat::OpenRouter
        } else {
            SessionAffinityFormat::OpenAi
        }),
        thinking_level_map: BTreeMap::new(),
    }
}

/// Detect heuristic defaults for OpenAI Responses endpoints.
pub fn detect_openai_responses_compat(profile: &ProviderProfile) -> ResolvedOpenAiResponsesCompat {
    let is_openrouter = profile
        .endpoint_origin
        .to_ascii_lowercase()
        .contains("openrouter.ai");
    ResolvedOpenAiResponsesCompat {
        supports_developer_role: CompatSetting::heuristic(true),
        supports_mid_convo_system_messages: CompatSetting::heuristic(false),
        supports_max_output_tokens: CompatSetting::heuristic(true),
        supports_long_cache_retention: CompatSetting::heuristic(true),
        supports_strict_mode: CompatSetting::heuristic(false),
        supports_explicit_prompt_cache_mode: CompatSetting::heuristic(false),
        session_affinity_format: CompatSetting::heuristic(if is_openrouter {
            SessionAffinityFormat::OpenRouter
        } else {
            SessionAffinityFormat::OpenAi
        }),
    }
}

/// Detect defaults for Anthropic Messages endpoints, honoring the bound
/// Anthropic API version (`2026-10-21` forbids `temperature`, `top_p`, `top_k`).
pub fn detect_anthropic_messages_compat(
    profile: &ProviderProfile,
) -> ResolvedAnthropicMessagesCompat {
    let api_version = profile
        .api_version
        .as_deref()
        .unwrap_or(crate::anthropic_rules::ANTHROPIC_API_VERSION);
    let rules = crate::anthropic_rules::AnthropicRuleSet::for_api_version(api_version);
    let is_openrouter = profile
        .endpoint_origin
        .to_ascii_lowercase()
        .contains("openrouter.ai");

    // Sampling prohibition comes from the pinned API version contract, not an
    // arbitrary guess, so it is `Declared` when forbidden by the bound version.
    let supports_temperature = if rules.sampling_forbidden || profile.sampling.forbids("temperature")
    {
        CompatSetting::declared(false)
    } else {
        CompatSetting::heuristic(true)
    };

    ResolvedAnthropicMessagesCompat {
        supports_eager_tool_input_streaming: CompatSetting::heuristic(true),
        supports_long_cache_retention: CompatSetting::heuristic(true),
        send_session_affinity_headers: CompatSetting::heuristic(is_openrouter),
        supports_cache_control_on_tools: CompatSetting::heuristic(true),
        supports_temperature,
        force_adaptive_thinking: CompatSetting::heuristic(false),
        allow_empty_signature: CompatSetting::heuristic(false),
        supports_strict_tools: CompatSetting::heuristic(false),
        supports_mid_convo_system_messages: CompatSetting::heuristic(false),
    }
}

/// Detect heuristic defaults for Google Generative AI endpoints.
pub fn detect_google_generative_ai_compat(
    _profile: &ProviderProfile,
) -> ResolvedGoogleGenerativeAiCompat {
    ResolvedGoogleGenerativeAiCompat {
        supports_thinking_config: CompatSetting::heuristic(true),
        supports_system_instruction: CompatSetting::heuristic(true),
        supports_cached_content: CompatSetting::heuristic(false),
    }
}

/// Resolve the full compatibility profile for one [`ProviderProfile`], layering
/// explicit [`CompatProvenance::Declared`] overrides on top of
/// [`CompatProvenance::HeuristicDefault`] detection.
pub fn resolve_provider_compat(profile: &ProviderProfile) -> ResolvedProviderCompat {
    let protocol = ApiProtocol::from_profile(profile);
    match protocol {
        ApiProtocol::OpenAiCompletions => {
            let detected = detect_openai_completions_compat(profile);
            let resolved = match profile.compat.as_deref() {
                Some(ProviderCompat::OpenAiCompletions(overrides)) => {
                    detected.with_declared(overrides)
                }
                _ => detected,
            };
            ResolvedProviderCompat::OpenAiCompletions(resolved)
        }
        ApiProtocol::OpenAiResponses => {
            let detected = detect_openai_responses_compat(profile);
            let resolved = match profile.compat.as_deref() {
                Some(ProviderCompat::OpenAiResponses(overrides)) => {
                    detected.with_declared(overrides)
                }
                _ => detected,
            };
            ResolvedProviderCompat::OpenAiResponses(resolved)
        }
        ApiProtocol::AnthropicMessages => {
            let detected = detect_anthropic_messages_compat(profile);
            let resolved = match profile.compat.as_deref() {
                Some(ProviderCompat::AnthropicMessages(overrides)) => {
                    detected.with_declared(overrides)
                }
                _ => detected,
            };
            ResolvedProviderCompat::AnthropicMessages(resolved)
        }
        ApiProtocol::GoogleGenerativeAi => {
            let detected = detect_google_generative_ai_compat(profile);
            let resolved = match profile.compat.as_deref() {
                Some(ProviderCompat::GoogleGenerativeAi(overrides)) => {
                    detected.with_declared(overrides)
                }
                _ => detected,
            };
            ResolvedProviderCompat::GoogleGenerativeAi(resolved)
        }
    }
}
