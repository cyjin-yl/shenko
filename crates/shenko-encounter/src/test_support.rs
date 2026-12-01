//! Real keys and really signed cards for this crate's tests.

use crate::card::{Card, SignedCard};
use crate::key::SubjectKey;
use crate::lan::{Encounter, LAN_TRANSPORT};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};

/// A fresh Ed25519 key. Its file is removed once loaded: the key stays in
/// memory and the test leaves nothing behind.
pub(crate) fn key(name: &str) -> SubjectKey {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "shenko-encounter-test-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let key = SubjectKey::load_or_create(&dir.join("k.pk8")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    key
}

pub(crate) fn card(
    key: &SubjectKey,
    name: &str,
    capabilities: &[&str],
    nonce: &str,
    issued_at: i64,
) -> SignedCard {
    Card {
        v: 1,
        identity: key.identity().clone(),
        display_name: name.into(),
        capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
        endpoint: None,
        issued_at,
        nonce: nonce.into(),
    }
    .sign(key)
    .unwrap()
}

pub(crate) fn signed(key: &SubjectKey, name: &str, nonce: &str, issued_at: i64) -> SignedCard {
    card(key, name, &[], nonce, issued_at)
}

/// The encounter a LAN listener would report for `signed` heard at `at`.
pub(crate) fn encounter(signed: &SignedCard, at: i64) -> Encounter {
    let datagram = signed.to_bytes().unwrap();
    let verified = SignedCard::verify(&datagram, at).unwrap();
    Encounter {
        transport: LAN_TRANSPORT,
        peer: verified.card.identity.clone(),
        card: verified.card,
        signed: verified.signed,
        card_digest: verified.digest,
        datagram,
        source: SocketAddr::from((Ipv4Addr::new(192, 168, 7, 9), 47077)),
        observed_at: at,
    }
}
