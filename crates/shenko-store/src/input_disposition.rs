//! Shared SQL predicates for subject input readiness.

//! The old harness recorded an unmentioned input as a system-authored
//! `deferred` row with this exact reason. Those immutable rows are read for
//! compatibility, but the reason match is only a migration heuristic: there
//! is no authorship column in the historical schema.
pub(crate) const LEGACY_SYSTEM_DEFERRED_REASON: &str =
    "本轮未明确处置；系统保留待复查，未推定主体决定忽略";

pub(crate) fn deferred_disposition_sql(column: &str) -> String {
    format!(
        "(COALESCE({column}='\"deferred\"',0) \
         OR COALESCE(json_extract({column},'$.disposition')='deferred',0))"
    )
}

pub(crate) fn legacy_system_deferred_sql(column: &str) -> String {
    format!(
        "COALESCE(json_type({column})='object' \
         AND json_extract({column},'$.disposition')='deferred' \
         AND json_extract({column},'$.reason')='{LEGACY_SYSTEM_DEFERRED_REASON}',0)"
    )
}

pub(crate) fn observed_disposition_sql(column: &str) -> String {
    format!(
        "(COALESCE({column}='\"observed\"',0) \
         OR COALESCE(json_extract({column},'$.disposition')='observed',0))"
    )
}

pub(crate) fn pending_disposition_sql(column: &str) -> String {
    let deferred = deferred_disposition_sql(column);
    let legacy = legacy_system_deferred_sql(column);
    format!("(({column} IS NULL OR {deferred}) AND NOT {legacy})")
}

pub(crate) fn unsettled_disposition_sql(column: &str) -> String {
    let deferred = deferred_disposition_sql(column);
    let legacy = legacy_system_deferred_sql(column);
    format!("({deferred} AND NOT {legacy})")
}
