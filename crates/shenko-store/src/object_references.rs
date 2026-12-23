//! Compact object references for closure walks, and a bounded memo of the
//! references that verified JSON objects contain.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};

use shenko_types::object::{Digest, ObjectRef, SchemaRef};

use crate::cognition::raw_codec;
use crate::roots::expansion_of;

/// The hash bytes of a canonical digest. They sort like the digest text.
pub(crate) type ObjectKey = [u8; 32];

/// `None` for a digest that no object of this store can have.
pub(crate) fn object_key(digest: &Digest) -> Option<ObjectKey> {
    let hash = blake3::Hash::from_hex(digest.canonical_blake3_hex()?).ok()?;
    Some(*hash.as_bytes())
}

pub(crate) fn key_digest(key: &ObjectKey) -> Digest {
    Digest(format!("blake3:{}", blake3::Hash::from_bytes(*key).to_hex()))
}

/// What a reference declares besides digest and length. Many references
/// share one declaration.
#[derive(PartialEq, Eq, Hash)]
struct Declaration {
    media_type: String,
    store_namespace: String,
    codec: SchemaRef,
}

impl Declaration {
    fn text_bytes(&self) -> usize {
        self.media_type.len() + self.store_namespace.len() + self.codec.name.len() + self.codec.digest.0.len()
    }
}

/// A complete reference to an object that this store can hold.
#[derive(Clone)]
pub(crate) struct CompactRef {
    pub(crate) key: ObjectKey,
    pub(crate) bytes: u64,
    /// The schema expansion of the reference, see `expansion_of`.
    pub(crate) expansion: u8,
    declaration: Arc<Declaration>,
}

impl CompactRef {
    /// `Err` returns the digest that no object of this store can have.
    pub(crate) fn new(object: ObjectRef) -> Result<Self, Digest> {
        let expansion = expansion_of(&object);
        let Some(key) = object_key(&object.digest) else { return Err(object.digest) };
        Ok(Self {
            key, bytes: object.bytes, expansion,
            declaration: Arc::new(Declaration {
                media_type: object.media_type,
                store_namespace: object.store_namespace,
                codec: object.codec,
            }),
        })
    }

    /// The compact form of `opaque_object`.
    pub(crate) fn opaque(key: ObjectKey, bytes: u64) -> Self {
        static OPAQUE: OnceLock<Arc<Declaration>> = OnceLock::new();
        let declaration = OPAQUE.get_or_init(|| Arc::new(Declaration {
            media_type: OPAQUE_MEDIA_TYPE.into(),
            store_namespace: OPAQUE_NAMESPACE.into(),
            codec: raw_codec(),
        })).clone();
        Self { key, bytes, expansion: 0, declaration }
    }

    pub(crate) fn object(&self) -> ObjectRef {
        ObjectRef {
            digest: key_digest(&self.key),
            bytes: self.bytes,
            media_type: self.declaration.media_type.clone(),
            store_namespace: self.declaration.store_namespace.clone(),
            locator: String::new(),
            codec: self.declaration.codec.clone(),
        }
    }
}

const OPAQUE_MEDIA_TYPE: &str = "application/octet-stream";
const OPAQUE_NAMESPACE: &str = "replicated";

/// A digest that exists in the CAS, seen as a plain object.
pub(crate) fn opaque_object(digest: &Digest, bytes: u64) -> ObjectRef {
    ObjectRef {
        digest: digest.clone(),
        bytes,
        media_type: OPAQUE_MEDIA_TYPE.into(),
        store_namespace: OPAQUE_NAMESPACE.into(),
        locator: String::new(),
        codec: raw_codec(),
    }
}

/// The references that the bytes of one JSON object contain.
#[derive(Default)]
pub(crate) struct ObjectReferences {
    pub(crate) objects: Vec<CompactRef>,
    /// Digests of complete references that no object can have.
    pub(crate) unresolvable: Vec<Digest>,
    /// Bare digests, which may or may not name an object.
    pub(crate) hints: Vec<ObjectKey>,
}

/// Memory bound of the memo. The memo only saves JSON scans: a walk reads and
/// checks the object's bytes before it uses an entry.
const MEMO_BYTES: usize = 4 * 1024 * 1024;
/// Map slot, `Arc` and three vectors of one entry.
const MEMO_ENTRY_BYTES: usize = 160;

#[derive(Default)]
pub(crate) struct ReferenceMemo {
    scans: HashMap<ObjectKey, Arc<ObjectReferences>>,
    declarations: HashSet<Arc<Declaration>>,
    held_bytes: usize,
}

impl ReferenceMemo {
    pub(crate) fn get(&self, key: &ObjectKey) -> Option<Arc<ObjectReferences>> {
        self.scans.get(key).cloned()
    }

    /// Remember the scan of an object whose bytes match `key`. A scan that
    /// does not fit is not kept, and the memo starts over.
    pub(crate) fn remember(
        &mut self, key: ObjectKey, objects: Vec<ObjectRef>, hints: Vec<Digest>,
    ) -> Arc<ObjectReferences> {
        let mut references = ObjectReferences {
            hints: hints.iter().filter_map(object_key).collect(),
            ..Default::default()
        };
        references.hints.shrink_to_fit();
        references.objects.reserve_exact(objects.len());
        for object in objects {
            match CompactRef::new(object) {
                Ok(mut object) => {
                    if let Some(shared) = self.declarations.get(&object.declaration) {
                        object.declaration = shared.clone();
                    } else {
                        self.held_bytes += size_of::<Declaration>() + object.declaration.text_bytes();
                        self.declarations.insert(object.declaration.clone());
                    }
                    references.objects.push(object);
                }
                Err(digest) => references.unresolvable.push(digest),
            }
        }
        let bytes = MEMO_ENTRY_BYTES
            + size_of_val(references.objects.as_slice())
            + size_of_val(references.hints.as_slice())
            + references.unresolvable.iter().map(|digest| size_of::<Digest>() + digest.0.len()).sum::<usize>();
        let references = Arc::new(references);
        self.held_bytes += bytes;
        if self.held_bytes > MEMO_BYTES {
            *self = Self::default();
        } else {
            self.scans.insert(key, references.clone());
        }
        references
    }
}

/// What a closure walk knows about one digest.
#[derive(Clone, Copy, Default)]
struct WalkedObject {
    bytes: u64,
    verified: bool,
    /// Schema expansions already followed.
    expanded: u8,
    /// Expansions already queued at this length, see `queue_bit`.
    queued: u8,
    /// A bare digest already named this object.
    hinted: bool,
}

/// An opaque reference has expansion 0 and needs a bit of its own.
fn queue_bit(expansion: u8) -> u8 {
    if expansion == 0 { 1 << 7 } else { expansion }
}

/// The objects of one closure walk, with length and followed expansions.
#[derive(Default)]
pub(crate) struct VerifiedObjectMap(HashMap<ObjectKey, WalkedObject>);

impl VerifiedObjectMap {
    pub(crate) fn get(&self, digest: &Digest) -> Option<(u64, u8)> {
        self.verified(&object_key(digest)?)
    }

    pub(crate) fn verified(&self, key: &ObjectKey) -> Option<(u64, u8)> {
        self.0.get(key).filter(|object| object.verified).map(|object| (object.bytes, object.expanded))
    }

    /// Record a verified read and return the expansions followed before it.
    pub(crate) fn record(&mut self, key: ObjectKey, bytes: u64, expansion: u8) -> u8 {
        let object = self.0.entry(key).or_default();
        if object.bytes != bytes {
            object.bytes = bytes;
            object.queued = 0;
        }
        object.verified = true;
        let before = object.expanded;
        object.expanded |= expansion;
        before
    }

    /// Queue a reference unless an equal one is queued or already followed.
    pub(crate) fn enqueue(&mut self, object: CompactRef, queue: &mut VecDeque<CompactRef>) {
        let known = self.0.entry(object.key).or_insert(WalkedObject { bytes: object.bytes, ..Default::default() });
        if known.bytes == object.bytes {
            let followed = known.verified && (object.expansion == 0 || known.expanded & object.expansion != 0);
            let bit = queue_bit(object.expansion);
            if followed || known.queued & bit != 0 { return; }
            known.queued |= bit;
        }
        queue.push_back(object);
    }

    /// Whether a bare digest still needs a lookup.
    pub(crate) fn is_new_hint(&self, key: &ObjectKey) -> bool {
        self.0.get(key).is_none_or(|object| !object.verified && !object.hinted)
    }

    pub(crate) fn enqueue_hint(&mut self, object: CompactRef, queue: &mut VecDeque<CompactRef>) {
        let key = object.key;
        self.enqueue(object, queue);
        self.0.entry(key).or_default().hinted = true;
    }

    pub(crate) fn into_digests(self) -> impl Iterator<Item = Digest> {
        self.0.into_iter().filter(|(_, object)| object.verified).map(|(key, _)| key_digest(&key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_reference_memo_starts_over() {
        let object = |media_type: String| ObjectRef { media_type, ..opaque_object(&Digest::blake3(b"child"), 5) };
        let key = |n: usize| *blake3::hash(&n.to_le_bytes()).as_bytes();
        let mut memo = ReferenceMemo::default();
        let references = memo.remember(key(0), vec![object("text/plain".into())], vec![Digest("not a digest".into())]);
        assert_eq!(references.objects[0].object(), object("text/plain".into()));
        assert!(references.hints.is_empty());
        let mut kept = 0;
        for n in 1.. {
            memo.remember(key(n), vec![object("x".repeat(64 * 1024) + &n.to_string())], Vec::new());
            assert!(memo.held_bytes <= MEMO_BYTES);
            if memo.scans.is_empty() { break; }
            kept = n;
        }
        assert!(kept > 1 && memo.declarations.is_empty());
        // Text of a declaration counts, also in a single scan.
        assert_eq!(memo.remember(key(0), vec![object("x".repeat(MEMO_BYTES))], Vec::new()).objects.len(), 1);
        assert!(memo.get(&key(0)).is_none());
    }
}
