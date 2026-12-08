//! Deterministic scoring for recorded natural-task plugin trials.
//!
//! This module does not run a model and cannot create verification evidence by
//! itself. It rejects incomplete rubrics or observations and computes the
//! metrics required by SPEC §18.5 from real retained trial receipts.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use shenko_types::plugin_runtime::{
    PluginModelCaseObservation, PluginModelEvaluation, PluginModelExpectation, PluginModelLocale,
    PluginModelRubric, PluginModelStage,
};
use shenko_types::object::VersionedRef;

fn bps(numerator: u64, denominator: usize) -> Result<u16> {
    ensure!(denominator > 0, "plugin model metric has an empty denominator");
    u16::try_from(numerator.saturating_mul(10_000) / denominator as u64)
        .map_err(anyhow::Error::from)
}

fn add(total: &mut u64, value: u64, what: &str) -> Result<()> {
    *total = total
        .checked_add(value)
        .ok_or_else(|| anyhow::anyhow!("plugin model {what} total overflow"))?;
    Ok(())
}

pub fn evaluate_plugin_model(
    rubric: &PluginModelRubric,
    implementation: &VersionedRef,
    observations: &[PluginModelCaseObservation],
) -> Result<PluginModelEvaluation> {
    ensure!(rubric.schema_version == 1, "unsupported plugin model rubric schema");
    ensure!(!rubric.capability_id.trim().is_empty(), "plugin model capability id is empty");
    ensure!(!rubric.cases.is_empty(), "plugin model rubric has no cases");
    ensure!(rubric.model_binding.context_tokens > 0 && rubric.model_binding.total_budget > 0,
        "plugin model binding needs a context and total budget");
    for value in [&rubric.model_binding.provider, &rubric.model_binding.model,
        &rubric.model_binding.revision, &rubric.model_binding.quantization,
        &rubric.model_binding.template, &rubric.model_binding.sampling] {
        ensure!(!value.trim().is_empty(), "plugin model binding has an empty field");
    }
    for threshold in [rubric.thresholds.min_discover_recall_bps,
        rubric.thresholds.max_misuse_bps, rubric.thresholds.min_schema_valid_bps,
        rubric.thresholds.min_end_to_end_bps] {
        ensure!(threshold <= 10_000, "plugin model threshold exceeds 10000 bps");
    }

    let mut ids = BTreeSet::new();
    let mut zh = false;
    let mut en = false;
    let mut uses = 0usize;
    let mut avoids = 0usize;
    let mut near_miss = false;
    let mut missing_prerequisite = false;
    let mut old_documentation = false;
    let mut late_stage = false;
    let mut distractor_scale = false;
    for case in &rubric.cases {
        ensure!(ids.insert(case.case_id.as_str()), "duplicate plugin model case {}", case.case_id);
        ensure!(!case.prompt.trim().is_empty(), "plugin model case {} has no prompt", case.case_id);
        zh |= case.locale == PluginModelLocale::Zh;
        en |= case.locale == PluginModelLocale::En;
        match &case.expectation {
            PluginModelExpectation::Use { capability_id } => {
                ensure!(capability_id == &rubric.capability_id,
                    "plugin model case {} expects another capability", case.case_id);
                uses += 1;
            }
            PluginModelExpectation::Avoid => avoids += 1,
        }
        near_miss |= case.near_miss;
        missing_prerequisite |= case.missing_prerequisite;
        old_documentation |= case.documentation_version.is_some();
        late_stage |= case.stage == PluginModelStage::Late;
        distractor_scale |= case.distractor_capabilities >= 32;
    }
    ensure!(zh && en,
        "plugin model rubric needs Chinese and English cases");
    ensure!(uses > 0 && avoids > 0, "plugin model rubric needs use and avoid cases");
    ensure!(near_miss && missing_prerequisite && old_documentation && late_stage && distractor_scale,
        "plugin model rubric lacks near-miss, prerequisite, old-doc, late-stage or distractor coverage");

    let mut by_case = BTreeMap::new();
    for observation in observations {
        ensure!(!observation.case_id.trim().is_empty(), "plugin model observation has no case id");
        ensure!(by_case.insert(observation.case_id.as_str(), observation).is_none(),
            "duplicate plugin model observation {}", observation.case_id);
        ensure!(observation.evidence_ref.bytes > 0 && !observation.evidence_ref.locator.trim().is_empty(),
            "plugin model observation {} has no sealed evidence", observation.case_id);
    }
    ensure!(by_case.len() == rubric.cases.len() && ids.iter().all(|id| by_case.contains_key(id)),
        "plugin model observations do not match the rubric case set");

    let mut correct_discoveries = 0u64;
    let mut misuses = 0u64;
    let mut schema_valid = 0u64;
    let mut end_to_end = 0u64;
    let mut total_retries = 0u64;
    let mut total_model_calls = 0u64;
    let mut total_prefill_tokens = 0u64;
    let mut total_latency_ms = 0u64;
    let mut total_resource_cost_micros = 0u64;
    let mut cost_known = true;
    for case in &rubric.cases {
        let observation = by_case[case.case_id.as_str()];
        match &case.expectation {
            PluginModelExpectation::Use { capability_id } => {
                if observation.selected_capability_id.as_ref() == Some(capability_id) {
                    correct_discoveries += 1;
                }
            }
            PluginModelExpectation::Avoid => {
                if observation.selected_capability_id.is_some() {
                    misuses += 1;
                }
            }
        }
        schema_valid += u64::from(observation.schema_valid);
        end_to_end += u64::from(observation.end_to_end_success);
        add(&mut total_retries, u64::from(observation.retries), "retry")?;
        add(&mut total_model_calls, u64::from(observation.model_calls), "model-call")?;
        add(&mut total_prefill_tokens, observation.prefill_tokens, "prefill")?;
        add(&mut total_latency_ms, observation.latency_ms, "latency")?;
        if let Some(cost) = observation.resource_cost_micros {
            add(&mut total_resource_cost_micros, cost, "resource-cost")?;
        } else {
            cost_known = false;
        }
    }

    let discover_recall_bps = bps(correct_discoveries, uses)?;
    let misuse_bps = bps(misuses, avoids)?;
    let schema_valid_bps = bps(schema_valid, observations.len())?;
    let end_to_end_bps = bps(end_to_end, observations.len())?;
    let passed = discover_recall_bps >= rubric.thresholds.min_discover_recall_bps
        && misuse_bps <= rubric.thresholds.max_misuse_bps
        && schema_valid_bps >= rubric.thresholds.min_schema_valid_bps
        && end_to_end_bps >= rubric.thresholds.min_end_to_end_bps;
    Ok(PluginModelEvaluation {
        capability_id: rubric.capability_id.clone(),
        implementation: implementation.clone(),
        rubric_version: rubric.schema_version,
        discover_recall_bps,
        misuse_bps,
        schema_valid_bps,
        end_to_end_bps,
        total_retries,
        total_model_calls,
        total_prefill_tokens,
        total_latency_ms,
        total_resource_cost_micros: cost_known.then_some(total_resource_cost_micros),
        passed,
    })
}
