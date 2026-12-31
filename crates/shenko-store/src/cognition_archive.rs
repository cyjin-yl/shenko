//! Streaming archive framing for cognition recovery bundles.
//!
//! The archive is a self-describing byte stream: a manifest frame that
//! declares every payload, followed by the payload frames themselves. Each
//! payload is verified against its declared digest and length before the
//! receiver uses it, so a truncated or corrupted transfer can never be
//! mistaken for a complete recovery snapshot.
//!
//! Frame layout (LF terminated):
//!
//! ```text
//! shenko-cognition-archive/1
//! manifest <bytes>
//! <manifest json bytes>
//! object <index> <bytes>
//! <object bytes>
//! file <index> <bytes>
//! <file bytes>
//! git <bytes>
//! <git bundle bytes>
//! ```

use std::io::{Read, Write};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::object::{Digest, SchemaRef};

/// Magic line that opens every archive.
pub const ARCHIVE_MAGIC: &str = "shenko-cognition-archive/1";
/// Schema 5 includes every durable fact class: research epochs, durable
/// seats and questions, provider quota facts, channel facts, activation
/// selectors, contact/person facts, output parts and the content stream
/// journal, plus the media facts of schema 4. Older receivers must reject
/// rather than omit this closure, and this reader admits only schemas it
/// can interpret completely — an archive naming a fact class this reader
/// does not know is refused whole at manifest validation.
///
/// Schema 6 adds the cognitive atoms: the canonical content
/// registry, the append-only attitude ledger and the insert-only legacy
/// content mapping. These are REQUIRED facts, not optional extras: an archive
/// that carries them and no longer declares the classes they belong to would
/// be a silent loss of the subject's attitudes, so the schema is bumped
/// instead of smuggling them in as optional rows. A schema-5 receiver rejects
/// this archive at the version gate, and a current reader still admits
/// schemas 2..=7 and 10..=14 after complete format, closure and membership admission.
/// Two original producers independently used schema 7: dialogue endpoints and
/// messages, or forks and immutable parent-head history. Each declares exactly
/// its complete native family, even when empty. This build owns the fork/history
/// tables; recognizing another native format does not supply its row owner.
/// The combined format is schema 8; required evidence-conflict/Root facts are
/// schema 9. Neither is implemented by this writer.
/// Schema 10 retains the fork/history family and permits the direct native
/// creator-key/successor-predicate readers, retaining their original meaning.
/// Schema 11 additionally declares direct claim codec 3 and paired arm/childless
/// original T2 codec 4 with row-schema-4 operation, attempt and receipt selectors.
/// Generic dispatch codec 2 and ordinary T2 codec 5 use row-schema-5 ancestry and
/// authoring-step selectors; ordinary T2 also retains its ordinary-child range.
/// Schema 12 additionally declares the anchored native E1 codec 6 envelope.
/// Its original inner fact and predecessor roots remain complete archive/GC
/// graph edges; only the separate E1 transport uses an incremental budget.
/// Schema 13 additionally declares control-predecessor codec 2, whose original
/// object inventory binds optional bare-digest availability. Its archive closure
/// admits optional hints only from its declared objects; typed and schema-required
/// children still require full verification and membership.
/// Schema 14 adds the complete Root chain and refused evidence originals.
/// Older readers must refuse the new archive before receiving any payload.
/// Schema 9 has a different closure and remains unsupported. Retained schemas
/// 10 through 13 keep their original format, membership and fingerprint rules.
/// Schema 15 adds the reader for an original direct T2 whose materialization
/// follows a later S1 on the same subject branch and authority.
/// 第 16 版有两种独立写入的历史：分页 predecessor 或 T1 发布读见证。
/// 第 17 版允许同一归档同时携带两者。
/// 第 19 版可携带 S1 codec 10：收件箱只见证本步处置的事件。
pub const ARCHIVE_SCHEMA: u32 = 19;
pub(crate) const ROOT_FACT_SCHEMA: u32 = 14;
const DIRECT_COMPLETION_SCHEMA: u32 = 15;
pub(crate) const PAGED_INVENTORY_SCHEMA: u32 = 16;
pub(crate) const DELTA_SCOPE_SCHEMA: u32 = 17;
pub(crate) const DISPATCH_EVIDENCE_SCHEMA: u32 = 18;
const DISPOSED_INBOX_SCHEMA: u32 = 19;

pub(crate) const ROOT_FACT_CLASSES: &[&str] = &[
    "evidence_receipt_conflicts", "cognitive_root_nodes", "cognitive_root_requests",
    "cognitive_root_effects", "cognitive_root_applications",
];

/// Validate the original producer format before reading or publishing payloads.
/// The two native schema-7 families remain distinct; combining them requires
/// their own writer format and both domains' complete recovery owners.
pub(crate) fn validate_manifest_schema(manifest: &CognitionManifest) -> Result<()> {
    ensure!(matches!(manifest.schema, 2..=7 | 10..=ARCHIVE_SCHEMA),
        "unsupported cognition archive schema {}", manifest.schema);
    if manifest.schema >= 6 {
        ensure!(!manifest.fact_classes.is_empty(),
            "cognition schema 6 and later must declare its fact classes");
    }
    ensure!(manifest.schema >= DIRECT_COMPLETION_SCHEMA || !manifest.objects.iter().any(|object|
        object.codec.name == crate::native_transition::CODEC
            && object.codec.major == crate::native_transition::DIRECT_COMPLETION_CODEC_MAJOR),
        "schema-{} archive cannot carry direct native T2 codec 6", manifest.schema);
    ensure!(manifest.schema >= DISPOSED_INBOX_SCHEMA || !manifest.objects.iter().any(|object|
        object.codec.name == crate::control_transition::CODEC
            && object.codec.major >= crate::control_transition::DISPOSED_INBOX_READ_SCHEMA),
        "schema-{} archive cannot carry S1 codec 10", manifest.schema);
    let paged = manifest.objects.iter().any(|object|
        object.codec.name == crate::control_predecessor::ROOT_CODEC
            && object.codec.major == crate::control_predecessor::PAGED_INVENTORY_MAJOR);
    let scoped = manifest.objects.iter().any(|object|
        object.codec.name == crate::control_predecessor::ROOT_CODEC
        && object.codec.major == crate::control_predecessor::DELTA_MAJOR);
    let publication = manifest.objects.iter().any(|object|
        crate::arming_transition::uses_publication_predicate(&object.codec));
    ensure!(manifest.schema >= PAGED_INVENTORY_SCHEMA || !paged,
        "schema-{} archive cannot carry control predecessor codec 3", manifest.schema);
    ensure!(manifest.schema >= DELTA_SCOPE_SCHEMA || !scoped,
        "schema-{} archive cannot carry control predecessor codec 4", manifest.schema);
    ensure!(manifest.schema >= 16 || !publication,
        "schema-{} archive cannot carry native arm codec 8/9", manifest.schema);
    ensure!(manifest.schema != 16 || !(paged && publication),
        "schema-16 archive combines two distinct producer formats");
    let carries_dispatch_evidence = manifest.rows.iter().any(|row| {
        row.table == "subject_intents"
            && row.values.iter().any(|(name, _)| name == "dispatch_attempted")
    });
    ensure!(manifest.schema >= DISPATCH_EVIDENCE_SCHEMA || !carries_dispatch_evidence,
        "schema-{} archive cannot carry subject_intents.dispatch_attempted", manifest.schema);
    // Flags preserve historical duplicate declarations without allocating or
    // mistaking a repeated class for its missing companion.
    let mut dialogue = 0u8;
    let mut lineage = 0u8;
    for class in &manifest.fact_classes {
        match class.as_str() {
            "dialogue_endpoints" => dialogue |= 0b01,
            "dialogue_messages" => dialogue |= 0b10,
            "subject_branch_forks" => lineage |= 0b01,
            "subject_head_history" => lineage |= 0b10,
            _ => {}
        }
    }
    if manifest.schema == 7 {
        ensure!((dialogue == 0b11 && lineage == 0)
                || (dialogue == 0 && lineage == 0b11),
            "schema-7 archive must identify exactly one native producer: dialogue or fork/history");
    } else if manifest.schema >= 10 {
        ensure!(dialogue == 0 && lineage == 0b11,
            "schema-{} archive requires fork/history membership without dialogue facts", manifest.schema);
    } else {
        ensure!(dialogue == 0 && lineage == 0,
            "historical archive cannot claim later dialogue or fork/history membership");
    }
    for name in ROOT_FACT_CLASSES {
        let declared = manifest.fact_classes.iter().any(|class| class.as_str() == *name);
        ensure!(declared == (manifest.schema >= ROOT_FACT_SCHEMA),
            "schema-{} archive has invalid membership for required Root class {name}", manifest.schema);
    }
    for row in &manifest.rows {
        ensure!(manifest.schema >= ROOT_FACT_SCHEMA || !ROOT_FACT_CLASSES.contains(&row.table.as_str()),
            "historical archive carries undeclared Root fact {}", row.table);
        match row.table.as_str() {
            "dialogue_endpoints" | "dialogue_messages" => ensure!(dialogue == 0b11,
                "archive carries dialogue facts without their native membership"),
            "subject_branch_forks" | "subject_head_history" => ensure!(lineage == 0b11,
                "archive carries fork/history facts without their native membership"),
            _ => {}
        }
    }
    Ok(())
}

/// One replicated table row.
///
/// The values keep the exact stored text, so a fact is never reshaped on its
/// way between stores. `None` is a SQL NULL and stays NULL on import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionRow {
    pub table: String,
    /// Primary key of the row, joined with the unit separator.
    pub key: String,
    /// Column name and text value, in the table's declared column order.
    pub values: Vec<(String, Option<String>)>,
}

impl CognitionRow {
    pub fn value(&self, column: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(name, _)| name == column)
            .and_then(|(_, value)| value.as_deref())
    }
}

/// Where a replicated file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CognitionFileOrigin {
    /// The managed memory root. It is recovery data by default.
    Memory,
    /// An explicitly requested workspace root.
    Workspace,
}

/// A verified CAS object of the closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionObjectDescriptor {
    pub digest: Digest,
    pub bytes: u64,
    pub media_type: String,
    pub store_namespace: String,
    pub codec: SchemaRef,
}

/// One memory or opt-in workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionFileDescriptor {
    /// Path relative to the file's root.
    pub path: String,
    pub bytes: u64,
    pub digest: Digest,
    pub origin: CognitionFileOrigin,
}

/// The history of the memory repository, as a Git bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionGitDescriptor {
    pub bytes: u64,
    pub digest: Digest,
    /// The source repository's symbolic HEAD, such as `refs/heads/master`.
    /// Ref names alone cannot tell the receiver which branch to continue.
    pub head: String,
    /// Ref name and object id as the source repository reports them.
    pub refs: Vec<(String, String)>,
}

/// One derivative frame of a context window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionDerivative {
    pub window_id: EntityId,
    pub idx: i64,
    pub media_type: String,
    pub blake3: String,
    pub bytes: Vec<u8>,
}

/// A hole in the exported closure.
///
/// A blocking gap means the snapshot is not complete: the receiver must not
/// publish it and the sender must not claim it as recoverable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionGap {
    pub kind: String,
    pub detail: String,
    pub blocking: bool,
}

/// The manifest of one archive: every fact and every payload the receiver
/// needs, plus the watermark the snapshot was taken at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitionManifest {
    pub schema: u32,
    /// The fact classes this archive was taken from — the MEMBERSHIP of the
    /// archive, declared by the exporter and checked by the reader.
    ///
    /// A class is a durable fact family, not a table with rows: an export
    /// of a store that has no research epoch still declares the research
    /// class, because the store's schema knows it. The reader refuses an
    /// archive that names a class it does not know, and an archive that
    /// carries a row outside its declared membership.
    ///
    /// Archives written before this field existed declare nothing; the
    /// reader then admits them under their own schema version.
    #[serde(default)]
    pub fact_classes: Vec<String>,
    /// Content fingerprint of the snapshot. Equal fingerprints mean equal
    /// recovery content, whatever the ledger sequence is.
    pub fingerprint: Digest,
    pub source_ledger_id: EntityId,
    pub source_incarnation: EntityId,
    /// Durable, source-local export order. Unlike wall-clock timestamps this
    /// orders same-ledger snapshots even when the commit watermark is equal.
    /// It is transfer bookkeeping, not snapshot content, so it is not hashed.
    pub source_snapshot_seq: u64,
    pub agent_id: Option<EntityId>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Local ledger sequence the snapshot was taken at.
    pub high_water: LedgerSeq,
    pub rows: Vec<CognitionRow>,
    pub derivatives: Vec<CognitionDerivative>,
    pub objects: Vec<CognitionObjectDescriptor>,
    /// Origins whose complete current file sets are represented by `files`.
    /// This distinguishes an authoritative source deletion from an origin
    /// that was simply not included in this export.
    pub file_origins: Vec<CognitionFileOrigin>,
    pub files: Vec<CognitionFileDescriptor>,
    pub git_history: Option<CognitionGitDescriptor>,
    pub gaps: Vec<CognitionGap>,
}

impl CognitionManifest {
    /// The gaps that forbid claiming this snapshot recoverable.
    pub fn blocking_gaps(&self) -> Vec<&CognitionGap> {
        self.gaps.iter().filter(|gap| gap.blocking).collect()
    }
}

/// Write the archive header: the magic line and the manifest frame.
pub fn write_manifest<W: Write>(writer: &mut W, manifest: &CognitionManifest) -> Result<()> {
    let manifest_bytes = serde_json::to_vec(manifest)?;
    writeln!(writer, "{ARCHIVE_MAGIC}")?;
    write_payload(
        writer,
        "manifest",
        &[manifest_bytes.len().to_string()],
        &manifest_bytes,
    )
}

/// Write one payload frame.
pub fn write_payload<W: Write>(
    writer: &mut W,
    kind: &str,
    args: &[String],
    bytes: &[u8],
) -> Result<()> {
    write!(writer, "{kind}")?;
    for arg in args {
        write!(writer, " {arg}")?;
    }
    writeln!(writer)?;
    writer.write_all(bytes)?;
    writer.write_all(b"\n")?;
    Ok(())
}

/// Read an archive.
///
/// Every payload is verified against the manifest before it is handed to
/// `on_object` (CAS objects) or buffered (files, git history). The caller
/// therefore never sees unverified bytes.
pub fn read_archive<R: Read, F>(
    reader: &mut R,
    mut on_object: F,
    files: &mut Vec<(CognitionFileDescriptor, Vec<u8>)>,
    git_history: &mut Option<(CognitionGitDescriptor, Vec<u8>)>,
) -> Result<CognitionManifest>
where
    F: FnMut(&CognitionObjectDescriptor, &[u8]) -> Result<()>,
{
    let magic = read_line(reader)?;
    ensure!(magic == ARCHIVE_MAGIC, "not a cognition archive: {magic}");
    let (kind, args) = read_frame_header(reader)?;
    ensure!(
        kind == "manifest",
        "cognition archive must start with its manifest"
    );
    let length = frame_length(&args)?;
    let mut manifest_bytes = vec![0u8; length];
    reader.read_exact(&mut manifest_bytes)?;
    expect_newline(reader)?;
    let manifest: CognitionManifest =
        serde_json::from_slice(&manifest_bytes).context("decode cognition archive manifest")?;
    validate_manifest_schema(&manifest)?;

    for (index, descriptor) in manifest.objects.iter().enumerate() {
        let (kind, args) = read_frame_header(reader)?;
        ensure!(
            kind == "object",
            "cognition archive expected object {index}, found {kind}"
        );
        let expected = index.to_string();
        ensure!(
            args.first() == Some(&expected),
            "cognition archive object {index} arrived out of order"
        );
        let length = frame_length(&args)?;
        ensure!(
            length as u64 == descriptor.bytes,
            "cognition archive object {index} has the wrong length"
        );
        let mut bytes = vec![0u8; length];
        reader.read_exact(&mut bytes)?;
        expect_newline(reader)?;
        ensure!(
            Digest::blake3(&bytes) == descriptor.digest,
            "cognition archive object {index} fails its digest"
        );
        on_object(descriptor, &bytes)?;
    }

    files.clear();
    for (index, descriptor) in manifest.files.iter().enumerate() {
        let (kind, args) = read_frame_header(reader)?;
        ensure!(
            kind == "file",
            "cognition archive expected file {index}, found {kind}"
        );
        let expected = index.to_string();
        ensure!(
            args.first() == Some(&expected),
            "cognition archive file {index} arrived out of order"
        );
        let length = frame_length(&args)?;
        ensure!(
            length as u64 == descriptor.bytes,
            "cognition archive file {} has the wrong length",
            descriptor.path
        );
        let mut bytes = vec![0u8; length];
        reader.read_exact(&mut bytes)?;
        expect_newline(reader)?;
        ensure!(
            Digest::blake3(&bytes) == descriptor.digest,
            "cognition archive file {} fails its digest",
            descriptor.path
        );
        files.push((descriptor.clone(), bytes));
    }

    *git_history = None;
    if let Some(descriptor) = manifest.git_history.as_ref() {
        let (kind, args) = read_frame_header(reader)?;
        ensure!(kind == "git", "cognition archive expected the git history");
        let length = frame_length(&args)?;
        ensure!(
            length as u64 == descriptor.bytes,
            "cognition archive git history has the wrong length"
        );
        let mut bytes = vec![0u8; length];
        reader.read_exact(&mut bytes)?;
        expect_newline(reader)?;
        ensure!(
            Digest::blake3(&bytes) == descriptor.digest,
            "cognition archive git history fails its digest"
        );
        *git_history = Some((descriptor.clone(), bytes));
    }
    Ok(manifest)
}

fn read_line<R: Read>(reader: &mut R) -> Result<String> {
    let mut out: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = reader.read(&mut byte)?;
        if read == 0 {
            bail!("cognition archive ended in the middle of a line");
        }
        if byte[0] == b'\n' {
            break;
        }
        out.push(byte[0]);
        if out.len() > 4096 {
            bail!("cognition archive line is too long");
        }
    }
    String::from_utf8(out).context("cognition archive line is not utf-8")
}

fn read_frame_header<R: Read>(reader: &mut R) -> Result<(String, Vec<String>)> {
    let line = read_line(reader)?;
    let mut parts = line.split_whitespace();
    let kind = parts.next().unwrap_or_default().to_string();
    let args: Vec<String> = parts.map(|part| part.to_string()).collect();
    Ok((kind, args))
}

fn frame_length(args: &[String]) -> Result<usize> {
    let raw = args
        .last()
        .context("cognition archive frame has no length")?
        .clone();
    raw.parse::<usize>()
        .with_context(|| format!("cognition archive frame length {raw}"))
}

fn expect_newline<R: Read>(reader: &mut R) -> Result<()> {
    let mut byte = [0u8; 1];
    let read = reader.read(&mut byte)?;
    ensure!(
        read == 1 && byte[0] == b'\n',
        "cognition archive frame is not terminated"
    );
    Ok(())
}
