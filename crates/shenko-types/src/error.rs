//! 协议错误
//! ProtocolError 携带 code、scope、retry 策略和 details。

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::commit::CommitRef;
use crate::ids::EntityId;

/// 错误 scope
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Call,
    Task,
    Operation,
    Request,
    Activation,
    Writer,
    Seat,
    Inbox,
}

/// 重试策略略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryStrategy {
    SameKey,
    AfterReconcile,
    NewRevision,
    NeverAutomatically,
}

/// 规范协议错误
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: String,
    pub scope: ErrorScope,
    pub retry: RetryStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<CommitRef>,
    pub details: serde_json::Value,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.scope_as_str(), self.code)
    }
}

impl ProtocolError {
    pub fn scope_as_str(&self) -> &'static str {
        match self.scope {
            ErrorScope::Call => "call",
            ErrorScope::Task => "task",
            ErrorScope::Operation => "operation",
            ErrorScope::Request => "request",
            ErrorScope::Activation => "activation",
            ErrorScope::Writer => "writer",
            ErrorScope::Seat => "seat",
            ErrorScope::Inbox => "inbox",
        }
    }

    pub fn new(code: impl Into<String>, scope: ErrorScope, retry: RetryStrategy) -> Self {
        Self {
            code: code.into(),
            scope,
            retry,
            operation_id: None,
            commit_ref: None,
            details: serde_json::Value::Null,
        }
    }

    pub fn with_operation(mut self, id: EntityId) -> Self {
        self.operation_id = Some(id);
        self
    }

    pub fn with_commit(mut self, ref_: CommitRef) -> Self {
        self.commit_ref = Some(ref_);
        self
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = details;
        self
    }
}

impl std::error::Error for ProtocolError {}

/// An input row observed again while preparing a fresh ordered action.
/// This is not a chosen transition's witness or a materialization result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPreparationRecord {
    SubjectHead,
    Task,
    Step,
}

/// 顶层错误类型
#[derive(Debug, thiserror::Error)]
pub enum ShenkoError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("object closure incomplete: missing {missing_count} object(s)")]
    ObjectClosureIncomplete { missing_count: usize },

    #[error("resnapshot required: {reason}")]
    ResnapshotRequired { reason: String },

    /// This writer's owner explicitly requested ordinary runtime shutdown.
    /// Admission was refused; no commit, send or remote termination is implied.
    /// Authority loss and failure-driven cancellation use their original errors.
    #[error("runtime admission closed by shutdown of writer {writer_incarnation}")]
    RuntimeAdmissionClosed { writer_incarnation: EntityId },

    /// 捕获前驱或准备事务时，同一身份与授权下的记录已推进。此时尚未排序，
    /// 已获选动作的应用、恢复和结果未知的写入都不能据此重试。
    #[error("ordered action preparation changed before admission: {record:?} {record_id} for subject {subject_id}, revision {expected_revision} -> {actual_revision}")]
    ControlPreparationChanged {
        subject_id: EntityId,
        record: ControlPreparationRecord,
        record_id: EntityId,
        expected_revision: u64,
        actual_revision: u64,
    },

    /// 授权源已确认读前驱被消费。若存在封存计划，Store 已完成对应清理。
    /// 本地投影可能尚未推进，不能虚构新修订号。
    #[error("task or ancestor changed before its authority plan was ordered (subject {subject_id}, action {action_id})")]
    ControlAdmissionSuperseded { subject_id: EntityId, action_id: EntityId },

    /// The unsealed input needs compaction but the live registry has no strategy.
    #[error("projected input budget {projected} exceeds available context {available}; no context policy is installed in the running registry; no dispatch")]
    ContextPoliciesMissing { projected: u32, available: u32, policy_revision: u64 },

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

impl ShenkoError {
    pub fn is_control_preparation_changed_for(&self, subject: EntityId) -> bool {
        matches!(self, Self::ControlPreparationChanged { subject_id, .. } if *subject_id == subject)
    }

    pub fn is_runtime_admission_closed_for(&self, incarnation: EntityId) -> bool {
        matches!(self, Self::RuntimeAdmissionClosed { writer_incarnation }
            if *writer_incarnation == incarnation)
    }

    pub fn storage(msg: impl Into<String>) -> Self {
        Self::Storage(msg.into())
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict(msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }
}
