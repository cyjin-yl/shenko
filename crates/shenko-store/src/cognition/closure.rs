//! Typed CAS reference discovery and complete recovery-object verification.
//!
//! Opaque content never gains graph authority by looking like JSON. Export
//! and admission share the same treatment of typed aliases and raw digests.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::OnceLock;

use anyhow::Result;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use shenko_types::object::{Digest, ObjectRef, SchemaRef};

use crate::cognition_archive::{
    CognitionGap, CognitionManifest, CognitionObjectDescriptor, CognitionRow,
};
use crate::store::Store;

pub(crate) type VerifiedObjectMap = HashMap<Digest, (u64, u8)>;

pub(crate) struct VerifiedInventoryClosure {
    pub(crate) objects: Vec<CognitionObjectDescriptor>,
    pub(crate) missing: Vec<Digest>,
    pub(crate) verified: VerifiedObjectMap,
    /// Every optional bare hint the traversal followed, so a caller can
    /// freeze the set a scope proved.
    pub(crate) optional: HashSet<Digest>,
}

impl Store {
    pub(crate) fn cognition_object_roots_detailed_filtered(
        &self,
        rows: &[CognitionRow],
        include_row: impl Fn(&CognitionRow) -> bool,
    ) -> (Vec<ObjectRef>, Vec<ObjectRef>, Vec<Digest>, Vec<Digest>) {
        let (declared, external) = declared_object_roots(rows.iter().filter(|row| include_row(row)));
        let mut resolved = declared.clone();
        let mut missing_external = Vec::new();
        let mut cache: HashMap<&Digest, Option<u64>> = HashMap::with_capacity(external.len());
        let mut pushed_external: HashSet<&Digest> = HashSet::with_capacity(external.len());
        for digest in &external {
            let size = *cache
                .entry(digest)
                .or_insert_with(|| self.cas.object_len(digest).ok().flatten());
            match size {
                Some(bytes) => {
                    if pushed_external.insert(digest) {
                        resolved.push(bare_object_with_len(digest, bytes));
                    }
                }
                None => missing_external.push(digest.clone()),
            }
        }
        (resolved, declared, external, missing_external)
    }

    pub(crate) fn roots_in_inventory(
        &self,
        mut declared: Vec<ObjectRef>,
        external: Vec<Digest>,
        inventory: &BTreeSet<Digest>,
    ) -> Vec<ObjectRef> {
        let mut seen: HashSet<Digest> = HashSet::new();
        for digest in external {
            if inventory.contains(&digest)
                && seen.insert(digest.clone())
                && let Some(object) = self.bare_object(&digest)
            {
                declared.push(object);
            }
        }
        declared
    }

    /// Discover roots directly from bounded borrowed SQL cells, retaining the
    /// same schema authority as the owned archive rows.
    pub(crate) fn cognition_text_object_roots<'a>(
        &self,
        values: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    ) -> (Vec<ObjectRef>, Vec<Digest>) {
        let (mut roots, external) = declared_text_object_roots(values);
        let mut seen: HashSet<&Digest> = HashSet::with_capacity(external.len());
        for digest in &external {
            if seen.insert(digest) && let Some(object) = self.bare_object(digest) {
                roots.push(object);
            }
        }
        (roots, external)
    }

    /// The verified CAS closure of the given roots, recursively.
    pub(crate) fn collect_closure(
        &self,
        roots: &[ObjectRef],
    ) -> Result<(Vec<CognitionObjectDescriptor>, Vec<Digest>)> {
        self.collect_closure_bounded(roots, usize::MAX, u64::MAX)
    }

    /// The verified CAS closure with an optional cancellation/deadline gate.
    /// Without a gate the traversal is identical to the unbounded historical
    /// one; with one it stops between objects and returns an error. This layer
    /// only reads CAS and assembles descriptors, so a stop leaves nothing
    /// behind: no partial closure is retained by anyone.
    pub(crate) fn collect_closure_gated(
        &self,
        roots: &[ObjectRef],
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<(Vec<CognitionObjectDescriptor>, Vec<Digest>)> {
        self.collect_closure_inner(roots, usize::MAX, u64::MAX, None, gate)
    }

    /// Apply finite transport budgets to the same schema-aware closure.
    pub(crate) fn collect_closure_bounded(
        &self,
        roots: &[ObjectRef],
        max_objects: usize,
        max_bytes: u64,
    ) -> Result<(Vec<CognitionObjectDescriptor>, Vec<Digest>)> {
        self.collect_closure_inner(roots, max_objects, max_bytes, None, None)
    }

    pub(crate) fn collect_closure_in_inventory(
        &self, roots: &[ObjectRef], inventory: &BTreeSet<Digest>,
    ) -> Result<(Vec<CognitionObjectDescriptor>, Vec<Digest>)> {
        self.collect_closure_inner(roots, usize::MAX, u64::MAX, Some(inventory), None)
    }

    /// Verify closure in `inventory` and return the verified `(bytes, expansion)`
    /// map so predecessor inspection can verify `declared_object_roots(&manifest.rows)`
    /// without a second full-CAS hash pass.
    pub(crate) fn collect_closure_in_inventory_verified(
        &self,
        roots: &[ObjectRef],
        inventory: &BTreeSet<Digest>,
    ) -> Result<VerifiedInventoryClosure> {
        let mut objects: BTreeMap<Digest, ((bool, bool), CognitionObjectDescriptor)> = BTreeMap::new();
        let mut verified_map: VerifiedObjectMap = HashMap::new();
        let mut traversed: HashSet<Digest> = HashSet::new();
        let closure = crate::roots::object_closure_with_inventory_verified(
            &self.cas,
            roots.to_vec(),
            inventory,
            &mut verified_map,
            &mut traversed,
            |object, required| record_verified_descriptor(&mut objects, object, required),
        );
        Ok(VerifiedInventoryClosure {
            objects: objects.into_values().map(|(_, object)| object).collect(),
            missing: closure.missing.into_iter().collect(),
            verified: verified_map,
            optional: traversed,
        })
    }

    /// The same single-pass verified closure for a root set that is itself
    /// the whole read scope: there is no frozen inventory to restrict
    /// optional bare hints, because the action's declared rows are the scope.
    pub(crate) fn collect_closure_verified(
        &self,
        roots: &[ObjectRef],
        optional: Option<&BTreeSet<Digest>>,
    ) -> Result<VerifiedInventoryClosure> {
        let mut objects: BTreeMap<Digest, ((bool, bool), CognitionObjectDescriptor)> = BTreeMap::new();
        let mut verified_map: VerifiedObjectMap = HashMap::new();
        let mut traversed: HashSet<Digest> = HashSet::new();
        let closure = crate::roots::object_closure_verified(
            &self.cas,
            roots.to_vec(),
            optional,
            &mut verified_map,
            &mut traversed,
            |object, required| record_verified_descriptor(&mut objects, object, required),
        );
        Ok(VerifiedInventoryClosure {
            objects: objects.into_values().map(|(_, object)| object).collect(),
            missing: closure.missing.into_iter().collect(),
            verified: verified_map,
            optional: traversed,
        })
    }

    /// Every object the closure of `roots` reaches, in first-visit order,
    /// with its declared reference but without its payload bytes.
    ///
    /// Each object is still read and hashed once by the shared traversal, so
    /// this is an inventory of verified objects rather than a list of claims;
    /// it only declines to retain the payload for the caller.
    pub(crate) fn collect_closure_references(
        &self,
        roots: &[ObjectRef],
    ) -> Result<(Vec<ObjectRef>, Vec<Digest>)> {
        let mut order: Vec<ObjectRef> = Vec::new();
        let mut seen: HashSet<Digest> = HashSet::new();
        let closure = crate::roots::object_closure_with(&self.cas, roots.to_vec(), |object, _| {
            if seen.insert(object.digest.clone()) { order.push(object.clone()); }
        });
        Ok((order, closure.missing.into_iter().collect()))
    }

    fn collect_closure_inner(
        &self, roots: &[ObjectRef], max_objects: usize, max_bytes: u64,
        inventory: Option<&BTreeSet<Digest>>,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<(Vec<CognitionObjectDescriptor>, Vec<Digest>)> {
        // One schema-aware traversal verifies required bare-digest children
        // as well as complete ObjectRefs. Retain the strongest declaration
        // when opaque, generic JSON and required-child aliases share bytes.
        let mut objects: BTreeMap<Digest, ((bool, bool), CognitionObjectDescriptor)> = BTreeMap::new();
        let verified = |object: &ObjectRef, required: bool| {
            record_verified_descriptor(&mut objects, object, required);
        };
        let closure = match inventory {
            Some(inventory) => crate::roots::object_closure_with_inventory(
                &self.cas, roots.to_vec(), inventory, verified),
            None => crate::roots::object_closure_with_limits(
                &self.cas, roots.to_vec(), max_objects, max_bytes,
                gate.copied().unwrap_or_default(), verified)?,
        };
        Ok((objects.into_values().map(|(_, object)| object).collect(),
            closure.missing.into_iter().collect()))
    }

    /// A digest that exists in this store's CAS, seen as a plain object.
    fn bare_object(&self, digest: &Digest) -> Option<ObjectRef> {
        let bytes = self.cas.object_len(digest).ok().flatten()?;
        Some(bare_object_with_len(digest, bytes))
    }

    /// Verify that every typed root declared by `manifest.rows` was already
    /// verified at matching length and full schema expansion in `verified_map`.
    /// Returns any missing/unexpanded/mismatched roots as blocking gaps.
    pub(crate) fn verify_declared_roots_against_verified(
        &self,
        manifest: &CognitionManifest,
        verified_map: &VerifiedObjectMap,
        head: &shenko_types::subject::SubjectBranchHead,
    ) -> Vec<CognitionGap> {
        let listed: BTreeSet<&Digest> = manifest.objects.iter().map(|d| &d.digest).collect();
        // 按原操作封存的控制边界复查。历史行仍参与指纹，普通归档仍检查全部行。
        let (declared, _) = declared_object_roots(manifest.rows.iter().filter(|row| {
            !super::snapshot::historical_control_row(row, head.controller_epoch.0, Some(head.committed_at.seq.0))
        }));
        let mut gaps = Vec::new();
        let mut seen_gap = HashSet::new();
        for object in declared {
            let needed = crate::roots::expansion_of(&object);
            let satisfied = verified_map.get(&object.digest).is_some_and(|&(v_bytes, v_exp)| {
                v_bytes == object.bytes && (needed == 0 || (v_exp & needed) != 0)
            });
            if !satisfied && seen_gap.insert(object.digest.clone()) {
                gaps.push(CognitionGap {
                    kind: if listed.contains(&object.digest) {
                        "corrupt_retained_object"
                    } else {
                        "missing_object"
                    }
                    .into(),
                    detail: object.digest.to_string(),
                    blocking: true,
                });
            }
        }
        gaps
    }

    /// Check on the receiving side that every referenced object really is in
    /// the archive, including the objects referenced by other objects.
    pub(super) fn verify_manifest_closure(&self, manifest: &CognitionManifest) -> Vec<CognitionGap> {
        let listed: BTreeSet<Digest> = manifest
            .objects
            .iter()
            .map(|descriptor| descriptor.digest.clone())
            .collect();
        // Optional graph/checksum identities are not required membership.
        // Required bare children are discovered by their declared schema.
        let (mut roots, _) = declared_object_roots(&manifest.rows);
        roots.reserve(manifest.objects.len());
        roots.extend(manifest.objects.iter().map(|descriptor| ObjectRef {
            digest: descriptor.digest.clone(),
            bytes: descriptor.bytes,
            media_type: descriptor.media_type.clone(),
            store_namespace: descriptor.store_namespace.clone(),
            locator: String::new(),
            codec: descriptor.codec.clone(),
        }));
        let closure = if manifest.schema >= 13 {
            crate::roots::object_closure_with_inventory(&self.cas, roots, &listed, |_, _| {})
        } else {
            crate::roots::object_closure(&self.cas, roots)
        };
        let mut missing = closure.missing;
        missing.extend(closure.digests.into_iter().filter(|digest| !listed.contains(digest)));
        missing.into_iter().map(|digest| CognitionGap {
            kind: if listed.contains(&digest) { "corrupt_retained_object" } else { "missing_object" }.into(),
            detail: digest.to_string(),
            blocking: true,
        }).collect()
    }
}

/// Row schema supplies authority independently of an earlier opaque alias.
fn declared_object_roots<'a>(rows: impl IntoIterator<Item = &'a CognitionRow>) -> (Vec<ObjectRef>, Vec<Digest>) {
    let rows: Vec<&CognitionRow> = rows.into_iter().collect();
    let retired: HashSet<&str> = rows.iter()
        .filter(|row| row.table == "subject_input_retirements")
        .filter_map(|row| row.value("step_id"))
        .collect();
    let mut roots = Vec::new();
    let mut external = Vec::new();
    for row in rows {
        if row.table == "subject_input_retirements" {
            // Lifecycle metadata names the retired object for auditability;
            // it is explicitly not an object root. Treating this digest as an
            // external hint would keep the retired input alive forever.
            continue;
        }
        let retired_step = row.value("step_id").is_some_and(|id| retired.contains(id));
        for (name, value) in &row.values {
            let Some(value) = value.as_deref() else { continue; };
            // The immutable row remains in the archive, but its retired input
            // field is no longer a live CAS root. Keep result/decision refs in
            // the same row so recovery evidence remains retained.
            if retired_step && row.table == "subject_request_attempts" && name == "input_plan_ref" {
                continue;
            }
            if retired_step
                && matches!(row.table.as_str(), "subject_steps" | "subject_request_attempts")
                && name == "data"
            {
                let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(value) else {
                    continue;
                };
                if let Some(object) = parsed.as_object_mut() {
                    object.remove("input_plan_ref");
                }
                if let Ok(filtered) = serde_json::to_string(&parsed) {
                    let (mut row_roots, mut row_external) = declared_text_object_roots(
                        [(row.table.as_str(), name.as_str(), filtered.as_str())],
                    );
                    roots.append(&mut row_roots);
                    external.append(&mut row_external);
                }
                continue;
            }
            let (mut row_roots, mut row_external) = declared_text_object_roots(
                [(row.table.as_str(), name.as_str(), value)],
            );
            roots.append(&mut row_roots);
            external.append(&mut row_external);
        }
    }
    (roots, external)
}

pub(crate) fn declared_text_object_roots<'a>(
    values: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> (Vec<ObjectRef>, Vec<Digest>) {
    let mut roots = Vec::new();
    let mut external = Vec::new();
    for (table, name, value) in values {
        if table == "cognitive_root_nodes" && name == "content_record_json" {
            if let Ok(content) = serde_json::from_str::<shenko_types::cognition::ContentRecord>(value) {
                roots.push(crate::roots::cognitive_root_reference(content.object));
                continue;
            }
        }
        if !has_digest_marker(value.as_bytes()) {
            continue;
        }
        if !collect_references_from_json_str(value, &mut roots, &mut external)
            && table == "context_notes"
            && name == "body"
        {
            // Authored free text stays optional and byte-preserving.
            if let Some(digest) = parse_digest(value) { external.push(digest); }
        }
    }
    (roots, external)
}

/// Fast byte pre-check: valid JSON cannot encode a `"blake3:<64 hex>"` digest
/// without either the literal ASCII bytes `"blake3:"` or a `\u` unicode escape.
#[inline]
pub(crate) fn has_digest_marker(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'b' if bytes[i..].starts_with(b"blake3:") => return true,
            b'\\' if i + 1 < bytes.len() && bytes[i + 1] == b'u' => return true,
            _ => i += 1,
        }
    }
    false
}

/// Zero-DOM streaming equivalent of `serde_json::from_slice::<Value>` +
/// `collect_references`. Returns `false` and rolls back any partial output if
/// `bytes` is not valid JSON.
pub(crate) fn collect_references_from_json_slice(
    bytes: &[u8],
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
) -> bool {
    if !has_digest_marker(bytes) {
        return true;
    }
    scan_references(serde_json::Deserializer::from_slice(bytes), roots, external)
}

pub(crate) fn collect_references_from_json_stream(
    reader: impl std::io::BufRead,
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
) -> bool {
    scan_references(serde_json::Deserializer::from_reader(reader), roots, external)
}

fn scan_references<'de>(
    mut de: serde_json::Deserializer<impl serde_json::de::Read<'de>>,
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
) -> bool {
    let roots_start = roots.len();
    let ext_start = external.len();
    let ok = RefScanSeed { roots, external }.deserialize(&mut de).is_ok() && de.end().is_ok();
    if !ok {
        roots.truncate(roots_start);
        external.truncate(ext_start);
    }
    ok
}

pub(crate) fn collect_references_from_json_str(
    text: &str,
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
) -> bool {
    if !has_digest_marker(text.as_bytes()) {
        return true;
    }
    scan_references(serde_json::Deserializer::from_str(text), roots, external)
}

enum FieldKey {
    Digest,
    Bytes,
    MediaType,
    StoreNamespace,
    Codec,
    Name,
    Major,
    Other,
}

impl<'de> serde::Deserialize<'de> for FieldKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeyVisitor;
        impl Visitor<'_> for KeyVisitor {
            type Value = FieldKey;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object key")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<FieldKey, E> {
                Ok(match v {
                    "digest" => FieldKey::Digest,
                    "bytes" => FieldKey::Bytes,
                    "media_type" => FieldKey::MediaType,
                    "store_namespace" => FieldKey::StoreNamespace,
                    "codec" => FieldKey::Codec,
                    "name" => FieldKey::Name,
                    "major" => FieldKey::Major,
                    _ => FieldKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

struct RefScanSeed<'a> {
    roots: &'a mut Vec<ObjectRef>,
    external: &'a mut Vec<Digest>,
}

impl<'de> DeserializeSeed<'de> for RefScanSeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RefScanSeed<'_> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<(), E> { Ok(()) }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<(), E> { Ok(()) }
    fn visit_none<E: de::Error>(self) -> std::result::Result<(), E> { Ok(()) }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<(), E> {
        if let Some(digest) = parse_digest(v) {
            self.external.push(digest);
        }
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element_seed(RefScanSeed { roots: self.roots, external: self.external })?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<(), A::Error> {
        let _ = scan_object_map(map, self.roots, self.external, false)?;
        Ok(())
    }
}

struct DigestSlotSeed<'a> {
    roots: &'a mut Vec<ObjectRef>,
    external: &'a mut Vec<Digest>,
}

impl<'de> DeserializeSeed<'de> for DigestSlotSeed<'_> {
    type Value = (Option<Digest>, Option<String>);
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for DigestSlotSeed<'_> {
    type Value = (Option<Digest>, Option<String>);
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok((None, None)) }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
        Ok((parse_digest(v), Some(v.to_owned())))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(RefScanSeed { roots: self.roots, external: self.external })?.is_some() {}
        Ok((None, None))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        let _ = scan_object_map(map, self.roots, self.external, false)?;
        Ok((None, None))
    }
}

struct U64SlotSeed<'a> {
    roots: &'a mut Vec<ObjectRef>,
    external: &'a mut Vec<Digest>,
}

impl<'de> DeserializeSeed<'de> for U64SlotSeed<'_> {
    type Value = Option<u64>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for U64SlotSeed<'_> {
    type Value = Option<u64>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> { Ok(u64::try_from(v).ok()) }
    fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> { Ok(Some(v)) }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
        if let Some(digest) = parse_digest(v) {
            self.external.push(digest);
        }
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(RefScanSeed { roots: self.roots, external: self.external })?.is_some() {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        let _ = scan_object_map(map, self.roots, self.external, false)?;
        Ok(None)
    }
}

struct StringSlotSeed<'a> {
    roots: &'a mut Vec<ObjectRef>,
    external: &'a mut Vec<Digest>,
}

impl<'de> DeserializeSeed<'de> for StringSlotSeed<'_> {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for StringSlotSeed<'_> {
    type Value = Option<String>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
        if let Some(digest) = parse_digest(v) {
            self.external.push(digest);
        }
        Ok(Some(v.to_owned()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(RefScanSeed { roots: self.roots, external: self.external })?.is_some() {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        let _ = scan_object_map(map, self.roots, self.external, false)?;
        Ok(None)
    }
}

struct CodecSlotSeed<'a> {
    roots: &'a mut Vec<ObjectRef>,
    external: &'a mut Vec<Digest>,
}

impl<'de> DeserializeSeed<'de> for CodecSlotSeed<'_> {
    type Value = Option<SchemaRef>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for CodecSlotSeed<'_> {
    type Value = Option<SchemaRef>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok(None) }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
        if let Some(digest) = parse_digest(v) {
            self.external.push(digest);
        }
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(RefScanSeed { roots: self.roots, external: self.external })?.is_some() {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        scan_object_map(map, self.roots, self.external, true)
    }
}

fn scan_object_map<'de, A: MapAccess<'de>>(
    mut map: A,
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
    parse_schema_ref: bool,
) -> std::result::Result<Option<SchemaRef>, A::Error> {
    let map_roots_start = roots.len();
    let map_ext_start = external.len();
    let mut digest: Option<Digest> = None;
    let mut raw_digest: Option<String> = None;
    let mut bytes: Option<u64> = None;
    let mut media_type: Option<String> = None;
    let mut store_namespace: Option<String> = None;
    let mut codec: Option<SchemaRef> = None;
    let mut schema_name: Option<String> = None;
    let mut schema_major: Option<u32> = None;

    while let Some(key) = map.next_key::<FieldKey>()? {
        match key {
            FieldKey::Digest => {
                let (parsed, raw) = map.next_value_seed(DigestSlotSeed { roots, external })?;
                digest = parsed;
                raw_digest = raw;
            }
            FieldKey::Bytes => {
                bytes = map.next_value_seed(U64SlotSeed { roots, external })?;
            }
            FieldKey::MediaType => {
                media_type = map.next_value_seed(StringSlotSeed { roots, external })?;
            }
            FieldKey::StoreNamespace => {
                store_namespace = map.next_value_seed(StringSlotSeed { roots, external })?;
            }
            FieldKey::Codec => {
                codec = map.next_value_seed(CodecSlotSeed { roots, external })?;
            }
            FieldKey::Name if parse_schema_ref => {
                schema_name = map.next_value_seed(StringSlotSeed { roots, external })?;
            }
            FieldKey::Major if parse_schema_ref => {
                schema_major = map
                    .next_value_seed(U64SlotSeed { roots, external })?
                    .and_then(|v| u32::try_from(v).ok());
            }
            FieldKey::Name | FieldKey::Major | FieldKey::Other => {
                map.next_value_seed(RefScanSeed { roots, external })?;
            }
        }
    }

    let parsed_schema = if parse_schema_ref {
        match (schema_name, schema_major, raw_digest) {
            (Some(name), Some(major), Some(raw)) => Some(SchemaRef {
                name,
                major,
                digest: Digest(raw),
            }),
            _ => None,
        }
    } else {
        None
    };

    if let (Some(digest), Some(bytes), Some(media_type), Some(store_namespace), Some(codec)) =
        (digest.clone(), bytes, media_type, store_namespace, codec)
    {
        roots.truncate(map_roots_start);
        external.truncate(map_ext_start);
        roots.push(ObjectRef {
            digest,
            bytes,
            media_type,
            store_namespace,
            locator: String::new(),
            codec,
        });
    } else if let Some(digest) = digest {
        external.push(digest);
    }

    Ok(parsed_schema)
}

fn record_verified_descriptor(
    objects: &mut BTreeMap<Digest, ((bool, bool), CognitionObjectDescriptor)>,
    object: &ObjectRef,
    required: bool,
) {
    let priority = (required, is_json_reference(&object.media_type));
    let descriptor = || CognitionObjectDescriptor {
        digest: object.digest.clone(),
        bytes: object.bytes,
        media_type: object.media_type.clone(),
        store_namespace: object.store_namespace.clone(),
        codec: object.codec.clone(),
    };
    match objects.entry(object.digest.clone()) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert((priority, descriptor()));
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            if priority > entry.get().0 {
                entry.insert((priority, descriptor()));
            }
        }
    }
}

fn bare_object_with_len(digest: &Digest, bytes: u64) -> ObjectRef {
    ObjectRef {
        digest: digest.clone(),
        bytes,
        media_type: "application/octet-stream".into(),
        store_namespace: "replicated".into(),
        locator: String::new(),
        codec: raw_codec(),
    }
}

/// Opaque bytes never acquire reference-graph authority by parsing as JSON.
/// Both export and import use this rule, including later typed aliases of a
/// digest already visited under an opaque reference.
pub(crate) fn is_json_reference(media_type: &str) -> bool {
    media_type == "application/json" || media_type.ends_with("+json")
}

/// Collect complete typed references without treating identifiers as objects.
pub(crate) fn collect_object_references(value: &serde_json::Value, roots: &mut Vec<ObjectRef>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(object) = object_ref_from(map) {
                roots.push(object);
            } else {
                for nested in map.values() {
                    collect_object_references(nested, roots);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for nested in items {
                collect_object_references(nested, roots);
            }
        }
        _ => {}
    }
}

/// Collect every CAS reference of a JSON value.
#[cfg(test)]
pub(crate) fn collect_references(
    value: &serde_json::Value,
    roots: &mut Vec<ObjectRef>,
    external: &mut Vec<Digest>,
) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(object) = object_ref_from(map) {
                roots.push(object);
                return;
            }
            if let Some(digest) = digest_from(map) {
                external.push(digest);
                // A map that names a digest but is not a whole object
                // reference is still a container: descend into it as well,
                // so a manifest that names its artifact inline does not
                // hide the objects it points at. The named digest itself is
                // skipped — it was already recorded as the alias.
                for (name, nested) in map {
                    if name == "digest" {
                        continue;
                    }
                    collect_references(nested, roots, external);
                }
                return;
            }
            for nested in map.values() {
                collect_references(nested, roots, external);
            }
        }
        serde_json::Value::Array(items) => {
            for nested in items {
                collect_references(nested, roots, external);
            }
        }
        serde_json::Value::String(text) => {
            if let Some(digest) = parse_digest(text) {
                external.push(digest);
            }
        }
        _ => {}
    }
}

fn object_ref_from(map: &serde_json::Map<String, serde_json::Value>) -> Option<ObjectRef> {
    let digest = map.get("digest").and_then(serde_json::Value::as_str)?;
    let digest = parse_digest(digest)?;
    let bytes = map.get("bytes").and_then(serde_json::Value::as_u64)?;
    let media_type = map.get("media_type").and_then(serde_json::Value::as_str)?;
    let store_namespace = map
        .get("store_namespace")
        .and_then(serde_json::Value::as_str)?;
    let codec: SchemaRef = serde_json::from_value(map.get("codec")?.clone()).ok()?;
    Some(ObjectRef {
        digest,
        bytes,
        media_type: media_type.to_string(),
        store_namespace: store_namespace.to_string(),
        locator: String::new(),
        codec,
    })
}

#[cfg(test)]
fn digest_from(map: &serde_json::Map<String, serde_json::Value>) -> Option<Digest> {
    let digest = map.get("digest").and_then(serde_json::Value::as_str)?;
    parse_digest(digest)
}

fn parse_digest(text: &str) -> Option<Digest> {
    let hex = text.strip_prefix("blake3:")?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(Digest(text.to_string()))
}

pub(crate) fn raw_codec() -> SchemaRef {
    static RAW: OnceLock<SchemaRef> = OnceLock::new();
    RAW.get_or_init(|| SchemaRef {
        name: "raw".into(),
        major: 1,
        digest: Digest::blake3(b"raw"),
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_digest_is_lifecycle_metadata_not_a_cas_root() {
        let digest = Digest::blake3(b"retired-input");
        let row = CognitionRow {
            table: "subject_input_retirements".into(),
            key: "step".into(),
            values: vec![
                ("step_id".into(), Some("step".into())),
                ("branch_id".into(), Some("branch".into())),
                ("digest".into(), Some(digest.0.clone())),
                ("retired_at_seq".into(), Some("3".into())),
                ("reason".into(), Some("outside recovery window".into())),
            ],
        };
        let (roots, external) = declared_object_roots([&row]);
        assert!(roots.is_empty());
        assert!(external.is_empty());
    }

    #[test]
    fn streaming_json_reference_scanner_matches_dom_and_handles_edge_cases() {
        let d1 = Digest::blake3(b"obj-1");
        let d2 = Digest::blake3(b"obj-2");
        let d3 = Digest::blake3(b"obj-3");
        let d4 = Digest::blake3(b"obj-4");
        let raw_c = raw_codec();
        let samples = vec![
            // Full ObjectRef with extra nested digest that must be skipped once matched
            serde_json::json!({
                "digest": d1, "bytes": 42, "media_type": "application/json",
                "store_namespace": "test", "codec": raw_c,
                "extra_ignored": d2,
            }).to_string(),
            // Partial ObjectRef (missing bytes) -> must emit d1 as external AND descend into nested + codec
            serde_json::json!({
                "digest": d1, "media_type": "application/json",
                "store_namespace": "test", "codec": raw_c,
                "nested": [d2, {"digest": d3, "bytes": 7, "media_type": "text/plain",
                    "store_namespace": "s", "codec": raw_c}]
            }).to_string(),
            // Unicode-escaped "blake3:" prefix and escaped key "\u0064igest"
            format!(r#"{{"\u0064igest":"\u0062lake3:{}","nested":["\u0062lake3:{}"]}}"#,
                d1.hex(), d4.hex()),
            // No digest marker at all
            serde_json::json!({"plain": "hello", "nums": [1, 2, 3], "nested": {"k": true}}).to_string(),
            // Array with mixed ObjectRefs, bare digests, and scalars
            serde_json::json!([d1, null, 99, {"x": d2}, {"digest": "not-a-digest", "inner": d3}]).to_string(),
        ];

        for sample in &samples {
            let dom: serde_json::Value = serde_json::from_str(sample).unwrap();
            let mut dom_roots = Vec::new();
            let mut dom_ext = Vec::new();
            collect_references(&dom, &mut dom_roots, &mut dom_ext);

            let mut slice_roots = Vec::new();
            let mut slice_ext = Vec::new();
            assert!(collect_references_from_json_slice(sample.as_bytes(), &mut slice_roots, &mut slice_ext));

            assert_eq!(slice_roots, dom_roots, "roots mismatch for {sample}");
            let dom_ext_set: BTreeSet<_> = dom_ext.into_iter().collect();
            let slice_ext_set: BTreeSet<_> = slice_ext.into_iter().collect();
            assert_eq!(slice_ext_set, dom_ext_set, "external mismatch for {sample}");
            let mut streamed = Vec::new();
            let mut external = Vec::new();
            let reader = std::io::BufReader::with_capacity(7, sample.as_bytes());
            assert!(collect_references_from_json_stream(reader, &mut streamed, &mut external));
            assert_eq!(streamed, dom_roots, "stream roots mismatch for {sample}");
            assert_eq!(external.into_iter().collect::<BTreeSet<_>>(), dom_ext_set);
        }

        // Malformed JSON containing a valid digest earlier must roll back completely.
        let malformed = format!(r#"{{"a":"{}","broken":"#, d1.0);
        let mut roots = Vec::new();
        let mut ext = Vec::new();
        assert!(!collect_references_from_json_slice(malformed.as_bytes(), &mut roots, &mut ext));
        assert!(roots.is_empty() && ext.is_empty());
        assert!(!collect_references_from_json_stream(malformed.as_bytes(), &mut roots, &mut ext));
        assert!(roots.is_empty() && ext.is_empty());
    }
}
