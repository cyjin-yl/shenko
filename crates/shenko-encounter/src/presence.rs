//! Which sightings are new encounters (decision 0008 §4).
//!
//! A peer re-signs its beacon with a fresh nonce every few minutes, so every
//! datagram is a distinct verified card. Recording each one would grow the
//! subject's experience without bound and wake it on every beacon. An
//! episode is the unit that is remembered instead: one per (transport, peer
//! key), which stays open while the peer keeps being heard with the same
//! public card content.
//!
//! This is pure policy. It reads no clock (only [`Encounter::observed_at`])
//! and does no I/O, so the same sightings always give the same answers.

use crate::card::{Card, MAX_AGE_SECS};
use crate::key::PublicIdentity;
use crate::lan::Encounter;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

/// The bounds of the episode policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresenceBounds {
    /// A peer unheard for longer than this starts a new episode. The default
    /// reuses the card validity window rather than inventing another bound.
    pub absence_secs: i64,
    /// How many peers are tracked; the least recently seen one is forgotten
    /// first.
    pub max_peers: usize,
    /// How many new episodes may open per window. A LAN attacker can mint
    /// unlimited keys, so a flood is bounded here rather than in the subject.
    pub new_episodes_per_window: usize,
    pub window_secs: i64,
}

impl Default for PresenceBounds {
    /// These numbers are first estimates; no long run has measured them yet.
    fn default() -> Self {
        Self {
            absence_secs: MAX_AGE_SECS,
            max_peers: 1024,
            new_episodes_per_window: 16,
            window_secs: 60,
        }
    }
}

/// What one verified sighting means for the episode policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sighting {
    /// A new encounter: the first sighting since this process started, the
    /// first after an absence, or a change of the peer's public card content.
    NewEpisode,
    /// The peer is still here with the same card content.
    Continuing,
    /// It would open a new episode, but the window's budget is spent. It is
    /// not remembered, so the peer is tried again on its next beacon.
    OverBudget,
}

#[derive(Debug, Clone, Copy)]
struct Peer {
    last_seen: i64,
    content: [u8; 32],
}

/// In-memory episode state for one listener.
#[derive(Debug)]
pub struct Presence {
    bounds: PresenceBounds,
    /// Ordered, so the least recently seen peer is chosen the same way on
    /// every run even when several were last seen in the same second.
    peers: BTreeMap<(&'static str, PublicIdentity), Peer>,
    /// When the episodes inside the current window opened, oldest first.
    opened: VecDeque<i64>,
}

impl Presence {
    pub fn new(bounds: PresenceBounds) -> Self {
        Self {
            bounds,
            peers: BTreeMap::new(),
            opened: VecDeque::new(),
        }
    }

    /// Classify one verified sighting and update the episode state.
    pub fn observe(&mut self, encounter: &Encounter) -> Sighting {
        let now = encounter.observed_at;
        let key = (encounter.transport, encounter.peer.clone());
        let content = content_digest(&encounter.card);
        if let Some(peer) = self.peers.get_mut(&key)
            && peer.content == content
            && now - peer.last_seen <= self.bounds.absence_secs
        {
            peer.last_seen = peer.last_seen.max(now);
            return Sighting::Continuing;
        }
        while self
            .opened
            .front()
            .is_some_and(|opened| now - opened >= self.bounds.window_secs)
        {
            self.opened.pop_front();
        }
        if self.opened.len() >= self.bounds.new_episodes_per_window {
            return Sighting::OverBudget;
        }
        self.opened.push_back(now);
        if !self.peers.contains_key(&key) && self.peers.len() >= self.bounds.max_peers {
            let least_recent = self
                .peers
                .iter()
                .min_by_key(|(_, peer)| peer.last_seen)
                .map(|(key, _)| key.clone());
            if let Some(least_recent) = least_recent {
                self.peers.remove(&least_recent);
            }
        }
        self.peers.insert(
            key,
            Peer {
                last_seen: now,
                content,
            },
        );
        Sighting::NewEpisode
    }
}

/// The public content an episode is about: everything on the card except its
/// identity, issue time and nonce, which change on every beacon.
fn content_digest(card: &Card) -> [u8; 32] {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, card.display_name.as_bytes());
    hasher.update((card.capabilities.len() as u64).to_be_bytes());
    for capability in &card.capabilities {
        field(&mut hasher, capability.as_bytes());
    }
    match &card.endpoint {
        Some(endpoint) => {
            hasher.update([1]);
            field(&mut hasher, endpoint.as_bytes());
        }
        None => hasher.update([0]),
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{encounter, key, signed};

    #[test]
    fn one_episode_per_peer_until_absence_or_card_change_within_budget() {
        let (a, b, c) = (key("presence-a"), key("presence-b"), key("presence-c"));
        let mut presence = Presence::new(PresenceBounds {
            absence_secs: MAX_AGE_SECS,
            max_peers: 2,
            new_episodes_per_window: 2,
            window_secs: 60,
        });
        let t = 1_800_000_000;
        let mut seen = |key: &crate::SubjectKey, name: &str, nonce: &str, at: i64| {
            presence.observe(&encounter(&signed(key, name, nonce, at), at))
        };

        // Re-signed beacons with the same content continue one episode.
        assert_eq!(seen(&a, "A", "1", t), Sighting::NewEpisode);
        assert_eq!(seen(&a, "A", "2", t + 10), Sighting::Continuing);
        assert_eq!(seen(&a, "A", "3", t + 20), Sighting::Continuing);
        // B is independent of A; both fit the window's budget of two.
        assert_eq!(seen(&b, "B", "1", t + 30), Sighting::NewEpisode);
        // A renamed is a new episode, but the window's budget is spent: it is
        // not remembered, so its next beacon after the window still counts.
        assert_eq!(seen(&a, "A2", "4", t + 40), Sighting::OverBudget);
        assert_eq!(seen(&a, "A2", "5", t + 61), Sighting::NewEpisode);
        assert_eq!(seen(&a, "A2", "6", t + 70), Sighting::Continuing);
        // At max_peers the least recently seen peer (B) is forgotten, so its
        // next sighting is new although it is inside B's absence window.
        assert_eq!(seen(&c, "C", "1", t + 130), Sighting::NewEpisode);
        assert_eq!(seen(&a, "A2", "7", t + 131), Sighting::Continuing);
        assert_eq!(seen(&b, "B", "2", t + 140), Sighting::NewEpisode);
        // More than MAX_AGE_SECS unseen opens a new episode for the same card.
        let back = t + 131 + MAX_AGE_SECS + 1;
        assert_eq!(seen(&a, "A2", "8", back), Sighting::NewEpisode);
        assert_eq!(seen(&a, "A2", "9", back + 1), Sighting::Continuing);
    }
}
