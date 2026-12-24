use super::*;
use serde::Deserialize;
use shenko_awareness_core::CognitionCatalog;
use shenko_broker::{broker::Broker, local_provider::LocalModelProvider};
use shenko_exec_host::{CommittedTrialOutput, PreparedSandbox, SandboxRuntime,
    UnresolvedSandboxObservation, run_prepared_sandbox};
use shenko_types::operation::{EffectStatus, OperationState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct ProtocolRuntime {
    node: Arc<Mutex<Node>>,
}

impl SandboxRuntime for ProtocolRuntime {
    fn install(
        &self,
        supervisor: &Supervisor,
        sandbox: &PreparedSandbox,
        catalog: &Arc<CognitionCatalog>,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        async move {
            supervisor.spawn(McpPlugin,
                AdapterHost::new(supervisor, Arc::clone(sandbox.store()), Arc::clone(&self.node))).await?;
            let reader: Arc<dyn NativeTaskHandler> = Arc::new(shenko_exec_host::CognitionReadHandler::new(
                Arc::clone(sandbox.store()), Arc::clone(catalog)));
            supervisor.spawn(NativeTaskHandlerPlugin, reader).await?;
            let native = supervisor.context().try_service::<NativeChildService>()?;
            ensure!(native.has_handler("compat.mcp.request", 1), "initial MCP runtime was not published");
            Ok(())
        }
    }

    /// The execution-only MCP definition is reachable only through a finite
    /// child, so this sandbox installs the production model-child handler on
    /// its own caller-owned broker — exactly what the real installation does.
    async fn install_broker_capabilities(
        &self,
        supervisor: &Supervisor,
        sandbox: &PreparedSandbox,
        broker: &shenko_broker::broker::BrokerHandle,
    ) -> Result<()> {
        let child: Arc<dyn NativeTaskHandler> = Arc::new(shenko_subject::ModelChildHandler::new(
            Arc::clone(sandbox.store()), broker.clone(), supervisor.context().clone())?);
        supervisor.spawn(NativeTaskHandlerPlugin, child).await?;
        let native = supervisor.context().try_service::<NativeChildService>()?;
        ensure!(native.has_handler("model.child", 1), "finite child handler was not published");
        Ok(())
    }

    fn accept_result(&self, store: &Store, definition: &NativeTaskDefinition, result: &TaskResult) -> Result<()> {
        // A finite child reports what it observed; its own outcome is not a
        // protocol observation of this scenario.
        if result.outcome == TaskOutcome::Succeeded || definition.kind == "model.child" { return Ok(()); }
        ensure!(definition.kind == "compat.mcp.request" && definition.definition_version == 1
            && matches!(result.outcome, TaskOutcome::Failed { .. }), "nonprotocol failure is not a scenario observation");
        let receipt = store.external_evidence(result.receipt_id)?;
        let value = result.result.as_ref().context("failed MCP result has no sealed observation")?;
        let source = ObjectRef::deserialize(&value["source_receipt"])?;
        ensure!(receipt.operation_id == Some(result.operation_id) && receipt.raw_ref == source,
            "failed MCP result lost its original E1");
        Ok(())
    }

    fn accept_unresolved(&self, definition: &NativeTaskDefinition,
        observation: UnresolvedSandboxObservation<'_>) -> Result<()> {
        ensure!(matches!(definition.kind.as_str(), "compat.mcp.request" | "model.child")
            && definition.definition_version == 1, "unrecognized unresolved provider: {}", definition.kind);
        if definition.kind == "model.child" {
            // The child's own run stayed unresolved; its sealed evidence is the
            // fact this scenario observes.
            return Ok(());
        }
        let normalized = observation.normalized.context("unknown MCP observation has no normalized original")?;
        let source = ObjectRef::deserialize(&normalized["source_receipt"])?;
        ensure!(source == observation.receipt.raw_ref, "unknown normalized result points at another E1");
        Ok(())
    }

    fn capture(&self, sandbox: &PreparedSandbox, step: &SubjectStep,
        _output: &CommittedTrialOutput) -> impl std::future::Future<Output = Result<Option<ObjectRef>>> + Send {
        async move {
            Ok(Some(shenko_compat::recorded::seal(sandbox.store(), &json!({
                "step_id":step.step_id,"commit_ref":step.commit_ref,
                "observed_requests":effects(sandbox.installation())?,
            }), "sandbox-native-facts")?))
        }
    }
}

async fn request(socket: &mut tokio::net::TcpStream) -> Result<Value> {
    let mut bytes = Vec::new();
    let (start, length) = loop {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await?;
        ensure!(count > 0, "provider fixture closed before headers");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let length = std::str::from_utf8(&bytes[..end])?.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>())
            }).context("provider fixture has no body length")??;
            break (end + 4, length);
        }
        ensure!(bytes.len() <= 64 * 1024, "provider headers exceed bound");
    };
    ensure!(length <= 512 * 1024, "provider body exceeds bound");
    while bytes.len() < start + length {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await?;
        ensure!(count > 0, "provider fixture closed before body");
        bytes.extend_from_slice(&chunk[..count]);
    }
    Ok(serde_json::from_slice(&bytes[start..start + length])?)
}

#[tokio::test]
async fn failed_mcp_t2_reaches_a_committed_continuation() -> Result<()> {
    continuation(false, false, false).await
}

#[tokio::test]
async fn unknown_mcp_e1_reaches_a_committed_continuation_without_t2() -> Result<()> {
    continuation(true, false, false).await
}

#[tokio::test]
async fn deferred_unknown_e1_is_reselected_and_consumed_without_settlement() -> Result<()> {
    continuation(true, true, false).await
}

#[tokio::test]
async fn a_joined_subject_failure_retires_its_owned_sandbox() -> Result<()> {
    continuation(false, false, true).await
}

async fn continuation(unknown: bool, defer_first: bool, provider_rejected: bool) -> Result<()> {
    let base = std::env::var_os("SHENKO_COMPAT_EVIDENCE_ROOT").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/compat-native-fixtures"));
    let prepared = PreparedSandbox::fresh("protocol-subject", &base)?;
    let root = prepared.installation().to_owned();
    let store = Arc::clone(prepared.store());
    let agent = prepared.agent_id();
    std::fs::write(root.join("server.py"), SERVER)?;
    let node = Arc::new(Mutex::new(Node::open(&root.join("node"))?));
    let profile = McpConnection {
        description: "owned subject protocol observation fixture".into(),
        provenance_refs: vec!["synthetic:subject-observation@1".into()],
        connection: ConnectionSpec::Stdio {
            program: "/usr/bin/python3".into(),
            args: vec!["-I".into(), root.join("server.py").display().to_string(), root.display().to_string()],
            cwd: Some(root.clone()), env_refs: BTreeMap::new(),
        },
    };
    let export = profile.export("mcp.subject-observation", true)?;
    let unit = UnitRef { unit_id: export.root_unit_id.clone(),
        revision: export.root_revision.clone().context("revision")?,
        artifact_digest: export.root_artifact_digest.clone().context("digest")? };
    {
        let mut node = node.lock();
        let package_root = root.join("units").display().to_string();
        node.handle_unit_request(UnitRequest::Import {
            export: plugin_export(UNIT_ID, true)?, package_root: package_root.clone(), enable: Some(true),
        })?;
        node.handle_unit_request(UnitRequest::Import { export, package_root, enable: Some(true) })?;
    }
    let catalog = Arc::new(CognitionCatalog::new(Arc::clone(&node)));
    let name = if unknown { "drop_after_effect" } else { "reported_error" };
    let delegate_input = json!({
        "unit":unit,"request":{"method":"tools/call","params":{"name":name,"arguments":{}}},"timeout_secs":5,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let observed_store = Arc::clone(&store);
    let observed_root = root.clone();
    let server = tokio::spawn(async move {
        let mut delegated = false;
        let mut child_tool_called = false;
        let mut deferred = false;
        let mut rejections = 0;
        loop {
            let (mut socket, _) = listener.accept().await?;
            let request = request(&mut socket).await?;
            if provider_rejected {
                rejections += 1;
                std::fs::write(observed_root.join(format!("provider-rejection-{rejections}.json")),
                    serde_json::to_vec_pretty(&request)?)?;
                let body = br#"{"error":{"message":"synthetic invalid request","type":"invalid_request_error"}}"#;
                socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
                socket.write_all(body).await?;
                continue;
            }
            if request["model"].as_str() == Some("mcp-child") {
                let messages = request["messages"].as_array().context("child provider messages missing")?;
                let system = messages.iter()
                    .filter(|message| message["role"] == "system")
                    .filter_map(|message| message["content"].as_str())
                    .collect::<Vec<_>>().join("\n");
                let name = shenko_types::tool::provider_tool_name("task", "compat.mcp.request", 1);
                ensure!(request["tools"].as_array().is_some_and(|tools| tools.iter()
                        .any(|tool| tool["function"]["name"] == name.as_str())),
                    "the finite child was not offered the registered MCP tool");
                ensure!(!system.contains("[delegate:compat.mcp.request:1]"),
                    "the finite child received a direct-delegation address");
                let content = "The MCP tool returned its actual observation.";
                let (message, finish_reason) = if child_tool_called
                    || messages.iter().any(|message| message["role"] == "tool")
                {
                    (json!({"content":content}), "stop")
                } else {
                    child_tool_called = true;
                    (json!({"content":null,"tool_calls":[{"id":"call_0","type":"function",
                        "function":{"name":name,"arguments":delegate_input.to_string()}}]}), "tool_calls")
                };
                std::fs::write(observed_root.join("advertised-child-tool.json"),
                    serde_json::to_vec_pretty(&json!({
                        "provider_request":request,"output":message.clone(),
                    }))?)?;
                let body = serde_json::to_vec(&json!({
                    "choices":[{"message":message,"finish_reason":finish_reason}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1},
                }))?;
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
                socket.write_all(&body).await?;
                continue;
            }
            let observed = effects(&observed_root)?;
            let arrival = if let Some(effect) = observed.first() {
                let task_id: EntityId = serde_json::from_value(effect["task_id"].clone())?;
                if unknown {
                    let operation_id: EntityId = serde_json::from_value(effect["operation_id"].clone())?;
                    observed_store.external_operation_attempt(operation_id)?.final_receipt_id
                } else {
                    observed_store.native_task_result(task_id)?.map(|result| result.result_id)
                }
            } else { None };
            let identity = arrival.map(|id| id.to_string());
            let (_, step) = observed_store.load_subject(agent)?;
            let input = step.input_plan_ref.as_ref().map(|reference| -> Result<Value> {
                Ok(serde_json::from_slice(&observed_store.cas.read_object(&reference.digest)?)?)
            }).transpose()?;
            let events = input.as_ref()
                .and_then(|input| input["events"].as_array())
                .cloned()
                .unwrap_or_default();
            // Every event about the delegated work — the finite child itself
            // or a tool subtask it owns — carries that task's id in its
            // payload. An unknown tool effect therefore reaches the subject
            // as the subtask's E1 observation even though the child itself can
            // never complete while that effect stays unresolved.
            let delegated_identity = events.iter().find_map(|event| {
                let task_id: EntityId = event["payload"]["task_id"].as_str()?.parse().ok()?;
                let task = observed_store.get_task(task_id).ok()??;
                if task.kind == "subject_root" { return None; }
                event["event_id"].as_str().map(str::to_owned)
            });
            {
                use std::io::Write as _;
                let mut seen = std::fs::OpenOptions::new()
                    .create(true).append(true)
                    .open(observed_root.join("observed-events.jsonl"))?;
                for event in &events {
                    let Some(task_id) = event["payload"]["task_id"].as_str() else { continue };
                    let Ok(task_id) = task_id.parse::<EntityId>() else { continue };
                    let Some(task) = observed_store.get_task(task_id).ok().flatten() else { continue };
                    if task.kind == "subject_root" { continue; }
                    writeln!(seen, "{}", json!({
                        "event_id": event["event_id"], "task_id": task_id, "kind": task.kind,
                    }))?;
                }
            }
            // The delegated work drives this continuation in every scenario;
            // everything staged is disposed in the same step, so no event can
            // stall the loop.
            let selected = delegated_identity.is_some();
            let dispose = |event_id: &str, disposition: &str, reason: Option<&str>| -> Value {
                let mut arguments = json!({"event_id": event_id, "disposition": disposition});
                if let Some(reason) = reason {
                    arguments["reason"] = json!(reason);
                }
                json!({"id": format!("dispose-{event_id}"), "type": "function", "function": {
                    "name": "dispose", "arguments": arguments.to_string()}})
            };
            let acks = |events: &[Value]| -> Vec<Value> {
                events
                    .iter()
                    .filter_map(|event| event["event_id"].as_str())
                    .map(|event_id| dispose(event_id, "acknowledged", None))
                    .collect()
            };
            let (content, calls): (String, Vec<Value>) = if selected && defer_first && !deferred {
                let deferred_event = identity.clone()
                    .or_else(|| delegated_identity.clone())
                    .context("selected step has no event identity")?;
                std::fs::write(observed_root.join("deferred-event.json"), serde_json::to_vec_pretty(&json!({
                    "step_id":step.step_id,"step_no":step.step_no,"input_plan_ref":step.input_plan_ref,
                    "event_id":deferred_event,
                }))?)?;
                deferred = true;
                let mut calls = acks(&events.iter()
                    .filter(|event| event["event_id"].as_str() != Some(deferred_event.as_str()))
                    .cloned()
                    .collect::<Vec<_>>());
                calls.push(dispose(
                    &deferred_event,
                    "deferred",
                    Some("Observe this input on the next step"),
                ));
                ("Deferring this selected observation for one step.".to_owned(), calls)
            } else if selected {
                ("original protocol observation reached this continuation".to_owned(), acks(&events))
            } else if !delegated {
                let system = request["messages"].as_array().context("provider messages missing")?
                    .iter().filter(|message| message["role"] == "system")
                    .filter_map(|message| message["content"].as_str())
                    .collect::<Vec<_>>().join("\n");
                ensure!(!system.contains("[delegate:compat.mcp.request:1]"),
                    "the subject was directly advertised an execution-only native definition");
                let delegation = json!({
                    "goal":"Perform the requested MCP protocol operation and report its actual observation.",
                    "system_prompt":"Use the granted compat.mcp.request tool once. Preserve failed or unknown outcomes; do not infer success.",
                    "model":"mcp-child","max_tokens":128,
                    "budget":{"max_total_tokens":512,"max_steps":3,"max_tool_calls":1},
                    "tools":[{"kind":"compat.mcp.request","definition_version":1}],
                });
                // The model child is the one offered task tool whose input is
                // the authored child contract.
                let model_child = request["tools"].as_array()
                    .and_then(|tools| tools.iter().find_map(|tool| {
                        let name = tool["function"]["name"].as_str()?;
                        let properties = tool["function"]["parameters"]["properties"].as_object()?;
                        (name.starts_with("task_")
                            && ["goal", "system_prompt", "model", "max_tokens"]
                                .iter().all(|key| properties.contains_key(*key)))
                            .then(|| name.to_owned())
                    }))
                    .context("the model child tool is offered")?;
                let mut calls = acks(&events);
                calls.push(json!({"id": "delegate-model-child", "type": "function", "function": {
                    "name": model_child, "arguments": delegation.to_string()}}));
                std::fs::write(observed_root.join("advertised-model-child.json"), serde_json::to_vec_pretty(&json!({
                    "provider_request":request,"output":{"content":"","tool_calls":calls.clone()},
                }))?)?;
                delegated = true;
                (String::new(), calls)
            } else {
                ("intervening thought while the finite child runs".to_owned(), acks(&events))
            };
            let body = serde_json::to_vec(&json!({
                "choices":[{"message":{"content":content,"tool_calls":calls},
                    "finish_reason": if calls.is_empty() {"stop"} else {"tool_calls"}}],
                "usage":{"prompt_tokens":1,"completion_tokens":1},
            }))?;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
            socket.write_all(&body).await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "protocol-subject-fixture".into()), 1)?;
    let broker_task = tokio::spawn(broker.run());
    let measured = run_prepared_sandbox(prepared, &handle, catalog,
        "Perform the requested protocol operation and report its actual observation.",
        tokio::time::Instant::now() + Duration::from_secs(90), &ProtocolRuntime { node }).await;
    let shutdown = tokio::time::timeout(Duration::from_secs(10), handle.quiesce_for_handoff()).await;
    broker_task.abort();
    let broker_join = broker_task.await;
    server.abort();
    let server_join = server.await;
    ensure!(broker_join.is_err_and(|error| error.is_cancelled()), "provider broker did not join");
    ensure!(matches!(&server_join, Err(error) if error.is_cancelled()), "provider fixture did not join: {server_join:?}");
    let shutdown = shutdown.context("fixture broker drain exceeded deadline")??;
    ensure!(shutdown["local_provider_readers_drained"] == true, "fixture reader did not drain");
    if provider_rejected {
        let error = match measured {
            Err(error) => error,
            Ok(_) => anyhow::bail!("a rejected provider request produced a sandbox decision"),
        };
        ensure!(error.downcast_ref::<shenko_exec_host::SandboxCleanupFailure>().is_none(),
            "a joined subject error was misclassified as an unretired sandbox: {error:#}");
        let (head, step) = store.load_subject(agent)?;
        ensure!(head.committed_step_no == 0 && effects(&root)?.is_empty(),
            "a rejected model request committed an answer or dispatched the operation");
        // The refused input is selected once more, together with the refusal.
        // After that nothing is sent: the route is the same and no new input came.
        let rejected = |number: u8| root.join(format!("provider-rejection-{number}.json"));
        let second = std::fs::read_to_string(rejected(2))?;
        ensure!(second != std::fs::read_to_string(rejected(1))? && second.contains("PROVIDER_REJECTED"),
            "the failed sandbox replayed its original request");
        ensure!(!rejected(3).exists(), "the failed sandbox sent a third request");
        std::fs::write(root.join("receipt.json"), serde_json::to_vec_pretty(&json!({
            "execution_error":format!("{error:#}"),"head":head,"step":step,
            "broker_shutdown":shutdown,"owned_provider_and_broker_joined":true,
            "scope":"Real subject and HTTP provider rejection; the original failed request remains failed while owned runtime retirement completes."
        }))?)?;
        return Ok(());
    }
    if unknown {
        // An unknown effect inside the delegated child keeps that delegation
        // unresolved: the child cannot finalize a T2 while its own subtask has
        // no settled result, so this round is never scored. What the scenario
        // proves is the durable state it leaves behind.
        let error = match measured {
            Err(error) => error,
            Ok(_) => anyhow::bail!("an unresolved delegated effect was scored as complete"),
        };
        ensure!(error.to_string().contains("unresolved delegated tasks"),
            "the sandbox failed for another reason: {error:#}");
        let observed = effects(&root)?;
        ensure!(observed.len() == 1, "the delegated child repeated the original protocol request");
        let task_id: EntityId = serde_json::from_value(observed[0]["task_id"].clone())?;
        let operation_id: EntityId = serde_json::from_value(observed[0]["operation_id"].clone())?;
        ensure!(store.native_task_result(task_id)?.is_none(), "the unknown protocol task was settled");
        let operation = store.external_operation(operation_id)?;
        ensure!(operation.state == OperationState::Reconciling && operation.outcome.is_none()
            && operation.effect_status == EffectStatus::Unknown
            && !store.external_task(task_id)?.is_terminal(),
            "observing the unknown effect resolved the original operation or task");
        let subtask = store.get_task(task_id)?.context("delegated tool subtask missing")?;
        let child_id = subtask.owner.id();
        let child = store.get_task(child_id)?.context("delegated child missing")?;
        ensure!(child.kind == "model.child" && !child.is_terminal()
            && store.native_task_result(child_id)?.is_none(),
            "the delegated child fabricated a completion over an unresolved effect");
        // The subject observed the unknown effect and did not settle it.
        let seen = std::fs::read_to_string(root.join("observed-events.jsonl"))?;
        let observation = seen.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["task_id"].as_str() == Some(task_id.to_string().as_str()))
            .context("the subject never saw the unknown observation")?;
        let event_id: EntityId = observation["event_id"].as_str()
            .context("observation event identity missing")?.parse()?;
        let consumed = store.event_disposition_commit(agent, event_id)?
            .context("the subject's consumption of the unknown observation did not commit")?;
        if defer_first {
            let before: Value = serde_json::from_slice(&std::fs::read(root.join("deferred-event.json"))?)?;
            let (head, _) = store.load_subject(agent)?;
            let deferred_id: EntityId = before["step_id"].as_str()
                .context("deferred step identity missing")?.parse()?;
            let deferred = store.get_step(&head.branch_id, deferred_id)?
                .context("deferred step missing")?;
            let deferred_commit = deferred.commit_ref.context("deferred step has no commit")?;
            ensure!(deferred.step_id == deferred_id && Some(deferred.step_no) == before["step_no"].as_u64()
                && deferred.state == SubjectStepState::Committed && consumed.seq > deferred_commit.seq,
                "the observation was not deferred in an earlier committed step");
            let decision_ref = deferred.decision_ref.context("deferred decision missing")?;
            let decision: StepDecision = serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
            let deferred_event: EntityId = before["event_id"].as_str()
                .context("deferred event missing")?.parse()?;
            ensure!(deferred_event == event_id, "the deferred event is not the unknown observation");
            ensure!(decision.event_dispositions.iter().any(|disposition|
                disposition.event_id == deferred_event && disposition.disposition == Disposition::Deferred),
                "the earlier committed decision did not defer the selected event");
            ensure!(store.external_operation_attempts(operation_id)?.len() == 1
                && store.external_operation_evidence(operation_id)?.len() == 1,
                "the deferred observation repeated the original execution");
        }
        std::fs::write(root.join("receipt.json"), serde_json::to_vec_pretty(&json!({
            "unresolved_delegation": format!("{error:#}"),
            "original_task_id": task_id, "operation_id": operation_id,
            "delegated_child_id": child_id, "observed_event_id": event_id,
            "consumption_commit": consumed, "broker_shutdown": shutdown,
            "scope":"synthetic provider; real subject, MCP stdio, Store and committed input; an unknown effect inside the delegated child stays unresolved, is observed and never settled or scored; no model efficacy",
        }))?)?;
        eprintln!("protocol subject fixture: {}", root.display());
        return Ok(());
    }
    let result = measured?;
    ensure!(result.committed.output.text == "original protocol observation reached this continuation",
        "selected a decision before protocol observation consumption");
    let facts_ref = result.facts_ref.context("independent facts missing")?;
    let facts: Value = serde_json::from_slice(&store.cas.read_object(&facts_ref.digest)?)?;
    let observed = effects(&root)?;
    ensure!(observed.len() == 1 && facts["observed_requests"] == serde_json::to_value(&observed)?,
        "capture did not observe the original request exactly once");
    let task_id: EntityId = serde_json::from_value(observed[0]["task_id"].clone())?;
    // The finite child completion is the subject-visible end of every
    // scenario; the original protocol task keeps its own durable truth.
    let child_result = result.committed.consumed_results.iter()
        .find(|consumed| store.get_task(consumed.task_id).ok().flatten()
            .is_some_and(|task| task.kind == "model.child"));
    let child_observation = result.committed.consumed_observations.iter()
        .find(|observation| store.get_task(observation.task_id).ok().flatten()
            .is_some_and(|task| task.kind == "model.child"));
    if let Some(consumed) = child_result {
        ensure!(store.event_disposition_commit(agent, consumed.result_id)?.is_some(),
            "child T2 lacks committed consumption");
    } else if let Some(observation) = child_observation {
        ensure!(store.event_disposition_commit(agent, observation.receipt_id)?.is_some(),
            "child E1 lacks committed consumption");
    } else {
        anyhow::bail!("the finite child completion was not consumed");
    }
    ensure!(result.committed.consumed_observations.is_empty(), "failed T2 fabricated an unknown event");
    let child = child_result.context("the settled scenario has no finite child result")?;
    ensure!(child.outcome == TaskOutcome::Succeeded,
        "finite child lost the protocol outcome: {:?}", child.outcome);
    let original = store.native_task_result(task_id)?.context("failed protocol task has no T2")?;
    ensure!(matches!(original.outcome, TaskOutcome::Failed { .. }),
        "real business error became success");
    ensure!(original.result.as_ref().context("failed result body missing")?["observation"]["protocol"]["result"]["isError"] == true,
        "original MCP isError was lost");
    if result.committed.consumed_results.iter().any(|consumed| consumed.task_id == task_id) {
        ensure!(store.event_disposition_commit(agent, original.result_id)?.is_some(),
            "failed T2 lacks committed consumption");
    }
    std::fs::write(root.join("receipt.json"), serde_json::to_vec_pretty(&json!({
        "committed":result.committed,"facts_ref":facts_ref,"facts":facts,"broker_shutdown":shutdown,
        "scope":"synthetic provider; real subject, MCP stdio, Store and committed input; no model efficacy",
    }))?)?;
    eprintln!("protocol subject fixture: {}", root.display());
    Ok(())
}
