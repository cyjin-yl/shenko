use anyhow::{Context, Result, ensure};
use shenko_node::{
    ComponentCandidate, ComponentCertificate, ComponentObservation, ComponentProposal, Identity,
    MemberChangeRequest, ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome,
    ModelUsabilitySource, Node, Request,
};
use shenko_types::{ids::EntityId, object::Digest};

fn publish(leader: &Node, peers: &mut [Node]) -> Result<()> {
    let configuration = leader
        .member_configuration()?
        .context("configuration missing")?;
    let entries = leader.control_log()?;
    for peer in peers {
        peer.adopt_member_configuration(&configuration, &entries)?;
    }
    Ok(())
}

fn persist(leader: &mut Node, peers: &mut [Node]) -> Result<()> {
    let request = leader
        .pending_control_replication()?
        .context("pending control missing")?;
    for peer in peers {
        let id = peer.local_node_id()?.context("peer missing")?;
        let acknowledgement =
            leader.replicate_control_to(id, &request, &mut |request| peer.handle(request))?;
        ensure!(
            acknowledgement.accepted,
            "acceptor refused: {}",
            acknowledgement.reason
        );
        leader.record_control_acknowledgement(&request, &acknowledgement)?;
    }
    ensure!(
        leader.commit_prepared_control(&request)?.committed,
        "control did not commit"
    );
    Ok(())
}

fn elect(leader: &mut Node, peers: &mut [Node]) -> Result<()> {
    let campaign = leader.campaign()?;
    for peer in peers.iter_mut() {
        let response = peer.handle_vote_request(&campaign.request)?;
        leader.record_vote_response(&campaign.request, &response)?;
    }
    if !leader.tally(campaign.term)?.elected {
        persist(leader, peers)?;
    }
    ensure!(leader.tally(campaign.term)?.elected, "election missing");
    publish(leader, peers)
}

fn proposal(a: &Node, b: &Node, c: &Node, coordinator: EntityId) -> Result<ComponentProposal> {
    let mut observations = vec![
        a.component_presence()?,
        b.component_presence()?,
        c.component_presence()?,
    ];
    observations.sort_by_key(|observation| observation.node_id);
    let members = observations
        .iter()
        .map(|observation| observation.node_id)
        .collect::<Vec<_>>();
    let decision_id = EntityId::new();
    Ok(ComponentProposal {
        decision_id,
        branch_id: EntityId::derived(
            "availability-component-branch-v1",
            decision_id.to_string().as_bytes(),
        ),
        coordinator,
        observations: observations
            .into_iter()
            .map(|mut presence| {
                presence.committed = None;
                let reachable = if presence.node_id == coordinator {
                    members.clone()
                } else {
                    let mut neighbours = vec![presence.node_id, coordinator];
                    neighbours.sort();
                    neighbours
                };
                ComponentObservation {
                    presence,
                    reachable,
                    complete: true,
                }
            })
            .collect(),
    })
}

fn observed(node: &Node, proposal: &ComponentProposal) -> Result<ComponentObservation> {
    let presence = node.component_presence()?;
    let reachable = proposal
        .observations
        .iter()
        .find(|observation| observation.presence.node_id == presence.node_id)
        .context("fixture observation missing")?
        .reachable
        .clone();
    Ok(ComponentObservation {
        presence,
        reachable,
        complete: true,
    })
}

#[test]
fn minority_agreement_survives_reopen_and_supersession_fences_original_branch() -> Result<()> {
    let now = chrono::Utc::now();
    let profile = Digest::blake3(b"binding-specific eligibility fixture");
    let runtime = EntityId::new();
    let evidence = ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"retained fixture capability observation"),
        source: ModelUsabilitySource::CapabilityProbe,
        observed_at: now,
        valid_until: now + chrono::Duration::minutes(5),
    };
    let mut health = ModelEligibility::default();
    assert!(health.candidate_at(runtime, &profile, None, now).is_none());
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    health.observe(profile.clone(), ModelUsabilityOutcome::Unknown, evidence.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now).is_some());
    health.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, evidence.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now).is_some());
    health.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, evidence.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now).is_none());
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now).is_none());
    assert!(health.candidate_at(runtime, &profile, None, now + chrono::Duration::seconds(31)).is_some());
    assert!(health.candidate_at(runtime, &profile, None, evidence.valid_until).is_none());
    // The metadata endpoint may stay healthy while generation is forbidden.
    // Persist/restore preserves that distinction across runtime recreation.
    let mut generation = evidence.clone();
    generation.source = ModelUsabilitySource::Inference { request_id: EntityId::new() };
    generation.observed_at = now + chrono::Duration::seconds(1);
    let mut newer_metadata = evidence.clone();
    newer_metadata.observed_at = now + chrono::Duration::seconds(2);
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, newer_metadata.clone())?;
    health.observe(profile.clone(), ModelUsabilityOutcome::BindingRejected, generation.clone())?;
    health = serde_json::from_slice(&serde_json::to_vec(&health)?)?;
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, newer_metadata)?;
    assert!(health.candidate_at(runtime, &profile, None, now + chrono::Duration::seconds(31)).is_none(),
        "a later GET must not mask the earlier generation refusal's delayed callback");
    let mut unknown_generation = generation.clone();
    unknown_generation.observed_at = now + chrono::Duration::seconds(3);
    health.observe(profile.clone(), ModelUsabilityOutcome::Unknown, unknown_generation)?;
    assert!(health.candidate_at(runtime, &profile, None, now + chrono::Duration::seconds(31)).is_none());
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, generation.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now + chrono::Duration::seconds(31)).is_some());
    health.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, generation.clone())?;
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    health.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, generation.clone())?;
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, now + chrono::Duration::seconds(31)).is_none(),
        "cooldown alone does not invent a new observation");
    let recovery_at = now + chrono::Duration::seconds(31);
    let mut recovery_probe = evidence.clone();
    recovery_probe.observed_at = recovery_at;
    recovery_probe.valid_until = recovery_at + chrono::Duration::minutes(15);
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, recovery_probe.clone())?;
    let provisional = health.candidate_at(runtime, &profile, None, recovery_at).expect("finite half-open recovery");
    let proof = provisional.usability.unwrap();
    assert!(matches!(proof.source, ModelUsabilitySource::CapabilityProbe));
    assert_eq!(proof.valid_until, recovery_at + chrono::Duration::minutes(5));
    health = serde_json::from_slice(&serde_json::to_vec(&health)?)?;
    recovery_probe.observed_at = recovery_at + chrono::Duration::seconds(1);
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, recovery_probe.clone())?;
    assert_eq!(health.candidate_at(runtime, &profile, None, recovery_probe.observed_at).unwrap()
        .usability.unwrap().valid_until, proof.valid_until, "metadata cannot extend the recovery window");
    assert!(health.candidate_at(runtime, &profile, None, proof.valid_until).is_none());
    recovery_probe.observed_at = proof.valid_until + chrono::Duration::seconds(1);
    recovery_probe.valid_until = recovery_probe.observed_at + chrono::Duration::minutes(15);
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, recovery_probe.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, recovery_probe.observed_at).is_none());
    recovery_probe.observed_at = proof.valid_until + chrono::Duration::seconds(31);
    health.observe(profile.clone(), ModelUsabilityOutcome::Available, recovery_probe.clone())?;
    assert!(health.candidate_at(runtime, &profile, None, recovery_probe.observed_at).is_some());
    generation.observed_at = recovery_probe.observed_at;
    generation.valid_until = recovery_probe.valid_until;
    health.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, generation)?;
    assert!(health.candidate_at(runtime, &profile, None, recovery_probe.observed_at).is_none(),
        "a real new failure closes half-open immediately");
    // A clock put back leaves every remembered time in the future. The next
    // observation still counts, and what failed before is not forgotten.
    let mut put_back = ModelEligibility::default();
    let mut ahead = evidence.clone();
    ahead.observed_at = now + chrono::Duration::days(3);
    ahead.valid_until = ahead.observed_at + chrono::Duration::minutes(15);
    put_back.observe(profile.clone(), ModelUsabilityOutcome::Available, ahead)?;
    assert!(put_back.candidate_at(runtime, &profile, None, now).is_none());
    put_back.observe(profile.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    assert!(put_back.candidate_at(runtime, &profile, None, now).is_some());
    let rebound = Digest::blake3(b"changed exact provider/credential revision");
    health.observe(rebound.clone(), ModelUsabilityOutcome::Available, evidence.clone())?;
    assert!(health.candidate_at(runtime, &rebound, None, now).is_some());
    let root = tempfile::tempdir()?;
    let identity = Identity {
        agent_id: EntityId::new(),
        branch_id: EntityId::new(),
        origin_proof: Digest::blake3(b"component shared origin"),
    };
    let mut nodes = Vec::new();
    for index in 0..7 {
        let mut node = Node::open(&root.path().join(index.to_string()))?;
        node.handle(Request::Initialize {
            node_id: EntityId::new(),
            identity: Some(identity.clone()),
        })?;
        nodes.push(node);
    }
    // Build the actual seven-member configuration through both Joint and Final
    // persistence quorums. No direct SQL fixture fabricates global membership.
    let (leader, peers) = nodes.split_first_mut().context("leader missing")?;
    leader.ensure_member_configuration()?;
    elect(leader, &mut [])?;
    publish(leader, peers)?;
    let joint = leader.propose_member_change(MemberChangeRequest {
        operation_id: EntityId::new(),
        expected_revision: 1,
        add: peers
            .iter()
            .map(|peer| peer.local_node_id()?.context("member missing"))
            .collect::<Result<Vec<_>>>()?,
        remove: vec![],
        reason: "seven-node durable component fixture".into(),
    })?;
    for peer in peers.iter_mut() {
        let response = peer.handle_vote_request(&joint.request)?;
        leader.record_vote_response(&joint.request, &response)?;
    }
    leader.tally_member_change(&joint.proposal)?;
    persist(leader, peers)?;
    leader.tally_member_change(&joint.proposal)?;
    publish(leader, peers)?;
    elect(leader, peers)?;
    let final_round = leader.propose_final_member_change(&joint.proposal)?;
    for peer in peers.iter_mut() {
        let response = peer.handle_vote_request(&final_round.request)?;
        leader.record_vote_response(&final_round.request, &response)?;
    }
    leader.tally_member_change(&final_round.proposal)?;
    persist(leader, peers)?;
    leader.tally_member_change(&final_round.proposal)?;
    publish(leader, peers)?;
    for (index, node) in nodes.iter_mut().enumerate() {
        node.campaign()?; // No votes/acceptances: none has a new global fence.
        let runtime_id = EntityId::new();
        node.advertise_component_runtime(
            runtime_id,
            (index != 2).then_some(ComponentCandidate {
                runtime_id,
                profile_digest: Digest::blake3(b"configured fixture model, not inference evidence"),
                preference: None,
                usability: Some(evidence.clone()),
            }),
        )?;
    }
    let a_id = nodes[0].local_node_id()?.context("a missing")?;
    let b_id = nodes[1].local_node_id()?.context("b missing")?;
    let coordinator = a_id.min(b_id);
    let (a, remaining) = nodes.split_first_mut().context("a missing")?;
    let (b, remaining) = remaining.split_first_mut().context("b missing")?;
    let c = &mut remaining[0]; // A model-free resident still participates in agreement.
    a.open_availability_branch(
        identity.branch_id,
        Some(identity.agent_id),
        "previous isolated episode",
    )?;
    let first = proposal(a, b, c, coordinator)?;
    first.validate()?;
    assert_eq!(
        first
            .observations
            .iter()
            .filter(|observation| observation.reachable.len() == 2)
            .count(),
        2,
        "the two followers cannot directly contact each other"
    );
    let mut omitted = first.clone();
    omitted.observations[0].reachable.pop();
    assert!(
        omitted.validate().is_err(),
        "a reachable peer cannot be omitted"
    );
    let mut open_view = first.clone();
    open_view.observations[0].reachable.push(EntityId::new());
    open_view.observations[0].reachable.sort();
    assert!(
        open_view.validate().is_err(),
        "a newly observed outside member prevents a closed agreement"
    );
    let mut unreachable_coordinator = first.clone();
    let preferred_leaf = if coordinator == a_id { b_id } else { a_id };
    unreachable_coordinator.coordinator = preferred_leaf;
    unreachable_coordinator
        .observations
        .iter_mut()
        .find(|observation| observation.presence.node_id == preferred_leaf)
        .context("fixture candidate missing")?
        .presence
        .candidate
        .as_mut()
        .context("fixture candidate missing")?
        .preference = Some(shenko_node::ComponentPreference {
        rank: 1,
        model_evidence: Digest::blake3(
            b"supplied fixture preference; not measured model readiness",
        ),
    });
    assert!(
        unreachable_coordinator.validate().is_err(),
        "a preferred leaf cannot silently delegate coordinator authority to the hub"
    );
    let a_observed = observed(a, &first)?;
    let a_ack = a.prepare_component(&first, &a_observed)?;
    let old_guard = Node::open(&root.path().join("0"))?.reserve_authority()?;
    assert!(
        !old_guard.snapshot().is_current_availability(),
        "acknowledgement fences prior singleton branch before reply"
    );
    drop(old_guard);
    let partial = ComponentCertificate {
        proposal: Box::new(first.clone()),
        acknowledgements: vec![a_ack.clone()],
    };
    assert!(
        a.commit_component(&partial).is_err(),
        "partial component agreement is not authority"
    );
    let b_observed = observed(b, &first)?;
    let b_ack = b.prepare_component(&first, &b_observed)?;
    let two_of_three = ComponentCertificate {
        proposal: Box::new(first.clone()),
        acknowledgements: vec![a_ack.clone(), b_ack.clone()],
    };
    assert!(
        a.commit_component(&two_of_three).is_err(),
        "both candidates still need the model-free follower's acknowledgement"
    );
    let c_ack = c.prepare_component(&first, &observed(c, &first)?)?;
    let mut acknowledgements = vec![a_ack, b_ack, c_ack];
    acknowledgements.sort_by_key(|ack| ack.node_id);
    let certificate = ComponentCertificate {
        proposal: Box::new(first.clone()),
        acknowledgements,
    };
    a.commit_component(&certificate)?;
    b.commit_component(&certificate)?;
    c.commit_component(&certificate)?;
    drop(nodes);

    let mut a = Node::open(&root.path().join("0"))?;
    let mut b = Node::open(&root.path().join("1"))?;
    let mut c = Node::open(&root.path().join("2"))?;
    assert_eq!(a.component_presence()?.committed, Some(certificate.clone()));
    assert_eq!(c.component_presence()?.committed, Some(certificate.clone()));
    assert_eq!(
        b.commit_component(&certificate)?,
        certificate,
        "lost commit reply is an exact replay"
    );
    let (coordinator_node, follower_node) = if coordinator == a_id {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };
    coordinator_node.open_availability_branch(
        first.branch_id,
        Some(identity.agent_id),
        "agreed component",
    )?;
    assert!(
        follower_node
            .open_availability_branch(
                first.branch_id,
                Some(identity.agent_id),
                "cannot impersonate coordinator"
            )
            .is_err()
    );
    assert!(
        c.open_availability_branch(
            first.branch_id,
            Some(identity.agent_id),
            "model-free follower cannot admit work"
        )
        .is_err()
    );
    let historical = coordinator_node.branches()?;
    assert!(
        historical
            .iter()
            .any(|branch| branch.branch_id == first.branch_id && !branch.global_quorum)
    );

    // Another accepted view supersedes the first; replaying its old complete
    // certificate cannot regain authority after either participant restarts.
    let second = proposal(&a, &b, &c, coordinator)?;
    let next_a = a.prepare_component(&second, &observed(&a, &second)?)?;
    assert!(a.commit_component(&certificate).is_err());
    let next_b = b.prepare_component(&second, &observed(&b, &second)?)?;
    let next_c = c.prepare_component(&second, &observed(&c, &second)?)?;
    let mut acknowledgements = vec![next_a, next_b, next_c];
    acknowledgements.sort_by_key(|ack| ack.node_id);
    let next = ComponentCertificate {
        proposal: Box::new(second),
        acknowledgements,
    };
    a.commit_component(&next)?;
    b.commit_component(&next)?;
    c.commit_component(&next)?;
    assert!(
        a.fencing_token()?.is_none()
            && b.fencing_token()?.is_none()
            && c.fencing_token()?.is_none(),
        "component never creates a global fence"
    );
    let coordinator_node = if coordinator == a_id { &mut a } else { &mut b };
    coordinator_node.relinquish_component_if_current(
        &next,
        "original prepared transition cannot materialize on this branch",
    )?;
    assert!(coordinator_node.component_presence()?.committed.is_none());
    assert!(coordinator_node.commit_component(&next).is_err());
    let retirement = coordinator_node.handle(Request::Status {
        operation_id: Some(EntityId::derived(
            "component-retirement-v1",
            format!("{}:{coordinator}", next.proposal.decision_id).as_bytes(),
        )),
    })?;
    assert_eq!(
        retirement["operation"]["certificate"],
        serde_json::to_value(&next)?
    );
    let third = proposal(&a, &b, &c, coordinator)?;
    let mut acknowledgements = vec![
        a.prepare_component(&third, &observed(&a, &third)?)?,
        b.prepare_component(&third, &observed(&b, &third)?)?,
        c.prepare_component(&third, &observed(&c, &third)?)?,
    ];
    acknowledgements.sort_by_key(|ack| ack.node_id);
    let renewed = ComponentCertificate {
        proposal: Box::new(third),
        acknowledgements,
    };
    a.commit_component(&renewed)?;
    b.commit_component(&renewed)?;
    c.commit_component(&renewed)?;
    a.campaign()?;
    assert!(
        a.component_presence()?.committed.is_none(),
        "new global term invalidates old component selection"
    );
    assert!(a.commit_component(&renewed).is_err());
    let retained = a.handle(Request::Status {
        operation_id: Some(EntityId::derived(
            "component-commit-v1",
            format!("{}:{a_id}", first.decision_id).as_bytes(),
        )),
    })?;
    assert_eq!(
        retained["operation"],
        serde_json::to_value(&certificate)?,
        "superseded selection keeps its original full agreement evidence"
    );
    let historical = if coordinator == a_id {
        a.branches()?
    } else {
        b.branches()?
    };
    assert!(
        historical
            .iter()
            .any(|branch| branch.branch_id == first.branch_id && !branch.global_quorum),
        "superseded branch experience remains retained"
    );
    let old_runtime = a
        .component_presence()?
        .runtime_id
        .context("observed runtime missing")?;
    let replacement_runtime = EntityId::new();
    let observed = a.advertise_component_runtime(replacement_runtime, None)?;
    let deadline = observed + shenko_node::COMPONENT_RENEWAL_WINDOW;
    assert!(!a.is_sole_voter()?, "other voters may select a successor");
    let superseded = a
        .refresh_component_runtime(old_runtime, None, deadline, |_| ())
        .err()
        .context("superseded renewal accepted")?;
    assert!(
        !shenko_node::node_contention(&superseded),
        "supersession stops its runtime"
    );
    // Another local connection holding the Node file past the busy timeout
    // is retryable contention, not a refused observation.
    let holder = rusqlite::Connection::open(root.path().join("0").join("node.sqlite3"))?;
    holder.execute_batch("BEGIN EXCLUSIVE")?;
    let busy = a
        .refresh_component_runtime(replacement_runtime, None, deadline, |_| ())
        .err()
        .context("renewal wrote through a held Node file")?;
    assert!(shenko_node::node_contention(&busy), "{busy:#}");
    holder.execute_batch("ROLLBACK")?;
    a.refresh_component_runtime(replacement_runtime, None, deadline, |_| ())?;
    assert_eq!(
        a.component_presence()?.runtime_id,
        Some(replacement_runtime)
    );
    assert!(
        a.component_presence()?.candidate.is_none(),
        "process presence is not model readiness"
    );
    Ok(())
}

#[test]
fn recovery_probe_rollback_compat_clock_put_back_and_backoff_invariants() -> Result<()> {
    use shenko_node::RecoveryProbeSchedule;

    // Exact pre-PR schema-version-1 layout with `deny_unknown_fields`: rolling
    // back to an older binary must deserialize every persisted snapshot.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyModelEligibility {
        profile_digest: Option<Digest>,
        evidence: Option<ModelUsabilityEvidence>,
        last_observed_at: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        last_capability_at: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        last_generation_at: Option<chrono::DateTime<chrono::Utc>>,
        capability_failures: u32,
        generation_failures: u32,
        generation_blocked: bool,
        #[serde(default)]
        half_open_until: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        next_recovery_probe_after: Option<chrono::DateTime<chrono::Utc>>,
        retry_after: Option<chrono::DateTime<chrono::Utc>>,
    }

    let t0 = chrono::DateTime::parse_from_rfc3339("2027-01-01T12:00:00Z")?
        .with_timezone(&chrono::Utc);
    let profile = Digest::blake3(b"recovery-probe-invariants-fixture");
    let cap_ev = |at: chrono::DateTime<chrono::Utc>| ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"cap"),
        source: ModelUsabilitySource::CapabilityProbe,
        observed_at: at,
        valid_until: at + chrono::Duration::minutes(15),
    };
    let gen_ev = |at: chrono::DateTime<chrono::Utc>| ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"gen"),
        source: ModelUsabilitySource::Inference {
            request_id: EntityId::new(),
        },
        observed_at: at,
        valid_until: at + chrono::Duration::minutes(15),
    };

    // 1. Expired evidence -> Unknown probes back off 30s -> 60s -> 120s -> HTTP 503
    // clears evidence with capability_failures=1 but MUST keep RecoveryAt(+120s).
    let mut expired = ModelEligibility::default();
    expired.observe(profile.clone(), ModelUsabilityOutcome::Available, cap_ev(t0))?;
    let t_exp = t0 + chrono::Duration::minutes(15);
    assert_eq!(
        expired.recovery_probe_schedule_at(t_exp),
        RecoveryProbeSchedule::RecoveryAt(t_exp)
    );
    expired.observe(profile.clone(), ModelUsabilityOutcome::Unknown, cap_ev(t_exp))?;
    let t_30 = t_exp + chrono::Duration::seconds(30);
    assert_eq!(
        expired.recovery_probe_schedule_at(t_exp),
        RecoveryProbeSchedule::RecoveryAt(t_30)
    );
    expired.observe(profile.clone(), ModelUsabilityOutcome::Unknown, cap_ev(t_30))?;
    let t_90 = t_30 + chrono::Duration::seconds(60);
    assert_eq!(
        expired.recovery_probe_schedule_at(t_30),
        RecoveryProbeSchedule::RecoveryAt(t_90)
    );
    expired.observe(profile.clone(), ModelUsabilityOutcome::Unknown, cap_ev(t_90))?;
    let t_210 = t_90 + chrono::Duration::seconds(120);
    assert_eq!(
        expired.recovery_probe_schedule_at(t_90),
        RecoveryProbeSchedule::RecoveryAt(t_210)
    );
    // HTTP 503 at t_210 sets capability_failures=1 and evidence=None; schedule must stay RecoveryAt(t_210 + 120s).
    expired.observe(
        profile.clone(),
        ModelUsabilityOutcome::Unavailable,
        cap_ev(t_210),
    )?;
    let t_330 = t_210 + chrono::Duration::seconds(120);
    assert_eq!(
        expired.recovery_probe_schedule_at(t_210),
        RecoveryProbeSchedule::RecoveryAt(t_330),
        "expired evidence hitting first 503 must preserve 120s recovery backoff instead of dropping to Routine"
    );

    // 2. Rollback compatibility: persisted JSON must contain zero new/unknown fields
    // and deserialize directly into the pre-PR `deny_unknown_fields` layout.
    let json_bytes = serde_json::to_vec(&expired)?;
    let json_val: serde_json::Value = serde_json::from_slice(&json_bytes)?;
    assert!(
        json_val.get("recovery_probe_failures").is_none(),
        "schema-version-1 JSON must not serialize recovery_probe_failures: {json_val}"
    );
    let legacy: LegacyModelEligibility = serde_json::from_slice(&json_bytes)?;
    assert_eq!(legacy.profile_digest, Some(profile.clone()));
    assert!(legacy.evidence.is_none());
    assert!(legacy.last_observed_at.is_some());
    assert!(legacy.last_capability_at.is_some());
    assert!(legacy.last_generation_at.is_none());
    assert_eq!(legacy.capability_failures, 1);
    assert_eq!(legacy.generation_failures, 0);
    assert!(!legacy.generation_blocked);
    assert!(legacy.half_open_until.is_none());
    assert_eq!(legacy.next_recovery_probe_after, Some(t_330));
    assert_eq!(legacy.retry_after, Some(t_330));

    // 3. Late in-flight generation Unavailable while already withdrawn at 120s backoff
    // must NOT shorten next_recovery_probe_after / retry_after or reset backoff step.
    let mut gen_backed_off = ModelEligibility::default();
    gen_backed_off.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, gen_ev(t0))?;
    gen_backed_off.observe(profile.clone(), ModelUsabilityOutcome::Unavailable, gen_ev(t0))?;
    gen_backed_off.observe(
        profile.clone(),
        ModelUsabilityOutcome::Unknown,
        cap_ev(t0 + chrono::Duration::seconds(30)),
    )?;
    gen_backed_off.observe(
        profile.clone(),
        ModelUsabilityOutcome::Unknown,
        cap_ev(t0 + chrono::Duration::seconds(90)),
    )?;
    let established_due = t0 + chrono::Duration::seconds(210);
    assert_eq!(
        gen_backed_off.recovery_probe_schedule_at(t0 + chrono::Duration::seconds(90)),
        RecoveryProbeSchedule::RecoveryAt(established_due)
    );
    // Late in-flight generation 503 arrives at T+95 (T+95+30 = T+125 < T+210).
    let t_late = t0 + chrono::Duration::seconds(95);
    gen_backed_off.observe(
        profile.clone(),
        ModelUsabilityOutcome::Unavailable,
        gen_ev(t_late),
    )?;
    assert_eq!(
        gen_backed_off.recovery_probe_schedule_at(t_late),
        RecoveryProbeSchedule::RecoveryAt(established_due),
        "late in-flight generation failure must not shorten established 120s backoff"
    );
    // Next due recovery probe failure at T+210 must still back off by 120s (not reset to 60s).
    gen_backed_off.observe(
        profile.clone(),
        ModelUsabilityOutcome::Unknown,
        cap_ev(established_due),
    )?;
    assert_eq!(
        gen_backed_off.recovery_probe_schedule_at(established_due),
        RecoveryProbeSchedule::RecoveryAt(established_due + chrono::Duration::seconds(120))
    );

    // 4. Large clock put-back (> 5 min, e.g., 3 days) invalidates stale future deadlines
    // in `recovery_probe_schedule_at` so neither startup nor monitor sleeps for days.
    let past_now = t0 - chrono::Duration::days(3);
    assert_eq!(
        gen_backed_off.recovery_probe_schedule_at(past_now),
        RecoveryProbeSchedule::RecoveryAt(past_now)
    );

    Ok(())
}
