//! 工具身份由封存目录决定。相似性只影响候选展示顺序。
use shenko_types::tool::{OfferedTool, ToolExecutor, resolve_tool, tool_slug};
use std::fmt;

pub(crate) struct LookupError<'a> {
    name: String,
    ambiguous: bool,
    candidates: Vec<&'a OfferedTool>,
}

type ToolLookupResult<'a> = Result<&'a OfferedTool, LookupError<'a>>;

impl fmt::Display for LookupError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ambiguous {
            write!(f, "工具名 {} 匹配多个实现，未执行。", self.name)?;
        } else {
            write!(f, "本次请求没有名为 {} 的工具。", self.name)?;
        }
        if !self.candidates.is_empty() {
            write!(f, "本步可用工具的精确名称：")?;
            for (i, tool) in self.candidates.iter().enumerate() {
                if i != 0 { write!(f, "、")?; }
                write!(f, "{}", tool.name)?;
                if let ToolExecutor::Native { kind, .. } = &tool.executor { write!(f, "（{kind}）")?; }
            }
        }
        Ok(())
    }
}

pub(crate) fn resolve_offered_tool<'a>(offered: &'a [OfferedTool], name: &str) -> ToolLookupResult<'a> {
    resolve_tool(offered, name).map_err(|mut candidates| {
        let ambiguous = !candidates.is_empty();
        if !ambiguous {
            let query = tool_slug(name.strip_prefix("task_").unwrap_or(name));
            let words: Vec<_> = query.split('_').filter(|s| s.len() > 1).take(6).collect();
            candidates.extend(offered);
            candidates.sort_by_cached_key(|tool| {
                let (slug, delegate) = match &tool.executor {
                    ToolExecutor::Native { kind, .. } => (tool_slug(kind), kind == crate::model_child::MODEL_CHILD_KIND),
                    _ => (tool.name.clone(), false),
                };
                let common = slug.split('_').filter(|s| words.contains(s)).count();
                std::cmp::Reverse((query.starts_with(&slug), common, delegate, name.split_once('_').is_some_and(|(prefix, _)| tool.name.starts_with(prefix))))
            });
            candidates.truncate(5);
        }
        LookupError { name: name.chars().take(128).collect(), ambiguous, candidates }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::{ids::EntityId, object::Digest, task::ImplementationRef, tool::provider_tool_name};

    #[test]
    fn only_unambiguous_native_names_resolve_inside_the_sealed_set() {
        let native = |kind: &str, version| OfferedTool {
            name: provider_tool_name("task", kind, version), description: String::new(),
            parameters: serde_json::json!({}), executor: ToolExecutor::Native {
                kind: kind.into(), definition_version: version, implementation: ImplementationRef {
                    plugin_id: EntityId::new(), artifact_digest: Digest::blake3(b"test"), registry_revision: 1,
                },
            },
        };
        let tools = [native("topic.note", 1), native("topic.note", 2), native("topic_note", 1)];
        for alias in ["topic.note", "topic_note", "topic_note_1", &tools[0].name[5..]] {
            assert!(std::ptr::eq(resolve_offered_tool(&tools[..1], alias).ok().unwrap(), &tools[0]));
        }
        for alias in ["topic.note", "topic_note", "topic_note_1", "task_topic_note_1_deadbeef00", "elsewhere"] {
            let error = resolve_offered_tool(&tools, alias).unwrap_err().to_string();
            assert!(error.contains(&tools[0].name) && error.contains("（topic.note）"));
        }
        assert_eq!(resolve_offered_tool(&tools, &tools[2].name).ok(), Some(&tools[2]));
        let decoded = crate::model_child_calls::decode(&[shenko_types::output::ProviderToolCall {
            id: "original".into(), name: "topic.note".into(), arguments: "{}".into(),
        }], &tools[..1], "step");
        assert_eq!(decoded.calls[0].name, "topic.note");
        assert_eq!(decoded.tool_calls[0].kind, "topic.note");
        assert_eq!(decoded.tool_calls[0].definition_version, 1);
        assert!(resolve_offered_tool(&[], &tools[0].name).is_err());
    }
}
