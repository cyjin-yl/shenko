// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! 纯计划校验。宿主在提交前应以当前 surface 重新校验，并核对调用身份和代际。
use crate::{Compaction, CompactionKind, Decision, DecisionOutput, Node, NodeKind, Pool, Preset};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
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
pub struct GrantedGroup {
    pub id: String,
    pub seqs: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FoldGrant {
    /// 外层是展示顺序，每个内层序列是不可拆分的一个通知条目。
    pub entries: Vec<Vec<GrantedGroup>>,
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

/// 宿主按 plans 写入，整体提交后才用 observations 更新控制器。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedFold {
    pub plans: Vec<ValidatedFoldPlan>,
    pub observations: Vec<Compaction>,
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
    for pair in indices.windows(2) {
        let prev = pair[0];
        if pair[1] == prev {
            return Some(format!("Duplicate {kind} group: {}", allowed[prev]));
        }
        if pair[1] < prev {
            return Some(format!("Use the listed order for {kind} groups"));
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
    let mut ordered = decision.authorized_ids.iter();
    for id in requested {
        if !ordered.any(|allowed| allowed == id) {
            return Some(format!(
                "Protected, unlisted or out-of-order fold range {id}"
            ));
        }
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

fn check_saving(plans: &[&ValidatedFoldPlan]) -> Result<(u64, u64), FoldReject> {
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
    Ok((removed, retained))
}

fn validate_savings(
    plans: &[ValidatedFoldPlan],
    preset: Preset,
) -> Result<Vec<Compaction>, FoldReject> {
    let mut observations = Vec::new();
    let mut pending = Vec::new();
    for plan in plans {
        if preset != Preset::PaperV1 && plan.observation.pool == Some(Pool::Fold) {
            // 先删除的摘要转移到下一个重写的摘要。工作条目不参与抵偿或反馈。
            if plan.text.is_none() {
                pending.push(plan);
                continue;
            }
            if !pending.is_empty() {
                pending.push(plan);
                let (removed, retained) = check_saving(&pending)?;
                let mut group = plan.observation.clone();
                group.removed_tokens = removed;
                group.removed_summary_tokens = Some(group.removed_tokens);
                group.removed_summary_count = pending
                    .iter()
                    .map(|p| p.observation.removed_summary_count)
                    .sum();
                group.summary_tokens = retained;
                observations.push(group);
                pending.clear();
                continue;
            }
        }
        if !plan.override_summary {
            check_saving(&[plan])?;
        }
        observations.push(plan.observation.clone());
    }
    for deletion in pending {
        check_saving(&[deletion])?;
        observations.push(deletion.observation.clone());
    }
    Ok(observations)
}

/// 只返回可整体应用的计划。失败时不消费授权，不写入任何存储。
pub fn validate_fold_changes(input: &FoldValidationInput) -> Result<ValidatedFold, FoldReject> {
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
    }
    // 授权顺序来自已展示的通知。当前 surface 只能验证它，不能重新定义它。
    let mut listed = HashMap::new();
    let mut previous = None;
    for (index, entry) in input.grant.entries.iter().enumerate() {
        for group in entry {
            let id = group.id.as_str();
            let Some(&at) = order.get(id) else {
                return Err(FoldReject::new(format!(
                    "Stale grant: listed group {id} is missing from the current surface"
                )));
            };
            if previous.is_some_and(|prev| prev >= at) {
                return Err(FoldReject::new(format!(
                    "Stale grant: listed order changed at {id}"
                )));
            }
            listed.insert(id, index);
            previous = Some(at);
        }
    }
    let mut previous_entry = None;
    let mut last_by_kind = HashMap::new();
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
        let Some(&index) = listed.get(first) else {
            return Err(FoldReject::new(format!(
                "{label} crosses unlisted group {first}"
            )));
        };
        let entry = &input.grant.entries[index];
        if !span
            .iter()
            .map(|g| &g.node.id)
            .eq(entry.iter().map(|g| &g.id))
        {
            return Err(FoldReject::new(format!(
                "{label} must match one entire listed entry"
            )));
        }
        if previous_entry == Some(index) {
            return Err(FoldReject::new(format!("Overlapping ranges at {label}")));
        }
        if previous_entry.is_some_and(|prev| prev > index) {
            return Err(FoldReject::new(format!("Use the listed order at {label}")));
        }
        previous_entry = Some(index);
        let prefix = first.as_bytes()[0];
        if let Some(prev) = last_by_kind.insert(prefix, index)
            && let Some(skipped) = input.grant.entries[prev + 1..index]
                .iter()
                .filter_map(|e| e.first())
                .find(|g| g.id.as_bytes().first() == Some(&prefix))
        {
            return Err(FoldReject::new(format!("{label} skips {}", skipped.id)));
        }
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
        for (group, granted) in span.iter().zip(entry) {
            let node = &group.node;
            let id = node.id.as_str();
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
                || node.kind != span[0].node.kind
                || granted.seqs != group.seqs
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
    let observations = validate_savings(&plans, input.preset)?;
    Ok(ValidatedFold {
        plans,
        observations,
    })
}
