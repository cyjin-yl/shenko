// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! 纯计划校验。宿主在提交前应以当前 surface 重新校验，并核对调用身份和代际。
use crate::{Compaction, CompactionKind, Decision, DecisionOutput, Node, NodeKind, Pool, Preset};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

pub const MAX_FOLD_CHANGES: usize = 8;
const JS_MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub fn minimum_saving(tokens: u64) -> u64 {
    256.max((tokens as f64 * 0.01).ceil() as u64)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldReject {
    pub reason: String,
}
impl FoldReject {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}
impl fmt::Display for FoldReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}
impl std::error::Error for FoldReject {}

// 要求显式传 text，避免把缺失字段默认为删除。布尔开关允许省略，显式 null 无效。
fn required_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)
}
fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoldChange {
    pub start_id: String,
    pub end_id: Option<String>,
    #[serde(deserialize_with = "required_text")]
    pub text: Option<String>,
    #[serde(
        default,
        rename = "override",
        deserialize_with = "flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub override_summary: Option<bool>,
    #[serde(
        default,
        deserialize_with = "flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub correction: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldGroup {
    pub node: Node,
    pub seqs: Vec<u64>,
    /// 宿主从首条消息提取的标题。
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FoldGrant {
    /// 只包含通知实际列出的组。排序取当前 surface 的顺序，数字后缀可能乱序。
    pub authorized_ids: BTreeMap<String, Vec<u64>>,
    pub fold_only_authorized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoUpdate {
    pub surface_index: usize,
    pub open: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldValidationInput {
    pub preset: Preset,
    pub grant: FoldGrant,
    pub changes: Vec<FoldChange>,
    /// 按 surface 顺序提供全部组，包括未授权项。
    pub groups: Vec<FoldGroup>,
    pub surface_seqs: Vec<u64>,
    pub balanced_before: Vec<bool>,
    pub balanced_after: Vec<bool>,
    pub outer_seq: u64,
    /// 宿主逐项度量最终检查点，含目录、转移链接和纯删除标记。
    pub retained_tokens: Vec<u64>,
    /// 宿主按最新在前提供可见的待办更新。
    pub todo_updates: Vec<TodoUpdate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedFoldPlan {
    pub start_id: String,
    pub end_id: String,
    pub seqs: Vec<u64>,
    pub text: Option<String>,
    pub observation: Compaction,
    pub override_summary: bool,
}

fn valid_id(s: &str) -> bool {
    s.len() >= 7
        && matches!(s.as_bytes()[0], b'r' | b'x')
        && s.as_bytes()[1..].iter().all(u8::is_ascii_digit)
}

pub fn expand_span_shorthand<'a>(
    start: &'a str,
    end: Option<&'a str>,
) -> Result<(&'a str, &'a str), FoldReject> {
    let (first, last) = if let Some(last) = end.filter(|s| !s.is_empty()) {
        (start, last)
    } else {
        start.split_once("..").unwrap_or((start, start))
    };
    for id in [first, last] {
        if !valid_id(id) {
            return Err(FoldReject::new(format!(
                "Invalid fold ID {id:?}. Use r or x followed by at least six digits"
            )));
        }
    }
    Ok((first, last))
}

fn sequence_error(allowed: &[&str], requested: &[&str], kind: &str) -> Option<String> {
    let order: HashMap<_, _> = allowed.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let mut indices = Vec::new();
    for id in requested {
        let Some(&index) = order.get(id) else {
            return Some(format!("Protected or unlisted {kind} group {id}"));
        };
        indices.push(index);
    }
    indices.sort_unstable();
    for pair in indices.windows(2) {
        let prev = pair[0];
        if pair[1] == prev {
            return Some(format!("Duplicate {kind} group: {}", allowed[prev]));
        }
        if pair[1] != prev + 1 {
            return Some(format!(
                "Invalid non-contiguous fold boundary: {kind} skips {} after {}",
                allowed[prev + 1],
                allowed[prev]
            ));
        }
    }
    None
}

fn boundary(summaries: &[&str], work: &[&str], requested: &[&str]) -> Option<String> {
    if requested.is_empty() || (summaries.is_empty() && work.is_empty()) {
        return Some("No authorized fold range".into());
    }
    let (sum, raw): (Vec<_>, Vec<_>) = requested
        .iter()
        .copied()
        .partition(|id| id.starts_with('x'));
    sequence_error(summaries, &sum, "summary").or_else(|| sequence_error(work, &raw, "work"))
}

pub fn deletion_boundary_error(decision: &DecisionOutput, requested: &[String]) -> Option<String> {
    let authorized: HashSet<_> = decision.authorized_ids.iter().collect();
    if let Some(id) = requested.iter().find(|id| !authorized.contains(id)) {
        return Some(format!("Protected or unlisted fold range {id}"));
    }
    let summaries = decision
        .authorized_summary_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let work = if decision.mode == Decision::Fold || decision.fold_only_authorized {
        Vec::new()
    } else {
        decision
            .authorized_work_ids
            .iter()
            .map(String::as_str)
            .collect()
    };
    boundary(
        &summaries,
        &work,
        &requested.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}
pub fn validate_deletion_boundary(decision: &DecisionOutput, requested: &[String]) -> bool {
    deletion_boundary_error(decision, requested).is_none()
}

fn check_text(change: &FoldChange) -> Result<Option<String>, FoldReject> {
    let Some(text) = &change.text else {
        return Ok(None);
    };
    let reason = if text.trim().is_empty() {
        "must be non-empty text or null for deletion"
    } else if text.encode_utf16().count() > 32000 {
        "exceeds 32000 characters"
    } else if text.contains("<penro_directory") || text.contains("</penro_directory") {
        "must omit penro_directory tags"
    } else {
        return Ok(Some(text.trim().to_owned()));
    };
    Err(FoldReject::new(format!(
        "Fold summary {} {reason}",
        change.start_id
    )))
}

fn check_surface(
    input: &FoldValidationInput,
    seqs: &[u64],
    label: &str,
) -> Result<std::ops::Range<usize>, FoldReject> {
    let at = seqs
        .first()
        .and_then(|start| input.surface_seqs.iter().position(|s| s == start))
        .ok_or_else(|| FoldReject::new(format!("{label} missing from surface")))?;
    let end = at.saturating_add(seqs.len());
    if input.surface_seqs.get(at..end) != Some(seqs) {
        return Err(FoldReject::new(format!(
            "{label} is not contiguous on the current surface"
        )));
    }
    if input.balanced_before.get(at) != Some(&true)
        || input.balanced_after.get(end - 1) != Some(&true)
    {
        return Err(FoldReject::new(format!(
            "{label} crosses an unpaired tool call at surface indices {at}..{}",
            end - 1
        )));
    }
    Ok(at..end)
}

fn revives_todo(updates: &[TodoUpdate], removed: impl Fn(usize) -> bool) -> bool {
    let Some(latest) = updates.first() else {
        return false;
    };
    removed(latest.surface_index)
        && (latest.open
            || updates
                .iter()
                .find(|u| !removed(u.surface_index))
                .is_some_and(|u| u.open))
}

fn check_saving(plans: &[&ValidatedFoldPlan]) -> Result<(), FoldReject> {
    let removed: u64 = plans.iter().map(|p| p.observation.removed_tokens).sum();
    let retained: u64 = plans.iter().map(|p| p.observation.summary_tokens).sum();
    let minimum = minimum_saving(removed);
    if removed.saturating_sub(retained) < minimum {
        let spans = plans
            .iter()
            .map(|p| format!("{}..{}", p.start_id, p.end_id))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(FoldReject::new(format!(
            "Insufficient net saving for {spans}: removed {removed}, retained {retained}, minimumSaving {minimum}"
        )));
    }
    Ok(())
}

fn validate_savings(plans: &[ValidatedFoldPlan], preset: Preset) -> Result<(), FoldReject> {
    let primary = plans.iter().position(|p| p.text.is_some());
    let mut transfer = Vec::new();
    if preset != Preset::PaperV1
        && let Some(first) = primary
    {
        let selected: Vec<_> = plans
            .iter()
            .enumerate()
            .filter(|(i, p)| *i == first || p.text.is_none())
            .map(|(_, p)| p)
            .collect();
        if selected.len() > 1
            && selected
                .iter()
                .all(|p| p.observation.pool == Some(Pool::Fold))
        {
            // 组内的非缩减重写也必须由同组删除实际抵偿。
            check_saving(&selected)?;
            transfer = selected;
        }
    }
    for plan in plans {
        if !plan.override_summary && !transfer.contains(&plan) {
            check_saving(&[plan])?;
        }
    }
    Ok(())
}

/// 只返回可整体应用的计划。失败时不消费授权，不写入任何存储。
pub fn validate_fold_changes(
    input: &FoldValidationInput,
) -> Result<Vec<ValidatedFoldPlan>, FoldReject> {
    let count = input.changes.len();
    if !(1..=MAX_FOLD_CHANGES).contains(&count) {
        return Err(FoldReject::new(format!(
            "Expected 1–8 changes, got {count}"
        )));
    }
    if input.retained_tokens.len() != count {
        return Err(FoldReject::new(
            "Expected a measured checkpoint cost for every change",
        ));
    }
    let mut order = HashMap::new();
    let mut work = Vec::new();
    let mut summaries = Vec::new();
    let mut last_user = None;
    for (i, g) in input.groups.iter().enumerate() {
        let id = g.node.id.as_str();
        if g.node.kind == NodeKind::User {
            last_user = Some(i);
        }
        if !matches!(g.node.kind, NodeKind::Summary | NodeKind::Work) {
            continue;
        }
        if order.insert(id, i).is_some() {
            return Err(FoldReject::new(format!(
                "Ambiguous duplicate surface ID {id}"
            )));
        }
        if input.grant.authorized_ids.contains_key(id) {
            if g.node.kind == NodeKind::Summary {
                summaries.push(id);
            } else {
                work.push(id);
            }
        }
    }
    // 若通知中的中间项已消失，不能把原来不相邻的两项视作连续。
    if let Some(id) = input
        .grant
        .authorized_ids
        .keys()
        .find(|id| !order.contains_key(id.as_str()))
    {
        return Err(FoldReject::new(format!(
            "Stale grant: listed group {id} is missing from the current surface"
        )));
    }
    let mut used = HashMap::new();
    let mut removed = HashSet::new();
    let mut plans = Vec::with_capacity(count);
    for (change, &retained) in input.changes.iter().zip(&input.retained_tokens) {
        let (first, last) = expand_span_shorthand(&change.start_id, change.end_id.as_deref())?;
        let label = format!("{first}..{last}");
        let lookup = |id: &str| {
            order.get(id).copied().ok_or_else(|| {
                FoldReject::new(format!(
                    "Unknown fold ID {id}. Use IDs from the current notice"
                ))
            })
        };
        let (i, j) = (lookup(first)?, lookup(last)?);
        if j < i {
            return Err(FoldReject::new(format!(
                "Fold end_id {last} precedes start_id {first}. Use the listed order"
            )));
        }
        let text = check_text(change)?;
        let span = &input.groups[i..=j];
        let override_summary = change.override_summary == Some(true);
        if input.preset != Preset::Experimental
            && (change.correction.is_some() || change.override_summary.is_some())
        {
            return Err(FoldReject::new(format!(
                "{label} requires experimental preset for correction or override"
            )));
        }
        if change.correction == Some(true)
            || (override_summary
                && (span.len() != 1 || span[0].node.kind != NodeKind::Summary || text.is_none()))
        {
            return Err(FoldReject::new(format!(
                "{label}: override requires a single summary rewrite. Append corrections separately"
            )));
        }
        let mut seqs = Vec::new();
        let mut gross = 0u64;
        let mut summary = 0u64;
        let mut summary_count = 0;
        for group in span {
            let node = &group.node;
            let id = node.id.as_str();
            if let Some(other) = used.insert(id, label.clone()) {
                return Err(FoldReject::new(format!(
                    "Overlapping ranges {other} and {label} both use {id}"
                )));
            }
            let Some(granted) = input.grant.authorized_ids.get(id) else {
                return Err(FoldReject::new(format!(
                    "{label} crosses unlisted group {id}. Submit separate changes for separate listed entries"
                )));
            };
            if input.grant.fold_only_authorized && node.kind != NodeKind::Summary {
                return Err(FoldReject::new(format!(
                    "Summary-only grant excludes work group {id} in {label}"
                )));
            }
            if !valid_id(id)
                || !matches!(
                    (node.kind, id.as_bytes()[0]),
                    (NodeKind::Summary, b'x') | (NodeKind::Work, b'r')
                )
                || !node.complete
                || group.seqs.is_empty()
                || granted != &group.seqs
                || group.seqs.iter().any(|s| *s >= input.outer_seq)
            {
                return Err(FoldReject::new(format!(
                    "Protected, incomplete or stale group {id} in {label}"
                )));
            }
            seqs.extend_from_slice(&group.seqs);
            gross = gross.saturating_add(node.tokens);
            if node.kind == NodeKind::Summary {
                summary = summary.saturating_add(node.tokens);
                summary_count += 1;
            }
        }
        let range = check_surface(input, &seqs, &label)?;
        if revives_todo(&input.todo_updates, |at| range.contains(&at)) {
            return Err(FoldReject::new(format!(
                "{label} would remove or revive an open todo list"
            )));
        }
        for at in range {
            if !removed.insert(at) {
                return Err(FoldReject::new(format!(
                    "{label} overlaps a previous surface span at {at}"
                )));
            }
        }
        if retained == 0 || retained > JS_MAX_SAFE_INTEGER || gross > JS_MAX_SAFE_INTEGER {
            return Err(FoldReject::new(format!(
                "Invalid measured token counts for {label}: removed {gross}, retained {retained}"
            )));
        }
        let kind = if text.is_none() {
            CompactionKind::Delete
        } else if summary > 0 {
            CompactionKind::Fold
        } else {
            CompactionKind::Append
        };
        let pool = if summary_count == span.len() {
            Pool::Fold
        } else if last_user.is_none_or(|user| i > user) {
            Pool::Active
        } else {
            Pool::Done
        };
        let observation = Compaction {
            kind,
            pool: Some(pool),
            removed_tokens: gross,
            summary_tokens: retained,
            removed_summary_tokens: Some(summary),
            removed_summary_count: summary_count,
            compaction_output_tokens: None,
        };
        plans.push(ValidatedFoldPlan {
            start_id: first.into(),
            end_id: last.into(),
            seqs,
            text,
            observation,
            override_summary,
        });
    }
    if count > 1 && revives_todo(&input.todo_updates, |at| removed.contains(&at)) {
        return Err(FoldReject::new(
            "Combined fold would remove or revive an open todo list",
        ));
    }
    validate_savings(&plans, input.preset)?;
    if let Some(error) = boundary(&summaries, &work, &used.keys().copied().collect::<Vec<_>>()) {
        return Err(FoldReject::new(error));
    }
    Ok(plans)
}
