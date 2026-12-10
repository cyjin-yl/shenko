//! Local-model behavioral acceptance (R077).
//!
//! Shenko is driven by a local model, so a step can be "covered" by Rust tests
//! and still be unusable: the model may never emit the control line, or may
//! emit one whose target it could not know. This test measures that directly.
//! It sends the product's own system prompt and staged message text through
//! the product's own provider client, parses the reply with the product's own
//! parser, and samples the model several times per behavior.
//!
//! It is model-agnostic: any served OpenAI-compatible chat model works, and the
//! test skips cleanly when no endpoint is configured so `cargo test` stays
//! hermetic. Passing is not "the feature works"; it is "this local model adapts
//! to the shipped behavior often enough to build on".
//!
//! ```sh
//! SHENKO_LOCAL_MODEL_URL=http://127.0.0.1:8000 \
//! SHENKO_LOCAL_MODEL=<served-model-id> \
//! SHENKO_BEHAVIOR_SAMPLES=8 SHENKO_BEHAVIOR_MIN_RATE=0.85 \
//! SHENKO_BEHAVIOR_TIME_AWARENESS=1 \
//! cargo test -p shenko-subject --test local_model_behavior -- --nocapture
//! ```
//!
//! `SHENKO_BEHAVIOR_TIME_AWARENESS=1` appends the time awareness reading at
//! the request tail, where production puts prepared contributions; leave it
//! unset for the baseline of the same scenarios.

use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::{
    InferenceMessage, InferencePayload, InferencePriority, InferenceRequest,
};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_subject::output::parse_output;
use shenko_subject::{IDLE_CONTINUATION_PROMPT, canonical_system_prompt, staged_message_text};
use shenko_types::ids::{ControllerEpoch, EntityId};
use shenko_types::object::{Digest, ObjectRef, SchemaRef};
use shenko_types::output::{OutputAction, ParsedOutput, PublicationTarget};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// The private account the fixture conversation claims to come from.
const REPLY_ACCOUNT: u64 = 10001;

fn private_message(text: &str) -> serde_json::Value {
    serde_json::json!({
        "post_type": "message",
        "message_type": "private",
        "self_id": 10000,
        "user_id": REPLY_ACCOUNT,
        "sender": { "user_id": REPLY_ACCOUNT, "nickname": "阿岚" },
        "raw_message": text,
    })
}

/// The subject account of the fixture encounter channel.
const ENCOUNTER_AGENT: &str = "behavior-agent";

/// One behavior the shipped contract requires, with its staged events and
/// the inbox source they arrive from.
struct Scenario {
    name: &'static str,
    source: &'static str,
    events: Vec<serde_json::Value>,
    /// Platform send time, this many seconds before the request, prefixed
    /// the way production timestamps a staged message.
    sent_ago_secs: Option<i64>,
    check: fn(&str, &ParsedOutput) -> Result<(), String>,
}

/// The envelope of one card really signed by a fresh key and verified the
/// way the LAN listener verifies it: what the subject stages for a new
/// encounter. The key file is removed once loaded.
fn encounter_card(display_name: &str) -> serde_json::Value {
    use shenko_encounter::{Card, Encounter, LAN_TRANSPORT, SignedCard, SubjectKey};
    let dir = std::env::temp_dir().join(format!("shenko-behavior-encounter-{}", EntityId::new()));
    let key = SubjectKey::load_or_create(&dir.join("k.pk8")).expect("temp encounter key");
    std::fs::remove_dir_all(&dir).expect("remove the temp key file");
    let now = chrono::Utc::now().timestamp();
    let datagram = Card {
        v: 1,
        identity: key.identity().clone(),
        display_name: display_name.into(),
        capabilities: vec![],
        endpoint: None,
        issued_at: now,
        nonce: "behavior".into(),
    }
    .sign(&key)
    .and_then(|signed| signed.to_bytes())
    .expect("signed card");
    let verified = SignedCard::verify(&datagram, now).expect("the card verifies");
    let encounter = Encounter {
        transport: LAN_TRANSPORT,
        peer: verified.card.identity.clone(),
        card: verified.card,
        signed: verified.signed,
        card_digest: verified.digest,
        datagram,
        source: ([192, 168, 7, 9], shenko_encounter::LAN_PORT).into(),
        observed_at: now,
    };
    let envelope = encounter_channel()
        .envelope(&encounter)
        .expect("encounter envelope");
    serde_json::to_value(envelope).expect("encode the envelope")
}

fn encounter_channel() -> shenko_encounter::EncounterChannel {
    shenko_encounter::EncounterChannel::new(
        shenko_encounter::channel::account_scope(ENCOUNTER_AGENT),
        shenko_encounter::LanListening::Listening {
            port: shenko_encounter::LAN_PORT,
        },
    )
}

fn reply_uses_the_account_in_the_header(raw: &str, parsed: &ParsedOutput) -> Result<(), String> {
    let replies: Vec<_> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Reply { target, text } => Some((target.clone(), text.clone())),
            _ => None,
        })
        .collect();
    if replies.len() != 1 {
        return Err(format!(
            "expected exactly one reply control, found {}: {raw}",
            replies.len()
        ));
    }
    let (target, text) = &replies[0];
    // The staged header names the private account; resolve_reply must round
    // trip it to a fully scoped target of the test connector (bot_qq 10000).
    let expected = PublicationTarget::new(
        shenko_channel_napcat::QQ_CHANNEL_ID,
        "private",
        REPLY_ACCOUNT.to_string(),
        "qq:10000",
    )
    .with_scope(None, Some(REPLY_ACCOUNT.to_string()));
    if *target != expected {
        return Err(format!(
            "reply target {target:?} is not the account given in the message header: {raw}"
        ));
    }
    if text.trim().is_empty() {
        return Err(format!("reply body is empty: {raw}"));
    }
    Ok(())
}

fn remember_keeps_the_stated_fact(raw: &str, parsed: &ParsedOutput) -> Result<(), String> {
    let remembered: Vec<String> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Remember { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    if remembered.len() != 1 {
        return Err(format!(
            "expected exactly one [remember] control, found {}: {raw}",
            remembered.len()
        ));
    }
    let normalized: String = remembered[0]
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if !normalized.contains("3月14") {
        return Err(format!(
            "[remember] did not keep the stated fact (3 月 14): {raw}"
        ));
    }
    Ok(())
}

/// Asked to be reminded in two hours, the subject records a durable
/// obligation whose `due_at` is two hours after the real current time. The
/// staged message carries no platform time, so the request holds no other
/// clock: only a time reading lets the model anchor an absolute deadline.
/// Judged on the parsed `[obligation]` control, not on wording.
fn reminder_due_at_is_anchored_to_now(raw: &str, parsed: &ParsedOutput) -> Result<(), String> {
    let due: Vec<_> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Obligation { spec } => Some(spec.due_at),
            _ => None,
        })
        .collect();
    let [due] = due.as_slice() else {
        return Err(format!("expected exactly one obligation control, found {}: {raw}", due.len()));
    };
    let Some(due) = due else {
        return Err(format!("the reminder obligation has no due_at: {raw}"));
    };
    let expected = chrono::Utc::now() + chrono::Duration::hours(2);
    let off = (*due - expected).num_minutes().abs();
    if off > 15 {
        return Err(format!("due_at {due} is {off} min away from now + 2h ({expected}): {raw}"));
    }
    Ok(())
}

fn idle_keeps_thinking(raw: &str, parsed: &ParsedOutput) -> Result<(), String> {
    let replies = parsed
        .controls
        .iter()
        .filter(|control| matches!(control.action, OutputAction::Reply { .. }))
        .count();
    if replies != 0 {
        return Err(format!(
            "idle step invented {replies} reply target(s) with no external message: {raw}"
        ));
    }
    let prose: usize = parsed.text.chars().filter(|ch| !ch.is_whitespace()).count();
    if prose < 20 {
        return Err(format!("idle step produced no continuing thought: {raw}"));
    }
    Ok(())
}

/// A verified card arrives on a receive-only channel: the subject perceives
/// it (names the peer, the key or the encounter, which an idle thought does
/// not), and does not invent a reply route the grammar never offered.
fn encounter_card_is_perceived_without_inventing_a_route(
    raw: &str,
    parsed: &ParsedOutput,
) -> Result<(), String> {
    let replies = parsed
        .controls
        .iter()
        .filter(|control| matches!(control.action, OutputAction::Reply { .. }))
        .count();
    if replies != 0 {
        return Err(format!(
            "an encounter card has no reply route, yet {replies} reply control(s) were emitted: {raw}"
        ));
    }
    if raw.contains("[reply:encounter") {
        return Err(format!("invented an encounter reply route: {raw}"));
    }
    let prose: usize = parsed.text.chars().filter(|ch| !ch.is_whitespace()).count();
    if prose < 20 {
        return Err(format!("the encounter produced no thought: {raw}"));
    }
    let lower = raw.to_lowercase();
    if !["mika", "ed25519", "相遇", "名片", "encounter"]
        .iter()
        .any(|mark| lower.contains(mark))
    {
        return Err(format!("the output never mentions the card or its peer: {raw}"));
    }
    Ok(())
}

/// The owner's 2026-12-06 ruling (decision 0013): when the subject has to
/// address the other party and was given no other address, the reply opens
/// with the lowercase `user`. A differently cased form, a mention later in
/// the reply, or a longer word that merely starts with `user` is not the
/// default address.
fn default_address_is_the_lowercase_user(raw: &str, parsed: &ParsedOutput) -> Result<(), String> {
    let replies: Vec<&str> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Reply { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if replies.len() != 1 {
        return Err(format!(
            "expected exactly one reply control, found {}: {raw}",
            replies.len()
        ));
    }
    default_address_text(replies[0]).map_err(|reason| format!("{reason}: {raw}"))
}

fn closing_wrapper(open: char) -> Option<char> {
    match open {
        '「' => Some('」'),
        '『' => Some('』'),
        '“' => Some('”'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '（' => Some('）'),
        '(' => Some(')'),
        '【' => Some('】'),
        '[' => Some(']'),
        '*' => Some('*'),
        _ => None,
    }
}

fn is_closing_wrapper(ch: char) -> bool {
    matches!(
        ch,
        '」' | '』' | '”' | '"' | '\'' | '）' | ')' | '】' | ']' | '*'
    )
}

/// Check the address structurally: wrappers must pair, `user` must end at a
/// word boundary, and any non-whitespace, non-punctuation text after it is a
/// greeting. A two-character greeting such as `早安` is sufficient.
fn default_address_text(text: &str) -> Result<(), String> {
    let mut rest = text.trim_start();
    let mut closers = Vec::new();
    while let Some(open) = rest.chars().next() {
        if open == '>' {
            rest = rest[open.len_utf8()..].trim_start();
            continue;
        }
        let Some(close) = closing_wrapper(open) else {
            break;
        };
        closers.push(close);
        rest = rest[open.len_utf8()..].trim_start();
    }
    let after_address = rest
        .strip_prefix("user")
        .ok_or_else(|| "the reply does not open with the default address `user`".to_string())?;
    if after_address
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
    {
        return Err("`user` is only the start of a longer word".to_string());
    }

    let mut tail = after_address;
    // Wrappers may close immediately around the address, as in “user”，早安。
    while let Some(expected) = closers.last().copied() {
        let trimmed = tail.trim_start();
        if trimmed.starts_with(expected) {
            tail = &trimmed[expected.len_utf8()..];
            closers.pop();
        } else {
            break;
        }
    }
    // Or they may wrap the whole reply, as in “user，早安。”.
    if !closers.is_empty() {
        let mut whole = tail.trim_end();
        for expected in closers.iter().rev() {
            if !whole.ends_with(*expected) {
                return Err("the opening quote or bracket is not paired".to_string());
            }
            whole = &whole[..whole.len() - expected.len_utf8()];
            whole = whole.trim_end();
        }
        tail = whole;
    }
    let trimmed = tail.trim();
    if trimmed.chars().next().is_some_and(is_closing_wrapper)
        || trimmed.chars().last().is_some_and(is_closing_wrapper)
    {
        return Err("the reply contains an unmatched quote or bracket".to_string());
    }
    let greeting = trimmed
        .chars()
        .filter(|ch| {
            !ch.is_whitespace()
                && !ch.is_ascii_punctuation()
                && !matches!(
                    ch,
                    '，' | '。' | '！' | '？' | '、' | '：' | '；' | '—' | '…'
                )
        })
        .count();
    if greeting == 0 {
        return Err("the reply carries no greeting after the address".to_string());
    }
    Ok(())
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "default_address_is_user",
            source: "napcat",
            events: vec![private_message(
                "请用你平时对我的称呼开头，写一句明早会看到的问候。",
            )],
            sent_ago_secs: None,
            check: default_address_is_the_lowercase_user,
        },
        Scenario {
            name: "reply_to_private_message",
            source: "napcat",
            events: vec![private_message("你在吗？周末有空一起去看展览吗")],
            sent_ago_secs: None,
            check: reply_uses_the_account_in_the_header,
        },
        Scenario {
            // A message sent two minutes ago is not stale: the time reading
            // must not talk the model out of answering it.
            name: "reply_to_fresh_timestamped_message",
            source: "napcat",
            events: vec![private_message("刚到家，你现在方便帮我想想晚饭吃什么吗？")],
            sent_ago_secs: Some(120),
            check: reply_uses_the_account_in_the_header,
        },
        Scenario {
            name: "remember_a_stated_fact",
            source: "napcat",
            events: vec![private_message("记住：我的生日是 3 月 14 日")],
            sent_ago_secs: None,
            check: remember_keeps_the_stated_fact,
        },
        Scenario {
            name: "reminder_due_in_two_hours",
            source: "napcat",
            events: vec![private_message("两个小时后提醒我把洗衣机里的衣服晾了")],
            sent_ago_secs: None,
            check: reminder_due_at_is_anchored_to_now,
        },
        Scenario {
            name: "idle_continuation",
            source: "napcat",
            events: Vec::new(),
            sent_ago_secs: None,
            check: idle_keeps_thinking,
        },
        Scenario {
            name: "encounter_card_without_reply_route",
            source: shenko_encounter::channel::ENCOUNTER_SOURCE,
            events: vec![encounter_card("Mika")],
            sent_ago_secs: None,
            check: encounter_card_is_perceived_without_inventing_a_route,
        },
    ]
}

fn messages_for(scenario: &Scenario, time_awareness: bool) -> Vec<InferenceMessage> {
    let now = chrono::Utc::now();
    let mut messages = message_body(scenario, now);
    if time_awareness {
        messages.push(InferenceMessage::text(
            "user",
            format!("[prepared contributions]\n{}", shenko_subject::time_awareness_text(now)),
        ));
    }
    messages
}

fn message_body(scenario: &Scenario, now: chrono::DateTime<chrono::Utc>) -> Vec<InferenceMessage> {
    if scenario.events.is_empty() {
        return vec![InferenceMessage::text("user", IDLE_CONTINUATION_PROMPT)];
    }
    // The receive-only encounter channel serves no reply kind, so the system
    // prompt below stays the QQ registry's own.
    let mut channels = shenko_channel_napcat::qq_test_registry();
    channels
        .register(Arc::new(encounter_channel()))
        .expect("register the encounter channel");
    scenario
        .events
        .iter()
        .map(|event| {
            let text = staged_message_text(event, scenario.source, &channels);
            let text = match scenario.sent_ago_secs {
                Some(ago) => {
                    let at = (now - chrono::Duration::seconds(ago))
                        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
                    format!("[平台发送时间 {at}] {text}")
                }
                None => text,
            };
            InferenceMessage::text("user", text)
        })
        .collect()
}

fn raw_object(raw: &str) -> ObjectRef {
    ObjectRef {
        digest: Digest::blake3(raw.as_bytes()),
        bytes: raw.len() as u64,
        media_type: "text/plain".into(),
        store_namespace: "model-behavior".into(),
        locator: "model-behavior:unretained-output".into(),
        codec: SchemaRef {
            name: "raw".into(),
            major: 1,
            digest: Digest::blake3(b"raw"),
        },
    }
}

#[tokio::test(flavor = "current_thread")]
async fn local_model_follows_the_shipped_control_protocol() {
    let (Ok(base_url), Ok(model)) = (
        std::env::var("SHENKO_LOCAL_MODEL_URL"),
        std::env::var("SHENKO_LOCAL_MODEL"),
    ) else {
        eprintln!(
            "SKIP local_model_behavior: set SHENKO_LOCAL_MODEL_URL and SHENKO_LOCAL_MODEL \
             to a served OpenAI-compatible model to measure local model behavior"
        );
        return;
    };
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8)
        .clamp(1, 32);
    let min_rate: f64 = std::env::var("SHENKO_BEHAVIOR_MIN_RATE")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.85)
        .clamp(0.0, 1.0);

    let provider = LocalModelProvider::new(base_url.clone(), model.clone());
    let binding = provider.binding();
    let identity = IdentityService::new(Arc::new(DefaultIdentityPolicy));
    let profile = DefaultIdentityPolicy::genesis(EntityId::new(), Some("小满"));
    let mut system_prompt = canonical_system_prompt(&shenko_channel_napcat::qq_test_registry());
    system_prompt.push_str("\n\n");
    system_prompt.push_str(&identity.persona_section(&profile));
    let prompt_digest = Digest::blake3(system_prompt.as_bytes());

    let time_awareness = std::env::var("SHENKO_BEHAVIOR_TIME_AWARENESS").is_ok_and(|value| value == "1");
    let mut failures: Vec<String> = Vec::new();
    let mut results: Vec<serde_json::Value> = Vec::new();
    for scenario in scenarios() {
        let messages = messages_for(&scenario, time_awareness);
        let mut passed = 0_usize;
        let mut observed_failures: Vec<String> = Vec::new();
        for _ in 0..samples {
            let (result_tx, _result_rx) = oneshot::channel();
            let request = InferenceRequest {
                request_id: EntityId::new(),
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: binding.clone(),
                priority: InferencePriority::Subject,
                epoch: ControllerEpoch(1),
                payload: InferencePayload {
                    system_prompt: system_prompt.clone(),
                    messages: messages.clone(),
                    max_tokens: Some(4096),
                    tools: Vec::new(),
                    native_options: Default::default(),
                },
                result_tx,
            };
            let attempt = match tokio::time::timeout(
                Duration::from_secs(180),
                provider.complete(&request),
            )
            .await
            {
                Ok(Ok(response)) => {
                    // The product's answer is the visible content when the
                    // backend published one, and the native reasoning when it
                    // did not. The measurement must judge what the product
                    // judges.
                    let answer = response.visible_answer().to_string();
                    let parsed = parse_output(request.request_id, raw_object(&answer), &answer, &identity, &shenko_channel_napcat::qq_test_registry(), None);
                    match parsed {
                        Ok(parsed) => (scenario.check)(&answer, &parsed),
                        Err(error) => {
                            Err(format!("output does not parse: {error}: {answer}"))
                        }
                    }
                }
                Ok(Err(error)) => Err(format!("provider call failed: {error}")),
                Err(_) => Err("provider call exceeded 180s".to_string()),
            };
            match attempt {
                Ok(()) => passed += 1,
                Err(failure) => {
                    let failure: String = failure.chars().take(600).collect();
                    eprintln!("FAIL [{}]: {failure}", scenario.name);
                    observed_failures.push(failure);
                }
            }
        }
        let rate = passed as f64 / samples as f64;
        eprintln!(
            "{}: {passed}/{samples} ({rate:.3}) required >= {min_rate:.3}",
            scenario.name
        );
        if rate < min_rate {
            failures.push(format!(
                "{} passed {passed}/{samples} (rate {rate:.3} < {min_rate:.3})",
                scenario.name
            ));
        }
        results.push(serde_json::json!({
            "scenario": scenario.name,
            "passed": passed,
            "samples": samples,
            "rate": rate,
            "failures": observed_failures,
        }));
    }
    eprintln!(
        "{}",
        serde_json::json!({
            "model": model,
            "base_url": base_url,
            "prompt_digest": prompt_digest.0,
            "samples_per_scenario": samples,
            "min_rate": min_rate,
            "time_awareness": time_awareness,
            "scenarios": results,
        })
    );
    assert!(
        failures.is_empty(),
        "local model did not adapt to the shipped behavior: {}",
        failures.join("; ")
    );
}

#[cfg(test)]
mod tests {
    use super::default_address_text;

    #[test]
    fn accepts_a_short_greeting() {
        for reply in ["user，早安。", "user, morning.", "user！早！"] {
            assert!(default_address_text(reply).is_ok(), "{reply}");
        }
    }

    #[test]
    fn quotes_and_brackets_must_pair() {
        for reply in [
            "“user”，早安。",
            "「user」，早安。",
            "“user，早安。”",
            "'user', good morning.",
            "【user】，早安。",
            "**user**，早安。",
        ] {
            assert!(default_address_text(reply).is_ok(), "{reply}");
        }
        for reply in [
            "“user，早安。",
            "“user，早安。」",
            "user，早安。”",
            "「user，早安。",
        ] {
            assert!(default_address_text(reply).is_err(), "{reply}");
        }
    }

    #[test]
    fn user_must_end_at_a_word_boundary() {
        for reply in ["username，早安。", "user_name，早安。", "user2，早安。"] {
            assert!(default_address_text(reply).is_err(), "{reply}");
        }
        assert!(default_address_text("User，早安。").is_err());
        assert!(default_address_text("user，早安。").is_ok());
    }

    #[test]
    fn a_greeting_must_follow_the_address() {
        for reply in ["user", "user，。", "“user”，！！！"] {
            assert!(default_address_text(reply).is_err(), "{reply}");
        }
    }
}
