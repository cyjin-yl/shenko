//! Async recorded native writes shared by capability growth and plugin learning.

use anyhow::Result;
use shenko_kernel::task::NativeTaskInvocation;
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::object::ObjectRef;
use shenko_types::operation::{OperationOutcome, OperationRecord};
use std::future::Future;

use crate::research_task::{operation_parts, record_outcome, seal};

pub(crate) struct RecordedAsync<'a, T> {
    pub store: &'a Store,
    pub invocation: &'a NativeTaskInvocation,
    pub contract: &'a [u8],
    pub plugin_id: EntityId,
    pub operation_name: &'a str,
    pub symbol: &'a str,
    pub schema_name: &'a str,
    pub capability_level: &'a str,
    pub frozen: &'a T,
}

pub(crate) async fn run_recorded_async<T, F, Fut>(
    request: RecordedAsync<'_, T>,
    write: F,
) -> Result<OperationRecord>
where
    T: serde::Serialize,
    F: FnOnce(&T) -> Fut,
    Fut: Future<Output = Result<(serde_json::Value, OperationOutcome)>>,
{
    let RecordedAsync {
        store,
        invocation,
        contract,
        plugin_id,
        operation_name,
        symbol,
        schema_name,
        capability_level,
        frozen,
    } = request;
    let input_ref: ObjectRef = seal(store, frozen, &format!("{operation_name}-frozen-input"))?;
    let (mut operation, mut attempt) = operation_parts(
        store,
        invocation,
        contract,
        plugin_id,
        operation_name,
        symbol,
        schema_name,
        capability_level,
        input_ref,
    )?;
    if let Some(existing) =
        store.arm_external_operation(&invocation.task_invocation, &mut operation, &mut attempt)?
    {
        return Ok(existing);
    }
    let (result, outcome) = match write(frozen).await {
        Ok(result) => result,
        Err(error) => (
            serde_json::json!({
                "schema_version": 1,
                "status": "failed",
                "error": format!("{error:#}"),
            }),
            OperationOutcome::Failed,
        ),
    };
    record_outcome(
        store,
        &operation,
        &attempt,
        operation_name,
        &result,
        outcome,
        shenko_types::operation::EffectStatus::Complete,
    )
}
