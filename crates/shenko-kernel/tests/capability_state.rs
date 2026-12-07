use shenko_kernel::runtime::{CapabilityRegistration, PluginRuntime, ProviderRegistration};
use shenko_types::agent::AgentCapability;
use shenko_types::ids::EntityId;
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
use shenko_types::plugin_runtime::{CapabilityView, ModelVerification, ProviderHealth};

fn implementation() -> VersionedRef {
    let digest = Digest::blake3(b"capability-state-test");
    VersionedRef {
        artifact: ArtifactRef {
            digest: digest.clone(),
            locator: "test:capability-state".into(),
        },
        symbol: "capability.state.test".into(),
        schema: SchemaRef {
            name: "capability-state-v1".into(),
            major: 1,
            digest,
        },
    }
}

fn evidence(locator: &str, bytes: u64) -> ObjectRef {
    let digest = Digest::blake3(locator.as_bytes());
    ObjectRef {
        digest: digest.clone(),
        bytes,
        media_type: "application/json".into(),
        store_namespace: "test".into(),
        locator: locator.into(),
        codec: SchemaRef {
            name: "model-verification-v1".into(),
            major: 1,
            digest,
        },
    }
}

#[test]
fn legacy_capability_records_keep_installed_and_unverified_defaults() {
    let view: CapabilityView = serde_json::from_value(serde_json::json!({
        "capability_id": "legacy.capability",
        "version": "1",
        "description": "legacy",
        "plugin_id": EntityId::new(),
        "provider_id": null,
        "enabled": true
    })).unwrap();
    assert_eq!(view.model_verification, ModelVerification::Unverified);
    let agent: AgentCapability = serde_json::from_value(serde_json::json!({
        "capability_id": "legacy.capability",
        "version": "1",
        "description": "legacy",
        "plugin_ref": null,
        "enabled": true
    })).unwrap();
    assert_eq!(agent.health, ProviderHealth::Installed);
    assert_eq!(agent.model_verification, ModelVerification::Unverified);
}

#[test]
fn installed_healthy_discoverable_and_model_verified_are_distinct() {
    let runtime = PluginRuntime::new();
    let provider = runtime.register_provider(ProviderRegistration {
        provider_id: "test.capability-state".into(),
        kind: "native.task".into(),
        version: "1".into(),
        plugin_id: EntityId::new(),
        implementation: implementation(),
        description: "state fixture".into(),
        operations: vec![],
        capabilities: vec!["test.capability".into()],
        health: ProviderHealth::Installed,
    }).unwrap();
    let capability = runtime.register_capability(CapabilityRegistration {
        capability_id: "test.capability".into(),
        version: "1".into(),
        description: "state fixture".into(),
        plugin_id: EntityId::new(),
        provider_id: Some("test.capability-state".into()),
        enabled: true,
    }).unwrap();

    let installed = runtime.agent_capabilities();
    assert_eq!(installed[0].health, ProviderHealth::Installed);
    assert_eq!(installed[0].model_verification, ModelVerification::Unverified);
    assert!(installed[0].enabled);

    runtime.set_provider_health(provider.provider_id(), ProviderHealth::Healthy).unwrap();
    let healthy = runtime.agent_capabilities();
    assert_eq!(healthy[0].health, ProviderHealth::Healthy);
    assert_eq!(healthy[0].model_verification, ModelVerification::Unverified);

    assert!(!runtime.set_capability_model_verification(&capability, ModelVerification::Verified {
        evidence_ref: evidence("", 1), rubric_version: 1,
    }));
    assert!(!runtime.set_capability_model_verification(&capability, ModelVerification::Verified {
        evidence_ref: evidence("evidence:empty-rubric", 0), rubric_version: 0,
    }));
    assert!(runtime.set_capability_model_verification(&capability, ModelVerification::Verified {
        evidence_ref: evidence("evidence:natural-task-rubric", 1), rubric_version: 1,
    }));
    assert_eq!(runtime.agent_capabilities()[0].model_verification, ModelVerification::Verified {
        evidence_ref: evidence("evidence:natural-task-rubric", 1), rubric_version: 1,
    });

    let replacement = runtime.register_capability(CapabilityRegistration {
        capability_id: "test.capability".into(),
        version: "2".into(),
        description: "replacement".into(),
        plugin_id: EntityId::new(),
        provider_id: Some("test.capability-state".into()),
        enabled: false,
    }).unwrap();
    assert!(!runtime.set_capability_model_verification(&capability, ModelVerification::Verified {
        evidence_ref: evidence("evidence:stale", 1), rubric_version: 1,
    }));
    let current = runtime.agent_capabilities();
    assert_eq!(current[0].version, "2");
    assert!(!current[0].enabled);
    assert_eq!(current[0].health, ProviderHealth::Healthy);
    assert_eq!(current[0].model_verification, ModelVerification::Unverified);
    assert!(runtime.set_capability_model_verification(&replacement, ModelVerification::Verified {
        evidence_ref: evidence("evidence:replacement", 1), rubric_version: 1,
    }));
}
