//! Real Store/parser/broker/HTTP mechanics with scripted loopback responses.
//! These are not live-model behavior or provider-capacity evidence.
use super::{commit_output, execute_step, fixture, record_result, state};
use crate::{ModelChildHandler, NativeChildService};
use anyhow::Context as _;
use shenko_broker::{
    broker::{Broker, BrokerHandle},
    local_provider::LocalModelProvider,
};
use shenko_store::{Store, external::MODEL_CHILD_STEP_OPERATION};
use shenko_types::{
    ids::*,
    inbox::{InboxEvent, InboxEventKind},
    operation::{OperationOutcome, OperationState},
    task::*,
};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[path = "model_child_continuation_tests.rs"]
mod continuation;

/// Answer native metadata probes without consuming a scripted generation.
async fn read_wire(listener: &TcpListener) -> (TcpStream, serde_json::Value) {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
    let result = async {
        loop {
            let (mut socket, _) = listener.accept().await.context("accept loopback request")?;
            let (bytes, start) = tokio::time::timeout(Duration::from_secs(5), async {
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let (start, length) = loop {
                    let count = socket.read(&mut chunk).await.context("read loopback headers")?;
                    anyhow::ensure!(count != 0, "loopback request ended before complete headers");
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        anyhow::ensure!(end + 4 <= MAX_HEADER_BYTES, "loopback headers exceed fixture bound");
                        let headers = std::str::from_utf8(&bytes[..end]).context("decode loopback headers")?;
                        let mut length = None;
                        for line in headers.split("\r\n").skip(1) {
                            anyhow::ensure!(!line.contains(['\r', '\n']), "malformed loopback header line");
                            let (name, value) = line.split_once(':').context("loopback header lacks colon")?;
                            anyhow::ensure!(!name.is_empty() && !name.bytes().any(|byte| byte.is_ascii_whitespace()),
                                "malformed loopback header name");
                            anyhow::ensure!(!name.eq_ignore_ascii_case("transfer-encoding"),
                                "unexpected transfer-encoding on native sized JSON request");
                            if name.eq_ignore_ascii_case("content-length") {
                                anyhow::ensure!(length.is_none(), "duplicate loopback content-length");
                                let value = value.trim();
                                anyhow::ensure!(!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
                                    "invalid loopback content-length");
                                length = Some(value.parse::<usize>().context("loopback content-length overflow")?);
                            }
                        }
                        let length = length.unwrap_or(0);
                        anyhow::ensure!(length <= MAX_BODY_BYTES, "loopback body exceeds fixture bound");
                        break (end + 4, length);
                    }
                    anyhow::ensure!(bytes.len() < MAX_HEADER_BYTES, "loopback headers exceed fixture bound");
                };
                let end = start.checked_add(length).context("loopback request length overflow")?;
                while bytes.len() < end {
                    let remaining = (end - bytes.len()).min(chunk.len());
                    let count = socket.read(&mut chunk[..remaining]).await.context("read loopback body")?;
                    anyhow::ensure!(count != 0, "loopback request ended before complete body");
                    bytes.extend_from_slice(&chunk[..count]);
                }
                anyhow::ensure!(bytes.len() == end, "unexpected bytes after framed loopback body");
                Ok::<_, anyhow::Error>((bytes, start))
            }).await.context("loopback headers/body timed out")??;
            let headers = std::str::from_utf8(&bytes[..start - 4]).context("decode loopback request line")?;
            let mut request = headers.split("\r\n").next().context("missing request line")?.split_whitespace();
            let method = request.next().context("missing request method")?;
            let target = request.next().context("missing request target")?;
            anyhow::ensure!(request.next() == Some("HTTP/1.1") && request.next().is_none(),
                "malformed loopback HTTP/1.1 request line");
            let path = target.split('?').next().context("missing request path")?;
            let body = &bytes[start..];
            let (content_type, response) = match (method, path) {
                ("GET", "/v1/models") => ("application/json", r#"{"data":[]}"#),
                ("GET", "/metrics") => ("text/plain; version=0.0.4", "process_start_time_seconds 1\n"),
                ("POST", "/v1/chat/completions" | "/v1/messages") => {
                    anyhow::ensure!(!body.is_empty(), "generation has no framed JSON body");
                    let wire = serde_json::from_slice(body).context("decode complete generation JSON")?;
                    return Ok::<_, anyhow::Error>((socket, wire));
                }
                _ => anyhow::bail!("unexpected loopback provider request: {method} {target}"),
            };
            anyhow::ensure!(body.is_empty(), "metadata probe must have an empty body");
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).as_bytes())
                .await.context("answer loopback metadata probe")?;
            socket.shutdown().await.context("close loopback metadata probe")?;
        }
    }.await;
    match result {
        Ok(request) => request,
        Err(error) => panic!("loopback provider fixture failed: {error:#}"),
    }
}

async fn reply(socket: &mut TcpStream, model: &str) {
    reply_text(socket, &format!("scripted answer for {model}")).await;
}

async fn reply_text(socket: &mut TcpStream, text: &str) {
    reply_calls(socket, text, &[]).await;
}

/// The provider name of a registered tool at version 1.
fn tool_name(kind: &str) -> String {
    shenko_types::tool::provider_tool_name("task", kind, 1)
}

/// One completion that carries its calls in the provider's own tool channel.
async fn reply_calls(socket: &mut TcpStream, text: &str, calls: &[(String, serde_json::Value)]) {
    let tool_calls: Vec<_> = calls.iter().enumerate().map(|(index, (name, arguments))| serde_json::json!({
        "id":format!("call_{index}"), "type":"function",
        // A string stands for arguments the model wrote badly.
        "function":{"name":name, "arguments":arguments.as_str().map_or_else(|| arguments.to_string(), str::to_owned)},
    })).collect();
    let mut message = serde_json::json!({"role":"assistant", "content":text});
    if !tool_calls.is_empty() {
        message["tool_calls"] = tool_calls.into();
    }
    let raw = serde_json::json!({
        "id":"scripted-loopback-result",
        "choices":[{"message":message, "finish_reason":if calls.is_empty() { "stop" } else { "tool_calls" }}],
        "usage":{"prompt_tokens":12,"completion_tokens":7},
    })
    .to_string();
    socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}", raw.len()).as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

/// A batch cannot allocate the same remainder to siblings. The first nested
/// run keeps its full allocation after completion, and the parent may still
/// synthesize a final text with zero tool credits left. Reopening retains
/// both the allocation and the refused call's original feedback.
#[tokio::test]
async fn nested_siblings_share_durable_budget_and_leave_room_for_final_text() -> anyhow::Result<()>
{
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let nested = serde_json::json!({
        "goal":"Read the supplied fact.", "system_prompt":"Return a finite observation.",
        "model":"nested-child", "profile_id":"local.openai.chat_completions", "max_tokens":64,
        "budget":{"max_total_tokens":512,"max_steps":1,"max_tool_calls":0},
    });
    let batch = [
        (tool_name("model.child"), nested.clone()),
        (tool_name("model.child"), nested),
    ];
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        // These are the three stages of one parent/nested/parent execution.
        let (mut first, wire) = read_wire(&listener).await;
        wires_tx.send(wire)?;
        reply_calls(&mut first, "", &batch).await;
        let (mut child, wire) = read_wire(&listener).await;
        wires_tx.send(wire)?;
        reply_text(&mut child, "The supplied fact was read.").await;
        let (mut final_step, wire) = read_wire(&listener).await;
        wires_tx.send(wire)?;
        reply_text(
            &mut final_step,
            "One child completed; its sibling could not be allocated.",
        )
        .await;
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(&store, &mut subject, 1, &[], &format!("[delegate] {}", serde_json::json!({
        "goal":"Review the supplied fact.","system_prompt":"Use the granted finite child and report.",
        "model":"parent-child","max_tokens":128,
        "budget":{"max_total_tokens":768,"max_steps":2,"max_tool_calls":1},
        "tools":[{"kind":"model.child","definition_version":1}],
    }))).await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("parent task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || format!("usage={:?}", store.model_child_budget_usage(task.task_id)),
    )
    .await;
    server.await??;
    assert_eq!(
        wires_rx.recv().await.context("parent request")?["model"],
        "parent-child"
    );
    assert_eq!(
        wires_rx.recv().await.context("nested request")?["model"],
        "nested-child"
    );
    let summary = wires_rx.recv().await.context("parent summary")?;
    assert_eq!(summary["model"], "parent-child");
    assert!(
        summary["messages"]
            .to_string()
            .contains("model child budget exhausted")
    );
    let result = store
        .native_task_result(task.task_id)?
        .context("parent result")?
        .result
        .context("payload")?;
    assert_eq!(result["termination"], "completed");
    assert_eq!(result["reserved_tokens"], 526);
    assert_eq!(result["reserved_tool_calls"], 1);
    let call_id = result["transcript"][0]["tool_calls"][1]["call_id"]
        .as_str()
        .context("refused call id")?;
    let refused_id = shenko_store::child_tool_task_id(call_id);
    assert!(store.get_task(refused_id)?.is_none());
    assert!(
        store
            .model_child_tool_refusal(task.task_id, refused_id)?
            .is_some()
    );
    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    drop(store);
    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    let usage = reopened.model_child_budget_usage(task.task_id)?;
    assert_eq!(usage.reserved_tokens, 526);
    assert_eq!(usage.reserved_tool_calls, 1);
    assert!(
        reopened
            .model_child_tool_refusal(task.task_id, refused_id)?
            .is_some()
    );
    Ok(())
}

/// A call that names no offered tool, or whose arguments are not JSON, runs
/// nothing. The child reads why and may repair it within the same finite
/// budget; refused calls never become Completed.
#[tokio::test]
async fn refused_child_calls_exhaust_the_same_finite_repair_budget() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut original, _) = read_wire(&listener).await;
        reply_calls(
            &mut original,
            "",
            &[("host_printf".into(), serde_json::json!({}))],
        )
        .await;
        let (mut repair, wire) = read_wire(&listener).await;
        let messages = wire["messages"].as_array().unwrap();
        let answer = messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(answer["tool_call_id"], "call_0");
        assert!(
            answer["content"]
                .as_str()
                .unwrap()
                .contains("没有名为 host_printf 的工具"),
            "{answer}"
        );
        reply_calls(&mut repair, "", &[("ask".into(), "{\"question\":".into())]).await;
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal":"Return a finite observation.","system_prompt":"Report the supplied fact.",
                "model":"invalid-child","max_tokens":64,
                "budget":{"max_total_tokens":128,"max_steps":2,"max_tool_calls":0},
            })
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("child task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || "invalid control repair remains pending".into(),
    )
    .await;
    server.await?;
    let settled = store
        .native_task_result(task.task_id)?
        .context("failed child result")?;
    assert!(matches!(settled.outcome, TaskOutcome::Failed { .. }));
    let result = settled.result.context("result payload")?;
    assert_eq!(result["termination"], "steps_exhausted");
    assert_eq!(
        result["step_records"][0]["not_executed"][0]["name"],
        "host_printf"
    );
    assert!(
        result["step_records"][1]["not_executed"][0]["reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(result["reserved_tokens"], 14);
    assert_eq!(
        result["transcript"].as_array().context("transcript")?.len(),
        2
    );
    for record in result["transcript"].as_array().unwrap() {
        assert!(record["complete"].as_bool().unwrap());
        assert_eq!(record["calls"][0]["action"]["type"], "rejected", "{record}");
        assert!(
            record["question"].is_null() && record["tool_calls"].as_array().unwrap().is_empty()
        );
    }
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

fn delegation(model: &str, prompt: &str, goal: &str, max_tokens: u64) -> String {
    format!(
        "[delegate] {}",
        serde_json::json!({"goal":goal,"system_prompt":prompt,"model":model,"max_tokens":max_tokens})
    )
}

fn service(
    store: &Arc<Store>,
    handle: BrokerHandle,
    generation: RuntimeGeneration,
) -> Arc<NativeChildService> {
    let service = Arc::new(NativeChildService::new(Arc::clone(store), generation));
    service
        .install(Arc::new(
            ModelChildHandler::new(Arc::clone(store), handle, cordis_core::Context::new()).unwrap(),
        ))
        .unwrap();
    service.recover().unwrap();
    service
}
/// The subject's own native-child service, published in its plugin context
/// before any step seals S0: the frozen request then offers the same
/// model-child tool a live subject has, and S1 admits the tool call the
/// fixture records for the legacy control line.
fn publish_service(
    subject: &mut crate::loop_runner::SubjectLoopState,
    service: &Arc<NativeChildService>,
) -> cordis_core::service::ServicePublication<NativeChildService> {
    subject.plugin_context.provide(Arc::clone(service)).unwrap()
}

/// The implementation reference the subject's own registry offers for a native
/// kind. The dispatcher claims with this exact registered reference, so a
/// manual claim in a test uses it too instead of the handler's unregistered one.
fn offered_implementation(
    service: &NativeChildService,
    kind: &str,
) -> shenko_types::task::ImplementationRef {
    use shenko_types::tool::ToolExecutor;
    service
        .offered_tools(None)
        .into_iter()
        .find_map(|tool| match tool.executor {
            ToolExecutor::Native {
                kind: offered,
                implementation,
                ..
            } if offered == kind => Some(implementation),
            _ => None,
        })
        .expect("the subject offers this native kind")
}

/// The one durable model step of a child run. Every model step of a finite
/// child is its own operation on the shared inference ledger.
fn child_step(store: &Store, task_id: EntityId) -> shenko_types::operation::OperationRecord {
    store
        .external_task_operations(task_id, MODEL_CHILD_STEP_OPERATION)
        .expect("the child run records its model steps")
        .pop()
        .expect("the child run has at least one model step")
}

/// The visible text is bounded for display and kept whole beside it. Text
/// that looks like a call stays text; the calls travel in their own channel.
#[test]
fn child_step_bounds_display_text_and_keeps_calls_apart() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (_dir, store, agent) = fixture();
            store.start_subject_dispatcher()?;
            let display_limit = 64 * 1024;
            let leading = "[tool:example.read:1] {}\n\n";
            let padding = "x".repeat(display_limit - 1 - leading.len());
            // The display bound falls inside this multibyte character.
            let raw = format!("{leading}{padding}界 continued evidence\n");
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("http://{}", listener.local_addr()?);
            let text = raw.clone();
            let server = tokio::spawn(async move {
                let (mut socket, wire) = read_wire(&listener).await;
                reply_calls(
                    &mut socket,
                    &text,
                    &[(
                        "ask".into(),
                        serde_json::json!({"question":"Which source?"}),
                    )],
                )
                .await;
                Ok::<_, std::io::Error>(wire)
            });
            let (broker, handle) = Broker::with_local_provider(
                LocalModelProvider::new(endpoint, "subject-model".into()),
                1,
            )?;
            let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
            let native = service(&store, handle, subject.head.software_generation.clone());
            let _publication = publish_service(&mut subject, &native);
            commit_output(
                &store,
                &mut subject,
                1,
                &[],
                &delegation(
                    "literal-review",
                    "Keep source examples literal.",
                    "Review the complete source.",
                    64,
                ),
            )
            .await;
            let task = store
                .native_task_candidates_after(None, 8)?
                .pop()
                .context("the delegation creates a native child task")?
                .1;
            let run = tokio::spawn(broker.run());
            drive_until(
                &native,
                || {
                    store
                        .native_task_result(task.task_id)
                        .is_ok_and(|result| result.is_some())
                },
                || {
                    format!(
                        "operations={:?}",
                        store
                            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                            .map(|rows| rows.len())
                    )
                },
            )
            .await;
            assert_eq!(server.await??["model"], "literal-review");

            let step = child_step(&store, task.task_id);
            let attempt = store.external_operation_attempt(step.operation_id)?;
            let receipt = store.external_evidence(
                attempt
                    .final_receipt_id
                    .context("the completed model step has a final receipt")?,
            )?;
            let original: serde_json::Value =
                serde_json::from_slice(&store.cas.read_object(&receipt.raw_ref.digest)?)?;
            assert_eq!(original["response"]["content"].as_str(), Some(raw.as_str()));
            let normalized = receipt
                .normalized_ref
                .as_ref()
                .context("the receipt retains its normalized step record")?;
            let record: serde_json::Value =
                serde_json::from_slice(&store.cas.read_object(&normalized.digest)?)?;
            assert_eq!(record["text"].as_str(), Some(&raw[..display_limit - 1]));
            assert_eq!(record["text_truncated"], true);
            assert_eq!(record["complete"], true);
            assert_eq!(record["tool_calls"], serde_json::json!([]));
            assert_eq!(record["reasoning"], serde_json::Value::Null);
            assert_eq!(record["question"], "Which source?");
            let output_ref: shenko_types::object::ObjectRef =
                serde_json::from_value(record["output_ref"].clone())?;
            assert_eq!(output_ref.bytes, raw.len() as u64);
            assert_eq!(
                output_ref.digest,
                shenko_types::object::Digest::blake3(raw.as_bytes())
            );
            assert_eq!(store.cas.read_object(&output_ref.digest)?, raw.as_bytes());
            let result = store
                .native_task_result(task.task_id)?
                .context("the child run has a settled result")?;
            assert!(matches!(result.outcome, TaskOutcome::Succeeded));
            let result = result
                .result
                .as_ref()
                .context("the successful child run retains its result payload")?;
            assert_eq!(result["termination"], "needs_decision");
            assert_eq!(result["question"], "Which source?");
            assert_eq!(result["transcript"][0], record);
            assert_eq!(
                store.external_operation_attempts(step.operation_id)?.len(),
                1
            );
            native.close_and_join(0).await;
            run.abort();
            let _ = run.await;
            Ok(())
        })
}

/// A terminal provider refusal is a Failed generation, never an empty
/// successful run. The step keeps its original E1 and the run-result
/// operation settles Failed with the refusal as its durable record.
#[test]
fn a_rejected_generation_settles_the_run_as_failed_with_its_original_e1() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            for truncated in [false, true] {
                assert_failed_generation(truncated).await?;
            }
            Ok(())
        })
}

async fn assert_failed_generation(truncated: bool) -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            let (status, body) = if truncated {
                ("200 OK", serde_json::json!({"choices":[{"message":{"role":"assistant",
                    "content":"incomplete answer must not publish",
                    "tool_calls":[{"id":"call_0","type":"function","function":{"name":"reply","arguments":"{\"text\":\"incomplete\"}"}}]},
                    "finish_reason":"length"}]}).to_string())
            } else {
                (
                    "404 Not Found",
                    serde_json::json!({"error":"no such model"}).to_string(),
                )
            };
            socket.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let spec = serde_json::json!({"model":"rejected-child", "system_prompt":"Report only observed facts.",
        "goal":"Return this finite review.", "max_tokens":64,
        "reply_grant":{"target":{"schema_version":2,"channel":"qq","kind":"group","id":"12345","account":"qq:9"},
            "allowed_message_types":["text"],"expires_at":chrono::Utc::now()+chrono::Duration::hours(1)}});
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(&store, &mut subject, 1, &[], &format!("[delegate] {spec}")).await;
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || {
            store
                .native_task_result(task.task_id)
                .is_ok_and(|result| result.is_some())
        },
        || {
            format!(
                "operations={:?}",
                store
                    .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let step = child_step(&store, task.task_id);
    assert!(
        matches!(
            step.outcome,
            Some(shenko_types::operation::OperationOutcome::Failed)
        ),
        "a rejected generation is a failed step, not a successful one: {:?}",
        step.outcome
    );
    let attempt = store.external_operation_attempt(step.operation_id).unwrap();
    let receipt = store
        .external_evidence(
            attempt
                .final_receipt_id
                .expect("the refusal is durable evidence"),
        )
        .unwrap();
    let raw: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&receipt.raw_ref.digest)?)?;
    if truncated {
        assert_eq!(
            raw["response"]["content"],
            "incomplete answer must not publish"
        );
        assert_eq!(raw["response"]["stop_reason"], "length");
    } else {
        assert_eq!(raw["status"]["rejected"]["http_status"], 404);
        assert_eq!(raw["termination"]["kind"], "transport_rejected");
        assert!(
            raw["response"].is_null(),
            "a refused request has no provider text to adopt"
        );
    }
    let result = store.native_task_result(task.task_id).unwrap().unwrap();
    assert!(
        matches!(result.outcome, TaskOutcome::Failed { .. }),
        "a failed generation cannot settle a successful run: {:?}",
        result.outcome
    );
    assert_eq!(
        result.result.as_ref().unwrap()["termination"],
        "generation_failed"
    );
    assert_eq!(
        result.result.as_ref().unwrap()["publications"],
        serde_json::json!([])
    );
    assert!(
        store
            .committed_intents(Some("publication"), None, 1)
            .unwrap()
            .is_empty(),
        "a partial reply must not enter the publication ledger"
    );
    assert_eq!(
        wires_rx.len(),
        1,
        "a refused generation is terminal: no second request"
    );
    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    run.abort();
    let _ = run.await;
    drop(handle);
    server.abort();
    let _ = server.await;
    drop(store);
    // This is a reload of an already settled result, not run reconciliation.
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let (_, next) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let restored = service(&reopened, next.clone(), head.software_generation);
    restored.recover().unwrap();
    assert!(
        matches!(
            reopened
                .native_task_result(task.task_id)
                .unwrap()
                .unwrap()
                .outcome,
            TaskOutcome::Failed { .. }
        ),
        "a durable failed run must not become successful after a reopen"
    );
    restored.close_and_join(0).await;
    drop(restored);
    drop(next);
    Ok(())
}

#[tokio::test]
async fn failed_generation_reopens_after_e1_without_a_second_send() -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskHandler, NativeTaskInvocation};
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut wait = Some(wait);
        loop {
            let (mut socket, wire) = read_wire(&listener).await;
            sent.send(wire).unwrap();
            if let Some(wait) = wait.take() {
                wait.await.unwrap();
            }
            let body = b"{\"error\":\"no such model\"}";
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 404 Not Found\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let handler = Arc::new(
        ModelChildHandler::new(store.clone(), handle.clone(), cordis_core::Context::new()).unwrap(),
    );
    let descriptor = handler.descriptor()?;
    let native = Arc::new(NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    native.install(handler.clone()).unwrap();
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "failed-child",
            "Keep the original evidence.",
            "Report the provider outcome.",
            64,
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let claim = store
        .claim_native_task(
            task.task_id,
            offered_implementation(&native, crate::model_child::MODEL_CHILD_KIND),
            false,
        )
        .unwrap()
        .unwrap();
    let decision: shenko_types::subject::StepDecision =
        serde_json::from_slice(&store.cas.read_object(&task.input_ref.digest).unwrap()).unwrap();
    let input = decision
        .delegated_task_intents
        .iter()
        .find(|intent| intent.intent_id == task.task_id)
        .unwrap()
        .definition
        .as_ref()
        .unwrap()
        .input
        .clone();
    let invocation = NativeTaskInvocation {
        context: shenko_types::agent::CallContext {
            caller_instance_id: store.capabilities.incarnation,
            role_revision: descriptor.role_revision,
            task_id: Some(task.task_id),
            expected_task_revision: Some(claim.invocation.task_revision.0),
            invocation_id: Some(claim.invocation.invocation_id),
            controller_epoch: claim.invocation.epoch,
            software_generation: claim.software_generation.clone(),
            authority_refs: descriptor.authority_refs,
            trace_id: EntityId::new(),
        },
        task_invocation: claim.invocation.clone(),
        task: claim.task.clone(),
        operation_id: claim.operation_id,
        authority: shenko_types::operation::AuthorityRef {
            delegation_id: task.task_id,
            delegation_revision: RecordRevision(claim.invocation.task_revision.0),
            decision_ref: task.created_by_step_id.unwrap(),
        },
        input,
        child_tools: Some(native.tool_runtime()),
        cancellation: Default::default(),
    };
    let broker_run = tokio::spawn(broker.run());
    let mut execution = Box::pin(handler.execute(invocation));
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            result = &mut execution => panic!("child ended before provider release: {result:?}"),
            wire = received.recv() => assert_eq!(wire.unwrap()["model"], "failed-child"),
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    // Do not poll the worker again: the real broker records E1 independently.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if child_step(&store, task.task_id).state == OperationState::Resolved {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let step = child_step(&store, task.task_id);
    let attempt = store.external_operation_attempt(step.operation_id)?;
    let evidence = store
        .external_evidence(attempt.final_receipt_id.unwrap())
        .unwrap();
    let raw = store.cas.read_object(&evidence.raw_ref.digest).unwrap();
    assert_eq!(
        step.outcome,
        Some(shenko_types::operation::OperationOutcome::Failed)
    );
    assert!(store.get_operation(claim.operation_id).unwrap().is_none());
    assert!(store.native_task_result(task.task_id).unwrap().is_none());
    drop(execution);
    native.close_and_join(0).await;
    drop(native);
    drop(handler);
    drop(subject);
    broker_run.abort();
    let _ = broker_run.await;
    drop(handle);
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let (broker, next) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let restored = service(&reopened, next.clone(), head.software_generation);
    let broker_run = tokio::spawn(broker.run());
    drive_until(
        &restored,
        || reopened.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "task={:?}",
                reopened.external_task(task.task_id).map(|task| task.state)
            )
        },
    )
    .await;
    let result = reopened.native_task_result(task.task_id).unwrap().unwrap();
    assert!(matches!(result.outcome, TaskOutcome::Failed { .. }));
    assert_eq!(result.result.unwrap()["termination"], "generation_failed");
    assert_eq!(
        reopened
            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        reopened
            .external_operation_attempt(step.operation_id)
            .unwrap()
            .final_receipt_id,
        attempt.final_receipt_id
    );
    assert_eq!(
        reopened.cas.read_object(&evidence.raw_ref.digest).unwrap(),
        raw
    );
    assert!(
        received.try_recv().is_err(),
        "recovery sent a second generation"
    );
    restored.close_and_join(0).await;
    broker_run.abort();
    let _ = broker_run.await;
    server.abort();
    let _ = server.await;
    Ok(())
}

async fn converge_with_bounds<F, Fut, D, S>(
    mut step: F,
    mut done: D,
    mut state: S,
    pass_bound: Duration,
    convergence_bound: Duration,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
    D: FnMut() -> bool,
    S: FnMut() -> String,
{
    let started = std::time::Instant::now();
    let mut passes = 0u64;
    loop {
        if started.elapsed() > convergence_bound {
            return Err(format!(
                "no convergence within {convergence_bound:?} after {passes} dispatch passes (durable state: {})",
                state()
            ));
        }
        match tokio::time::timeout(pass_bound, step()).await {
            Ok(()) => {}
            Err(_) => {
                return Err(format!(
                    "a dispatch pass did not finish within {pass_bound:?} (durable state: {})",
                    state()
                ));
            }
        }
        passes += 1;
        if done() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// One bounded dispatch pass of the native service.
const PASS_BOUND: Duration = Duration::from_secs(30);
/// The overall bound of one convergence.
const CONVERGENCE_BOUND: Duration = Duration::from_secs(120);

/// The convergence bound must interrupt a dispatch pass that never finishes
/// and must bound a dispatch that never converges. A counter-only control
/// would prove neither.
#[tokio::test]
async fn convergence_bound_interrupts_a_stuck_pass_and_a_diverging_dispatch() {
    let stuck = converge_with_bounds(
        || std::future::pending::<()>(),
        || false,
        || "durable state: probe".to_string(),
        Duration::from_millis(50),
        Duration::from_secs(5),
    )
    .await
    .expect_err("a dispatch pass that never finishes must be interrupted");
    assert!(
        stuck.contains("did not finish"),
        "unexpected refusal: {stuck}"
    );

    let diverging = converge_with_bounds(
        || async {},
        || false,
        || "durable state: probe".to_string(),
        Duration::from_millis(50),
        Duration::from_millis(120),
    )
    .await
    .expect_err("a dispatch that never converges must be bounded");
    assert!(
        diverging.contains("no convergence"),
        "unexpected refusal: {diverging}"
    );
}

async fn drive_until(
    service: &Arc<NativeChildService>,
    done: impl Fn() -> bool,
    state: impl Fn() -> String,
) {
    converge_with_bounds(
        || async {
            service.run_once().await.unwrap();
        },
        done,
        state,
        PASS_BOUND,
        CONVERGENCE_BOUND,
    )
    .await
    .unwrap_or_else(|error| panic!("bounded model child mechanics did not converge: {error}"));
}

#[tokio::test]
async fn distinct_authored_children_use_selected_wire_and_reopen_owned_results()
-> anyhow::Result<()> {
    use shenko_broker::{
        admission::CapacityProvenance,
        provider::AnthropicProvider,
        registry::ProviderRegistry,
        request::ProviderBinding,
        resource::{ExternalClientUsage, ResourceDomain, ResourceDomainIdentity},
    };
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let other_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_endpoint = format!("http://{}", other_listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let other_wires = wires_tx.clone();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        assert_eq!(
            wire["model"], "child-a",
            "omitting profile_id keeps the original transport"
        );
        reply(&mut socket, wire["model"].as_str().unwrap()).await;
        wires_tx.send(wire).unwrap();
    });
    let other_server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&other_listener).await;
        assert_eq!(
            wire["model"], "child-b",
            "explicit profile reaches its own endpoint and protocol"
        );
        let raw = serde_json::json!({
            "id":"scripted-other-provider", "type":"message", "role":"assistant",
            "content":[{"type":"text","text":"scripted answer for child-b"}],
            "stop_reason":"end_turn", "usage":{"input_tokens":12,"output_tokens":7},
        })
        .to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}", raw.len()).as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        other_wires.send(wire).unwrap();
    });
    let make_domain = |id: &str| {
        ResourceDomain::new(
            ResourceDomainIdentity {
                domain_id: id.into(),
                engine_identity: id.into(),
                engine_incarnation: None,
                epoch: 1,
            },
            1,
            CapacityProvenance::Configured,
            None,
            CapacityProvenance::Unknown,
        )
    };
    let local_domain = make_domain("fixture.local");
    let other_domain = make_domain("fixture.other");
    let registry = Arc::new(ProviderRegistry::new());
    registry.install(Arc::new(LocalModelProvider::new(
        endpoint.clone(),
        "subject-model".into(),
    )));
    let mut profile = AnthropicProvider::with_endpoint(
        "fixture-key".into(),
        other_endpoint,
        "configured-other-model",
    )
    .profile()
    .clone();
    profile.profile_id = "fixture.anthropic.child".into();
    profile.resource_domain_id = "fixture.other".into();
    let other_binding = profile.binding();
    registry.install(Arc::new(
        AnthropicProvider::with_profile(profile, "fixture-key".into()).unwrap(),
    ));
    let (broker, handle) = Broker::with_registry(registry, Arc::clone(&local_domain))?;
    handle
        .domains()
        .register(Arc::clone(&other_domain))
        .unwrap();
    let other_handle = handle.for_binding(&other_binding).unwrap();
    assert_eq!(other_handle.domain().identity().domain_id, "fixture.other");
    assert_eq!(
        other_handle
            .for_binding(handle.binding())
            .unwrap()
            .domain()
            .identity()
            .domain_id,
        "fixture.local"
    );
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let first = delegation(
        "child-a",
        "Independent analyst. Keep literal evidence.",
        "Explain the supplied alpha evidence.",
        96,
    );
    let second = delegation(
        "child-b",
        "Independent critic. Question assumptions.",
        "Review the supplied beta assumptions.",
        128,
    );
    let mut second: serde_json::Value =
        serde_json::from_str(second.strip_prefix("[delegate] ").unwrap()).unwrap();
    second["profile_id"] = serde_json::json!("fixture.anthropic.child");
    let second = format!("[delegate] {second}");
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!("{first}\n{second}\n两项有限研究已委派。"),
    )
    .await;
    local_domain.register_external_client(ExternalClientUsage {
        client_ref: "busy-local-engine".into(),
        units: 1,
        enforceable: true,
        evidence: Some("fixture reservation".into()),
    });
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.ready_native_results(agent, 8).unwrap().len() == 1,
        || "other provider must progress while the original physical domain is full".into(),
    )
    .await;
    assert_eq!(
        store.ready_native_results(agent, 8).unwrap()[0]
            .result
            .as_ref()
            .unwrap()["provider_binding"]["profile"]["profile_id"],
        "fixture.anthropic.child"
    );
    assert_eq!(
        handle.active_count(),
        0,
        "another physical domain does not charge the original engine"
    );
    assert_eq!(
        other_handle.active_count(),
        0,
        "the other provider settled its own charge"
    );
    assert!(local_domain.release_external_client("busy-local-engine"));
    drive_until(
        &native,
        || store.ready_native_results(agent, 8).unwrap().len() == 2,
        || {
            let candidates = store
                .native_task_candidates_after(None, 8)
                .map(|rows| {
                    rows.iter()
                        .map(|(_, record)| format!("{:?}", record.state))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_else(|error| format!("unreadable:{error}"));
            format!(
                "candidates=[{candidates}] ready={} broker_active={}",
                store
                    .ready_native_results(agent, 8)
                    .map(|rows| rows.len())
                    .unwrap_or(0),
                handle.active_count(),
            )
        },
    )
    .await;
    let wires = [
        wires_rx.recv().await.unwrap(),
        wires_rx.recv().await.unwrap(),
    ];
    server.await.unwrap();
    other_server.await.unwrap();
    let results = store.ready_native_results(agent, 8).unwrap();
    for wire in &wires {
        let (semantic, goal, cap) = match wire["model"].as_str().unwrap() {
            "child-a" => (
                "Independent analyst. Keep literal evidence.",
                "Explain the supplied alpha evidence.",
                96,
            ),
            "child-b" => (
                "Independent critic. Question assumptions.",
                "Review the supplied beta assumptions.",
                128,
            ),
            other => panic!("unexpected provider model: {other}"),
        };
        // The child's own system prompt is the role contract, the authored
        // semantic prompt and the installed tool catalog.
        let sent_prompt = wire
            .get("system")
            .unwrap_or(&wire["messages"][0]["content"]);
        let goal_index = if wire.get("system").is_some() { 0 } else { 1 };
        assert!(sent_prompt.as_str().unwrap().contains(semantic));
        assert_eq!(wire["messages"][goal_index]["content"], goal);
        assert_eq!(wire["max_tokens"], cap);
        let result = results
            .iter()
            .find(|result| {
                let binding: ProviderBinding = serde_json::from_value(
                    result.result.as_ref().unwrap()["provider_binding"].clone(),
                )
                .unwrap();
                binding.model() == wire["model"].as_str().unwrap()
            })
            .unwrap();
        assert!(matches!(result.outcome, TaskOutcome::Succeeded));
        assert_eq!(result.result.as_ref().unwrap()["termination"], "completed");
        assert!(
            result.result.as_ref().unwrap()["answer"]
                .as_str()
                .unwrap()
                .contains(&format!(
                    "scripted answer for {}",
                    wire["model"].as_str().unwrap()
                ))
        );
        let task = store.external_task(result.task_id).unwrap();
        assert_eq!(
            task.owner,
            TaskOwner::Task {
                id: subject.head.subject_root_task_id
            }
        );
        let artifact: shenko_types::object::ObjectRef = serde_json::from_value(
            task.memos[shenko_store::child::NATIVE_IMPLEMENTATION_ARTIFACT].clone(),
        )
        .unwrap();
        assert_eq!(artifact.digest, task.implementation_ref.artifact_digest);
        assert_eq!(
            artifact.digest,
            shenko_kernel::native_artifact::native_artifact_digest()?
        );
        store.cas.verified_object_path(&artifact).unwrap();
        // The sealed delegation contract binds the authored choice.
        let operation = store.external_operation(result.operation_id).unwrap();
        assert_eq!(operation.contract_ref.artifact_digest, artifact.digest);
        assert_ne!(operation.contract_ref.contract_digest, artifact.digest);
        assert_ne!(
            operation.contract_ref.receipt_reader_ref.schema.digest,
            artifact.digest
        );
        let frozen: serde_json::Value =
            serde_json::from_slice(&store.cas.read_object(&operation.input_digest).unwrap())
                .unwrap();
        assert_eq!(frozen["spec"]["system_prompt"], semantic);
        let frozen_binding: ProviderBinding =
            serde_json::from_value(frozen["provider_binding"].clone()).unwrap();
        assert_eq!(frozen_binding.model(), wire["model"].as_str().unwrap());
        assert_eq!(frozen["schema_version"], 4);
        assert_eq!(
            frozen["child_provider_bindings"].as_array().unwrap().len(),
            2
        );
        if wire["model"] == "child-b" {
            assert_eq!(frozen_binding, other_binding.with_model("child-b").unwrap());
        }
        // The model step is its own durable operation with its own frozen payload.
        let step = child_step(&store, result.task_id);
        let step_input: serde_json::Value =
            serde_json::from_slice(&store.cas.read_object(&step.final_input_ref.digest).unwrap())
                .unwrap();
        assert_eq!(&step_input["payload"]["system_prompt"], sent_prompt);
        assert_eq!(step_input["max_tokens"], cap);
        assert_eq!(step_input["step_index"], 0);
        assert_eq!(
            store
                .external_operation_attempts(result.operation_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .external_operation_attempts(step.operation_id)
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(
        handle.binding().model(),
        "subject-model",
        "child choices cannot mutate the subject binding"
    );
    assert_eq!(handle.active_count(), 0);
    native.close_and_join(0).await;
    drop(native);
    run.abort();
    let _ = run.await;
    drop(subject);
    drop(store);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let (_, next) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let native = service(&reopened, next.clone(), head.software_generation);
    native.run_once().await.unwrap();
    assert_eq!(handle.active_count(), 0);
    let ready = reopened.ready_native_results(agent, 8).unwrap();
    assert_eq!(
        ready.iter().map(|r| r.result_id).collect::<Vec<_>>(),
        results.iter().map(|r| r.result_id).collect::<Vec<_>>()
    );
    for result in ready {
        assert_eq!(
            reopened
                .external_operation_attempts(result.operation_id)
                .unwrap()
                .len(),
            1
        );
        // The reopened child did not send a second generation.
        assert_eq!(
            reopened
                .external_operation_attempts(child_step(&reopened, result.task_id).operation_id)
                .unwrap()
                .len(),
            1
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_stopped_waiter_retains_late_provider_e1_without_t2() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wire_tx, wire_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        wire_tx.send(wire).unwrap();
        release_rx.await.unwrap();
        reply(&mut socket, "cancel-child").await;
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "cancel-child",
            "Report only the supplied facts.",
            "Return this finite review.",
            64,
        ),
    )
    .await;
    let run = tokio::spawn(broker.run());
    native.run_once().await.unwrap();
    let wire = tokio::time::timeout(Duration::from_secs(5), wire_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wire["model"], "cancel-child");
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let operation_id = child_step(&store, task.task_id).operation_id;
    assert_eq!(handle.active_count(), 1);
    native
        .cancel(task.task_id, "owner cancelled", AbortScope::Task)
        .unwrap();
    native.close_and_join(0).await;
    assert_eq!(
        handle.active_count(),
        1,
        "stopping a managed waiter is not provider termination"
    );
    release_tx.send(()).unwrap();
    server.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.external_operation(operation_id).unwrap().state != OperationState::Resolved {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(handle.active_count(), 0);
    assert!(
        store
            .external_task(task.task_id)
            .unwrap()
            .abort_request
            .is_some()
    );
    assert!(store.native_task_result(task.task_id).unwrap().is_none());
    assert!(store.ready_native_results(agent, 8).unwrap().is_empty());
    assert_eq!(
        store
            .external_operation_evidence(operation_id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .external_operation_attempts(operation_id)
            .unwrap()
            .len(),
        1
    );
    run.abort();
    let _ = run.await;
    Ok(())
}

#[tokio::test]
async fn interactive_input_yields_child_after_original_generation_and_settles_cancelled()
-> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wire_tx, wire_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        wire_tx
            .send(wire)
            .map_err(|error| anyhow::anyhow!("send the observed child wire: {error:?}"))?;
        release_rx
            .await
            .context("wait for the test to release the provider")?;
        reply(&mut socket, "yield-child").await;
        Ok::<_, anyhow::Error>(
            tokio::time::timeout(Duration::from_millis(150), listener.accept())
                .await
                .is_err(),
        )
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "yield-child",
            "Report only the supplied facts.",
            "Return this finite review.",
            64,
        ),
    )
    .await;
    let run = tokio::spawn(broker.run());
    native.run_once().await?;
    let wire = tokio::time::timeout(Duration::from_secs(5), wire_rx)
        .await?
        .context("receive the child wire")?;
    assert_eq!(wire["model"], "yield-child");
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("the subject admitted a model child")?
        .1;
    let event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"text":"new owner input"}),
        created_at: chrono::Utc::now(),
        source: "web_ui".into(),
    };
    let background = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::TaskResult,
        payload: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        source: "native-child".into(),
    };
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(
            Some(&native),
            std::slice::from_ref(&background)
        )?,
        0
    );
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(
            Some(&native),
            std::slice::from_ref(&event)
        )?,
        1
    );
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(
            Some(&native),
            std::slice::from_ref(&event)
        )?,
        0
    );
    let request_id = store
        .native_generation_yield_request(task.task_id)?
        .context("the interactive input created a yield request")?;
    assert!(store.external_task(task.task_id)?.abort_request.is_none());
    assert_eq!(
        handle.active_count(),
        1,
        "yield does not abandon the original provider waiter"
    );
    assert!(store.native_task_result(task.task_id)?.is_none());
    release_tx
        .send(())
        .map_err(|error| anyhow::anyhow!("release the original provider request: {error:?}"))?;
    assert!(
        server.await??,
        "the yielded child started another generation"
    );
    drive_until(
        &native,
        || {
            store
                .external_task(task.task_id)
                .is_ok_and(|task| task.is_terminal())
        },
        || {
            format!(
                "task={:?}",
                store.external_task(task.task_id).map(|task| task.state)
            )
        },
    )
    .await;
    let result = store
        .native_task_result(task.task_id)?
        .context("the yielded child settled a terminal result")?;
    assert_eq!(result.outcome, TaskOutcome::Cancelled);
    let value = result
        .result
        .context("the cancelled child retained its result payload")?;
    assert_eq!(value["termination"], "cancelled");
    assert_eq!(value["steps"], 1);
    assert_eq!(
        value["step_records"]
            .as_array()
            .context("step records are an array")?
            .len(),
        1
    );
    assert!(
        value["reserved_tokens"]
            .as_u64()
            .context("reserved tokens are numeric")?
            > 0
    );
    assert_eq!(
        value["continuation"]["continue_task_id"],
        task.task_id.to_string()
    );
    assert_eq!(value["continuation"]["owner_answer_required"], false);
    assert_eq!(
        store.external_operation(result.operation_id)?.outcome,
        Some(OperationOutcome::Cancelled)
    );
    assert_eq!(
        store
            .external_operation_attempts(child_step(&store, task.task_id).operation_id)?
            .len(),
        1
    );
    assert_eq!(
        store.native_generation_yield_request(task.task_id)?,
        Some(request_id)
    );
    let policy = crate::interrupt_policy::InterruptPolicyConfig {
        stall_threshold: 1,
        policy_revision: 1,
    };
    assert_eq!(
        crate::interrupt_policy::observe_and_propose(&store, Some(&handle), agent, policy)?,
        1
    );
    assert_eq!(
        crate::interrupt_policy::observe_and_propose(&store, Some(&handle), agent, policy)?,
        0
    );
    let events = store
        .pending_inbox_events(agent, 32)?
        .into_iter()
        .map(|(_, data)| serde_json::from_str::<InboxEvent>(&data))
        .collect::<Result<Vec<_>, _>>()?;
    let stall = events
        .into_iter()
        .find(|event| {
            event.payload.get("kind").and_then(|value| value.as_str())
                == Some(shenko_types::inbox::INTERRUPT_STALL_KIND)
        })
        .context("the stalled child produces one merged policy suggestion")?;
    assert_eq!(stall.payload["task_id"], task.task_id.to_string());
    assert_eq!(stall.payload["interruptions"], 1);
    assert!(
        stall.payload["replay_input_bytes"]
            .as_u64()
            .context("replay cost is numeric")?
            > 0
    );
    // 按取消回执续跑，不补造 owner_answer。只录下原生调用就关闭，再从原 S0 提交。
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    execute_step(2, &[], &mut subject, &stop).await?;
    let body = super::chat_body(
        "",
        &[(
            &tool_name("model.child"),
            serde_json::json!({
                "goal":"继续检查", "system_prompt":"只报告事实", "model":"yield-child",
                "continue_task_id":task.task_id, "max_tokens":64,
                "budget":{"max_total_tokens":128,"max_steps":2,"max_tool_calls":1}
            }),
        )],
    );
    super::record_result_with_response(&store, &mut subject, "", &body);
    let recorded = subject.step.clone();
    let head = subject.head.clone();
    let before = store.model_child_budget_usage(task.task_id)?;
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    drop((_publication, native, subject, store));
    let db = dir.join("store.db");
    let snapshot = dir.join("before-s1.db");
    rusqlite::Connection::open(&db)?.backup(rusqlite::DatabaseName::Main, &snapshot, None)?;
    let reopened = Arc::new(Store::open(db, dir.join("cas"))?);
    assert_eq!(
        reopened
            .native_task_result(task.task_id)?
            .context("the reopened store retains the cancelled result")?
            .outcome,
        TaskOutcome::Cancelled
    );
    assert_eq!(
        reopened.native_generation_yield_request(task.task_id)?,
        Some(request_id)
    );
    let mut resumed = state(reopened.clone(), agent)?;
    assert_eq!(
        resumed.step.state,
        shenko_types::subject::SubjectStepState::ResultRecorded
    );
    execute_step(
        2,
        &[],
        &mut resumed,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?
    .context("续跑在没有 broker 的重开进程中提交")?;
    let committed = reopened
        .get_step(&head.branch_id, recorded.step_id)?
        .unwrap();
    assert_eq!(committed.input_plan_ref, recorded.input_plan_ref);
    assert_eq!(committed.model_outcome_ref, recorded.model_outcome_ref);
    let next = resumed.step.step_id;
    assert!(
        reopened
            .commit_step_and_advance_head(&committed, &head, next)
            .is_err()
    );
    assert_eq!(reopened.load_subject(agent)?.1.step_id, next);
    let after = reopened.model_child_budget_usage(task.task_id)?;
    assert_eq!(after.reserved_tokens, before.reserved_tokens + 128);
    assert_eq!(after.reserved_tool_calls, before.reserved_tool_calls + 1);
    let calls = reopened.recorded_model_outcome(&recorded)?.tool_calls;
    let child = calls[0].action_id(recorded.active_request_id.unwrap());
    assert_eq!(
        reopened.external_task(child)?.created_by_step_id,
        Some(recorded.step_id)
    );

    // 在同一提交前快照上仅替换派生合同，防止旧 head 或其他无关冲突掩盖校验。
    let strict = Store::open(snapshot, dir.join("cas"))?;
    for field in ["provider_binding", "budget"] {
        let mut candidate = committed.clone();
        let mut decision: shenko_types::subject::StepDecision = serde_json::from_slice(
            &strict
                .cas
                .read_object(&candidate.decision_ref.as_ref().unwrap().digest)?,
        )?;
        let input = &mut decision.delegated_task_intents[0]
            .definition
            .as_mut()
            .unwrap()
            .input;
        if field == "provider_binding" {
            input[field]["model"] = serde_json::json!("other");
        } else {
            input[field]["max_total_tokens"] = serde_json::json!(129);
        }
        candidate.decision_ref = Some(
            strict
                .cas
                .seal_object(
                    &serde_json::to_vec(&decision)?,
                    "application/json",
                    "decisions",
                    "StepDecision",
                    decision.schema_version,
                )?
                .object,
        );
        let error = strict
            .commit_step_and_advance_head(&candidate, &head, next)
            .unwrap_err();
        assert!(
            matches!(&error, shenko_types::error::ShenkoError::Conflict(_)),
            "{error}"
        );
        assert_eq!(strict.model_child_budget_usage(task.task_id)?, before);
    }
    strict.commit_step_and_advance_head(&committed, &head, next)?;
    assert_eq!(strict.model_child_budget_usage(task.task_id)?, after);
    Ok(())
}

#[tokio::test]
async fn model_child_dispatch_conflict_waits_for_original_step_without_reclaim() -> anyhow::Result<()> {
    assert_child_dispatch_conflict(DispatchConflict::RepeatedRejection).await
}

#[tokio::test]
async fn nested_unknown_yield_before_park_settles_late_step_in_process() -> anyhow::Result<()> {
    assert_child_dispatch_conflict(DispatchConflict::NestedYield).await
}

#[tokio::test]
async fn model_child_dispatch_rejection_cannot_refresh_the_target() -> anyhow::Result<()> {
    assert_child_dispatch_conflict(DispatchConflict::TargetYield).await
}

#[tokio::test]
async fn nested_park_yield_before_snapshot_settles_late_step() -> anyhow::Result<()> {
    assert_child_dispatch_conflict(DispatchConflict::BeforeParkSnapshot).await
}

#[tokio::test]
async fn nested_park_yield_before_local_order_settles_late_step() -> anyhow::Result<()> {
    assert_child_dispatch_conflict(DispatchConflict::BeforeLocalPark).await
}

#[derive(Clone, Copy, Debug)]
enum DispatchConflict { RepeatedRejection, NestedYield, TargetYield, BeforeParkSnapshot, BeforeLocalPark }

async fn assert_child_dispatch_conflict(conflict: DispatchConflict) -> anyhow::Result<()> {
    use shenko_broker::request::{InferenceResult, TerminationKind};
    use shenko_types::{authority::*, error::ShenkoError, operation::EffectStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RefuseDispatch {
        stamp: CommitAuthorityStamp,
        preparations: AtomicUsize,
        parks: AtomicUsize,
        store: std::sync::Weak<Store>,
        parent: Option<EntityId>,
        conflict: DispatchConflict,
        child: std::sync::OnceLock<EntityId>,
        yielded: std::sync::OnceLock<EntityId>,
    }
    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    impl CommitAuthorityProvider for RefuseDispatch {
        fn source_id(&self) -> &str { &self.stamp.source_id }
        fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            if admission.conflict_key.ends_with("/dispatch") {
                let store = self.store.upgrade().unwrap();
                let id = store.external_operation(admission.operation_id.unwrap()).unwrap().task_id;
                if self.parent == Some(id) { return Ok(None); }
                assert_eq!(*self.child.get_or_init(|| id), id);
                let first = self.preparations.fetch_add(1, Ordering::Relaxed) == 0;
                if first && matches!(self.conflict, DispatchConflict::TargetYield) {
                    assert!(store.request_native_generation_yield(id, EntityId::new(), "target yield").unwrap());
                }
                if first && let Some(parent) = self.parent {
                    // 封存后先推进父任务，再连续拒绝重备，检查两种冲突共用一个预算。
                    assert!(store.request_native_generation_yield(parent, EntityId::new(), "parent yield").unwrap());
                    return Ok(None);
                }
                return Err(admission_superseded("ancestor revision was consumed"));
            }
            if self.parent.is_some() && let Some(&child) = self.child.get()
                && admission.conflict_key.starts_with(&format!("task/{child}/park/"))
                && self.parks.fetch_add(1, Ordering::Relaxed) == 0
            {
                if matches!(self.conflict, DispatchConflict::BeforeParkSnapshot) {
                    // 让下一轮在确定的停放调用内取得 position，再于捕获前驱前让出。
                    return Err(admission_superseded("prepare the next park snapshot"));
                }
                self.yielded.set(child).unwrap();
                assert!(self.store.upgrade().unwrap().request_native_generation_yield(
                    child, EntityId::new(), "nested yield").unwrap());
                if matches!(self.conflict, DispatchConflict::BeforeLocalPark) {
                    return Ok(None);
                }
                return Err(admission_superseded("nested park lost its revision"));
            }
            Ok(None)
        }
        fn acquire(&self, grant: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            if grant.is_none() && matches!(self.conflict, DispatchConflict::BeforeParkSnapshot)
                && self.parks.load(Ordering::Relaxed) == 1
                && let Some(&child) = self.child.get() && self.yielded.set(child).is_ok()
            {
                assert!(self.store.upgrade().unwrap().request_native_generation_yield(
                    child, EntityId::new(), "yield before park snapshot").unwrap());
            }
            Ok(Box::new(Guard(self.stamp.clone())))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(format!("http://{}", listener.local_addr()?), "subject-model".into()), 1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    let nested = matches!(conflict, DispatchConflict::NestedYield
        | DispatchConflict::BeforeParkSnapshot | DispatchConflict::BeforeLocalPark);
    let output = if nested {
        format!("[delegate] {}", serde_json::json!({
            "goal":"Review.","system_prompt":"Delegate.","model":"parent-child","max_tokens":128,
            "budget":{"max_total_tokens":768,"max_steps":1,"max_tool_calls":1},
            "tools":[{"kind":"model.child","definition_version":1}],
        }))
    } else {
        delegation("child", "Report.", "Finish.", 64)
    };
    commit_output(&store, &mut subject, 1, &[], &output).await;
    let root = store.native_task_candidates_after(None, 8)?.pop().context("child")?.1.task_id;
    let authority = Arc::new(RefuseDispatch {
        stamp: CommitAuthorityStamp {
            source_id: "child-dispatch-test".into(), holder_id: EntityId::new(), subject_id: agent,
            branch_id: subject.head.branch_id.clone(), revision: shenko_types::object::Digest::blake3(b"rev"),
        },
        preparations: AtomicUsize::new(0), parks: AtomicUsize::new(0), store: Arc::downgrade(&store), parent: nested.then_some(root), conflict,
        child: Default::default(), yielded: Default::default(),
    });
    store.attach_commit_authority(authority.clone())?;
    store.activate_runtime_authority(&subject.head)?;
    let run = tokio::spawn(broker.run());
    if nested {
        native.run_once().await?;
        let (mut socket, request) = tokio::time::timeout(Duration::from_secs(10), read_wire(&listener)).await?;
        assert_eq!(request["model"], "parent-child");
        reply_calls(&mut socket, "", &[(tool_name("model.child"), serde_json::json!({
            "goal":"Read.", "system_prompt":"Report.", "model":"nested-child", "max_tokens":64,
            "profile_id":"local.openai.chat_completions",
            "budget":{"max_total_tokens":512,"max_steps":1,"max_tool_calls":0},
        }))]).await;
    }
    let mut wire = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut method = [0; 4];
            if socket.peek(&mut method).await.unwrap() == 0 { continue; }
            socket.read_exact(&mut method).await.unwrap();
            if method != *b"GET " { return method; }
            let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });
    drive_until(&native, || {
        authority.child.get().is_some() && !store.external_task(root).unwrap().is_running()
    }, || format!("dispatches={:?}", authority.preparations)).await;
    let id = *authority.child.get().context("armed step")?;
    let parked = store.external_task(id)?;
    if nested {
        assert_eq!(authority.yielded.get(), Some(&id));
        assert!(store.native_generation_yield_request(id)?.is_some());
    }
    eprintln!("{conflict:?} preparations={:?} state={:?}", authority.preparations, parked.state);
    let step = child_step(&store, id);
    let attempt = store.external_operation_attempt(step.operation_id)?;
    assert_eq!(step.state, OperationState::Reconciling);
    assert_eq!(step.effect_status, EffectStatus::Unknown);
    assert_eq!(handle.active_count(), 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for _ in 0..8 {
        native.run_once().await?;
        tokio::task::yield_now().await;
    }
    let after = store.external_task(id)?;
    eprintln!("dispatch preparations={:?}, task {:?} -> {:?}, diagnostic={}",
        authority.preparations, parked.record_revision, after.record_revision, parked.memos.get("native_diagnostic").unwrap_or(&serde_json::Value::Null));
    assert_eq!(after.record_revision, parked.record_revision);
    assert!(store.native_task_result(id)?.is_none());
    assert_eq!(store.external_operation(step.operation_id)?.record_revision, step.record_revision);
    let expected = if matches!(conflict, DispatchConflict::TargetYield) { 1 } else { 4 };
    assert_eq!(authority.preparations.load(Ordering::Relaxed), expected);

    // 独立查询补到原请求的明确拒绝，原 Unknown 回执必须仍在。
    let original = store.external_evidence(attempt.final_receipt_id.context("unknown E1")?)?;
    let mut late = original.clone();
    let mut result: InferenceResult = serde_json::from_slice(&store.cas.read_object(&original.raw_ref.digest)?)?;
    assert_eq!(result.termination.kind, TerminationKind::Unknown);
    result.termination.kind = TerminationKind::TransportRejected;
    late.raw_ref = store.cas.seal_object(&serde_json::to_vec(&result)?, "application/json", "test", "late-rejection", 1)?.object;
    late.receipt_id = EntityId::new();
    late.source_event_key = Some(format!("query:{}", result.request_id));
    store.record_external_evidence(step.operation_id, attempt.attempt_id, late,
        Some(OperationOutcome::Failed), EffectStatus::None)?;
    for _ in 0..8 {
        native.run_once().await?;
        tokio::task::yield_now().await;
    }
    eprintln!("{conflict:?} park preparations={:?}, after late E1 state={:?}, settled={}",
        authority.parks, store.external_task(id)?.state, store.native_task_result(id)?.is_some());
    assert_eq!(shenko_store::child::park_reason(&parked), Some("reconciling"));
    if nested { assert_eq!(authority.parks.load(Ordering::Relaxed), 2); }
    drive_until(&native, || store.native_task_result(id).unwrap().is_some(), || format!("{id}")).await;
    let settled = store.native_task_result(id)?.context("settlement")?;
    assert!(matches!(settled.outcome, TaskOutcome::Failed { .. }));
    assert_eq!(store.external_operation(settled.operation_id)?.operation_name,
        shenko_store::external::MODEL_CHILD_RESULT_OPERATION);
    assert_eq!(store.external_task_operations(id, shenko_store::external::MODEL_CHILD_RESULT_OPERATION)?.len(), 1);
    assert_eq!(store.external_evidence(original.receipt_id)?, original);
    assert_eq!(store.external_operation_evidence(step.operation_id)?.len(), 2);
    assert_eq!(store.external_operation_attempts(step.operation_id)?.len(), 1);
    assert_eq!(store.external_task_operations(id, MODEL_CHILD_STEP_OPERATION)?.len(), 1);
    // 允许容量探测的 GET，从首轮派发到迟到结果结算都不允许推理 POST。
    if let Ok(request) = tokio::time::timeout(Duration::from_millis(100), &mut wire).await {
        panic!("unexpected request after refused dispatch: {request:?}");
    }
    wire.abort();
    native.close_and_join(0).await;
    run.abort();
    Ok(())
}

#[tokio::test]
async fn uncertain_child_restores_original_debt_and_never_redispatches() {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, wire) = read_wire(&listener).await;
        drop(socket); // No provider-terminal evidence, not a rejection.
        (wire, listener)
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "uncertain-child",
            "Keep uncertainty explicit.",
            "Review the supplied finite evidence.",
            64,
        ),
    )
    .await;
    let run = tokio::spawn(broker.run());
    native.run_once().await.unwrap();
    let (wire, listener) = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wire["model"], "uncertain-child");
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let operation_id = child_step(&store, task.task_id).operation_id;
    drive_until(
        &native,
        || store.external_operation(operation_id).unwrap().state == OperationState::Reconciling,
        || {
            format!(
                "operation={:?} attempts={:?}",
                store.external_operation(operation_id).map(|row| row.state),
                store
                    .external_operation_attempts(operation_id)
                    .map(|rows| rows.len()),
            )
        },
    )
    .await;
    let original = store.external_operation(operation_id).unwrap();
    let attempt = store.external_operation_attempt(operation_id).unwrap();
    assert_eq!(handle.active_count(), 1);
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    drop(native);
    drop(subject);
    drop(store);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let (broker, recovered) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let native = service(&reopened, recovered.clone(), head.software_generation);
    assert_eq!(
        recovered.active_count(),
        1,
        "debt is rebuilt before the broker starts"
    );
    let parked = reopened.external_task(task.task_id).unwrap();
    // Repeated reader construction/reconciliation must not double-charge it.
    let _reader = ModelChildHandler::new(
        reopened.clone(),
        recovered.clone(),
        cordis_core::Context::new(),
    )
    .unwrap();
    assert_eq!(recovered.active_count(), 1);
    let run = tokio::spawn(broker.run());
    for _ in 0..4 {
        native.run_once().await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        // The restored debt's idle-evidence probe may read the engine's
        // telemetry — a diagnostic GET, never a send. Only an inference wire
        // would replay the unknown child request, and the busy gauges keep
        // the debt retained either way.
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            let mut replayed = false;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (mut socket, _) = match tokio::time::timeout(remaining, listener.accept()).await
                {
                    Ok(Ok(accepted)) => accepted,
                    _ => break,
                };
                let mut first = [0; 1];
                if socket.peek(&mut first).await.unwrap() == 0 {
                    continue;
                }
                if first == *b"G" {
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        headers.push(socket.read_u8().await.unwrap());
                    }
                    assert!(headers.starts_with(b"GET /metrics "));
                    let body = "vllm:num_requests_running{model_name=\"uncertain-child\",engine=\"0\"} 2\nvllm:num_requests_waiting{model_name=\"uncertain-child\",engine=\"0\"} 0\n";
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                replayed = true;
                break;
            }
            !replayed
        },
        "uncertain model send was replayed"
    );
    assert_eq!(
        reopened
            .external_operation(operation_id)
            .unwrap()
            .input_digest,
        original.input_digest
    );
    assert_eq!(
        reopened
            .external_operation_attempt(operation_id)
            .unwrap()
            .attempt_id,
        attempt.attempt_id
    );
    assert_eq!(
        reopened
            .external_operation_attempts(operation_id)
            .unwrap()
            .len(),
        1
    );
    // 上面的监听窗口已越过首轮停放期限。同版本重开也只读原步骤。
    native.run_once().await.unwrap();
    assert_eq!(reopened.external_task(task.task_id).unwrap().record_revision, parked.record_revision);
    assert!(reopened.native_task_result(task.task_id).unwrap().is_none());
    assert_eq!(recovered.active_count(), 1);
    run.abort();
    let _ = run.await;
}

/// Accepted child requests consume their own transient material before the
/// provider answers. A replacement registry and a reopened Store must not
/// revive an older step's material, nor hide newly prepared material.
#[tokio::test]
async fn child_contributions_survive_registry_replacement_and_reopen_without_reuse()
-> anyhow::Result<()> {
    use shenko_context_policy::contribution::*;
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut release = Some(release_rx);
        for (text, calls) in [
            (
                "",
                vec![(tool_name("fixture.missing"), serde_json::json!({}))],
            ),
            ("finished the finite observation", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            if let Some(release) = release.take() {
                release.await.unwrap();
            }
            reply_calls(&mut socket, text, &calls).await;
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let supervisor = shenko_kernel::Supervisor::new(subject.head.software_generation.clone());
    let registry = Arc::new(ContributionRegistry::new());
    let host = supervisor
        .spawn(ContributionHost, registry.clone())
        .await
        .unwrap();
    let native = Arc::new(NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    native
        .install(Arc::new(
            ModelChildHandler::new(store.clone(), handle.clone(), supervisor.context().clone())
                .unwrap(),
        ))
        .unwrap();
    native.recover().unwrap();
    let _publication = publish_service(&mut subject, &native);
    commit_output(&store, &mut subject, 1, &[], &format!("[delegate] {}", serde_json::json!({
        "goal":"Observe prepared context.","system_prompt":"Use only supplied facts.","model":"child-contributions","max_tokens":64,
        "budget":{"max_steps":3,"max_total_tokens":192,"max_tool_calls":3},
        "tools":[{"kind":"fixture.missing","definition_version":1}]
    }))).await;
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let scope = ContributionScope {
        scope_id: task.task_id,
        task_id: Some(task.task_id),
    };
    let text = "PRIVATE_CHILD_MATERIAL_ONCE";
    let item = ContextContribution {
        key: "once".into(),
        slot: ContributionSlot::TransientReminder,
        source: ContributionSource {
            plugin_id: EntityId::new(),
            plugin_version: "fixture/1".into(),
            artifact_digest: None,
            kind: ContributionKind::Reminder,
        },
        scope: scope.clone(),
        input_revision: "original".into(),
        lifetime: ContributionLifetime::ThisRequest,
        required: true,
        budget_tokens: 32,
        tokens: 8,
        data: store
            .cas
            .seal_object(
                &ContributionPayload::seal(text).unwrap(),
                "application/json",
                "fixture",
                "ContributionPayload",
                1,
            )
            .unwrap()
            .object,
        prepared_at_ms: 1,
    };
    let publish = |registry: &ContributionRegistry, material: Vec<ContextContribution>| {
        let registration = registry.register_publisher(item.source.clone());
        registry
            .publish(
                registry.begin_publication(registration, &scope).unwrap(),
                material,
            )
            .unwrap();
    };
    publish(&registry, vec![item.clone()]);
    let run = tokio::spawn(broker.run());
    native.run_once().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), wires_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["content"].as_str()
                == Some("[prepared contributions]\nPRIVATE_CHILD_MATERIAL_ONCE"))
            .count(),
        1
    );
    let operation = child_step(&store, task.task_id);
    let input: serde_json::Value = serde_json::from_slice(
        &store
            .cas
            .read_object(&operation.final_input_ref.digest)
            .unwrap(),
    )
    .unwrap();
    let request_id: EntityId = serde_json::from_value(input["request_id"].clone()).unwrap();
    let used = registry
        .usage(&request_id)
        .expect("T1, not the provider answer, consumes material");
    assert_eq!(used.sent, vec![item.clone()]);
    assert_eq!(used.seal_digest, operation.final_input_ref.digest);
    assert!(store.native_task_result(task.task_id).unwrap().is_none());

    supervisor.uninstall(&host).await.unwrap();
    let replacement = Arc::new(ContributionRegistry::new());
    supervisor
        .spawn(ContributionHost, replacement.clone())
        .await
        .unwrap();
    let mut fresh = item.clone();
    fresh.key = "fresh".into();
    fresh.input_revision = "new observation".into();
    fresh.data = store
        .cas
        .seal_object(
            &ContributionPayload::seal("FRESH_AFTER_REPLACEMENT").unwrap(),
            "application/json",
            "fixture",
            "ContributionPayload",
            1,
        )
        .unwrap()
        .object;
    publish(&replacement, vec![item.clone(), fresh.clone()]);
    release_tx.send(()).unwrap();
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "attempts={:?}",
                store
                    .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let second = wires_rx.recv().await.unwrap();
    assert!(
        !second.to_string().contains(text),
        "an earlier request's material resurfaced"
    );
    assert!(
        second["messages"].as_array().unwrap().iter().any(
            |message| message["content"] == "[prepared contributions]\nFRESH_AFTER_REPLACEMENT"
        )
    );
    assert_eq!(replacement.usage(&request_id), Some(used));
    assert!(replacement.collect(&scope, 2).contributions.is_empty());
    assert!(matches!(
        store
            .native_task_result(task.task_id)
            .unwrap()
            .unwrap()
            .outcome,
        TaskOutcome::Succeeded
    ));
    // The inspection trajectory reads the same run back from ledger facts:
    // both model steps in order with their sealed records, the tool call the
    // first step made, and the final answer.
    let trajectory = store
        .task_trajectory(task.agent_id, task.task_id)?
        .context("the run has a trajectory")?;
    assert_eq!(trajectory.task.kind, crate::model_child::MODEL_CHILD_KIND);
    assert!(
        trajectory
            .input
            .as_ref()
            .is_some_and(|input| input.to_string().contains("Observe prepared context.")),
        "the delegation brief is readable: {:?}",
        trajectory.input
    );
    let steps: Vec<_> = trajectory
        .operations
        .iter()
        .filter(|operation| operation.operation_name == MODEL_CHILD_STEP_OPERATION)
        .collect();
    assert_eq!(steps.len(), 2, "{:?}", trajectory.operations);
    let first = steps[0]
        .record
        .as_ref()
        .context("first step record is sealed")?;
    assert_eq!(first["calls"].as_array().map(Vec::len), Some(1), "{first}");
    assert_eq!(
        steps[1]
            .record
            .as_ref()
            .context("second step record is sealed")?["text"],
        "finished the finite observation"
    );
    server.await.unwrap();
    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    run.abort();
    let _ = run.await;
    drop(handle);
    supervisor.stop().await.unwrap();
    drop(store);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (offline, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let context = cordis_core::Context::new();
    let restored = Arc::new(ContributionRegistry::new());
    let _ = context.provide(restored.clone()).unwrap();
    publish(&restored, vec![item.clone(), fresh]);
    let _reader = ModelChildHandler::new(reopened, handle, context).unwrap();
    assert!(restored.collect(&scope, 3).contributions.is_empty());
    assert_eq!(
        restored
            .usages()
            .iter()
            .map(|usage| usage.sent.len())
            .sum::<usize>(),
        2
    );
    assert_eq!(
        restored.usage(&request_id).unwrap().sent,
        vec![item.clone()]
    );
    assert_eq!(
        restored.usage(&request_id).unwrap().seal_digest,
        operation.final_input_ref.digest
    );
    drop(offline);
    Ok(())
}

/// A finite authored budget may exceed both the delegating step's budget and
/// transport defaults. Resource admission still happens before actual sends.
#[tokio::test]
async fn child_authored_budget_is_not_capped_by_defaults() {
    let (_dir, store, agent) = fixture();
    let (_, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:1".into(), "subject-model".into()),
        1,
    )
    .unwrap();
    let output_budget = handle
        .binding()
        .default_max_tokens()
        .checked_add(1)
        .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    subject.max_tokens = Some(32);
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    execute_step(1, &[], &mut subject, &stop).await.unwrap();
    let authored = format!(
        "[delegate] {}",
        serde_json::json!({
            "goal":"Finite task.", "system_prompt":"Independent semantic prompt.",
            "model":"child", "max_tokens":output_budget,
            "budget":{"max_steps":64,"max_tool_calls":64,"max_total_tokens":output_budget.checked_mul(64).unwrap()}
        })
    );
    record_result(&store, &mut subject, &authored);
    let committed = execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        committed.is_some(),
        "the child's budget is not the delegating step's cap"
    );
    assert_eq!(subject.head.committed_step_no, 1);
    assert_eq!(
        store.native_task_candidates_after(None, 8).unwrap().len(),
        1
    );
}

#[tokio::test]
async fn cloud_child_t1_and_result_keep_the_selected_send_not_a_later_budget() -> anyhow::Result<()>
{
    use shenko_broker::provider::AnthropicProvider;
    use shenko_quota::*;
    use shenko_store::external::InferenceSendBinding;
    use std::collections::HashMap;

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wire_tx, wire_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        wire_tx.send(wire).unwrap();
        release_rx.await.unwrap();
        let raw = r#"{"content":[{"type":"text","text":"scripted quota-bound cloud result"}],"stop_reason":"end_turn","usage":{"input_tokens":12,"cache_creation_input_tokens":2,"output_tokens":7}}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}", raw.len()).as_bytes()).await.unwrap();
        socket.shutdown().await?;
        Ok::<(), std::io::Error>(())
    });
    let (broker, handle) = Broker::with_anthropic_provider(
        AnthropicProvider::with_endpoint(
            "scripted-loopback-not-a-credential".into(),
            endpoint,
            "subject-cloud",
        ),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "cloud-child",
            "Independent finite reviewer.",
            "Review the supplied evidence.",
            64,
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    // Install the synthetic policy after the scripted parent result; that
    // fixture does not claim to perform a cloud subject inference under quota.
    let window = |key: &str| WindowRef {
        provider_id: "anthropic".into(),
        account_scope_ref: "synthetic-child-quota".into(),
        window_key: key.into(),
    };
    let costs = vec![
        WindowCost {
            window: window("api:requests"),
            unit: "requests".into(),
            amount: Range::point(1.0).unwrap(),
        },
        WindowCost {
            window: window("api:tokens"),
            unit: "tokens".into(),
            amount: Range::point(64.0).unwrap(),
        },
    ];
    let policy = QuotaPolicy {
        policy_id: EntityId::new(),
        revision: 1,
        profiles: vec![ModelProfile {
            profile_id: "cloud-child-profile".into(),
            model_ref: "cloud-child".into(),
            local: false,
            effort_levels: vec![EffortLevel {
                effort: "high".into(),
                cost_per_request: costs.clone(),
            }],
            cost_per_request: costs,
            max_output_tokens: std::num::NonZeroU32::new(32),
        }],
        assumptions: vec![],
        min_progress_per_hour: 0.0,
        switching_hysteresis: 0.0,
        on_unknown: UnknownQuota::Block,
        allow_overage: false,
        spending_authority_ref: None,
        decision_ttl: chrono::Duration::minutes(5),
        observation_sources: vec![SourceObservationPolicy {
            source_kind: SourceKind::ApiHeaders,
            contract: None,
            ttl: chrono::Duration::minutes(5),
            stale: StaleUse::Refuse,
            clock_uncertainty: chrono::Duration::zero(),
        }],
        objective: PolicyObjective::Balanced,
        target_utilization_range: None,
        planning_horizon: None,
        emergency_reserve_by_window: Vec::new(),
        uncertainty_margin: None,
        admission_pacing: AdmissionPacing::default(),
    };
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let snapshot = from_api_headers(
        &ObservationContext {
            provider_id: "anthropic".into(),
            account_scope_ref: "synthetic-child-quota".into(),
            source_version: None,
            attribution: Attribution::Exclusive,
            observed_at: chrono::Utc::now(),
        },
        [
            ("anthropic-ratelimit-requests-limit", "100"),
            ("anthropic-ratelimit-requests-remaining", "100"),
            ("anthropic-ratelimit-requests-reset", "2099-01-01T00:00:00Z"),
            ("anthropic-ratelimit-tokens-limit", "1000"),
            ("anthropic-ratelimit-tokens-remaining", "1000"),
            ("anthropic-ratelimit-tokens-reset", "2099-01-01T00:00:00Z"),
        ],
    );
    store.record_quota_snapshot(&snapshot).unwrap();
    let run = tokio::spawn(broker.run());
    native.run_once().await.unwrap();
    let wire = tokio::time::timeout(Duration::from_secs(5), wire_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wire["model"], "cloud-child");
    assert_eq!(wire["max_tokens"], 32);
    assert_eq!(wire["output_config"]["effort"], "high");
    assert!(
        wire["system"]
            .as_str()
            .unwrap()
            .contains("Independent finite reviewer.")
    );
    let step = child_step(&store, task.task_id);
    let operation_id = step.operation_id;
    let operation = store.external_operation(operation_id).unwrap();
    let frozen: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&operation.final_input_ref.digest)?)?;
    assert_eq!(operation.input_schema_version, 4);
    assert_eq!(frozen["max_tokens"], 32);
    assert_eq!(frozen["quota_selection"]["max_output_tokens"], 32);
    assert_eq!(
        store
            .model_child_budget_usage(task.task_id)?
            .reserved_tokens,
        32
    );
    assert_eq!(
        frozen["quota_selection"]["profile_id"],
        "cloud-child-profile"
    );
    assert_eq!(frozen["quota_selection"]["effort"]["requested"], "high");
    assert_eq!(
        frozen["payload"]["native_options"]["output_config"],
        wire["output_config"]
    );
    let attempt = store.external_operation_attempt(operation_id).unwrap();
    let selected: InferenceSendBinding = serde_json::from_slice(
        &store
            .cas
            .read_object(&attempt.transport_ref.unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    let send = selected
        .send_id
        .context("configured cloud quota must bind its exact send")?;
    assert_eq!(
        store.quota_send_ids(selected.request_id).unwrap(),
        vec![(send, operation.prepared_commit.seq.0)]
    );

    // A second budget is real durable state, but is not this wire's send.
    // Its later creation must not redirect E1 or settle somebody else's rows.
    let (_, decision) = store.latest_quota_decision().unwrap().unwrap();
    let later = EntityId::new();
    let availability = HashMap::from([("cloud-child-profile".into(), BackendState::Available)]);
    let admission = match store
        .admit_quota_send(
            selected.request_id,
            &policy,
            &decision,
            later,
            &availability,
            chrono::Utc::now(),
        )
        .unwrap()
        .outcome
    {
        AdmissionOutcome::Quota(admission) | AdmissionOutcome::Existing { admission }
            if admission.state == AdmissionState::Admitted =>
        {
            admission
        }
        other => panic!("later synthetic budget was not admitted: {other:?}"),
    };
    store
        .arm_quota_send(selected.request_id, &admission)
        .unwrap();
    release_tx.send(()).unwrap();
    server.await??;
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "result_present={:?} attempts={:?}",
                store
                    .native_task_result(task.task_id)
                    .map(|row| row.is_some()),
                store
                    .external_operation_attempts(child_step(&store, task.task_id).operation_id)
                    .map(|rows| rows.len()),
            )
        },
    )
    .await;
    let result = store.native_task_result(task.task_id).unwrap().unwrap();
    assert_eq!(result.result.as_ref().unwrap()["termination"], "completed");
    assert!(
        result.result.as_ref().unwrap()["answer"]
            .as_str()
            .unwrap()
            .contains("scripted quota-bound cloud result")
    );
    let rows = store
        .quota_attempts("anthropic", "synthetic-child-quota")
        .unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        if row.request_id == send {
            assert_eq!(row.billing, AttemptBilling::Settled);
            assert_eq!(
                row.cost,
                // Uncached input (12 plus 2 cache writes) and 7 output.
                Range::point(if row.window_key == "api:tokens" {
                    21.0
                } else {
                    1.0
                })
                .unwrap()
            );
        } else {
            assert_eq!(row.request_id, later);
            assert_eq!(row.billing, AttemptBilling::Unknown);
        }
    }
    assert!(
        store
            .quota_send_ids(selected.request_id)
            .unwrap()
            .contains(&(later, 0))
    );
    assert_eq!(
        store
            .external_operation_attempts(operation_id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(handle.active_count(), 0);
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

/// An owner message delivered while a child is running reaches that same
/// discussion, is settled exactly once after the step that read it, and is
/// never read again by a restart.
#[tokio::test]
async fn owner_message_reaches_a_running_child_and_is_settled_once() {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut release = Some(release_rx);
        for text in ["first observation recorded", "owner message answered"] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            if let Some(release) = release.take() {
                release.await.unwrap();
            }
            let raw = serde_json::json!({
                "choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":12,"completion_tokens":7},
            })
            .to_string();
            socket
                .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}", raw.len()).as_bytes())
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "owner-message-child",
            "同一讨论里继续观察。",
            "观察一次实验并交回结论。",
            64,
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    let run = tokio::spawn(broker.run());
    native.run_once().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), wires_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first["model"], "owner-message-child");
    assert!(
        !first.to_string().contains("OWNER_MESSAGE"),
        "a message authored after this step was sent cannot be inside it"
    );

    // The owner writes to the live child while its first generation is still
    // in flight. The delivery is a durable S1 fact bound to this endpoint.
    let message = "OWNER_MESSAGE: 用 alpha 数据集重看一遍。";
    let step_id = commit_output(
        &store,
        &mut subject,
        2,
        &[],
        &format!(
            "[dialogue] {}",
            serde_json::json!({"target_task_id": task.task_id, "message": message})
        ),
    )
    .await;
    let delivered = store.committed_intents(Some("dialogue"), None, 8).unwrap();
    assert_eq!(delivered.len(), 1, "one authored dialogue intent");
    let intent_id = delivered[0].intent_id;
    assert_eq!(delivered[0].step_id, step_id);
    assert_eq!(
        delivered[0].state, "claimed",
        "delivered to a live endpoint"
    );
    assert_eq!(store.pending_child_dialogue(task.task_id).unwrap().len(), 1);
    assert!(
        store.native_task_result(task.task_id).unwrap().is_none(),
        "the child had not finished when the owner wrote to it"
    );
    release_tx.send(()).unwrap();

    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "steps={:?} pending={:?}",
                store
                    .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                    .map(|rows| rows.len()),
                store
                    .pending_child_dialogue(task.task_id)
                    .map(|rows| rows.len()),
            )
        },
    )
    .await;
    let second = wires_rx.recv().await.unwrap();
    let rendered: Vec<String> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect();
    let turn = format!("[owner 消息 intent:{intent_id}]\n{message}");
    assert!(
        rendered.iter().any(|content| content == &turn),
        "the running child never read the owner message: {rendered:?}"
    );
    assert!(
        rendered
            .last()
            .is_some_and(|content| content.starts_with("[remaining_budget] ")),
        "the ephemeral budget note stays at the very tail so the prefix remains stable: {rendered:?}"
    );
    assert_eq!(
        rendered.iter().rev().nth(1).map(String::as_str),
        Some(turn.as_str()),
        "a delivered message is the newest discussion turn right before the ephemeral budget note"
    );

    let result = store.native_task_result(task.task_id).unwrap().unwrap();
    assert!(matches!(result.outcome, TaskOutcome::Succeeded));
    let payload = result.result.as_ref().unwrap();
    assert_eq!(payload["termination"], "completed");
    assert_eq!(payload["question"], serde_json::Value::Null);
    assert_eq!(payload["dialogue"]["read"], 1);
    assert_eq!(payload["dialogue"]["undelivered"], serde_json::json!([]));
    assert_eq!(
        store.committed_intents(Some("dialogue"), None, 8).unwrap()[0].state,
        "settled",
        "the step that read the message settles the authored intent"
    );
    assert!(
        store
            .pending_child_dialogue(task.task_id)
            .unwrap()
            .is_empty()
    );
    // The step that read the message sealed it together with its payload.
    let steps = store
        .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
        .unwrap();
    assert_eq!(steps.len(), 2);
    let sealed: serde_json::Value = serde_json::from_slice(
        &store
            .cas
            .read_object(&steps[1].final_input_ref.digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sealed["dialogue"][0]["message"], message);
    assert_eq!(
        sealed["dialogue"][0]["intent_id"],
        serde_json::json!(intent_id)
    );
    assert_eq!(
        sealed["dialogue"][0]["target_task_id"],
        serde_json::json!(task.task_id)
    );
    let sealed_messages = sealed["payload"]["messages"].as_array().unwrap();
    assert!(sealed_messages.len() >= 2);
    let sealed_turn = &sealed_messages[sealed_messages.len() - 2]["parts"][0];
    assert_eq!(sealed_turn["type"], "text");
    assert_eq!(sealed_turn["text"], serde_json::json!(turn));
    assert!(sealed_messages
        .last()
        .unwrap()["parts"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("[remaining_budget]"));
    assert_eq!(
        store
            .external_operation_attempts(steps[1].operation_id)
            .unwrap()
            .len(),
        1
    );

    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    assert_eq!(
        reopened
            .committed_intents(Some("dialogue"), None, 8)
            .unwrap()[0]
            .state,
        "settled",
        "a restart must not re-admit an already settled delivery"
    );
    let (next, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let restored = service(&reopened, handle.clone(), head.software_generation);
    let broker_run = tokio::spawn(next.run());
    for _ in 0..3 {
        restored.run_once().await.unwrap();
    }
    assert!(
        wires_rx.try_recv().is_err(),
        "a settled terminal child must not be dispatched again"
    );
    assert_eq!(
        reopened
            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap()
            .len(),
        2,
        "a restart never adds a step to a finished run"
    );
    assert_eq!(handle.active_count(), 0);
    restored.close_and_join(0).await;
    broker_run.abort();
    let _ = broker_run.await;
    server.abort();
    let _ = server.await;
}

/// A child that asks its owner a question ends as a durable decision, and the
/// owner's answer continues the very same discussion after a restart instead
/// of starting a second child or re-running the first run's steps.
#[tokio::test]
async fn a_child_question_is_answered_by_the_same_discussion_after_reopen() -> anyhow::Result<()> {
    // Keep the cooperative bound. Tokio cannot preempt a synchronous
    // connection self-lock, so the parent also bounds the test process.
    // Continuation admission must use its existing transaction.
    tokio::time::timeout(
        std::time::Duration::from_secs(180),
        a_child_question_is_answered_by_the_same_discussion_after_reopen_body(),
    )
    .await
    .context("the child's question must be answered by the owner after reopen (issue #266)")?
}

async fn a_child_question_is_answered_by_the_same_discussion_after_reopen_body()
-> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for (text, calls) in [
            (
                "",
                vec![(
                    "ask".to_owned(),
                    serde_json::json!({"question":"要观察哪个数据集？"}),
                )],
            ),
            ("数据集 alpha 的观察完成", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            reply_calls(&mut socket, text, &calls).await;
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    let task = {
        commit_output(
            &store,
            &mut subject,
            1,
            &[],
            &delegation(
                "question-child",
                "只报告观察事实。",
                "观察一次实验并交回结论。",
                64,
            ),
        )
        .await;
        store
            .native_task_candidates_after(None, 8)
            .unwrap()
            .pop()
            .unwrap()
            .1
    };
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "candidates={:?}",
                store
                    .native_task_candidates_after(None, 8)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let first = wires_rx.recv().await.unwrap();
    assert_eq!(first["model"], "question-child");
    let result = store.native_task_result(task.task_id).unwrap().unwrap();
    let payload = result.result.as_ref().unwrap();
    assert!(matches!(result.outcome, TaskOutcome::Succeeded));
    assert_eq!(payload["termination"], "needs_decision");
    assert_eq!(payload["question"], "要观察哪个数据集？");
    assert_eq!(
        payload["continuation"]["continue_task_id"],
        serde_json::json!(task.task_id)
    );
    assert_eq!(payload["continuation"]["owner_answer_required"], true);
    assert_eq!(
        payload["continuation"]["remaining_total_tokens"],
        serde_json::json!(512_u64 - 7_u64),
        "the answer may only spend what the question left"
    );
    assert_eq!(payload["steps"], 1, "the question ended the run");
    assert!(
        wires_rx.try_recv().is_err(),
        "asking does not send a second generation"
    );
    let question_step = child_step(&store, task.task_id);
    let question_attempt = store.external_operation_attempt(question_step.operation_id)?;
    let question_evidence = store.external_evidence(
        question_attempt
            .final_receipt_id
            .context("question has its original E1")?,
    )?;
    let question_raw = store.cas.read_object(&question_evidence.raw_ref.digest)?;
    let question_input: serde_json::Value = serde_json::from_slice(
        &store
            .cas
            .read_object(&question_step.final_input_ref.digest)?,
    )?;

    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    drop(store);

    // A restart keeps the question as the durable decision of that child.
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let kept = reopened.native_task_result(task.task_id).unwrap().unwrap();
    assert!(matches!(kept.outcome, TaskOutcome::Succeeded));
    assert_eq!(
        kept.result.as_ref().unwrap()["termination"],
        "needs_decision",
        "a restart must not turn a question into a completed answer"
    );

    // The owner answers the question it read: the continuation is the same
    // discussion, on the bounded remainder of the original run.
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(reopened.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let native = service(
        &reopened,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    let mut continuation_args = serde_json::json!({
        "goal": "观察一次实验并交回结论。", "system_prompt": "只报告观察事实。",
        "model": "question-child", "max_tokens": 64,
        "budget": {"max_total_tokens": 505, "max_steps": 4, "max_tool_calls": 4},
        "continue_task_id": task.task_id,
    });
    let stop_before_generation = tokio_util::sync::CancellationToken::new();
    stop_before_generation.cancel();
    let question_id = shenko_types::ids::EntityId::derived(
        "shenko.model-child.subject-question",
        format!("{}:0", task.task_id).as_bytes(),
    );
    let question = reopened
        .inbox_event_original(agent, question_id)?
        .expect("the child's question is durable before the owner answers it");
    execute_step(2, &[question], &mut subject, &stop_before_generation).await?;
    // 有待回答的问题时，省略答复仍须纠错，不能占用续跑额度或卡在 S1。
    let body = super::chat_body(
        "",
        &[(&tool_name("model.child"), continuation_args.clone())],
    );
    continuation_args["owner_answer"] = serde_json::json!("数据集是 alpha。");
    let continuation = format!("[delegate] {continuation_args}");
    let rejected = super::record_result_with_response(&reopened, &mut subject, "", &body);
    assert!(
        execute_step(
            2,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await?
        .is_none()
    );
    assert_ne!(subject.step.step_id, rejected);
    assert_eq!(
        reopened
            .model_child_budget_usage(task.task_id)?
            .reserved_tokens,
        7
    );
    record_result(
        &reopened,
        &mut subject,
        &format!("{continuation}\n{continuation}"),
    );
    assert!(
        execute_step(
            2,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await?
        .is_none(),
        "two continuations cannot both receive the same remainder"
    );
    assert_eq!(
        reopened
            .model_child_budget_usage(task.task_id)?
            .reserved_tokens,
        7,
        "rejected batch creates no partial transfer"
    );
    assert!(reopened.native_task_candidates_after(None, 8)?.is_empty());
    record_result(&reopened, &mut subject, &continuation);
    execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?
    .context("one corrected continuation is atomically admitted")?;
    assert_eq!(
        reopened
            .model_child_budget_usage(task.task_id)?
            .reserved_tokens,
        512
    );
    assert_eq!(
        reopened
            .model_child_budget_usage(task.task_id)?
            .reserved_tool_calls,
        4
    );
    let reservation_reader = Store::open(dir.join("store.db"), dir.join("cas"))?;
    assert_eq!(
        reservation_reader
            .model_child_continuation_remaining_budget(task.task_id)?
            .max_total_tokens,
        0,
        "restart retains the entire transfer before any new generation executes"
    );
    drop(reservation_reader);
    let continued = reopened
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    assert_ne!(
        continued.task_id, task.task_id,
        "a continuation is its own finite run"
    );
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || {
            reopened
                .native_task_result(continued.task_id)
                .unwrap()
                .is_some()
        },
        || {
            format!(
                "candidates={:?}",
                reopened
                    .native_task_candidates_after(None, 8)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let second = wires_rx.recv().await.unwrap();
    let rendered: Vec<String> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            if message["tool_calls"].is_array() {
                message["tool_calls"].to_string()
            } else {
                message["content"].as_str().unwrap_or_default().to_owned()
            }
        })
        .collect();
    assert!(
        rendered
            .iter()
            .any(|content| content.contains("要观察哪个数据集？")),
        "the continued discussion reads the question it asked: {rendered:?}"
    );
    assert!(
        rendered
            .iter()
            .any(|content| content == "[owner 回答]\n数据集是 alpha。"),
        "the owner's own words are the next turn: {rendered:?}"
    );
    let answer_turn = rendered
        .iter()
        .position(|content| content == "[owner 回答]\n数据集是 alpha。")
        .unwrap();
    let question_turn = rendered
        .iter()
        .position(|content| content.contains("要观察哪个数据集？"))
        .unwrap();
    assert!(
        question_turn < answer_turn,
        "the answer follows the question it answers"
    );

    let settled = reopened
        .native_task_result(continued.task_id)
        .unwrap()
        .unwrap();
    assert!(matches!(settled.outcome, TaskOutcome::Succeeded));
    let payload = settled.result.as_ref().unwrap();
    assert_eq!(payload["termination"], "completed");
    assert_eq!(payload["continued_from"], serde_json::json!(task.task_id));
    assert_eq!(payload["question"], serde_json::Value::Null);
    let step = child_step(&reopened, continued.task_id);
    let sealed: serde_json::Value = serde_json::from_slice(
        &reopened
            .cas
            .read_object(&step.final_input_ref.digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        sealed["step_index"], 1,
        "the continuation continues the transcript"
    );
    assert_ne!(step.operation_id, question_step.operation_id);
    assert_ne!(sealed["request_id"], question_input["request_id"]);
    let continued_attempt = reopened.external_operation_attempt(step.operation_id)?;
    assert_ne!(continued_attempt.attempt_id, question_attempt.attempt_id);
    assert_eq!(
        serde_json::to_value(reopened.external_operation(question_step.operation_id)?)?,
        serde_json::to_value(&question_step)?,
        "continuation preserves the original question operation"
    );
    assert_eq!(
        serde_json::to_value(reopened.external_operation_attempt(question_step.operation_id)?)?,
        serde_json::to_value(&question_attempt)?,
        "continuation preserves the original question attempt"
    );
    assert_eq!(
        serde_json::to_value(reopened.external_evidence(question_evidence.receipt_id)?)?,
        serde_json::to_value(&question_evidence)?,
        "continuation preserves the original question E1"
    );
    assert_eq!(
        reopened
            .cas
            .read_object(&question_evidence.raw_ref.digest)?,
        question_raw
    );
    // The first run's step is never re-sent by the continuation.
    assert_eq!(
        reopened
            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        reopened
            .external_operation_attempts(child_step(&reopened, task.task_id).operation_id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        reopened
            .external_task_operations(continued.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        handle.binding().model(),
        "subject-model",
        "child choices cannot mutate the subject binding"
    );

    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    server.abort();
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn a_child_question_is_delivered_to_the_subject_inbox() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wire_tx, mut wire_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        wire_tx.send(wire).unwrap();
        reply_calls(
            &mut socket,
            "",
            &[(
                "ask".into(),
                serde_json::json!({"question":"要观察哪个数据集？"}),
            )],
        )
        .await;
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    let task = {
        commit_output(
            &store,
            &mut subject,
            1,
            &[],
            &delegation(
                "question-inbox-child",
                "只报告观察事实。",
                "观察一次实验并交回结论。",
                64,
            ),
        )
        .await;
        store
            .native_task_candidates_after(None, 8)?
            .pop()
            .unwrap()
            .1
    };
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "candidates={:?}",
                store
                    .native_task_candidates_after(None, 8)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let wire = wire_rx.recv().await.unwrap();
    assert_eq!(wire["model"], "question-inbox-child");
    let result = store.native_task_result(task.task_id)?.unwrap();
    assert_eq!(
        result.result.as_ref().unwrap()["termination"],
        "needs_decision"
    );
    let question_id = shenko_types::ids::EntityId::derived(
        "shenko.model-child.subject-question",
        format!("{}:0", task.task_id).as_bytes(),
    );
    let dialogue = store
        .inbox_event_original(agent, question_id)?
        .expect("the child's question is a durable subject inbox message");
    assert_eq!(dialogue.source, shenko_types::inbox::CHILD_DIALOGUE_SOURCE);
    assert_eq!(dialogue.payload["message"], "要观察哪个数据集？");
    assert_eq!(dialogue.payload["sender_task_id"], task.task_id.to_string());
    assert_eq!(dialogue.payload["state"], "delivered");
    assert_eq!(
        dialogue.payload["state_history"],
        serde_json::json!(["received", "delivered"])
    );
    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    server.abort();
    let _ = server.await;
    drop(store);
    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    assert!(reopened.inbox_event_original(agent, question_id)?.is_some());
    Ok(())
}

/// A worker that disappears after the last step's E1 and before the run
/// result settles the same decision on recovery. It must not send a second
/// generation for a run that already answered.
#[tokio::test]
async fn a_decided_run_reopens_without_a_second_generation() -> anyhow::Result<()> {
    for needs_decision in [false, true] {
        decided_run_reopens_with_its_sealed_tell(needs_decision).await?;
    }
    Ok(())
}

async fn decided_run_reopens_with_its_sealed_tell(needs_decision: bool) -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskHandler, NativeTaskInvocation};
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, wire) = read_wire(&listener).await;
        sent.send(wire)?;
        release_rx.await?;
        if needs_decision {
            reply_calls(
                &mut socket,
                "scripted answer for decided-child",
                &[
                    (
                        "tell".into(),
                        serde_json::json!({"to":"乙","message":"sealed final observation"}),
                    ),
                    (
                        "ask".into(),
                        serde_json::json!({"question":"Which source?"}),
                    ),
                ],
            )
            .await;
        } else {
            reply_text(&mut socket, "scripted answer for decided-child").await;
        }
        // Metadata probes stay separate; only another generation is a resend.
        let (_socket, _) = read_wire(&listener).await;
        sent.send(serde_json::json!({"unexpected":"second send"}))?;
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let member = |model: &str, name: &str, goal: &str| {
        format!(
            "[delegate] {}",
            serde_json::json!({"goal":goal,"system_prompt":"只报告观察事实。","model":model,
            "max_tokens":64,"name":name,"team":"recovered observations"})
        )
    };
    let handler = Arc::new(
        ModelChildHandler::new(store.clone(), handle.clone(), cordis_core::Context::new()).unwrap(),
    );
    let native = Arc::new(NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    native.install(handler.clone()).unwrap();
    let descriptor = handler.descriptor()?;
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "{}\n{}",
            member("decided-child", "甲", "观察一次实验并交回结论。"),
            member("receiving-peer", "乙", "接收甲的观察事实。")
        ),
    )
    .await;
    let tasks: Vec<_> = store
        .native_task_candidates_after(None, 8)?
        .into_iter()
        .map(|(_, task)| task)
        .collect();
    assert_eq!(tasks.len(), 2);
    let task = tasks
        .iter()
        .find(|task| store.native_task_input(task).unwrap()["spec"]["name"] == "甲")
        .context("the decision admitted the sending child")?
        .clone();
    let peer = tasks
        .iter()
        .find(|peer| peer.task_id != task.task_id)
        .context("the same decision admitted its peer")?
        .clone();
    let implementation = offered_implementation(&native, crate::model_child::MODEL_CHILD_KIND);
    let claim = store
        .claim_native_task(task.task_id, implementation.clone(), false)
        .unwrap()
        .unwrap();
    let decision: shenko_types::subject::StepDecision =
        serde_json::from_slice(&store.cas.read_object(&task.input_ref.digest).unwrap()).unwrap();
    let input = decision
        .delegated_task_intents
        .iter()
        .find(|intent| intent.intent_id == task.task_id)
        .unwrap()
        .definition
        .as_ref()
        .unwrap()
        .input
        .clone();
    let invocation = NativeTaskInvocation {
        context: shenko_types::agent::CallContext {
            caller_instance_id: store.capabilities.incarnation,
            role_revision: descriptor.role_revision,
            task_id: Some(task.task_id),
            expected_task_revision: Some(claim.invocation.task_revision.0),
            invocation_id: Some(claim.invocation.invocation_id),
            controller_epoch: claim.invocation.epoch,
            software_generation: claim.software_generation.clone(),
            authority_refs: descriptor.authority_refs,
            trace_id: EntityId::new(),
        },
        task_invocation: claim.invocation.clone(),
        task: claim.task.clone(),
        operation_id: claim.operation_id,
        authority: shenko_types::operation::AuthorityRef {
            delegation_id: task.task_id,
            delegation_revision: RecordRevision(claim.invocation.task_revision.0),
            decision_ref: task.created_by_step_id.unwrap(),
        },
        input,
        child_tools: Some(native.tool_runtime()),
        cancellation: Default::default(),
    };
    let broker_run = tokio::spawn(broker.run());
    let mut execution = Box::pin(handler.execute(invocation));
    tokio::time::timeout(Duration::from_secs(30), async {
        use futures::future::{Either, select};
        let next_request = received.recv();
        futures::pin_mut!(next_request);
        match select(&mut execution, next_request).await {
            Either::Left((result, _)) => {
                panic!("the child ended before the provider answered: {result:?}")
            }
            Either::Right((wire, _)) => assert_eq!(
                wire.expect("provider request channel closed")["model"],
                "decided-child"
            ),
        }
    })
    .await
    .unwrap();
    // Release the provider answer but stop polling the worker: the real
    // broker records E1 independently, exactly as it does after a crash.
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if child_step(&store, task.task_id).state == OperationState::Resolved {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        store.native_task_result(task.task_id).unwrap().is_none(),
        "the run result must not exist yet"
    );
    let original_step = child_step(&store, task.task_id);
    let original_receipt = store
        .external_operation_attempt(original_step.operation_id)?
        .final_receipt_id
        .context("the broker durably retained the sealed final step")?;
    assert!(store.peer_outbox(task.task_id)?.is_empty());
    assert!(store.pending_child_dialogue(peer.task_id)?.is_empty());
    drop(execution);
    native.close_and_join(0).await;
    drop(native);
    drop(handler);
    drop(subject);
    broker_run.abort();
    let _ = broker_run.await;
    drop(handle);
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    reopened.start_subject_dispatcher().unwrap();
    let (broker, next) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let (head, _) = reopened.load_subject(agent).unwrap();
    let restored = service(&reopened, next.clone(), head.software_generation);
    // Hold a real endpoint invocation while the sender recovers. The peer's
    // worker is not polled, so its inbox can be inspected before consumption.
    let receiving = reopened
        .claim_native_task(peer.task_id, implementation, false)?
        .context("the peer owns a live invocation at recovery delivery")?;
    let broker_run = tokio::spawn(broker.run());
    drive_until(
        &restored,
        || reopened.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "steps={:?} pending={:?}",
                reopened
                    .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                    .map(|rows| rows.len()),
                reopened
                    .external_task(task.task_id)
                    .map(|task| format!("{:?}", task.state)),
            )
        },
    )
    .await;
    let result = reopened.native_task_result(task.task_id).unwrap().unwrap();
    assert!(matches!(result.outcome, TaskOutcome::Succeeded));
    assert_eq!(
        result.result.as_ref().unwrap()["termination"],
        if needs_decision {
            "needs_decision"
        } else {
            "completed"
        }
    );
    assert_eq!(
        result.result.as_ref().unwrap()["answer"],
        "scripted answer for decided-child"
    );
    if needs_decision {
        assert_eq!(result.result.as_ref().unwrap()["question"], "Which source?");
    }
    // A step that asks also told its peer; a plain answer carries no calls.
    let outbox = reopened.peer_outbox(task.task_id)?;
    assert_eq!(
        outbox.len(),
        usize::from(needs_decision),
        "the final step's tell is settled before returning"
    );
    if needs_decision {
        assert_eq!(outbox[0].state, "delivered");
        assert_eq!(outbox[0].recipient_task_id, Some(peer.task_id));
        let inbox = reopened.pending_child_dialogue(peer.task_id)?;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].intent_id, outbox[0].message_id);
        assert_eq!(inbox[0].message, "sealed final observation");
        assert_eq!(inbox[0].sender_step_id, original_step.operation_id);
        assert_eq!(inbox[0].sender_task_id, Some(task.task_id));
        assert_eq!(
            inbox[0].target_invocation_id,
            Some(receiving.invocation.invocation_id)
        );
        assert_eq!(
            reopened.consume_child_dialogue(peer.task_id, &[outbox[0].message_id])?,
            1
        );
        let replay = shenko_store::child::PeerMessage {
            message_id: outbox[0].message_id,
            sender_task_id: task.task_id,
            sender_name: "甲".into(),
            sender_operation_id: original_step.operation_id,
            step_index: 0,
            to: "乙".into(),
            recipient_task_id: Some(peer.task_id),
            unresolved_reason: None,
            message: "sealed final observation".into(),
        };
        let before_replay = reopened.current_commit_seq()?;
        assert_eq!(
            reopened.deliver_peer_dialogue(&claim.invocation, &replay)?,
            outbox[0]
        );
        assert_eq!(reopened.current_commit_seq()?, before_replay);
    }
    assert!(reopened.pending_child_dialogue(peer.task_id)?.is_empty());
    assert_eq!(
        reopened
            .external_operation_attempt(original_step.operation_id)?
            .final_receipt_id,
        Some(original_receipt)
    );
    assert_eq!(
        reopened
            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap()
            .len(),
        1,
        "recovery settles the decided run instead of adding a step"
    );
    assert_eq!(
        reopened
            .external_operation_attempts(child_step(&reopened, task.task_id).operation_id)
            .unwrap()
            .len(),
        1
    );
    assert!(
        received.try_recv().is_err(),
        "a decided run must not send a second generation after recovery"
    );
    restored.close_and_join(0).await;
    broker_run.abort();
    let _ = broker_run.await;
    server.abort();
    match server.await {
        Err(error) if error.is_cancelled() => {}
        result => result??,
    }
    Ok(())
}

/// A child cannot widen its own capability by spawning a nested child: the
/// nested tool choice stays inside what its parent was granted, and the child
/// reads the real refusal instead of an invented success or a reprieve.
#[tokio::test]
async fn a_nested_child_cannot_widen_its_parents_granted_tools() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for (text, calls) in [
            (
                "",
                vec![(
                    tool_name("model.child"),
                    serde_json::json!({
                        "goal": "嵌套观察。",
                        "system_prompt": "不要扩大能力。",
                        "model": "nested-child",
                        "max_tokens": 32,
                        "tools": [{"kind": "fixture.not_granted", "definition_version": 1}],
                    }),
                )],
            ),
            ("没有可执行的嵌套委派，如实交回。", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire)?;
            reply_calls(&mut socket, text, &calls).await;
        }
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal": "观察一次实验。",
                "system_prompt": "只报告观察事实。",
                "model": "narrowing-child",
                "max_tokens": 64,
                "budget": {"max_total_tokens": 256, "max_steps": 3, "max_tool_calls": 3},
                // Only the nested-child definition is granted. No other
                // capability is delegated to this child.
                "tools": [{"kind": "model.child", "definition_version": 1}],
            })
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("the delegation creates the parent child task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "steps={:?}",
                store
                    .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                    .map(|rows| rows.len())
            )
        },
    )
    .await;
    let first = wires_rx
        .recv()
        .await
        .context("the parent child sends its first model step")?;
    assert_eq!(first["model"], "narrowing-child");
    let second = wires_rx
        .recv()
        .await
        .context("the parent child reads the nested delegation refusal")?;
    let rendered: Vec<String> = second["messages"]
        .as_array()
        .context("the second model request has a message array")?
        .iter()
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect();
    let refusal = rendered
        .iter()
        .find(|content| content.starts_with("not_allowed "))
        .with_context(|| format!("the child never read its refusal: {rendered:?}"))?;
    assert!(
        refusal.contains("may not request a tool its own parent was not granted"),
        "the child must read the real reason: {refusal}"
    );
    assert!(refusal.contains("fixture.not_granted:1"));
    // No nested run exists at all: the widening was refused before execution.
    let result = store
        .native_task_result(task.task_id)?
        .context("the parent child has a settled result")?;
    assert_eq!(
        result
            .result
            .as_ref()
            .context("the settled parent child retains its result payload")?["termination"],
        "completed"
    );
    assert_eq!(
        store
            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)?
            .len(),
        2
    );
    // The parent subject-root task and this child exist; a refused widening
    // adds no third task at all.
    let parent = subject.head.subject_root_task_id.to_string();
    let children = store
        .list_task_summaries(agent, 64)?
        .into_iter()
        .filter(|recent| recent.task_id != task.task_id.to_string() && recent.task_id != parent)
        .count();
    assert_eq!(
        children, 0,
        "a refused nested delegation creates no child task at all"
    );
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    server.abort();
    match server.await {
        Err(error) if error.is_cancelled() => {}
        result => result??,
    }
    Ok(())
}

/// Children one decision started as a team talk to each other directly: a
/// message reaches its peer's durable inbox without the subject relaying it,
/// a waiting peer wakes on it, the sender reads honest receipts (a name no
/// peer has is undelivered, never guessed), and the members' system prompts
/// differ only in their last line, so one prefix can serve the whole team.
#[tokio::test]
async fn team_members_talk_directly_and_share_one_prompt_prefix() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    // The scripted provider answers like a cooperating model: each member
    // reacts to what its own discussion actually contains, so the run
    // converges whichever member the broker serves first.
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, wire) = read_wire(&listener).await;
            let body = wire.to_string();
            let call = |name: &str, arguments| (name.to_owned(), arguments);
            let (text, calls) = match wire["model"].as_str().unwrap_or_default() {
                "team-a" if body.contains("来自 乙 的消息") => {
                    ("完成：第 3 列需要补齐，乙已确认。", vec![])
                }
                "team-a" => (
                    "我先把检查结果告诉乙。",
                    vec![
                        call(
                            "tell",
                            serde_json::json!({"to":"乙","message":"alpha 数据集第 3 列有缺失。"}),
                        ),
                        call("tell", serde_json::json!({"to":"丙","message":"你好"})),
                        call("wait", serde_json::json!({"waiting_for":"乙的复核"})),
                    ],
                ),
                _ if body.contains("给 甲：已送达") => ("结论：补齐第 3 列。", vec![]),
                _ if body.contains("来自 甲 的消息") => (
                    "",
                    vec![call(
                        "tell",
                        serde_json::json!({"to":"甲","message":"收到，复核一致：第 3 列需要补齐。"}),
                    )],
                ),
                _ => (
                    "",
                    vec![call(
                        "wait",
                        serde_json::json!({"waiting_for":"甲的检查结果"}),
                    )],
                ),
            };
            wires_tx.send(wire).unwrap();
            reply_calls(&mut socket, text, &calls).await;
        }
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)
            .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let member = |model: &str, name: &str, goal: &str| {
        format!(
            "[delegate] {}",
            serde_json::json!({"goal":goal,"system_prompt":"一起核对数据集。","model":model,
                "max_tokens":64,"name":name,"team":"核对组"})
        )
    };
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "{}\n{}",
            member("team-a", "甲", "检查 alpha 数据集的缺失值。"),
            member("team-b", "乙", "复核甲的检查结果。"),
        ),
    )
    .await;
    let tasks: Vec<TaskRecord> = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .into_iter()
        .map(|(_, task)| task)
        .collect();
    assert_eq!(tasks.len(), 2, "one decision started two team members");
    let mut labels: Vec<_> = store
        .list_task_summaries(agent, 10)
        .unwrap()
        .into_iter()
        .filter_map(|summary| Some((summary.name?, summary.team?, summary.goal?)))
        .collect();
    labels.sort();
    assert_eq!(
        labels,
        [
            ("乙".into(), "核对组".into(), "复核甲的检查结果。".into()),
            (
                "甲".into(),
                "核对组".into(),
                "检查 alpha 数据集的缺失值。".into()
            ),
        ],
        "the task list names each member from its frozen input"
    );
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || {
            tasks
                .iter()
                .all(|task| store.native_task_result(task.task_id).unwrap().is_some())
        },
        || {
            tasks
                .iter()
                .map(|task| {
                    format!(
                        "{} steps={:?} inbox={:?}",
                        task.task_id,
                        store
                            .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                            .map(|rows| rows.len()),
                        store
                            .pending_child_dialogue(task.task_id)
                            .map(|rows| rows.len()),
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        },
    )
    .await;

    let mut wires = Vec::new();
    while let Ok(wire) = wires_rx.try_recv() {
        wires.push(wire);
    }
    let of = |model: &str| -> Vec<&serde_json::Value> {
        wires.iter().filter(|wire| wire["model"] == model).collect()
    };
    let system = |wire: &serde_json::Value| -> String {
        wire["messages"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let (a, b) = (of("team-a"), of("team-b"));
    assert_eq!(a.len(), 2, "甲: tell and wait, then the answer");
    assert!(
        (2..=3).contains(&b.len()),
        "乙: maybe a wait, a tell, then the answer"
    );

    // One prefix for the team: the prompts differ only in the last line.
    let (prompt_a, prompt_b) = (system(a[0]), system(b[0]));
    let (head_a, last_a) = prompt_a.trim_end().rsplit_once('\n').unwrap();
    let (head_b, last_b) = prompt_b.trim_end().rsplit_once('\n').unwrap();
    assert_eq!(
        head_a, head_b,
        "team members share every byte before their own name"
    );
    assert_eq!((last_a, last_b), ("你是「甲」。", "你是「乙」。"));
    assert!(
        head_a.contains("- 甲：检查 alpha 数据集的缺失值。")
            && head_a.contains("- 乙：复核甲的检查结果。")
    );

    // Every later request of one member repeats the earlier request byte for
    // byte and only appends: the newest message of a request is its budget
    // note, so the whole request before that note is one reusable prefix.
    let extends = |model: &str, before: &serde_json::Value, after: &serde_json::Value| {
        let before = before["messages"]
            .as_array()
            .expect("a request has messages");
        let after = after["messages"]
            .as_array()
            .expect("a request has messages");
        assert!(
            after.len() > before.len(),
            "{model} sent a shorter request than the one before it"
        );
        let reused = before.len() - 1;
        assert_eq!(
            after[..reused],
            before[..reused],
            "{model} rewrote {reused} messages it had already sent"
        );
        reused
    };
    assert!(extends("甲", a[0], a[1]) > 0);
    for pair in b.windows(2) {
        extends("乙", pair[0], pair[1]);
    }

    // 甲's message reached 乙 without the subject, and 乙's answer reached 甲.
    let sender = tasks
        .iter()
        .find(|task| {
            store
                .peer_outbox(task.task_id)
                .unwrap()
                .iter()
                .any(|sent| sent.to == "丙")
        })
        .expect("甲 recorded its sends");
    let outbox = store.peer_outbox(sender.task_id).unwrap();
    let to_b = outbox.iter().find(|sent| sent.to == "乙").unwrap();
    assert_eq!(to_b.state, "delivered");
    let to_c = outbox.iter().find(|sent| sent.to == "丙").unwrap();
    assert_eq!(
        (to_c.state.as_str(), to_c.reason.as_deref()),
        ("undelivered", Some("unknown_name"))
    );
    let b_read = b.iter().any(|wire| {
        wire.to_string().contains("alpha 数据集第 3 列有缺失。")
            && wire.to_string().contains("[来自 甲 的消息 msg:")
    });
    assert!(b_read, "乙 never read 甲's message");
    let final_a = a[1].to_string();
    assert!(
        final_a.contains("[来自 乙 的消息 msg:"),
        "甲 never read 乙's answer"
    );
    assert!(
        final_a.contains("给 乙：已送达")
            && final_a.contains("给 丙：未送达（团队里没有这个名字）"),
        "甲 never read honest receipts: {final_a}"
    );
    assert!(
        store
            .committed_intents(Some("dialogue"), None, 8)
            .unwrap()
            .is_empty(),
        "no subject intent relayed the conversation"
    );
    for task in &tasks {
        let result = store.native_task_result(task.task_id).unwrap().unwrap();
        assert!(matches!(result.outcome, TaskOutcome::Succeeded));
        assert_eq!(result.result.as_ref().unwrap()["termination"], "completed");
    }

    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    server.abort();
    let _ = server.await;
}

/// A tool that refuses a call before it arms any operation has answered. The
/// child reads that refusal and still delivers its own result.
#[tokio::test]
async fn a_refused_tool_call_does_not_hold_back_the_childs_result() -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::operation::OperationRecord;

    struct RefusingTool(EntityId);
    #[async_trait::async_trait]
    impl NativeTaskHandler for RefusingTool {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.refusing".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.0,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec!["fixture.refusing/1".into()],
                prompt_section: Some("Refuse every call.".into()),
            })
        }
        async fn execute(&self, _: NativeTaskInvocation) -> anyhow::Result<OperationRecord> {
            Err(anyhow::anyhow!("fixture target is not installed"))
        }
        async fn reconcile(&self, _: &TaskRecord, _: EntityId) -> anyhow::Result<OperationRecord> {
            Err(anyhow::anyhow!("no operation was armed"))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut first, _) = read_wire(&listener).await;
        reply_calls(
            &mut first,
            "",
            &[(tool_name("fixture.refusing"), serde_json::json!({}))],
        )
        .await;
        let (mut second, wire) = read_wire(&listener).await;
        reply_text(&mut second, "The target is not installed.").await;
        wire
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal":"Call the tool once.","system_prompt":"Report what the tool said.",
                "model":"refused-child","max_tokens":64,
                "budget":{"max_steps":3,"max_total_tokens":192,"max_tool_calls":3},
                "tools":[{"kind":"fixture.refusing","definition_version":1}]
            })
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("the subject admitted the finite child")?
        .1
        .task_id;
    native.install(Arc::new(RefusingTool(EntityId::new())))?;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task).unwrap().is_some(),
        || {
            format!(
                "child={:?}",
                store.external_task(task).map(|task| task.state)
            )
        },
    )
    .await;
    let wire = server.await?["messages"].to_string();
    assert!(wire.contains("fixture target is not installed"), "{wire}");
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

/// An unresolved native observation is still evidence the next model step
/// must read. The scripted provider exercises the real parser, native T1/E1
/// and next HTTP payload without claiming a real-model behavior result.
#[tokio::test]
async fn unresolved_tool_e1_reaches_the_next_child_wire_without_t2_or_replay() -> anyhow::Result<()>
{
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_store::child::{NATIVE_OPERATION_ID, memo_uuid};
    use shenko_types::{
        commit::CommitRef,
        evidence::{DecodeStatus, EvidenceReceipt},
        object::Digest,
        operation::*,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MESSAGE: &str = "The acknowledgement was lost; the effect may have occurred. Reconcile the original attempt before retrying.";
    struct UnsettledTool {
        store: Arc<Store>,
        plugin_id: EntityId,
        executions: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl NativeTaskHandler for UnsettledTool {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.unsettled".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec!["fixture.unsettled/1".into()],
                prompt_section: Some("Return one original unresolved observation.".into()),
            })
        }

        async fn execute(
            &self,
            invocation: NativeTaskInvocation,
        ) -> anyhow::Result<OperationRecord> {
            let descriptor = self.descriptor()?;
            let version = descriptor.implementation();
            let input = invocation.task.input_ref.clone();
            let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
            let mut operation = OperationRecord {
                record_schema_version: 1,
                operation_id: invocation.operation_id,
                record_revision: RecordRevision(0),
                task_id: invocation.task.task_id,
                logical_key: "native-handler".into(),
                operation_name: "fixture.unsettled.v1".into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: input.clone(),
                input_digest: input.digest.clone(),
                contract_ref: OperationContractRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: descriptor.implementation_ref.artifact_digest.clone(),
                    contract_digest: Digest::blake3(b"unsettled-tool-evidence-fixture/1"),
                    receipt_reader_ref: version.clone(),
                },
                resource_bindings_ref: input.clone(),
                authority_ref: invocation.authority,
                acceptance_predicate_ref: input.clone(),
                retry_contract_ref: input,
                checkpoint_scope_ref: None,
                state: OperationState::InFlight,
                outcome: None,
                outcome_conflict: false,
                effect_status: EffectStatus::Unknown,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: zero,
                evidence_through: None,
            };
            let mut attempt = AttemptRecord {
                record_schema_version: 1,
                attempt_id: EntityId::new(),
                operation_id: operation.operation_id,
                attempt_no: 1,
                invocation_id: invocation.task_invocation.invocation_id,
                worker_id: invocation.task_invocation.worker_id,
                node_id: invocation.task_invocation.node_id,
                epoch: invocation.task_invocation.epoch,
                implementation_ref: version.clone(),
                dispatch_stage: AttemptDispatchStage::Armed,
                armed_commit: zero,
                provider_handle: None,
                provider_idempotency: None,
                transport_ref: None,
                started_at: None,
                last_observed_at: None,
                final_receipt_id: None,
            };
            if let Some(original) = self.store.arm_native_operation_for_dispatch(
                &invocation.task_invocation,
                &mut operation,
                &mut attempt,
            )? {
                return Ok(original);
            }
            self.executions.fetch_add(1, Ordering::SeqCst);
            let raw = self
                .store
                .cas
                .seal_object(
                    &serde_json::to_vec(
                        &serde_json::json!({"acknowledgement":"lost","request":invocation.input}),
                    )?,
                    "application/json",
                    "fixture",
                    "unsettled-raw",
                    1,
                )?
                .object;
            // The normalized payload deliberately has no raw reference: the
            // runtime must project the receipt's own reference alongside it.
            let normalized = self.store.cas.seal_object(
                &serde_json::to_vec(&serde_json::json!({"status":"unknown","code":"effect_unresolved","message":MESSAGE}))?,
                "application/json", "fixture", "unsettled-normalized", 1,
            )?.object;
            self.store.record_external_evidence(
                operation.operation_id,
                attempt.attempt_id,
                EvidenceReceipt {
                    record_schema_version: 1,
                    receipt_id: EntityId::new(),
                    operation_id: Some(operation.operation_id),
                    attempt_id: Some(attempt.attempt_id),
                    source_id: "fixture.unsettled".into(),
                    source_instance_id: attempt.node_id.to_string(),
                    source_event_key: None,
                    producer_epoch: Some(attempt.epoch.0),
                    producer_schema_version: Some("1".into()),
                    raw_ref: raw,
                    decoder_ref: Some(version),
                    decode_status: DecodeStatus::Decoded,
                    observation_level: None,
                    normalized_ref: Some(normalized),
                    observed_at: Some(chrono::Utc::now()),
                    received_commit: operation.prepared_commit,
                },
                None,
                EffectStatus::Unknown,
            )
        }

        async fn reconcile(
            &self,
            task: &TaskRecord,
            operation_id: EntityId,
        ) -> anyhow::Result<OperationRecord> {
            let original = self.store.external_operation(operation_id)?;
            anyhow::ensure!(original.task_id == task.task_id, "wrong fixture operation");
            Ok(original)
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for (text, calls) in [
            (
                "",
                vec![(
                    tool_name("fixture.unsettled"),
                    serde_json::json!({"payload":"one attempt"}),
                )],
            ),
            ("The original effect remains unknown.", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire)?;
            reply_calls(&mut socket, text, &calls).await;
        }
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(&store, &mut subject, 1, &[], &format!("[delegate] {}", serde_json::json!({
        "goal":"Report the original tool observation.","system_prompt":"Keep unresolved effects unknown.",
        "model":"evidence-child","max_tokens":64,
        "budget":{"max_steps":3,"max_total_tokens":192,"max_tool_calls":3},
        "tools":[{"kind":"fixture.unsettled","definition_version":1}]
    }))).await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("the subject admitted the finite child")?
        .1;
    let tool = Arc::new(UnsettledTool {
        store: store.clone(),
        plugin_id: EntityId::new(),
        executions: AtomicUsize::new(0),
    });
    native.install(tool.clone())?;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || {
            matches!(
                store.external_task(task.task_id).unwrap().state,
                TaskState::Completing { .. }
            )
        },
        || {
            format!(
                "child={:?}",
                store.external_task(task.task_id).map(|task| task.state)
            )
        },
    )
    .await;
    server.await??;
    let first = wires_rx
        .recv()
        .await
        .context("the first child request reached the provider")?;
    assert!(
        first["tools"]
            .as_array()
            .context("the request declares its tools")?
            .iter()
            .any(|declared| declared["function"]["name"]
                == tool_name("fixture.unsettled").as_str()
                && declared["function"]["description"].as_str().is_some_and(
                    |text| text.contains("Return one original unresolved observation.")
                ))
    );
    let second = wires_rx
        .recv()
        .await
        .context("the next child request reached the provider")?;
    let feedback = second["messages"]
        .as_array()
        .context("the second wire has messages")?
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.starts_with("unknown "))
        .context("the next model input contains the tool observation")?;
    assert!(
        feedback.contains(MESSAGE),
        "the next model step lost the original E1 diagnostic: {feedback}"
    );
    let projected: serde_json::Value = serde_json::from_str(
        feedback
            .strip_prefix("unknown ")
            .context("an observation without T2 must remain unknown")?,
    )?;
    let tool_task = store
        .native_task_candidates_after(None, 8)?
        .into_iter()
        .find(|(_, task)| task.kind == "fixture.unsettled")
        .context("the original unresolved tool subtask remains durable")?
        .1;
    let operation_id = memo_uuid(&tool_task, NATIVE_OPERATION_ID)
        .context("the subtask binds its original operation")?;
    let operation = store.external_operation(operation_id)?;
    let attempt = store.external_operation_attempt(operation_id)?;
    let receipt = store.external_evidence(
        attempt
            .final_receipt_id
            .context("the attempt retained its E1")?,
    )?;
    assert_eq!(projected["operation_id"], serde_json::json!(operation_id));
    assert_eq!(
        projected["evidence_ref"],
        serde_json::to_value(&receipt.raw_ref)?
    );
    assert_eq!(projected["result"]["code"], "effect_unresolved");
    assert_eq!(projected["result"]["message"], MESSAGE);
    assert_eq!(operation.state, OperationState::Reconciling);
    assert_eq!(operation.outcome, None);
    assert_eq!(operation.effect_status, EffectStatus::Unknown);
    assert!(store.native_task_result(tool_task.task_id)?.is_none());
    assert!(
        store.native_task_result(task.task_id)?.is_none(),
        "the unresolved owned tool still prevents parent T2"
    );
    assert_eq!(tool.executions.load(Ordering::SeqCst), 1);
    assert_eq!(store.external_operation_attempts(operation_id)?.len(), 1);
    assert_eq!(store.external_operation_evidence(operation_id)?.len(), 1);
    let next_step = child_step(&store, task.task_id);
    let frozen: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&next_step.final_input_ref.digest)?)?;
    assert_eq!(frozen["step_index"], 1);
    assert!(
        frozen["payload"]["messages"].to_string().contains(MESSAGE),
        "the sent E1 projection is sealed with the next step"
    );
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

/// A child keeps the exact tool version it was granted. When that version was
/// replaced, its next step reads so, and the answer is durable.
#[tokio::test]
async fn a_child_reads_that_its_granted_tool_version_was_replaced() -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    struct Version(EntityId, u32);
    #[async_trait::async_trait]
    impl NativeTaskHandler for Version {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.replaced".into(),
                definition_version: self.1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.0,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec![],
                prompt_section: None,
            })
        }
        async fn execute(
            &self,
            _: NativeTaskInvocation,
        ) -> anyhow::Result<shenko_types::operation::OperationRecord> {
            Err(anyhow::anyhow!("a replaced tool was executed"))
        }
        async fn reconcile(
            &self,
            _: &TaskRecord,
            _: EntityId,
        ) -> anyhow::Result<shenko_types::operation::OperationRecord> {
            Err(anyhow::anyhow!("nothing to reconcile"))
        }
    }
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (replace, replaced) = tokio::sync::oneshot::channel::<Box<dyn FnOnce() + Send>>();
    let server = tokio::spawn(async move {
        let (mut first, _) = read_wire(&listener).await;
        replaced.await?();
        reply_calls(
            &mut first,
            "",
            &[(tool_name("fixture.replaced"), serde_json::json!({}))],
        )
        .await;
        let (mut second, wire) = read_wire(&listener).await;
        reply_text(&mut second, "The tool was replaced.").await;
        Ok::<_, anyhow::Error>(wire)
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(&store, &mut subject, 1, &[], &format!("[delegate] {}", serde_json::json!({
        "goal":"Use the tool.","system_prompt":"Report what the tool says.","model":"tool-child","max_tokens":64,
        "budget":{"max_steps":3,"max_total_tokens":192,"max_tool_calls":3},
        "tools":[{"kind":"fixture.replaced","definition_version":1}]
    }))).await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("child task")?
        .1;
    // The request offered version 1; the plugin is updated before the call.
    let (key, epoch) = native.install(Arc::new(Version(EntityId::new(), 1)))?;
    let registry = native.clone();
    let update = move || {
        registry.uninstall(&key, epoch);
        registry
            .install(Arc::new(Version(EntityId::new(), 2)))
            .unwrap();
    };
    anyhow::ensure!(
        replace.send(Box::new(update)).is_ok(),
        "the provider fixture ended early"
    );
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || "the child did not finish".into(),
    )
    .await;
    let wire = server.await??;
    let read = wire["messages"]
        .as_array()
        .context("messages")?
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.starts_with("failed "))
        .context("no tool result")?;
    assert!(
        read.contains("was replaced") && read.contains("\"installed_versions\":[2]"),
        "{read}"
    );
    let result = store
        .native_task_result(task.task_id)?
        .and_then(|result| result.result)
        .context("no child result")?;
    let call_id = result["transcript"][0]["tool_calls"][0]["call_id"]
        .as_str()
        .context("no call")?;
    let kept = store
        .unexecuted_child_tool(task.task_id, shenko_store::child_tool_task_id(call_id))?
        .context("the answer was not kept")?;
    assert_eq!(kept["outcome"], "failed");
    let trajectory = store
        .task_trajectory(agent, task.task_id)?
        .context("no trajectory")?;
    let shown = trajectory
        .tool_results
        .get(call_id)
        .context("the refused call shows no answer")?;
    assert_eq!(
        (
            shown.task_id.as_ref(),
            shown.state.as_str(),
            shown.outcome.as_deref()
        ),
        (None, "refused", Some("failed"))
    );
    assert!(
        shown
            .text
            .as_deref()
            .is_some_and(|text| text.contains("was replaced"))
    );
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

/// An update ends the runs of the program it replaces. The owner of a model
/// child gets that as a result, as the owner of any other action does.
#[tokio::test]
async fn a_model_child_ended_by_an_update_answers_its_owner() -> anyhow::Result<()> {
    assert_replaced_child(false).await
}

#[tokio::test]
async fn a_model_child_ended_by_an_update_keeps_unknown_evidence() -> anyhow::Result<()> {
    assert_replaced_child(true).await
}

async fn assert_replaced_child(disconnect: bool) -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::operation::OperationRecord;
    struct Updated(ModelChildHandler);
    #[async_trait::async_trait]
    impl NativeTaskHandler for Updated {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            let mut descriptor = self.0.descriptor()?;
            descriptor.implementation_ref.artifact_digest =
                shenko_types::object::Digest::blake3(b"updated program");
            Ok(descriptor)
        }
        async fn execute(
            &self,
            invocation: NativeTaskInvocation,
        ) -> anyhow::Result<OperationRecord> {
            self.0.execute(invocation).await
        }
        async fn reconcile(
            &self,
            task: &TaskRecord,
            operation: EntityId,
        ) -> anyhow::Result<OperationRecord> {
            self.0.reconcile(task, operation).await
        }
    }
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(format!("http://{}", listener.local_addr()?), "subject-model".into()), 1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let generation = subject.head.software_generation.clone();
    let before = service(&store, handle.clone(), generation.clone());
    let _publication = publish_service(&mut subject, &before);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("child", "Report.", "Finish.", 64),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("child task")?
        .1;
    let run = if disconnect {
        let run = tokio::spawn(broker.run());
        before.run_once().await?;
        let (socket, _) = tokio::time::timeout(Duration::from_secs(10), read_wire(&listener)).await?;
        drop(socket);
        drive_until(&before, || {
            shenko_store::child::park_reason(&store.external_task(task.task_id).unwrap()) == Some("reconciling")
        }, || format!("{:?}", task.task_id)).await;
        Some(run)
    } else {
        // 不启动 broker，保留换版前已武装但没有任何回执的窗口。
        drive_until(&before, || !store.external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
            .unwrap().is_empty(), || format!("{:?}", task.task_id)).await;
        None
    };
    let original = child_step(&store, task.task_id);
    assert_eq!(original.state, if disconnect { OperationState::Reconciling } else { OperationState::InFlight });
    let receipts = store.external_operation_evidence(original.operation_id)?;
    assert_eq!(receipts.len(), usize::from(disconnect));
    before.close_and_join(0).await;
    if let Some(run) = run { run.abort(); let _ = run.await; }
    drop((before, _publication, subject, handle, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(format!("http://{}", listener.local_addr()?), "subject-model".into()), 1,
    )?;
    let after = Arc::new(NativeChildService::new(store.clone(), generation));
    after.install(Arc::new(Updated(ModelChildHandler::new(
        store.clone(),
        handle.clone(),
        cordis_core::Context::new(),
    )?)))?;
    after.recover()?;
    drive_until(
        &after,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || "the replaced child has no result".into(),
    )
    .await;
    let ended = store.native_task_result(task.task_id)?.context("result")?;
    assert!(matches!(ended.outcome, TaskOutcome::Failed { .. }));
    let replacement = store.external_operation(ended.operation_id)?;
    assert_eq!(replacement.state, OperationState::Resolved);
    assert_eq!(replacement.outcome, Some(OperationOutcome::Failed));
    assert_eq!(replacement.effect_status, shenko_types::operation::EffectStatus::None);
    assert_eq!(serde_json::to_value(store.external_operation(original.operation_id)?)?, serde_json::to_value(&original)?);
    assert_eq!(store.external_operation_evidence(original.operation_id)?, receipts);
    assert_eq!(handle.active_count(), 1);
    let result = ended.result.context("reason")?;
    assert_eq!(result["executed"], true, "it had sent a step of its own");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("an update replaced the program")),
        "{result}"
    );
    after.close_and_join(0).await;
    Ok(())
}

/// A tool that refuses its input before it armed an operation did nothing.
/// The child reads the reason, and its own result is not held back.
#[tokio::test]
async fn tool_refused_before_arming_is_a_failure_the_child_reads_and_outlives() -> anyhow::Result<()>
{
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::operation::OperationRecord;

    struct RefusingTool(EntityId);
    #[async_trait::async_trait]
    impl NativeTaskHandler for RefusingTool {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.refusing".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.0,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec!["fixture.refusing/1".into()],
                prompt_section: Some("Refuse every input.".into()),
            })
        }
        async fn execute(&self, _: NativeTaskInvocation) -> anyhow::Result<OperationRecord> {
            Err(anyhow::anyhow!("field session_id is missing"))
        }
        async fn reconcile(&self, _: &TaskRecord, _: EntityId) -> anyhow::Result<OperationRecord> {
            Err(anyhow::anyhow!("nothing to reconcile"))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut wires = vec![];
        for (text, calls) in [
            (
                "",
                vec![(
                    tool_name("fixture.refusing"),
                    serde_json::json!({"payload":1}),
                )],
            ),
            ("The tool refused the input.", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires.push(wire);
            reply_calls(&mut socket, text, &calls).await;
        }
        Ok::<_, anyhow::Error>(wires)
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal":"Call the tool once.","system_prompt":"Report what the tool said.",
                "model":"evidence-child","max_tokens":64,
                "budget":{"max_steps":3,"max_total_tokens":192,"max_tool_calls":3},
                "tools":[{"kind":"fixture.refusing","definition_version":1}]
            })
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("the subject admitted the finite child")?
        .1;
    native.install(Arc::new(RefusingTool(EntityId::new())))?;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || {
            format!(
                "child={:?}",
                store.external_task(task.task_id).map(|task| task.state)
            )
        },
    )
    .await;
    let wires = server.await??;
    let feedback = wires[1]["messages"].to_string();
    assert!(
        feedback.contains(r#"field session_id is missing\",\"executed\":false"#),
        "{feedback}"
    );
    let shown = store
        .task_trajectory(agent, task.task_id)?
        .context("no trajectory")?
        .tool_results;
    assert!(
        shown.values().any(|result| result.task_id.is_some()
            && result
                .text
                .as_deref()
                .is_some_and(|text| text.contains("field session_id is missing"))),
        "{shown:?}"
    );
    let result = store
        .native_task_result(task.task_id)?
        .context("the child settled")?;
    assert!(
        matches!(result.outcome, shenko_types::task::TaskOutcome::Succeeded),
        "{:?}",
        result.outcome
    );
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}

async fn reply_calls_with_usage(
    socket: &mut TcpStream,
    text: &str,
    calls: &[(String, serde_json::Value)],
    completion_tokens: Option<u64>,
) {
    let tool_calls: Vec<_> = calls.iter().enumerate().map(|(index, (name, arguments))| serde_json::json!({
        "id": format!("call_{index}"), "type": "function",
        "function": {"name": name, "arguments": arguments.as_str().map_or_else(|| arguments.to_string(), str::to_owned)},
    })).collect();
    let mut message = serde_json::json!({"role": "assistant", "content": text});
    if !tool_calls.is_empty() {
        message["tool_calls"] = tool_calls.into();
    }
    let mut body = serde_json::json!({
        "id": "scripted-loopback-result",
        "choices": [{"message": message, "finish_reason": if calls.is_empty() { "stop" } else { "tool_calls" }}],
    });
    if let Some(tokens) = completion_tokens {
        body["usage"] = serde_json::json!({"prompt_tokens": 20, "completion_tokens": tokens});
    }
    let raw = body.to_string();
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}",
                raw.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    socket.shutdown().await.unwrap();
}

/// Reconciling a terminal step releases unused reserved tokens so a child whose
/// per-step `max_tokens` equals `max_total_tokens` (e.g. 2048/2048) still
/// completes with a real answer instead of `budget_exhausted` with `answer=""`.
#[tokio::test]
async fn reconciled_step_reservation_releases_unused_tokens_for_followup_answer()
-> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::operation::{AttemptDispatchStage, EffectStatus, OperationRecord};

    struct NoteTool {
        store: Arc<Store>,
        plugin_id: EntityId,
    }
    #[async_trait::async_trait]
    impl NativeTaskHandler for NoteTool {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.note".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec!["fixture.note/1".into()],
                prompt_section: Some("Return a fixed note.".into()),
            })
        }
        async fn execute(
            &self,
            invocation: NativeTaskInvocation,
        ) -> anyhow::Result<OperationRecord> {
            let input_ref = self
                .store
                .cas
                .seal_object(
                    &serde_json::to_vec(&invocation.input)?,
                    "application/json",
                    "test",
                    "note-in",
                    1,
                )?
                .object;
            let result_ref = self
                .store
                .cas
                .seal_object(
                    br#"{"note":"verified fact"}"#,
                    "application/json",
                    "test",
                    "note-out",
                    1,
                )?
                .object;
            let version = shenko_types::object::VersionRef {
                artifact: shenko_types::object::ArtifactRef {
                    digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    locator: "builtin:fixture-note".into(),
                },
                symbol: "fixture.note".into(),
                schema: shenko_types::object::SchemaRef {
                    name: "fixture-note".into(),
                    major: 1,
                    digest: shenko_kernel::native_artifact::native_schema_digest("fixture-note", 1),
                },
            };
            let zero = shenko_types::commit::CommitRef::new(
                EntityId::nil(),
                shenko_types::ids::LedgerSeq::ZERO,
            );
            let mut op = OperationRecord {
                record_schema_version: 1,
                operation_id: invocation.operation_id,
                record_revision: shenko_types::ids::RecordRevision(0),
                task_id: invocation.task.task_id,
                logical_key: "fixture-note".into(),
                operation_name: "fixture.note".into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: input_ref.clone(),
                input_digest: input_ref.digest.clone(),
                contract_ref: shenko_types::operation::OperationContractRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    contract_digest: shenko_types::object::Digest::blake3(b"fixture.note"),
                    receipt_reader_ref: version.clone(),
                },
                resource_bindings_ref: input_ref.clone(),
                authority_ref: invocation.authority.clone(),
                acceptance_predicate_ref: input_ref.clone(),
                retry_contract_ref: input_ref.clone(),
                checkpoint_scope_ref: None,
                state: OperationState::InFlight,
                outcome: None,
                outcome_conflict: false,
                effect_status: EffectStatus::Unknown,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: zero,
                evidence_through: None,
            };
            let mut att = shenko_types::operation::AttemptRecord {
                record_schema_version: 1,
                attempt_id: EntityId::new(),
                operation_id: op.operation_id,
                attempt_no: 1,
                invocation_id: invocation.task_invocation.invocation_id,
                worker_id: invocation.task_invocation.worker_id,
                node_id: invocation.task_invocation.node_id,
                epoch: invocation.task_invocation.epoch,
                implementation_ref: version.clone(),
                dispatch_stage: AttemptDispatchStage::Armed,
                armed_commit: zero,
                provider_handle: None,
                provider_idempotency: None,
                transport_ref: None,
                started_at: None,
                last_observed_at: None,
                final_receipt_id: None,
            };
            self.store
                .arm_external_operation(&invocation.task_invocation, &mut op, &mut att)?;
            let ev = shenko_types::evidence::EvidenceReceipt {
                record_schema_version: 1,
                receipt_id: EntityId::new(),
                operation_id: Some(op.operation_id),
                attempt_id: Some(att.attempt_id),
                source_id: "fixture.note".into(),
                source_instance_id: "test".into(),
                source_event_key: Some(format!("note:{}", op.operation_id)),
                producer_epoch: Some(invocation.task_invocation.epoch.0),
                producer_schema_version: Some("1".into()),
                raw_ref: result_ref.clone(),
                decoder_ref: Some(version),
                decode_status: shenko_types::evidence::DecodeStatus::Decoded,
                observation_level: None,
                normalized_ref: Some(result_ref),
                observed_at: Some(chrono::Utc::now()),
                received_commit: op.prepared_commit,
            };
            self.store.record_external_evidence(
                op.operation_id,
                att.attempt_id,
                ev,
                Some(OperationOutcome::Succeeded),
                EffectStatus::Complete,
            )
        }
        async fn reconcile(&self, _: &TaskRecord, id: EntityId) -> anyhow::Result<OperationRecord> {
            self.store.external_operation(id)
        }
    }

    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let mut wires = vec![];
        let (mut step0, wire0) = read_wire(&listener).await;
        wires.push(wire0);
        reply_calls_with_usage(
            &mut step0,
            "",
            &[(
                tool_name("fixture.note"),
                serde_json::json!({"topic": "check"}),
            )],
            Some(97),
        )
        .await;
        let (mut step1, wire1) = read_wire(&listener).await;
        wires.push(wire1);
        reply_calls_with_usage(&mut step1, "Final reconciled answer.", &[], Some(45)).await;
        Ok::<_, anyhow::Error>(wires)
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    native.install(Arc::new(NoteTool {
        store: Arc::clone(&store),
        plugin_id: EntityId::new(),
    }))?;
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal": "Check note and summarize.",
                "system_prompt": "Call fixture.note and answer.",
                "model": "reconcile-child",
                "max_tokens": 2048,
                "budget": {"max_total_tokens": 2048, "max_steps": 4, "max_tool_calls": 2},
                "tools": [{"kind": "fixture.note", "definition_version": 1}],
            })
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("child task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).unwrap().is_some(),
        || format!("usage={:?}", store.model_child_budget_usage(task.task_id)),
    )
    .await;
    let wires = server.await??;
    assert_eq!(
        wires.len(),
        2,
        "child must proceed to step 1 instead of dying at step 0"
    );
    assert_eq!(wires[0]["max_tokens"], 2048);
    assert_eq!(
        wires[1]["max_tokens"], 1951,
        "step 1 max_tokens must reflect 2048 - 97 remaining"
    );
    let settled = store
        .native_task_result(task.task_id)?
        .context("child result")?;
    assert!(
        matches!(settled.outcome, TaskOutcome::Succeeded),
        "{settled:?}"
    );
    let payload = settled.result.context("result payload")?;
    assert_eq!(payload["termination"], "completed", "{payload}");
    assert_eq!(payload["answer"], "Final reconciled answer.");
    assert_eq!(payload["reserved_tokens"], 142);
    assert_eq!(payload["spent_tokens"], 142);

    native.close_and_join(0).await;
    drop((native, _publication, subject, handle));
    run.abort();
    let _ = run.await;
    drop(store);
    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    assert_eq!(
        reopened
            .model_child_budget_usage(task.task_id)?
            .reserved_tokens,
        142
    );
    Ok(())
}

/// K5 invariant: an in-flight/Unknown step AND a resolved step without
/// observed `output_tokens` both keep their full `step.max_tokens` reservation.
#[tokio::test]
async fn unknown_and_usageless_steps_retain_full_reservation_k5() -> anyhow::Result<()> {
    // Part A: Unknown (provider drops connection mid-flight) retains full reservation.
    {
        let (_dir, store, agent) = fixture();
        store.start_subject_dispatcher()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (socket, _wire) = read_wire(&listener).await;
            let _ = hold_tx.send(());
            // Close without a valid HTTP response -> Unknown / transport failure after send.
            drop(socket);
        });
        let (broker, handle) = Broker::with_local_provider(
            LocalModelProvider::new(endpoint, "subject-model".into()),
            1,
        )?;
        let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
        let native = service(
            &store,
            handle.clone(),
            subject.head.software_generation.clone(),
        );
        let _publication = publish_service(&mut subject, &native);
        commit_output(
            &store,
            &mut subject,
            1,
            &[],
            &format!(
                "[delegate] {}",
                serde_json::json!({
                    "goal": "Probe unknown retention.",
                    "system_prompt": "Answer concisely.",
                    "model": "k5-child",
                    "max_tokens": 512,
                    "budget": {"max_total_tokens": 512, "max_steps": 2, "max_tool_calls": 0},
                })
            ),
        )
        .await;
        let task = store
            .native_task_candidates_after(None, 8)?
            .pop()
            .context("child task")?
            .1;
        let run = tokio::spawn(broker.run());
        tokio::time::timeout(Duration::from_secs(10), async {
            while store
                .external_task_operations(task.task_id, MODEL_CHILD_STEP_OPERATION)
                .unwrap()
                .is_empty()
            {
                let _ = native.run_once().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let _ = hold_rx.await;
        let _ = server.await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let step_op = child_step(&store, task.task_id);
        assert_ne!(
            step_op.state,
            OperationState::Resolved,
            "dropped send must remain unresolved/Unknown"
        );
        assert_eq!(
            store
                .model_child_budget_usage(task.task_id)?
                .reserved_tokens,
            512,
            "K5: Unknown/in-flight step must keep full max_tokens reservation"
        );
        native.close_and_join(0).await;
        run.abort();
        let _ = run.await;
    }

    // Part B: ProviderTerminal response without usage retains full reservation.
    {
        let (_dir, store, agent) = fixture();
        store.start_subject_dispatcher()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _wire) = read_wire(&listener).await;
            reply_calls_with_usage(&mut socket, "Done without usage.", &[], None).await;
        });
        let (broker, handle) = Broker::with_local_provider(
            LocalModelProvider::new(endpoint, "subject-model".into()),
            1,
        )?;
        let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
        let native = service(
            &store,
            handle.clone(),
            subject.head.software_generation.clone(),
        );
        let _publication = publish_service(&mut subject, &native);
        commit_output(
            &store,
            &mut subject,
            1,
            &[],
            &format!(
                "[delegate] {}",
                serde_json::json!({
                    "goal": "Answer without usage field.",
                    "system_prompt": "Answer concisely.",
                    "model": "no-usage-child",
                    "max_tokens": 256,
                    "budget": {"max_total_tokens": 512, "max_steps": 2, "max_tool_calls": 0},
                })
            ),
        )
        .await;
        let task = store
            .native_task_candidates_after(None, 8)?
            .pop()
            .context("child task")?
            .1;
        let run = tokio::spawn(broker.run());
        drive_until(
            &native,
            || store.native_task_result(task.task_id).unwrap().is_some(),
            || "no-usage child pending".into(),
        )
        .await;
        server.await?;
        let payload = store
            .native_task_result(task.task_id)?
            .context("result")?
            .result
            .context("payload")?;
        assert_eq!(payload["termination"], "completed");
        assert_eq!(
            payload["reserved_tokens"], 256,
            "missing provider usage must retain full step reservation"
        );
        assert_eq!(
            store
                .model_child_budget_usage(task.task_id)?
                .reserved_tokens,
            256
        );
        native.close_and_join(0).await;
        run.abort();
        let _ = run.await;
    }
    Ok(())
}

/// Continuing a child with `continue_task_id` inherits its frozen `tools` when
/// `tools` is omitted (`None`), and narrows to text-only when `tools: []` is
/// passed explicitly.
#[tokio::test]
async fn continue_task_id_inherits_omitted_tools_and_respects_explicit_empty_tools()
-> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::operation::{AttemptDispatchStage, EffectStatus, OperationRecord};

    struct PingTool {
        store: Arc<Store>,
        plugin_id: EntityId,
    }
    #[async_trait::async_trait]
    impl NativeTaskHandler for PingTool {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "fixture.ping".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "native-child/1".into(),
                authority_refs: vec!["fixture.ping/1".into()],
                prompt_section: Some("Ping tool.".into()),
            })
        }
        async fn execute(
            &self,
            invocation: NativeTaskInvocation,
        ) -> anyhow::Result<OperationRecord> {
            let input_ref = self
                .store
                .cas
                .seal_object(
                    &serde_json::to_vec(&invocation.input)?,
                    "application/json",
                    "test",
                    "ping-in",
                    1,
                )?
                .object;
            let result_ref = self
                .store
                .cas
                .seal_object(
                    br#"{"pong":true}"#,
                    "application/json",
                    "test",
                    "ping-out",
                    1,
                )?
                .object;
            let version = shenko_types::object::VersionRef {
                artifact: shenko_types::object::ArtifactRef {
                    digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    locator: "builtin:fixture-ping".into(),
                },
                symbol: "fixture.ping".into(),
                schema: shenko_types::object::SchemaRef {
                    name: "fixture-ping".into(),
                    major: 1,
                    digest: shenko_kernel::native_artifact::native_schema_digest("fixture-ping", 1),
                },
            };
            let zero = shenko_types::commit::CommitRef::new(
                EntityId::nil(),
                shenko_types::ids::LedgerSeq::ZERO,
            );
            let mut op = OperationRecord {
                record_schema_version: 1,
                operation_id: invocation.operation_id,
                record_revision: shenko_types::ids::RecordRevision(0),
                task_id: invocation.task.task_id,
                logical_key: "fixture-ping".into(),
                operation_name: "fixture.ping".into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: input_ref.clone(),
                input_digest: input_ref.digest.clone(),
                contract_ref: shenko_types::operation::OperationContractRef {
                    plugin_id: self.plugin_id,
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    contract_digest: shenko_types::object::Digest::blake3(b"fixture.ping"),
                    receipt_reader_ref: version.clone(),
                },
                resource_bindings_ref: input_ref.clone(),
                authority_ref: invocation.authority.clone(),
                acceptance_predicate_ref: input_ref.clone(),
                retry_contract_ref: input_ref.clone(),
                checkpoint_scope_ref: None,
                state: OperationState::InFlight,
                outcome: None,
                outcome_conflict: false,
                effect_status: EffectStatus::Unknown,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: zero,
                evidence_through: None,
            };
            let mut att = shenko_types::operation::AttemptRecord {
                record_schema_version: 1,
                attempt_id: EntityId::new(),
                operation_id: op.operation_id,
                attempt_no: 1,
                invocation_id: invocation.task_invocation.invocation_id,
                worker_id: invocation.task_invocation.worker_id,
                node_id: invocation.task_invocation.node_id,
                epoch: invocation.task_invocation.epoch,
                implementation_ref: version.clone(),
                dispatch_stage: AttemptDispatchStage::Armed,
                armed_commit: zero,
                provider_handle: None,
                provider_idempotency: None,
                transport_ref: None,
                started_at: None,
                last_observed_at: None,
                final_receipt_id: None,
            };
            self.store
                .arm_external_operation(&invocation.task_invocation, &mut op, &mut att)?;
            let ev = shenko_types::evidence::EvidenceReceipt {
                record_schema_version: 1,
                receipt_id: EntityId::new(),
                operation_id: Some(op.operation_id),
                attempt_id: Some(att.attempt_id),
                source_id: "fixture.ping".into(),
                source_instance_id: "test".into(),
                source_event_key: Some(format!("ping:{}", op.operation_id)),
                producer_epoch: Some(invocation.task_invocation.epoch.0),
                producer_schema_version: Some("1".into()),
                raw_ref: result_ref.clone(),
                decoder_ref: Some(version),
                decode_status: shenko_types::evidence::DecodeStatus::Decoded,
                observation_level: None,
                normalized_ref: Some(result_ref),
                observed_at: Some(chrono::Utc::now()),
                received_commit: op.prepared_commit,
            };
            self.store.record_external_evidence(
                op.operation_id,
                att.attempt_id,
                ev,
                Some(OperationOutcome::Succeeded),
                EffectStatus::Complete,
            )
        }
        async fn reconcile(&self, _: &TaskRecord, id: EntityId) -> anyhow::Result<OperationRecord> {
            self.store.external_operation(id)
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let ping_provider_name = tool_name("fixture.ping");
    let ping_for_server = ping_provider_name.clone();
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        // 1. Original child asks a question.
        let (mut s0, w0) = read_wire(&listener).await;
        wires_tx.send(w0)?;
        reply_calls(
            &mut s0,
            "",
            &[("ask".into(), serde_json::json!({"question": "Proceed?"}))],
        )
        .await;
        // 2. Continuation A (tools omitted) calls inherited fixture.ping, then completes.
        let (mut s1, w1) = read_wire(&listener).await;
        wires_tx.send(w1)?;
        reply_calls(&mut s1, "", &[(ping_for_server, serde_json::json!({}))]).await;
        let (mut s2, w2) = read_wire(&listener).await;
        wires_tx.send(w2)?;
        reply_text(&mut s2, "Ping succeeded after inheriting tools.").await;
        // 3. Continuation B (explicit tools: []) gets no fixture.ping and returns plain text.
        let (mut s3, w3) = read_wire(&listener).await;
        wires_tx.send(w3)?;
        reply_text(&mut s3, "Plain text continuation.").await;
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "subject-model".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    native.install(Arc::new(PingTool {
        store: Arc::clone(&store),
        plugin_id: EntityId::new(),
    }))?;
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal": "Ask then ping.",
                "system_prompt": "Use fixture.ping after owner confirms.",
                "model": "inherit-child",
                "max_tokens": 64,
                "budget": {"max_total_tokens": 512, "max_steps": 4, "max_tool_calls": 4},
                "tools": [{"kind": "fixture.ping", "definition_version": 1}],
            })
        ),
    )
    .await;
    let original = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("original task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || {
            store
                .native_task_result(original.task_id)
                .unwrap()
                .is_some()
        },
        || "orig".into(),
    )
    .await;
    let _w0 = wires_rx.recv().await.context("w0")?;

    // Continuation A: `tools` omitted -> must inherit `fixture.ping`.
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal": "Continue and ping.",
                "system_prompt": "Use fixture.ping now.",
                "model": "inherit-child",
                "max_tokens": 64,
                "budget": {"max_total_tokens": 200, "max_steps": 3, "max_tool_calls": 2},
                "continue_task_id": original.task_id,
                "owner_answer": "Yes, go ahead.",
            })
        ),
    )
    .await;
    let cont_a = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("cont_a")?
        .1;
    drive_until(
        &native,
        || store.native_task_result(cont_a.task_id).unwrap().is_some(),
        || "cont_a".into(),
    )
    .await;
    let w1 = wires_rx.recv().await.context("w1")?;
    let _w2 = wires_rx.recv().await.context("w2")?;
    let w1_tools: Vec<&str> = w1["tools"]
        .as_array()
        .context("w1 tools")?
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(|v| v.as_str()))
        .collect();
    assert!(
        w1_tools.contains(&ping_provider_name.as_str()),
        "omitted tools must inherit parent's fixture.ping: {w1_tools:?}"
    );
    let res_a = store
        .native_task_result(cont_a.task_id)?
        .context("res_a")?
        .result
        .context("payload_a")?;
    assert_eq!(res_a["termination"], "completed");
    assert_eq!(res_a["answer"], "Ping succeeded after inheriting tools.");
    assert_eq!(res_a["tool_calls"], 1);

    // Continuation B: explicit `tools: []` -> must narrow to plain text (no fixture.ping).
    commit_output(
        &store,
        &mut subject,
        3,
        &[],
        &format!(
            "[delegate] {}",
            serde_json::json!({
                "goal": "Summarize without tools.",
                "system_prompt": "Answer in plain text only.",
                "model": "inherit-child",
                "max_tokens": 64,
                "budget": {"max_total_tokens": 200, "max_steps": 2, "max_tool_calls": 0},
                "tools": [],
                "continue_task_id": original.task_id,
                "owner_answer": "Just summarize without tools.",
            })
        ),
    )
    .await;
    let cont_b = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("cont_b")?
        .1;
    drive_until(
        &native,
        || store.native_task_result(cont_b.task_id).unwrap().is_some(),
        || "cont_b".into(),
    )
    .await;
    let w3 = wires_rx.recv().await.context("w3")?;
    let w3_tools: Vec<&str> = w3["tools"]
        .as_array()
        .context("w3 tools")?
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(|v| v.as_str()))
        .collect();
    assert!(
        !w3_tools.contains(&ping_provider_name.as_str()),
        "explicit tools: [] must strip parent's fixture.ping: {w3_tools:?}"
    );
    let res_b = store
        .native_task_result(cont_b.task_id)?
        .context("res_b")?
        .result
        .context("payload_b")?;
    assert_eq!(res_b["termination"], "completed");
    assert_eq!(res_b["answer"], "Plain text continuation.");

    server.await??;
    native.close_and_join(0).await;
    run.abort();
    let _ = run.await;
    Ok(())
}


#[tokio::test]
async fn queued_model_child_yields_without_live_worker_on_interactive_input() -> anyhow::Result<()> {
    assert_claimed_but_unregistered_running_model_child_is_yielded().await?;
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation(
            "queued-yield-child",
            "Report only the supplied facts.",
            "Return this finite review.",
            64,
        ),
    )
    .await;
    // Do NOT call native.run_once(): the child is armed/queued in Store without
    // any live worker in NativeChildService::executions.
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("subject admitted a queued model child")?
        .1;
    assert!(store.queued_model_child_ids(0)?.is_empty());
    assert_eq!(store.queued_model_child_ids(8)?, vec![task.task_id]);

    let interactive = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"text": "urgent interactive input"}),
        created_at: chrono::Utc::now(),
        source: "web_ui".into(),
    };
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(
            Some(&native),
            std::slice::from_ref(&interactive),
        )?,
        1,
        "armed/queued model child must yield even before a live worker exists"
    );
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(
            Some(&native),
            std::slice::from_ref(&interactive),
        )?,
        0,
        "second interactive check is idempotent once yield is already requested"
    );
    assert!(store.native_generation_yield_request(task.task_id)?.is_some());
    Ok(())
}

#[tokio::test]
async fn queued_model_child_ids_skips_non_model_and_yielded_backlogs_with_bound() -> anyhow::Result<()> {
    assert_active_model_child_scan_bounds_page_and_advances_cursor().await?;
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);

    // Admit non-model pending tool tasks plus two queued model children without starting workers.
    super::commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "",
        &[
            ("history.query", serde_json::json!({"op": "recent", "limit": 1})),
            ("history.query", serde_json::json!({"op": "recent", "limit": 2})),
        ],
    )
    .await;
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        &delegation("first-queued-child", "Facts A.", "Finish A.", 64),
    )
    .await;
    commit_output(
        &store,
        &mut subject,
        3,
        &[],
        &delegation("second-queued-child", "Facts B.", "Finish B.", 64),
    )
    .await;

    let both = store.queued_model_child_ids(8)?;
    assert_eq!(both.len(), 2, "only pending model.child tasks are returned");
    assert_eq!(store.queued_model_child_ids(1)?, vec![both[0]], "limit caps returned IDs");

    // Mark the first queued child as already yielding; SQL skips it and returns the second within limit=1.
    assert!(store.request_native_generation_yield(both[0], EntityId::new(), "interactive_input")?);
    assert_eq!(
        store.queued_model_child_ids(1)?,
        vec![both[1]],
        "non-model tasks and already-yielded children must not starve eligible queued children"
    );
    Ok(())
}

async fn assert_paused_source_input_is_held_before_yielding_queued_model_child() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(
        &store,
        handle.clone(),
        subject.head.software_generation.clone(),
    );
    let _publication = publish_service(&mut subject, &native);
    let review_after = chrono::Utc::now() + chrono::Duration::minutes(10);
    super::commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "",
        &[(
            "dnd",
            serde_json::json!({
                "state": "off",
                "sources": ["napcat"],
                "reason": "pause napcat while working",
                "review_after": review_after,
            }),
        )],
    )
    .await;
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        &delegation(
            "paused-yield-child",
            "Report only the supplied facts.",
            "Return this finite review.",
            64,
        ),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("subject admitted a queued model child")?
        .1;

    // A message from the paused source is held out of this window and must not yield the child.
    let paused_event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "muted channel chatter"}),
        created_at: chrono::Utc::now(),
        source: "napcat".into(),
    };
    let kept = crate::loop_runner::hold_paused_sources(&mut subject, vec![paused_event])?;
    assert!(kept.is_empty(), "paused source must be held out of the window");
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(Some(&native), &kept)?,
        0
    );
    assert!(store.native_generation_yield_request(task.task_id)?.is_none());

    // An unpaused interactive source enters the window and yields the child.
    let live_event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "direct owner prompt"}),
        created_at: chrono::Utc::now(),
        source: "web_ui".into(),
    };
    let kept = crate::loop_runner::hold_paused_sources(&mut subject, vec![live_event])?;
    assert_eq!(kept.len(), 1);
    assert_eq!(
        crate::loop_runner::yield_model_children_for_interactive_events(Some(&native), &kept)?,
        1
    );
    assert!(store.native_generation_yield_request(task.task_id)?.is_some());
    Ok(())
}

#[tokio::test]
async fn inactive_owner_and_conflict_race_are_skipped_by_yield_without_failing_loop() -> anyhow::Result<()> {
    use shenko_types::authority::{
        CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider,
        CommitAuthorityStamp,
    };
    use shenko_types::error::ShenkoError;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct LocalGuard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for LocalGuard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }

    struct RaceOrStorageAuthority {
        stamp: CommitAuthorityStamp,
        store: Arc<Store>,
        cancel_target: EntityId,
        storage_fail: Arc<AtomicBool>,
        raced: AtomicBool,
    }
    impl CommitAuthorityProvider for RaceOrStorageAuthority {
        fn source_id(&self) -> &str { &self.stamp.source_id }
        fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            if self.storage_fail.load(Ordering::Acquire) {
                return Err(ShenkoError::Storage("simulated sqlite io error".into()));
            }
            if admission.conflict_key.contains("generation-yield")
                && !self.raced.swap(true, Ordering::AcqRel)
            {
                let task = self.store.external_task(self.cancel_target)
                    .map_err(|e| ShenkoError::Storage(e.to_string()))?;
                let _ = self.store.park_native_task(
                    self.cancel_target,
                    task.record_revision,
                    "owner_inactive",
                    "owner became inactive during race",
                    false,
                );
                return Err(ShenkoError::conflict("owner revoked before yield grant"));
            }
            Ok(None)
        }
        fn acquire(&self, _grant: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            Ok(Box::new(LocalGuard(self.stamp.clone())))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "{}\n{}\n{}",
            delegation("child-race-1", "Brief.", "Race task 1.", 64),
            delegation("child-race-2", "Brief.", "Race task 2.", 64),
            delegation("child-race-3", "Brief.", "Race task 3.", 64),
        ),
    )
    .await;
    let tasks: Vec<_> = store
        .native_task_candidates_after(None, 8)?
        .into_iter()
        .map(|(_, t)| t)
        .collect();
    assert_eq!(tasks.len(), 3);

    // Parked child must be treated as ineligible and skipped cleanly.
    assert!(store.park_native_task(tasks[1].task_id, tasks[1].record_revision, "paused", "parked for test", true)?);
    assert!(!store.request_native_generation_yield(tasks[1].task_id, EntityId::new(), "interactive")?);

    // Under commit authority, a Conflict when target becomes ineligible during reservation returns Ok(false).
    let storage_fail = Arc::new(AtomicBool::new(false));
    let stamp = CommitAuthorityStamp {
        source_id: "yield-race-test-authority".into(),
        holder_id: EntityId::new(),
        subject_id: agent,
        branch_id: subject.head.branch_id.clone(),
        revision: shenko_types::object::Digest::blake3(b"yield-race-rev-1"),
    };
    store.attach_commit_authority(Arc::new(RaceOrStorageAuthority {
        stamp,
        store: store.clone(),
        cancel_target: tasks[0].task_id,
        storage_fail: storage_fail.clone(),
        raced: AtomicBool::new(false),
    }))?;
    store.activate_runtime_authority(&subject.head)?;
    assert!(
        !store.request_native_generation_yield(tasks[0].task_id, EntityId::new(), "interactive")?,
        "conflict on task becoming ineligible during reservation must return Ok(false)"
    );
    // Verify real Storage errors on an eligible child (tasks[2]) are NOT swallowed.
    storage_fail.store(true, Ordering::Release);
    let err = store
        .request_native_generation_yield(tasks[2].task_id, EntityId::new(), "interactive")
        .err()
        .context("storage failure must propagate")?;
    assert!(err.to_string().contains("simulated sqlite io error"), "{err:#}");
    storage_fail.store(false, Ordering::Release);
    assert!(store.park_native_task(tasks[2].task_id, tasks[2].record_revision, "paused", "parked for clean skip check", true)?);
    assert_eq!(
        native.request_model_child_yield("interactive")?,
        0,
        "inactive/parked children must not crash interactive yield"
    );
    Ok(())
}

async fn assert_claimed_but_unregistered_running_model_child_is_yielded() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("claimed-gap-child", "Brief.", "Claimed before registration.", 64),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("queued model child")?
        .1;

    let implementation = offered_implementation(&native, crate::model_child::MODEL_CHILD_KIND);
    let claimed = store.claim_native_task(task.task_id, implementation, false)?;
    assert!(claimed.is_some(), "claim must transition task to Running");
    assert!(store.external_task(task.task_id)?.is_running());

    assert_eq!(native.request_model_child_yield("interactive")?, 1);
    assert!(store.native_generation_yield_request(task.task_id)?.is_some());
    assert_eq!(native.request_model_child_yield("interactive")?, 0);
    Ok(())
}

async fn assert_active_model_child_scan_bounds_page_and_advances_cursor() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "{}\n{}\n{}",
            delegation("scan-1", "Brief.", "Scan task 1.", 64),
            delegation("scan-2", "Brief.", "Scan task 2.", 64),
            delegation("scan-3", "Brief.", "Scan task 3.", 64),
        ),
    )
    .await;

    let (page1, cursor1) = store.active_model_child_ids_after(None, 2)?;
    assert_eq!(page1.len(), 2, "page 1 bounded to limit=2");
    let c1 = cursor1.as_ref().context("full page must return continuation cursor")?;

    let (page2, cursor2) = store.active_model_child_ids_after(Some((c1.0.as_str(), c1.1)), 2)?;
    assert_eq!(page2.len(), 1, "page 2 returns remaining child");
    assert!(cursor2.is_none(), "short final page wraps cursor to None");
    assert!(!page1.contains(&page2[0]));

    assert_eq!(native.request_model_child_yield("interactive")?, 3);
    assert_eq!(native.request_model_child_yield("interactive")?, 0);
    Ok(())
}

#[tokio::test]
async fn cancel_task_on_yielded_pending_child_arms_durable_abort_fence() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:9".into(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("yield-then-cancel", "Brief.", "Yielded then cancelled while pending.", 64),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("queued model child")?
        .1;

    assert_eq!(native.request_model_child_yield("interactive")?, 1);
    assert!(store.native_generation_yield_request(task.task_id)?.is_some());
    assert!(store.external_task(task.task_id)?.abort_request.is_none());

    let cancellation = native.cancel_task(task.task_id, "owner explicitly cancelled")?;
    assert_eq!(cancellation.cancelled, vec![task.task_id]);
    assert!(
        store.external_task(task.task_id)?.abort_request.is_some(),
        "explicit cancel_task on yielded Pending child must arm durable abort_request"
    );
    Ok(())
}

#[tokio::test]
async fn answered_continuation_yielding_before_step_zero_preserves_answer_and_budget() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for (text, calls) in [
            ("", vec![("ask".to_owned(), serde_json::json!({"question":"要观察哪个数据集？"}))]),
            ("数据集 alpha 的最终结论", vec![]),
        ] {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            reply_calls(&mut socket, text, &calls).await;
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("answer-keep-child", "只报告观察事实。", "观察一次实验并交回结论。", 64),
    )
    .await;
    let t1 = store.native_task_candidates_after(None, 8)?.pop().context("t1")?.1;
    let run = tokio::spawn(broker.run());
    drive_until(&native, || store.native_task_result(t1.task_id).unwrap().is_some(), || "t1".into()).await;
    let _w1 = wires_rx.recv().await.context("t1 wire")?;
    let t1_res = store.native_task_result(t1.task_id)?.context("t1 result")?;
    assert_eq!(t1_res.result.as_ref().unwrap()["termination"], "needs_decision");
    assert_eq!(t1_res.result.as_ref().unwrap()["continuation"]["owner_answer_required"], true);

    let t2_args = serde_json::json!({
        "goal": "观察一次实验并交回结论。",
        "system_prompt": "只报告观察事实。",
        "model": "answer-keep-child",
        "max_tokens": 64,
        "budget": {"max_total_tokens": 505, "max_steps": 4, "max_tool_calls": 4},
        "continue_task_id": t1.task_id,
        "owner_answer": "数据集是 alpha。",
    });
    commit_output(&store, &mut subject, 2, &[], &format!("[delegate] {t2_args}")).await;
    let t2 = store.native_task_candidates_after(None, 8)?.pop().context("t2")?.1;
    assert_eq!(native.request_model_child_yield("interactive before step 0")?, 1);
    drive_until(&native, || store.native_task_result(t2.task_id).unwrap().is_some(), || "t2".into()).await;
    assert!(wires_rx.try_recv().is_err(), "yielded T2 must not send any provider generation");

    let t2_res = store.native_task_result(t2.task_id)?.context("t2 result")?;
    assert!(matches!(t2_res.outcome, TaskOutcome::Cancelled));
    let t2_payload = t2_res.result.as_ref().context("t2 payload")?;
    assert_eq!(t2_payload["steps"], 1, "T2 inherits T1 step count without executing any new step");
    assert_eq!(t2_payload["continuation"]["owner_answer_required"], false);
    assert_eq!(t2_payload["pending_owner_answers"], serde_json::json!(["数据集是 alpha。"]));
    assert_eq!(t2_payload["continuation"]["remaining_total_tokens"], serde_json::json!(505));

    let t3_args = serde_json::json!({
        "goal": "观察一次实验并交回结论。",
        "system_prompt": "只报告观察事实。",
        "model": "answer-keep-child",
        "max_tokens": 64,
        "budget": {"max_total_tokens": 505, "max_steps": 4, "max_tool_calls": 4},
        "continue_task_id": t2.task_id,
    });
    commit_output(&store, &mut subject, 3, &[], &format!("[delegate] {t3_args}")).await;
    let t3 = store.native_task_candidates_after(None, 8)?.pop().context("t3")?.1;
    drive_until(&native, || store.native_task_result(t3.task_id).unwrap().is_some(), || "t3".into()).await;
    let w3 = wires_rx.recv().await.context("t3 wire")?;
    let w3_str = serde_json::to_string(&w3)?;
    assert!(
        w3_str.contains("数据集是 alpha。"),
        "T3 must preserve T2 unconsumed owner_answer in its prompt: {w3_str}"
    );
    let t3_res = store.native_task_result(t3.task_id)?.context("t3 result")?;
    assert!(matches!(t3_res.outcome, TaskOutcome::Succeeded));
    assert_eq!(store.model_child_budget_usage(t1.task_id)?.reserved_tokens, 512);
    assert_eq!(store.model_child_budget_usage(t2.task_id)?.reserved_tokens, 505);

    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    drop(handle);
    run.abort();
    let _ = run.await;
    server.await?;
    Ok(())
}

#[tokio::test]
async fn real_subject_loop_holds_paused_source_without_yielding_then_yields_on_live_input() -> anyhow::Result<()> {
    assert_paused_source_input_is_held_before_yielding_queued_model_child().await?;
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    let review_after = chrono::Utc::now() + chrono::Duration::minutes(10);
    super::commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "",
        &[(
            "dnd",
            serde_json::json!({
                "state": "off",
                "sources": ["napcat"],
                "reason": "mute napcat during background work",
                "review_after": review_after,
            }),
        )],
    )
    .await;
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        &delegation("loop-yield-child", "Brief.", "Background task.", 64),
    )
    .await;
    let child = store.native_task_candidates_after(None, 8)?.pop().context("child")?.1;

    // 1. Enqueue a paused napcat message BEFORE starting the real loop so step 3
    //    deterministically drains it, holds it out via hold_paused_sources, and does NOT yield.
    let inbox_tx = subject.inbox.sender();
    inbox_tx.send(InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "muted napcat message 1"}),
        created_at: chrono::Utc::now(),
        source: "napcat".into(),
    }).await?;

    let store_for_server = store.clone();
    let child_id = child.task_id;
    let inbox_for_server = inbox_tx.clone();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        // Step 3 (paused-only batch): child must NOT be yielded and muted text must stay held.
        let (mut sock1, wire1) = read_wire(&listener).await;
        let yielded_1 = store_for_server.native_generation_yield_request(child_id)?.is_some();
        let wire1_str = serde_json::to_string(&wire1)?;

        // Enqueue a mixed batch (paused napcat + live web_ui) BEFORE releasing step 3,
        // so step 4 deterministically drains both, holds napcat, and yields child BEFORE gen 2.
        inbox_for_server.send(InboxEvent {
            event_id: EntityId::new(),
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"v": 1, "text": "muted napcat message 2"}),
            created_at: chrono::Utc::now(),
            source: "napcat".into(),
        }).await?;
        inbox_for_server.send(InboxEvent {
            event_id: EntityId::new(),
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"v": 1, "text": "urgent live owner prompt"}),
            created_at: chrono::Utc::now(),
            source: "web_ui".into(),
        }).await?;
        reply(&mut sock1, "subject-model").await;

        // Step 4 (mixed batch): child MUST already be yielded before step 4 generation begins.
        let (mut sock2, wire2) = read_wire(&listener).await;
        let yielded_2 = store_for_server.native_generation_yield_request(child_id)?.is_some();
        let wire2_str = serde_json::to_string(&wire2)?;
        reply(&mut sock2, "subject-model").await;

        let _ = done_tx.send((yielded_1, wire1_str, yielded_2, wire2_str));
        Ok::<_, anyhow::Error>(())
    });

    let broker_run = tokio::spawn(broker.run());
    let cancel = tokio_util::sync::CancellationToken::new();
    let loop_task = tokio::spawn(crate::loop_runner::run_subject_loop(subject, cancel.clone()));

    let (yielded_1, wire1_str, yielded_2, wire2_str) = tokio::time::timeout(Duration::from_secs(15), done_rx)
        .await
        .context("real subject loop did not reach both generations")??;
    assert!(!yielded_1, "paused-only napcat batch must NOT yield queued model child");
    assert!(!wire1_str.contains("muted napcat message 1"), "paused napcat must stay held out of step 3");
    assert!(yielded_2, "mixed paused+live batch must yield queued model child BEFORE step 4 generation");
    assert!(wire2_str.contains("urgent live owner prompt"), "live web_ui message must enter step 4");
    assert!(!wire2_str.contains("muted napcat message 2"), "paused napcat in mixed batch must stay held");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), loop_task).await;
    broker_run.abort();
    let _ = broker_run.await;
    server.await??;
    Ok(())
}

#[tokio::test]
async fn reasoning_truncation_at_max_tokens_emits_structured_diagnostic() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut socket, _wire) = read_wire(&listener).await;
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "Step-by-step analysis that filled the entire single-step token budget before emitting any visible reply or tool call."
                },
                "finish_reason": "length"
            }],
            "usage": {
                "prompt_tokens": 24,
                "completion_tokens": 64
            }
        })
        .to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("thinking-child", "Analyze carefully.", "Return structured report.", 64),
    )
    .await;
    let task = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .context("child task")?
        .1;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.native_task_result(task.task_id).is_ok_and(|r| r.is_some()),
        || task.task_id.to_string(),
    )
    .await;

    let result = store.native_task_result(task.task_id)?.context("settled result")?;
    match &result.outcome {
        TaskOutcome::Failed { reason } => {
            assert!(
                reason.contains("reasoning_truncated_at_max_tokens")
                    && reason.contains("cap 64")
                    && !reason.contains("<redacted>"),
                "failed outcome reason should carry unredacted structured truncation diagnosis: {reason}"
            );
        }
        other => anyhow::bail!("expected Failed outcome for truncated thinking step, got {other:?}"),
    }
    let payload = result.result.as_ref().context("result payload")?;
    assert_eq!(payload["termination"], "generation_failed");
    assert_eq!(
        payload["failure_diagnostic"]["reason"],
        "reasoning_truncated_at_max_tokens"
    );
    assert_eq!(payload["failure_diagnostic"]["max_tokens"], 64);
    assert_eq!(payload["failure_diagnostic"]["output_tokens"], 64);
    assert_eq!(payload["failure_diagnostic"]["stop_reason"], "length");
    assert_eq!(payload["failure_diagnostic"]["text_bytes"], 0);
    assert!(
        payload["failure_diagnostic"]["reasoning_bytes"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "expected positive reasoning_bytes: {payload}"
    );
    assert!(
        payload["failure_diagnostic"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("max_tokens")),
        "expected actionable hint mentioning max_tokens: {payload}"
    );

    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    run.abort();
    let _ = run.await;
    drop(handle);
    server.await?;
    Ok(())
}
