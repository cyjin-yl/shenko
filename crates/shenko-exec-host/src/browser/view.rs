//! The browser result a model reads.
//!
//! A model child is shown a bounded part of a tool result, so a result is
//! built to fit it: identity, address, title, receipts and text are kept,
//! page targets fill the space that is left, and every cut is stated. The
//! whole observation is the raw evidence of the operation.
use serde_json::{Map, Value, json};

use super::protocol::PageTarget;
use super::{ActionReport, Observation, SessionFacts, TabFacts};

/// Below the 16 KiB of a tool result shown to a model child.
pub(super) const RESULT_BYTES: usize = 15 * 1024;

/// The longest prefix of `text` whose JSON encoding fits `limit` bytes.
fn fitting(text: &str, limit: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += match character {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            control if control < ' ' => 6,
            other => other.len_utf8(),
        };
        if used > limit {
            return &text[..index];
        }
    }
    text
}

/// `text` cut to `limit` encoded bytes, with the cut stated.
pub(super) fn clip(text: &str, limit: usize) -> String {
    match fitting(text, limit) {
        whole if whole.len() == text.len() => text.into(),
        part => format!("{part}…[cut, {} characters in all]", text.chars().count()),
    }
}

fn encoded(value: &Value) -> usize {
    value.to_string().len()
}

/// A field of `target` that carries nothing is left out.
fn target_row(target: &PageTarget) -> Value {
    let mut row = json!({"role": target.role, "name": clip(&target.name, 160), "selector": clip(&target.selector, 300)});
    if let Some(href) = &target.href {
        row["href"] = json!(clip(href, 300));
    }
    if let Some(input_type) = &target.input_type {
        row["type"] = json!(input_type);
    }
    if let Some(length) = target.value_len {
        row["value_len"] = json!(length);
    }
    if !target.visible {
        row["hidden"] = json!(true);
    }
    if let Some([x, y, w, h]) = target.rect {
        row["rect"] = json!({
            "x": x.round() as i64,
            "y": y.round() as i64,
            "w": w.round() as i64,
            "h": h.round() as i64,
        });
    }
    row
}

/// One page within `limit` bytes, its text from character `offset` on. A
/// later part of the text comes without the targets.
pub(super) fn page(observation: &Observation, offset: usize, limit: usize) -> Map<String, Value> {
    let total = observation.text.chars().count();
    let start = observation.text.char_indices().nth(offset).map_or(observation.text.len(), |(index, _)| index);
    let rest = &observation.text[start..];
    let is_button = |target: &&PageTarget| matches!(target.input_type.as_deref(), Some("submit" | "button"));
    let mut targets: Vec<&PageTarget> = observation
        .inputs
        .iter()
        .filter(|target| !is_button(target))
        .chain(&observation.buttons)
        .chain(&observation.links)
        .collect();
    targets.sort_by_key(|target| !target.visible);
    let mut view = json!({
        "observation_id": observation.observation_id,
        "session_id": observation.session_id,
        "tab_id": observation.tab_id,
        "url": clip(&observation.url, 1000),
        "title": clip(&observation.title, 200),
        "ready_state": observation.ready_state,
        "viewport": {
            "width": observation.viewport.width,
            "height": observation.viewport.height,
        },
        "text": "",
        "text_offset": offset.min(total),
        "text_total": total,
        "text_next_offset": null,
        "usable_targets": [],
        "usable_targets_total": targets.len(),
    });
    if observation.text_truncated {
        view["text_note"] = json!("the page is longer than one observation holds; text_total counts the part that was read");
    }
    for (key, value) in [
        ("screenshot_digest", &observation.screenshot_digest),
        ("sandbox_path", &observation.screenshot_sandbox_path),
        ("screenshot_note", &observation.screenshot_note),
    ] {
        if let Some(value) = value {
            view[key] = json!(clip(value, 300));
        }
    }
    if let Some(object) = &observation.screenshot_object
        && let Ok(serialized) = serde_json::to_value(object)
    {
        view["images"] = json!([serialized]);
    }
    if !observation.notices.is_empty() {
        view["notices"] = json!(clip(&observation.notices.join("; "), 1000));
    }
    if let Some(nodes) = &observation.ax_nodes {
        let mut room = limit / 4;
        let shown: Vec<Value> = nodes
            .iter()
            .filter(|node| !node.name.trim().is_empty() || node.value.is_some())
            .map(|node| json!({"role": node.role, "name": clip(&node.name, 160), "value": node.value.as_deref().map(|value| clip(value, 160))}))
            .take_while(|row| take(&mut room, encoded(row) + 1))
            .collect();
        view["ax_nodes_total"] = json!(nodes.len());
        view["ax_nodes"] = json!(shown);
    } else if observation.ax_requested {
        view["ax_note"] = json!(observation.ax_note);
    }
    // The numbers written below replace shorter placeholders.
    let mut room = limit.saturating_sub(encoded(&view) + 32);
    let rows: Vec<Value> = if offset == 0 { targets.into_iter().map(target_row).collect() } else { vec![] };
    let wanted: usize = rows.iter().map(|row| encoded(row) + 1).sum();
    let text = fitting(rest, room - wanted.min(room / 3));
    room -= encoded(&json!(text)) - 2;
    if text.len() < rest.len() {
        view["text_next_offset"] = json!(offset + text.chars().count());
    }
    view["text"] = json!(text);
    view["usable_targets"] =
        rows.into_iter().take_while(|row| take(&mut room, encoded(row) + 1)).collect();
    match view {
        Value::Object(view) => view,
        _ => Map::new(),
    }
}

/// The oldest tabs that fit `limit` bytes.
pub(super) fn tabs(tabs: &[TabFacts], limit: usize) -> Vec<Value> {
    let mut room = limit.saturating_sub(200);
    tabs.iter().map(|tab| json!(tab)).take_while(|row| take(&mut room, encoded(row) + 1)).collect()
}

/// One session within `limit` bytes, with the number of its tabs.
pub(super) fn session(facts: &SessionFacts, limit: usize) -> anyhow::Result<Value> {
    let mut view = serde_json::to_value(facts)?;
    view["tabs"] = json!([]);
    view["tabs_total"] = json!(facts.tabs.len());
    view["tabs"] = json!(tabs(&facts.tabs, limit.saturating_sub(encoded(&view))));
    Ok(view)
}

fn take(room: &mut usize, size: usize) -> bool {
    let fits = size <= *room;
    if fits {
        *room -= size;
    }
    fits
}

/// A batch report: its receipts, then the page it left behind.
pub(super) fn report(report: &ActionReport) -> Value {
    let share = 6000 / report.receipts.len().max(1);
    let mut images = Vec::new();
    let receipts: Vec<Value> = report
        .receipts
        .iter()
        .map(|receipt| {
            let mut row = json!({"index": receipt.index, "kind": receipt.kind, "transport": receipt.transport, "effect": receipt.effect});
            if let Some(detail) = &receipt.detail {
                row["detail"] = json!(clip(detail, (share / 3).max(120)));
            }
            if let Some(observed) = &receipt.observed_effect {
                row["observed_effect"] = json!(clip(observed, share - share / 3));
            }
            if let Some(sandbox_path) = &receipt.sandbox_path {
                row["sandbox_path"] = json!(clip(sandbox_path, 300));
            }
            if let Some(object) = &receipt.screenshot_object
                && let Ok(serialized) = serde_json::to_value(object)
            {
                images.push(serialized);
            }
            row
        })
        .collect();
    let mut view = json!({
        "session_id": report.session_id,
        "tab_id": report.tab_id,
        "effect": report.effect,
        "receipts": receipts,
    });
    if !report.notices.is_empty() {
        view["notices"] = json!(clip(&report.notices.join("; "), 1000));
    }
    if !images.is_empty() {
        view["images"] = json!(images);
    }
    match &report.after {
        Some(after) => {
            let used = encoded(&view);
            for (key, value) in page(after, 0, RESULT_BYTES.saturating_sub(used)) {
                if key == "images"
                    && let Some(existing) = view.get_mut("images").and_then(Value::as_array_mut)
                    && let Some(extra) = value.as_array()
                {
                    existing.extend(extra.iter().cloned());
                } else {
                    view[key] = value;
                }
            }
        }
        None => view["page_note"] = json!("the page could not be read after the batch; observe it before the next action"),
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page far larger than one tool result keeps its identity and first
    /// text, says what was cut, and hands out the rest by offset.
    #[test]
    fn long_page_fits_one_result_and_is_read_on_by_offset() {
        let text: String = (0..4000).map(|line| format!("line \"{line}\" 行\n")).collect();
        let link = json!({
            "role": "a", "name": "A link", "selector": "#link", "visible": true,
            "href": "https://example.test/a/long/address",
        });
        let observation: Observation = serde_json::from_value(json!({
            "observation_id": "blake3:one",
            "session_id": shenko_types::ids::EntityId::new(),
            "profile_id": "p", "tab_id": "tab-1", "group": "default",
            "url": "https://example.test/", "title": "Long", "ready_state": "complete",
            "revision": 1, "captured_at": "",
            "viewport": {"width": 800, "height": 600, "device_scale_factor": 1.0},
            "text": text, "text_truncated": false,
            "links": vec![link; 256], "inputs": [], "buttons": [],
            "ax_available": false, "ax_requested": false,
            "content_digest": "", "identity_digest": "", "controller_epoch": 1, "valid_for_ms": 0,
            "notices": [], "restore": super::super::protocol::RestoreCoverage::default(),
        }))
        .unwrap();
        let mut read = String::new();
        let mut offset = Some(0);
        while let Some(from) = offset {
            let view = Value::Object(page(&observation, from as usize, RESULT_BYTES));
            assert!(encoded(&view) <= RESULT_BYTES, "{} bytes", encoded(&view));
            assert_eq!(view["observation_id"], "blake3:one");
            assert_eq!(view["usable_targets_total"], 256);
            if from == 0 {
                let shown = view["usable_targets"].as_array().unwrap().len();
                assert!((1..256).contains(&shown), "{shown} targets");
            }
            read.push_str(view["text"].as_str().unwrap());
            offset = view["text_next_offset"].as_u64();
        }
        assert_eq!(read, text);
    }
}
