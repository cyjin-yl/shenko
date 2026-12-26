// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! DSH 的工具通知和对应的最小授权。策略本身的短通知见 policy::render_decision_notice。
use crate::{
    DecisionOutput, NodeKind, Preset,
    fold::{FoldGrant, FoldGroup, GrantedGroup, MAX_FOLD_CHANGES, minimum_saving},
    presets::FIDELITY_CONTRACT,
    round,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoticeOptions {
    pub usable_window: u64,
    pub pressure: u64,
    pub min_checkpoint_tokens: u64,
    pub preset: Preset,
    pub fidelity_contract: bool,
    pub ptc_only: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldNotice {
    pub text: String,
    pub grant: FoldGrant,
}

struct Entry<'a> {
    groups: &'a [FoldGroup],
    tokens: u64,
}
impl Entry<'_> {
    fn label(&self) -> String {
        let first = &self.groups[0];
        let mut ids = first.node.id.clone();
        if self.groups.len() > 1 {
            ids.push_str("..");
            ids.push_str(&self.groups[self.groups.len() - 1].node.id);
        }
        let kind = if first.node.kind == NodeKind::Summary {
            "summary"
        } else {
            "work"
        };
        let title: String = first
            .title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace(['<', '>'], "")
            .trim()
            .chars()
            .take(48)
            .collect();
        let extra = if title.is_empty() {
            String::new()
        } else {
            format!(": {title}")
        };
        format!("{ids} ({} tokens, {kind}{extra})", self.tokens)
    }
}

fn render(shown: &[Entry<'_>], d: &DecisionOutput, options: &NoticeOptions) -> String {
    let entries = shown
        .iter()
        .map(Entry::label)
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = vec![format!("<live_compact_notice>Completed ranges: {entries}.")];
    if d.urgent {
        let headroom = round(options.usable_window.saturating_sub(options.pressure) as f64 / 1000.);
        lines.push(format!(
            "Low headroom (~{headroom}K before limit). Fold now."
        ));
    }
    if d.fold_only_authorized {
        lines.push(if shown.iter().any(|r| r.groups.len() > 1 && r.groups[0].node.kind == NodeKind::Summary) {
            "Merge adjacent summaries within a listed xA..xB range into one current-state summary."
        } else { "Condense verbose listed summary entries (x*) individually; do not merge separate entries across user turns." }.into());
    } else if !d.urgent {
        let total = shown.iter().map(|r| r.tokens as f64).sum::<f64>();
        let target = round(d.removable_tokens.min(total) / 1000.).max(1.);
        lines.push(format!(
            "Aim to save ~{target}K net; skip if finishing soon or too little is obsolete."
        ));
    }
    lines.push(format!(
        "Protected tail: {}.",
        d.protected_tail_start_id
            .as_deref()
            .unwrap_or("latest request and recent tools")
    ));
    lines.push(format!("Submit 1–{MAX_FOLD_CHANGES} changes in one call."));
    lines.push(if options.ptc_only {
        "Call run_code alone with only await tools.live_compact_context({action:'fold',changes:[{start_id,end_id,text}]}). Use tools.live_compact_context({action:'find',queries:[...]}) to inspect groups."
    } else {"Call live_compact_context alone with action='fold', changes=[{start_id,end_id?,text}]. Use find to inspect groups."}.into());
    lines.push(r#"r=work; x=summary. Each listed entry is a separate surface block. For A..B pass {"start_id":"A","end_id":"B"}. For a single ID omit end_id. Never span across entries or user/protected turns. Select multiple entries in listed order without skipping an intervening listed entry of the same kind. Use text:null to delete an obsolete entry. To reconcile non-adjacent summaries, delete the earlier entry and put the reconciled text in the later entry in the same call."#.into());
    if options.preset == Preset::Experimental {
        lines.push("For one summary only: correction:true appends a factual correction at the tail and preserves the original; override:true explicitly permits a non-shrinking in-place rewrite. Use only one mode per change.".into());
    }
    lines.push(
        if options.fidelity_contract {
            FIDELITY_CONTRACT
        } else {
            "Preserve constraints, decisions, evidence, failures and next actions."
        }
        .into(),
    );
    lines.join("\n") + "</live_compact_notice>"
}

/// 先合并相邻同类组再估价，最后一项与上游一样即使超出预算也保留。
pub fn render_fold_notice(
    controller: &mut crate::PolicyController,
    d: &DecisionOutput,
    groups: &[FoldGroup],
    options: &NoticeOptions,
    estimate: impl Fn(&str) -> usize,
) -> Option<FoldNotice> {
    if !d.should_notify {
        return None;
    }
    let allowed: HashSet<_> = d.authorized_ids.iter().collect();
    let eligible = |g: &FoldGroup| {
        g.node.complete
            && allowed.contains(&g.node.id)
            && (g.node.kind == NodeKind::Summary
                || (!d.fold_only_authorized && g.node.kind == NodeKind::Work))
    };
    let mut shown = groups
        .chunk_by(|a, b| eligible(a) && eligible(b) && a.node.kind == b.node.kind)
        .filter(|g| eligible(&g[0]))
        .filter_map(|groups| {
            let tokens = groups
                .iter()
                .fold(0u64, |sum, g| sum.saturating_add(g.node.tokens));
            (tokens.saturating_sub(options.min_checkpoint_tokens) >= minimum_saving(tokens))
                .then_some(Entry { groups, tokens })
        })
        .take(MAX_FOLD_CHANGES)
        .collect::<Vec<_>>();
    if shown.is_empty() {
        return None;
    }
    let mut text = render(&shown, d, options);
    while shown.len() > 1 && estimate(&text) > 800 {
        shown.pop();
        text = render(&shown, d, options);
    }
    let entries = shown
        .iter()
        .map(|entry| {
            entry
                .groups
                .iter()
                .map(|g| GrantedGroup {
                    id: g.node.id.clone(),
                    seqs: g.seqs.clone(),
                })
                .collect()
        })
        .collect();
    let grant = FoldGrant {
        entries,
        fold_only_authorized: d.fold_only_authorized,
    };
    controller.on_notice_rendered(d, &grant);
    Some(FoldNotice { text, grant })
}
