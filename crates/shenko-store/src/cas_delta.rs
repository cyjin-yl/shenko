//! Compact physical form of large JSON objects.
//!
//! Successive input plans repeat almost all of their text: on a real
//! installation a 955 KB plan added 7–9 KB to the one before it. Writing each
//! one whole made the object store grow by about a megabyte per step. An
//! object of that kind is therefore stored as a zstd frame against an earlier
//! object of the same family, at the moment it is sealed.
//!
//! This is a storage form only. The digest, the logical length and every
//! reference still name the original bytes; a reader receives exactly those
//! bytes, verified against the digest, or an error.
//!
//! Bases form a skip chain, not a linked list: the object at position `i`
//! uses the one at `i & (i - 1)`. A chain of [`CHAIN_LENGTH`] objects is read
//! through at most log2 of that many frames.
//!
//! Layout next to where the plain file would be:
//! - `<hex>.z`: magic, logical length, base digest (zero for none), frame.
//! - `<hex>.d`: digests of objects that use this one as their base. It is
//!   made durable before the dependent is published, so removal can always
//!   find them. An entry may name an object that was never published.

use std::collections::HashMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use shenko_types::object::Digest;

pub(crate) const COMPACT_SUFFIX: &str = ".z";
pub(crate) const DEPENDENTS_SUFFIX: &str = ".d";
const MAGIC: &[u8; 8] = b"SHKCASZ1";
pub(crate) const HEADER_BYTES: usize = 8 + 8 + 32;

/// Below this a file already costs little more than its directory entry.
const MIN_BYTES: usize = 64 * 1024;
/// Encoding and decoding hold the object and its base in memory.
pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;
const CHAIN_LENGTH: u32 = 64;
/// More frames than any chain this module writes can need.
pub(crate) const MAX_DEPTH: usize = 16;
const LEVEL: i32 = 3;

pub(crate) fn eligible(media_type: &str, bytes: usize) -> bool {
    media_type == "application/json" && (MIN_BYTES..=MAX_BYTES).contains(&bytes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) bytes: u64,
    pub(crate) base: Option<Digest>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("compact CAS object: {message}"))
}

pub(crate) fn read_header(reader: &mut impl Read) -> io::Result<Header> {
    let (mut magic, mut bytes, mut base) = ([0u8; 8], [0u8; 8], [0u8; 32]);
    for part in [&mut magic[..], &mut bytes[..], &mut base[..]] { reader.read_exact(part)?; }
    if &magic != MAGIC { return Err(invalid("unknown format")); }
    let bytes = u64::from_le_bytes(bytes);
    let base: Option<Digest> = base.iter().any(|byte| *byte != 0).then(|| {
        let hash = blake3::Hash::from_bytes(base);
        Digest(format!("blake3:{}", hash.to_hex()))
    });
    // Only a frame without a base can be read as a stream.
    if base.is_some() && bytes > MAX_BYTES as u64 { return Err(invalid("declared length exceeds the format")); }
    Ok(Header { bytes, base })
}

fn window_log(bytes: usize) -> u32 {
    (usize::BITS - bytes.saturating_sub(1).leading_zeros()).clamp(17, 27)
}

/// One complete compact file for `data`, or `None` when it saves too little.
pub(crate) fn encode(data: &[u8], base: Option<(&Digest, &[u8])>) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::with_capacity(HEADER_BYTES + data.len() / 8);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    match base {
        Some((digest, _)) => {
            let hex = digest.0.strip_prefix("blake3:").ok_or_else(|| invalid("base digest"))?;
            let hash = blake3::Hash::from_hex(hex).map_err(|_| invalid("base digest"))?;
            out.extend_from_slice(hash.as_bytes());
        }
        None => out.extend_from_slice(&[0u8; 32]),
    }
    let prefix = base.map_or(&[][..], |(_, bytes)| bytes);
    let mut encoder = if prefix.is_empty() {
        zstd::stream::write::Encoder::new(out, LEVEL)?
    } else {
        zstd::stream::write::Encoder::with_ref_prefix(out, LEVEL, prefix)?
    };
    // The window has to reach across the whole base, or an unchanged object
    // larger than the default window would be written out again.
    encoder.window_log(window_log(data.len() + prefix.len()))?;
    encoder.long_distance_matching(true)?;
    encoder.include_checksum(true)?;
    encoder.write_all(data)?;
    let out = encoder.finish()?;
    if out.len() >= data.len() - data.len() / 8 { return Ok(None); }
    // The plain bytes are not kept anywhere else, so prove the frame first.
    let header = read_header(&mut &out[..])?;
    if decode(&out[HEADER_BYTES..], &header, prefix)? != data {
        return Err(invalid("frame does not reproduce the object"));
    }
    Ok(Some(out))
}

pub(crate) fn decode(frame: &[u8], header: &Header, base: &[u8]) -> io::Result<Vec<u8>> {
    let mut data = Vec::with_capacity(header.bytes.min(MAX_BYTES as u64) as usize);
    decode_to(frame, header, base, &mut data)?;
    Ok(data)
}

/// Decode without holding the frame or the result. The base has to be in
/// memory as a whole, and the decoder keeps a window over what it produced.
pub(crate) fn decode_to(frame: impl Read, header: &Header, base: &[u8], output: &mut impl Write) -> io::Result<()> {
    let frame = io::BufReader::new(frame);
    let mut decoder = if base.is_empty() {
        zstd::stream::read::Decoder::with_buffer(frame)?
    } else {
        zstd::stream::read::Decoder::with_ref_prefix(frame, base)?
    };
    decoder.window_log_max(27)?;
    // One byte past the declaration is enough to refuse a longer frame.
    if io::copy(&mut decoder.take(header.bytes + 1), output)? != header.bytes {
        return Err(invalid("length differs from its declaration"));
    }
    Ok(())
}

/// Write a frame without a base from a stream of any length, in fixed memory.
pub(crate) fn encode_stream(source: &mut impl Read, bytes: u64, out: impl Write) -> io::Result<()> {
    let mut out = out;
    out.write_all(MAGIC)?;
    out.write_all(&bytes.to_le_bytes())?;
    out.write_all(&[0u8; 32])?;
    let mut encoder = zstd::stream::write::Encoder::new(out, LEVEL)?;
    encoder.include_checksum(true)?;
    if io::copy(&mut source.take(bytes + 1), &mut encoder)? != bytes {
        return Err(invalid("source length changed"));
    }
    encoder.finish()?.flush()
}

pub(crate) type StreamDecoder = io::Take<zstd::stream::read::Decoder<'static, io::BufReader<std::fs::File>>>;

/// The bytes after a header without a base.
pub(crate) fn decode_stream(file: std::fs::File, header: &Header) -> io::Result<StreamDecoder> {
    Ok(zstd::stream::read::Decoder::new(file)?.take(header.bytes + 1))
}

pub(crate) fn needs_stream(header: &Header) -> bool { header.base.is_none() && header.bytes > MAX_BYTES as u64 }

/// Positions of one family's current chain that later objects may still use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Chain {
    next: u32,
    frames: Vec<(u32, Digest)>,
}

impl Chain {
    /// The base of the next object and its position. `None` starts a chain.
    pub(crate) fn base(&self) -> Option<&Digest> {
        if self.next == 0 || self.next >= CHAIN_LENGTH { return None; }
        let wanted = self.next & (self.next - 1);
        self.frames.iter().find(|(position, _)| *position == wanted).map(|(_, digest)| digest)
    }

    pub(crate) fn position(&self) -> u32 { self.next }

    /// Record the object just stored. A writer that lost the position to a
    /// concurrent one leaves the chain alone: its object is simply a leaf.
    pub(crate) fn push(&mut self, position: u32, base: Option<&Digest>, digest: &Digest) {
        if base.is_none() {
            *self = Self { next: 1, frames: vec![(0, digest.clone())] };
        } else if position == self.next {
            let kept = position & (position - 1);
            self.frames.retain(|(earlier, _)| *earlier <= kept);
            self.frames.push((position, digest.clone()));
            self.next += 1;
        }
    }
}

pub(crate) type Chains = HashMap<String, Chain>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chain_reaches_every_base_through_few_frames() {
        let digest = |n: u32| Digest::blake3(&n.to_le_bytes());
        let mut chain = Chain::default();
        let mut depth: Vec<usize> = Vec::new();
        for n in 0..CHAIN_LENGTH {
            let base = chain.base().cloned();
            assert_eq!(base.is_none(), n == 0, "position {n} has a base");
            depth.push(base.as_ref().map_or(0, |base| {
                1 + depth[(0..n).find(|earlier| digest(*earlier) == *base).unwrap() as usize]
            }));
            chain.push(chain.position(), base.as_ref(), &digest(n));
        }
        assert_eq!(depth.iter().max(), Some(&6));
        assert_eq!(chain.base(), None, "a full chain starts over");
    }
}
