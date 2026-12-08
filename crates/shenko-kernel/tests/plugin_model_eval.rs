use std::path::PathBuf;

use shenko_kernel::plugin_model_eval::evaluate_plugin_model;
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
use shenko_types::plugin_runtime::{
    PluginModelCaseObservation, PluginModelExpectation, PluginModelRubric,
};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/evaluation/plugin-model")
}

fn load_rubric() -> PluginModelRubric {
    serde_json::from_slice(&std::fs::read(root().join("memory-query-v1.json")).unwrap()).unwrap()
}

fn implementation() -> VersionedRef {
    let digest = Digest::blake3(b"memory-query-v1-test-implementation");
    VersionedRef {
        artifact: ArtifactRef {
            digest: digest.clone(),
            locator: "native:memory.query".into(),
        },
        symbol: "memory.query.execute".into(),
        schema: SchemaRef {
            name: "native-task/memory.query".into(),
            major: 1,
            digest,
        },
    }
}

fn evidence(case_id: &str) -> ObjectRef {
    let digest = Digest::blake3(case_id.as_bytes());
    ObjectRef {
        digest: digest.clone(),
        bytes: 1,
        media_type: "application/json".into(),
        store_namespace: "plugin-model-evaluation".into(),
        locator: format!("evidence:{case_id}"),
        codec: SchemaRef {
            name: "plugin-model-observation-v1".into(),
            major: 1,
            digest,
        },
    }
}

fn observations(rubric: &PluginModelRubric) -> Vec<PluginModelCaseObservation> {
    rubric.cases.iter().map(|case| PluginModelCaseObservation {
        case_id: case.case_id.clone(),
        selected_capability_id: match &case.expectation {
            PluginModelExpectation::Use { capability_id } => Some(capability_id.clone()),
            PluginModelExpectation::Avoid => None,
        },
        schema_valid: true,
        end_to_end_success: true,
        retries: 0,
        model_calls: 1,
        prefill_tokens: 100,
        latency_ms: 200,
        resource_cost_micros: Some(1),
        evidence_ref: evidence(&case.case_id),
    }).collect()
}

#[test]
fn complete_natural_task_receipts_compute_all_required_metrics() {
    let rubric = load_rubric();
    let implementation = implementation();
    let observations = observations(&rubric);
    let evaluation = evaluate_plugin_model(&rubric, &implementation, &observations).unwrap();
    assert!(evaluation.passed);
    assert_eq!(evaluation.discover_recall_bps, 10_000);
    assert_eq!(evaluation.misuse_bps, 0);
    assert_eq!(evaluation.schema_valid_bps, 10_000);
    assert_eq!(evaluation.end_to_end_bps, 10_000);
    assert_eq!(evaluation.total_model_calls, rubric.cases.len() as u64);
    assert_eq!(evaluation.total_prefill_tokens, rubric.cases.len() as u64 * 100);
    assert_eq!(evaluation.total_resource_cost_micros, Some(rubric.cases.len() as u64));
    assert_eq!(evaluation.implementation, implementation);
}

#[test]
fn misuse_missing_receipts_and_empty_evidence_cannot_pass() {
    let rubric = load_rubric();
    let implementation = implementation();
    let mut observed = observations(&rubric);
    let avoid = observed.iter_mut().find(|item| item.selected_capability_id.is_none()).unwrap();
    avoid.selected_capability_id = Some("native.memory.query".into());
    let evaluation = evaluate_plugin_model(&rubric, &implementation, &observed).unwrap();
    assert!(!evaluation.passed);
    assert!(evaluation.misuse_bps > 0);

    let mut incomplete = observations(&rubric);
    incomplete.pop();
    assert!(evaluate_plugin_model(&rubric, &implementation, &incomplete).is_err());

    let mut no_evidence = observations(&rubric);
    no_evidence[0].evidence_ref.bytes = 0;
    assert!(evaluate_plugin_model(&rubric, &implementation, &no_evidence).is_err());
}

#[test]
fn rubric_requires_both_locales_and_the_named_edge_classes() {
    let mut rubric = load_rubric();
    rubric.cases.retain(|case| case.locale == shenko_types::plugin_runtime::PluginModelLocale::Zh);
    assert!(evaluate_plugin_model(&rubric, &implementation(), &[]).is_err());

    let mut rubric = load_rubric();
    rubric.cases.iter_mut().for_each(|case| case.near_miss = false);
    assert!(evaluate_plugin_model(&rubric, &implementation(), &[]).is_err());
}
