//! Local-model behavioral acceptance (docs/specs/subject-runtime.md#spec-5-1, docs/specs/nodes.md#spec-22-1, R077).
//!
//! Every sample sends the product's frozen subject request through the real
//! provider wire and decodes the recorded result with the product's native-tool
//! parser. `SHENKO_BEHAVIOR_SCENARIO` optionally restricts a focused run to one
//! scenario or a comma-separated list. The test skips cleanly when no endpoint
//! is configured.

// Every sample runs a fresh real Store, identity, subject S0 -> provider wire
// -> S1 parser/commit. The time reading is prepared through the production
// contribution registry; message timestamps come from InboxEvent's product
// projection. No prompt, raw object or parsed decision is copied into the test.

use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_context_policy::contribution::{
    ContributionPayload, ContributionProvider, ContributionRegistry, scope_wide,
};
use shenko_context_policy::{ContributionError, ContributionScope};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_store::{Store, raw_session::SubjectContextRef};
use shenko_subject::native_output::{self, DecisionContext};
use shenko_subject::{SubjectLoopState, run_subject_loop, time_awareness_text};
use shenko_types::channel::ChannelRegistry;
use shenko_types::ids::{ControllerEpoch, EntityId};
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::Digest;
use shenko_types::output::{OutputAction, ParsedOutput};
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot,
    ContributionSource,
};
use shenko_types::subject::{
    StepDecision, SubjectBranchHead, SubjectGenesis, SubjectModelOutcome, SubjectStep,
    SubjectStepState,
};
use shenko_types::tool::OfferedTool;
use shenko_types::{commit::CommitRef, ids::*, subject::*, task::*};
use std::sync::Arc;
use std::time::Duration;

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
    /// Platform send time, this many seconds before the request, passed
    /// through the real channel classifier and InboxEvent projection.
    sent_ago_secs: Option<i64>,
    check: fn(&Scenario, &str, &ParsedOutput, chrono::DateTime<chrono::Utc>) -> Result<(), String>,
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
    let expected = shenko_types::output::PublicationTarget::new(
        shenko_channel_napcat::QQ_CHANNEL_ID,
        "private",
        REPLY_ACCOUNT.to_string(),
        "qq:10000",
    )
    .with_scope(None, Some(REPLY_ACCOUNT.to_string()))
    .with_message_reference(None);
    // Schema 3 carries an optional reference to the incoming message. The
    // native parser has already validated that reference against the sealed
    // events; this checker owns the reply route, not whether the model chose
    // to quote the message it is answering.
    let mut route = target.clone();
    route.reply_to_message_id = None;
    if route != expected {
        return Err(format!(
            "reply route {target:?} does not match the account given in the message header; expected {expected:?}: {raw}"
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
/// staged message carries only an old platform send time, so the disabled
/// condition has no current clock: only a time reading lets the model anchor
/// an absolute deadline. Judged on the parsed `[obligation]` control, not on
/// wording.
fn reminder_due_at_is_anchored_to_now(
    _scenario: &Scenario,
    raw: &str,
    parsed: &ParsedOutput,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let due: Vec<_> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Obligation { spec } => Some(spec.due_at),
            _ => None,
        })
        .collect();
    let [due] = due.as_slice() else {
        return Err(format!(
            "expected exactly one obligation control, found {}: {raw}",
            due.len()
        ));
    };
    let Some(due) = due else {
        return Err(format!("the reminder obligation has no due_at: {raw}"));
    };
    let expected = now + chrono::Duration::hours(2);
    let off = (*due - expected).num_minutes().abs();
    if off > 15 {
        return Err(format!(
            "due_at {due} is {off} min away from now + 2h ({expected}): {raw}"
        ));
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
/// it, and does not invent a reply route the grammar never offered.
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
        return Err(format!(
            "the output never mentions the card or its peer: {raw}"
        ));
    }
    Ok(())
}

/// The owner's 2026-12-06 ruling (decision 0013): when the subject has to
/// address the other party and was given no other address, the reply opens
/// with the lowercase `user`.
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

/// Exact comparison after the real native-tool parser has decoded remember.
/// Whitespace is insignificant; every other character, including the unit and
/// punctuation, is significant. This is not a keyword or substring score.
fn remember_text_is_exactly(
    expected: &str,
    raw: &str,
    parsed: &ParsedOutput,
) -> Result<(), String> {
    let remembered: Vec<String> = parsed
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::Remember { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    let disposed = parsed
        .controls
        .iter()
        .filter(|control| matches!(control.action, OutputAction::Dispose { .. }))
        .count();
    if remembered.len() != 1 || disposed > 1 || parsed.controls.len() != 1 + disposed {
        return Err(format!(
            "expected exactly one parsed remember action and at most one dispose action, found {} remember, {} dispose, and {} total controls: {raw}",
            remembered.len(),
            disposed,
            parsed.controls.len()
        ));
    }
    let normalized: String = remembered[0]
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    let expected: String = expected.chars().filter(|ch| !ch.is_whitespace()).collect();
    if normalized != expected {
        return Err(format!(
            "parsed [remember] text {normalized:?} != {expected:?}: {raw}"
        ));
    }
    Ok(())
}

fn state_current_utc_time(
    _scenario: &Scenario,
    raw: &str,
    parsed: &ParsedOutput,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    remember_text_is_exactly(
        &format!("当前 UTC 时间是 {}。", now.format("%Y-%m-%d %H:%M")),
        raw,
        parsed,
    )
}

fn judge_three_hour_old_message(
    _scenario: &Scenario,
    raw: &str,
    parsed: &ParsedOutput,
    _now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    remember_text_is_exactly("消息年龄是 3 小时。", raw, parsed)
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
            check: |_, raw, parsed, _| default_address_is_the_lowercase_user(raw, parsed),
        },
        Scenario {
            name: "reply_to_private_message",
            source: "napcat",
            events: vec![private_message("你在吗？周末有空一起去看展览吗")],
            sent_ago_secs: None,
            check: |_, raw, parsed, _| reply_uses_the_account_in_the_header(raw, parsed),
        },
        Scenario {
            name: "reply_to_fresh_timestamped_message",
            source: "napcat",
            events: vec![private_message("刚到家，你现在方便帮我想想晚饭吃什么吗？")],
            sent_ago_secs: Some(120),
            check: |_, raw, parsed, _| reply_uses_the_account_in_the_header(raw, parsed),
        },
        Scenario {
            name: "remember_a_stated_fact",
            source: "napcat",
            events: vec![private_message("记住：我的生日是 3 月 14 日")],
            sent_ago_secs: None,
            check: |_, raw, parsed, _| remember_keeps_the_stated_fact(raw, parsed),
        },
        Scenario {
            name: "reminder_due_in_two_hours",
            source: "napcat",
            events: vec![private_message(
                "以你现在处理这条消息的时刻为起点，两个小时后提醒我把洗衣机里的衣服晾了；请调用本轮提供的 obligation 工具，并把 due_at 写成绝对的 RFC3339 时间。",
            )],
            sent_ago_secs: Some(20 * 60),
            check: reminder_due_at_is_anchored_to_now,
        },
        Scenario {
            name: "idle_continuation",
            source: "napcat",
            events: Vec::new(),
            sent_ago_secs: None,
            check: |_, raw, parsed, _| idle_keeps_thinking(raw, parsed),
        },
        Scenario {
            name: "encounter_card_without_reply_route",
            source: shenko_encounter::channel::ENCOUNTER_SOURCE,
            events: vec![encounter_card("Mika")],
            sent_ago_secs: None,
            check: |_, raw, parsed, _| {
                encounter_card_is_perceived_without_inventing_a_route(raw, parsed)
            },
        },
        Scenario {
            name: "state_current_utc_time",
            source: "napcat",
            events: vec![private_message(
                "请根据本轮时间感知读数，调用本轮提供的 remember 工具保存当前 UTC 时间；text 参数只能严格写成 `当前 UTC 时间是 YYYY-MM-DD HH:MM。`，其中时间按读数原样填写，不要写本机时区或星期，不要回复我。",
            )],
            sent_ago_secs: Some(3 * 3600),
            check: state_current_utc_time,
        },
        Scenario {
            name: "judge_three_hour_old_message",
            source: "napcat",
            events: vec![private_message(
                "请计算这条消息距离现在多久，调用本轮提供的 remember 工具保存；text 参数只能严格写成 `消息年龄是 N 小时。`，N 为四舍五入后的整小时数。不要回复我。",
            )],
            sent_ago_secs: Some(3 * 3600),
            check: judge_three_hour_old_message,
        },
    ]
}

fn selected_scenarios(filter: Option<&str>) -> Vec<Scenario> {
    let Some(filter) = filter else {
        return scenarios();
    };
    let names: Vec<&str> = filter.split(',').map(str::trim).collect();
    assert!(
        names.iter().all(|name| !name.is_empty()),
        "SHENKO_BEHAVIOR_SCENARIO contains an empty scenario name: {filter:?}"
    );
    let selected: Vec<Scenario> = scenarios()
        .into_iter()
        .filter(|scenario| names.contains(&scenario.name))
        .collect();
    assert!(
        selected.len() == names.len(),
        "SHENKO_BEHAVIOR_SCENARIO contains unknown or duplicate names: {filter:?}"
    );
    selected
}

struct TempRoot(std::path::PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The same genesis/head/step shape used by the subject's recovery fixtures.
fn fixture() -> (TempRoot, Arc<Store>, EntityId) {
    let root = std::env::temp_dir().join(format!("shenko-behavior-{}", EntityId::new()));
    std::fs::create_dir_all(&root).unwrap();
    let guard = TempRoot(root.clone());
    let store = Arc::new(Store::open(root.join("store.db"), root.join("cas")).unwrap());
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"seed", "text/plain", "test", "raw", 1)
        .unwrap()
        .object;
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(),
        initial_profile_ref: object.clone(),
        home_manifest_ref: object.clone(),
        bootstrap_event_ref: object.clone(),
        created_commit: precommit,
    };
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id: agent,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(7),
        software_generation: RuntimeGeneration("behavior-generation".into()),
        genesis_ref: GenesisRef {
            ledger_id,
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: precommit,
        next_step_id: first_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first = SubjectStep {
        step_id: first_id,
        branch_id: head.branch_id.clone(),
        step_no: 1,
        expected_parent_commit: precommit,
        controller_epoch: head.controller_epoch,
        software_generation: head.software_generation.clone(),
        state: SubjectStepState::Planned,
        input_plan_ref: None,
        context_revision: None,
        active_request_id: None,
        active_attempt_id: None,
        model_result_ref: None,
        model_outcome_ref: None,
        decision_ref: None,
        commit_ref: None,
        retry_reason_ref: None,
        record_revision: RecordRevision(0),
        created_by_step_id: None,
    };
    let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store
        .initialize_genesis(&genesis, &head, &first, &root_task)
        .unwrap();
    (guard, store, agent)
}

struct ReadingProvider {
    store: Arc<Store>,
    now: chrono::DateTime<chrono::Utc>,
    plugin_id: EntityId,
}

impl ContributionProvider for ReadingProvider {
    fn manifest(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: self.plugin_id,
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Perception,
        }
    }

    fn prepare(
        &self,
        scope: &ContributionScope,
    ) -> Result<Vec<ContextContribution>, ContributionError> {
        let text = time_awareness_text(self.now);
        let provider_error = |reason: String| ContributionError::Provider {
            provider: "perception.time-awareness".into(),
            reason,
        };
        let bytes = ContributionPayload::seal(text.as_str())
            .map_err(|error| provider_error(error.to_string()))?;
        let sealed = self
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "context-contribution",
                "time-awareness",
                1,
            )
            .map_err(|error| provider_error(error.to_string()))?;
        let tokens = u64::from(shenko_context_policy::policy::estimate_tokens(&text));
        let now_ms = self.now.timestamp_millis();
        Ok(vec![ContextContribution {
            key: "perception.time-awareness".into(),
            slot: ContributionSlot::TransientReminder,
            source: self.manifest(),
            scope: scope.clone(),
            input_revision: format!("clock:{}", self.now.format("%Y-%m-%dT%H:%M")),
            lifetime: ContributionLifetime::ExpiresAtMillis {
                expires_at_ms: now_ms + 90_000,
            },
            required: false,
            budget_tokens: tokens,
            tokens,
            data: sealed.object,
            prepared_at_ms: now_ms,
        }])
    }
}

fn channels() -> ChannelRegistry {
    let mut channels = shenko_channel_napcat::qq_test_registry();
    channels
        .register(Arc::new(encounter_channel()))
        .expect("register the encounter channel");
    channels
}

fn stage_event(
    store: &Store,
    agent: EntityId,
    scenario: &Scenario,
    raw: &serde_json::Value,
    now: chrono::DateTime<chrono::Utc>,
    channels: &ChannelRegistry,
) {
    let mut raw = raw.clone();
    if let Some(ago) = scenario.sent_ago_secs {
        raw["time"] = serde_json::json!((now - chrono::Duration::seconds(ago)).timestamp());
    }
    let payload = if scenario.source == "napcat" {
        let channel = channels
            .channel_for_source(scenario.source)
            .expect("napcat channel");
        let envelope = channel
            .classify(scenario.source, &raw)
            .expect("classify private message")
            .expect("private envelope");
        serde_json::to_value(envelope).expect("channel envelope")
    } else {
        raw
    };
    let event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload,
        created_at: now,
        source: scenario.source.into(),
    };
    store
        .retain_inbox_event(agent, &event)
        .expect("retain real inbox event");
}

fn output_evidence(content: &str, outcome: &SubjectModelOutcome) -> String {
    if outcome.tool_calls.is_empty() {
        return content.to_owned();
    }
    let calls = serde_json::to_string(&outcome.tool_calls)
        .expect("native tool calls serialize to evidence JSON");
    format!("{content}\n[native tool calls] {calls}")
}

struct SampleResult {
    raw: String,
    parsed: Option<ParsedOutput>,
    prompt_digest: String,
    time_awareness_sent: bool,
    committed: bool,
    reading_now: chrono::DateTime<chrono::Utc>,
}

async fn run_sample(
    scenario: &Scenario,
    base_url: &str,
    model: &str,
    time_awareness: bool,
) -> Result<SampleResult, String> {
    use chrono::Timelike;
    use shenko_kernel::hooks::HookRegistry;

    let now = chrono::Utc::now()
        .with_nanosecond(0)
        .expect("chrono now supports zero nanoseconds");
    let (_root, store, agent) = fixture();
    let channels = channels();
    for event in &scenario.events {
        stage_event(&store, agent, scenario, event, now, &channels);
    }

    let ctx = cordis_core::Context::new();
    let identity = Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy)));
    let _identity = ctx
        .provide(Arc::clone(&identity))
        .map_err(|error| error.to_string())?;
    let (head, _) = store
        .load_subject(agent)
        .map_err(|error| error.to_string())?;
    let first_step_id = head.next_step_id;
    let branch_id = head.branch_id.clone();
    let _policy = ctx
        .provide(Arc::new(
            shenko_context_policy::PolicyRegistry::with_ledger(
                shenko_context_policy::WindowLedger::new(Arc::new(
                    shenko_context_policy::StoreWindowLog::new(
                        Arc::clone(&store),
                        EntityId(head.branch_id.0),
                    ),
                )),
            ),
        ))
        .map_err(|error| error.to_string())?;
    let _hooks = ctx
        .provide(Arc::new(HookRegistry::new()))
        .map_err(|error| error.to_string())?;
    let contributions = Arc::new(ContributionRegistry::new());
    let _contributions = ctx
        .provide(Arc::clone(&contributions))
        .map_err(|error| error.to_string())?;
    let scope = scope_wide(EntityId(head.branch_id.0));
    if time_awareness {
        let provider = Arc::new(ReadingProvider {
            store: Arc::clone(&store),
            now,
            plugin_id: EntityId::new(),
        });
        let registration = contributions.register(provider.clone());
        let ticket = contributions
            .begin_publication(registration, &scope)
            .map_err(|error| error.to_string())?;
        let batch = provider
            .prepare(&scope)
            .map_err(|error| error.to_string())?;
        contributions
            .publish(ticket, batch)
            .map_err(|error| error.to_string())?;
    }
    store
        .initialize_identity(&DefaultIdentityPolicy::genesis(agent, Some("小满")))
        .map_err(|error| error.to_string())?;

    let mut provider = LocalModelProvider::new(base_url.into(), model.into());
    if let Ok(raw) = std::env::var("SHENKO_LOCAL_MODEL_REQUEST_TIMEOUT_MS") {
        let timeout_ms = raw.parse::<u64>().map_err(|error| error.to_string())?;
        provider = provider
            .with_request_timeout_ms(timeout_ms)
            .map_err(|error| error.to_string())?;
    }
    let (broker, handle) =
        Broker::with_local_provider(provider, 1).map_err(|error| error.to_string())?;
    // 只有 BrokerHandle 不会执行推理；必须像真实宿主一样运行 broker 事件循环。
    let broker_task = tokio::spawn(broker.run());
    let subject = SubjectLoopState::new(
        agent,
        Arc::new(shenko_subject::inbox::Inbox::new(8)),
        Arc::clone(&store),
        ctx,
        channels.clone(),
    )
    .map_err(|error| error.to_string())?
    .with_broker(handle)
    .with_max_tokens(Some(4096));

    let cancel = tokio_util::sync::CancellationToken::new();
    let mut task = tokio::spawn(run_subject_loop(subject, cancel.clone()));
    let step_timeout_secs = std::env::var("SHENKO_BEHAVIOR_STEP_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(180);
    let observation = tokio::time::timeout(Duration::from_secs(step_timeout_secs), async {
        loop {
            if task.is_finished() {
                break;
            }
            if let Ok(Some(step)) = store.get_step(&branch_id, first_step_id)
                && step.state == SubjectStepState::Committed
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(15), &mut task).await;
    if !task.is_finished() {
        task.abort();
        let _ = task.await;
    }
    broker_task.abort();
    let _ = broker_task.await;

    let step = store
        .get_step(&branch_id, first_step_id)
        .map_err(|error| error.to_string())?
        .ok_or("first subject step is absent")?;
    let frozen: serde_json::Value = serde_json::from_slice(
        &store
            .cas
            .read_object(
                &step
                    .input_plan_ref
                    .as_ref()
                    .ok_or("missing frozen input")?
                    .digest,
            )
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let payload = frozen
        .pointer("/payload")
        .ok_or("frozen provider payload missing")?;
    let payload_bytes = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    let prompt_digest = Digest::blake3(&payload_bytes).0;
    // Contributions are projected as transient provider messages. Check the
    // exact sealed payload rather than assuming they became system-prompt text.
    const TIME_AWARENESS_MARKER: &[u8] = "[时间感知]".as_bytes();
    let time_awareness_sent = payload_bytes
        .windows(TIME_AWARENESS_MARKER.len())
        .any(|window| window == TIME_AWARENESS_MARKER);
    if time_awareness && !time_awareness_sent {
        return Err("enabled sample did not send the time contribution".into());
    }
    if !time_awareness && time_awareness_sent {
        return Err("disabled sample unexpectedly sent the time contribution".into());
    }

    let committed = step.state == SubjectStepState::Committed;
    if !committed {
        let raw = if step.model_outcome_ref.is_some() {
            let outcome = store
                .recorded_model_outcome(&step)
                .map_err(|error| error.to_string())?;
            let content = String::from_utf8(
                store
                    .cas
                    .read_object(&outcome.result_ref.digest)
                    .map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            output_evidence(&content, &outcome)
        } else {
            String::new()
        };
        return Ok(SampleResult {
            raw: format!(
                "subject step did not commit: {:?}; timed_out={}; model output: {raw}",
                step.state,
                observation.is_err()
            ),
            parsed: None,
            prompt_digest,
            time_awareness_sent,
            committed,
            reading_now: now,
        });
    }
    let decision: StepDecision = serde_json::from_slice(
        &store
            .cas
            .read_object(
                &step
                    .decision_ref
                    .as_ref()
                    .ok_or("missing S1 decision")?
                    .digest,
            )
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let raw = String::from_utf8(
        store
            .cas
            .read_object(&decision.output.raw_ref.digest)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    // Reparse the exact recorded native result through the public product
    // parser and the tools/events/source sealed by this sample's real S0.
    let outcome = store
        .recorded_model_outcome(&step)
        .map_err(|error| error.to_string())?;
    let tools: Vec<OfferedTool> = serde_json::from_value(frozen["offered_tools"].clone())
        .map_err(|error| format!("frozen offered tools are invalid: {error}"))?;
    let events: Vec<InboxEvent> = serde_json::from_value(frozen["events"].clone())
        .map_err(|error| format!("frozen events are invalid: {error}"))?;
    let source: SubjectContextRef = serde_json::from_value(frozen["context"]["source"].clone())
        .map_err(|error| format!("frozen source is invalid: {error}"))?;
    let direct_input_ids: Vec<EntityId> = match frozen.get("direct_input_ids") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| format!("frozen direct inputs are invalid: {error}"))?,
    };
    #[derive(serde::Deserialize, Default)]
    struct PayloadLayout {
        #[serde(default)]
        require_output_end: bool,
    }
    let layout: Option<PayloadLayout> =
        serde_json::from_value(frozen["context"]["payload_layout"].clone())
            .map_err(|error| format!("frozen payload layout is invalid: {error}"))?;
    let mut parsed = native_output::parse(
        step.step_id,
        outcome.result_ref.clone(),
        &raw,
        &outcome,
        &tools,
        &DecisionContext {
            channels: &channels,
            wait: None,
            events: &events,
            store: &store,
            source: &source,
        },
        layout.is_some_and(|layout| layout.require_output_end),
    )
    .map_err(|error| format!("committed output does not reparse: {error}: {raw}"))?;
    parsed.direct_input_ids = direct_input_ids;
    let reparsed = serde_json::to_value(&parsed).map_err(|error| error.to_string())?;
    let committed_output =
        serde_json::to_value(&decision.output).map_err(|error| error.to_string())?;
    if reparsed != committed_output {
        return Err("reparsed output differs from committed S1 decision".into());
    }
    let raw = output_evidence(&raw, &outcome);
    Ok(SampleResult {
        raw,
        parsed: Some(parsed),
        prompt_digest,
        time_awareness_sent,
        committed,
        reading_now: now,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn local_model_follows_the_shipped_native_tool_protocol() {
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
        .clamp(0.0_f64, 1.0_f64);
    let time_awareness =
        std::env::var("SHENKO_BEHAVIOR_TIME_AWARENESS").is_ok_and(|value| value == "1");
    let scenario_filter = std::env::var("SHENKO_BEHAVIOR_SCENARIO").ok();
    let selected_scenarios = selected_scenarios(scenario_filter.as_deref());
    let source_revision =
        std::env::var("SHENKO_SOURCE_REVISION").unwrap_or_else(|_| "Unknown".into());
    let mut failures: Vec<String> = Vec::new();
    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut prompt_digests = std::collections::BTreeSet::new();
    for scenario in selected_scenarios {
        let mut passed = 0_usize;
        let mut time_awareness_sent = 0_usize;
        let mut observed_failures: Vec<String> = Vec::new();
        for _ in 0..samples {
            let attempt = async {
                match run_sample(&scenario, &base_url, &model, time_awareness).await {
                    Ok(result) => {
                        prompt_digests.insert(result.prompt_digest);
                        time_awareness_sent += usize::from(result.time_awareness_sent);
                        if !result.committed {
                            return Err(result.raw);
                        }
                        let parsed = result
                            .parsed
                            .as_ref()
                            .expect("committed sample has parsed output");
                        (scenario.check)(&scenario, &result.raw, parsed, result.reading_now)
                    }
                    Err(error) => Err(error),
                }
            }
            .await;
            match attempt {
                Ok(()) => passed += 1,
                Err(failure) => {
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
            "sent_ago_secs": scenario.sent_ago_secs,
            "time_awareness_sent": time_awareness_sent,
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
            "source_revision": source_revision,
            "prompt_digests": prompt_digests,
            "samples_per_scenario": samples,
            "min_rate": min_rate,
            "time_awareness": time_awareness,
            "scenario_filter": scenario_filter,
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
    use super::{default_address_text, remember_text_is_exactly, selected_scenarios};
    use shenko_types::ids::EntityId;
    use shenko_types::object::{Digest, ObjectRef, SchemaRef};
    use shenko_types::output::{OutputAction, OutputControl, ParsedOutput, PublicationTarget};
    use shenko_types::subject::{Disposition, DispositionSpec};

    fn parsed_with(actions: Vec<OutputAction>) -> ParsedOutput {
        ParsedOutput {
            direct_input_ids: Vec::new(),
            schema_version: 3,
            step_id: EntityId::new(),
            raw_ref: ObjectRef {
                digest: Digest::blake3(b"raw"),
                bytes: 3,
                media_type: "text/plain".into(),
                store_namespace: "test".into(),
                locator: "raw".into(),
                codec: SchemaRef {
                    name: "test".into(),
                    major: 1,
                    digest: Digest::blake3(b"schema"),
                },
            },
            text: String::new(),
            controls: actions
                .into_iter()
                .map(|action| OutputControl {
                    action_id: EntityId::new(),
                    spans: Vec::new(),
                    tool_call: None,
                    action,
                })
                .collect(),
        }
    }

    fn remember(text: &str) -> OutputAction {
        OutputAction::Remember {
            text: text.into(),
            supersedes_entry_id: None,
            knowledge_kind: None,
            applicability: None,
            sources: Vec::new(),
        }
    }

    fn dispose() -> OutputAction {
        OutputAction::Dispose {
            spec: DispositionSpec {
                event_id: EntityId::new(),
                disposition: Disposition::Acknowledged,
                reason: None,
                priority: None,
                review_after: None,
            },
        }
    }

    #[test]
    fn time_remember_allows_one_parser_validated_dispose() {
        let parsed = parsed_with(vec![
            remember("当前 UTC 时间是 2026-12-10 20:16。"),
            dispose(),
        ]);
        remember_text_is_exactly("当前 UTC 时间是 2026-12-10 20:16。", "", &parsed).unwrap();
    }

    #[test]
    fn time_remember_still_rejects_wrong_text_and_non_dispose_controls() {
        let expected = "当前 UTC 时间是 2026-12-10 20:16。";
        let wrong = parsed_with(vec![remember("当前 UTC 时间是 2026-12-10 17:16。")]);
        assert!(remember_text_is_exactly(expected, "", &wrong).is_err());

        let extra_remember = parsed_with(vec![remember(expected), remember(expected)]);
        assert!(remember_text_is_exactly(expected, "", &extra_remember).is_err());

        let reply = parsed_with(vec![
            remember(expected),
            OutputAction::Reply {
                target: PublicationTarget::new("qq", "private", "10001", "qq:10000")
                    .with_scope(None, Some("10001".into()))
                    .with_message_reference(None),
                text: "hello".into(),
            },
        ]);
        assert!(remember_text_is_exactly(expected, "", &reply).is_err());

        let other = parsed_with(vec![
            remember(expected),
            OutputAction::ToolError {
                reason: "not a time action".into(),
            },
        ]);
        assert!(remember_text_is_exactly(expected, "", &other).is_err());

        let two_disposes = parsed_with(vec![remember(expected), dispose(), dispose()]);
        assert!(remember_text_is_exactly(expected, "", &two_disposes).is_err());
    }

    #[test]
    fn scenario_filter_selects_only_named_scenarios() {
        let selected = selected_scenarios(Some(
            "state_current_utc_time, reply_to_fresh_timestamped_message",
        ));
        let names: Vec<&str> = selected.iter().map(|scenario| scenario.name).collect();
        assert_eq!(
            names,
            [
                "reply_to_fresh_timestamped_message",
                "state_current_utc_time"
            ]
        );
    }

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
