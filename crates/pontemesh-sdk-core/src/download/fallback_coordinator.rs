use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::contracts::{AuthorizedSource, SourceType};
use crate::errors::PontemeshError;

/// How long a peer that failed is kept behind every other source.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

pub fn should_fallback(error: &PontemeshError) -> bool {
    !matches!(
        error,
        PontemeshError::Cancelled | PontemeshError::AccessDenied(_)
    )
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    Unavailable(Instant),
    Corrupted,
}

/// Remembers, for the duration of one transfer, which peers failed,
/// so the following fragments do not pay for the same failure again.
#[derive(Debug, Default)]
pub struct SourceHealth {
    faults: HashMap<String, Fault>,
}

impl SourceHealth {
    pub fn record_failure(&mut self, source: &AuthorizedSource, error: &PontemeshError) {
        self.record_failure_at(source, error, Instant::now());
    }

    /// Peers that served corrupted data are removed. Peers that recently
    /// failed are moved after all the others, so they remain a last resort.
    pub fn prioritize(&self, candidates: Vec<AuthorizedSource>) -> Vec<AuthorizedSource> {
        self.prioritize_at(candidates, Instant::now())
    }

    fn record_failure_at(
        &mut self,
        source: &AuthorizedSource,
        error: &PontemeshError,
        now: Instant,
    ) {
        if source.source_type != SourceType::Peer {
            return;
        }
        let fault = match error {
            PontemeshError::HashMismatch(_) => Fault::Corrupted,
            _ => Fault::Unavailable(now),
        };
        let entry = self.faults.entry(source.id.clone()).or_insert(fault);
        if !matches!(entry, Fault::Corrupted) {
            *entry = fault;
        }
    }

    fn prioritize_at(
        &self,
        candidates: Vec<AuthorizedSource>,
        now: Instant,
    ) -> Vec<AuthorizedSource> {
        let mut healthy = Vec::with_capacity(candidates.len());
        let mut cooling_down = Vec::new();
        for source in candidates {
            match self.faults.get(&source.id) {
                Some(Fault::Corrupted) => {}
                Some(Fault::Unavailable(since))
                    if now.saturating_duration_since(*since) < FAILURE_COOLDOWN =>
                {
                    cooling_down.push(source)
                }
                _ => healthy.push(source),
            }
        }
        healthy.append(&mut cooling_down);
        healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, source_type: SourceType) -> AuthorizedSource {
        AuthorizedSource {
            id: id.to_string(),
            source_type,
            endpoint: String::new(),
            peer_id: None,
            transport: None,
            priority: 1,
            expires_at: "2099-01-01T00:00:00Z".to_string(),
            available_fragments: vec![0],
        }
    }

    fn ids(sources: Vec<AuthorizedSource>) -> Vec<String> {
        sources.into_iter().map(|source| source.id).collect()
    }

    fn candidates() -> Vec<AuthorizedSource> {
        vec![
            source("a", SourceType::Peer),
            source("b", SourceType::Peer),
            source("origin", SourceType::Origin),
        ]
    }

    #[test]
    fn unavailable_peer_goes_last_and_returns_after_cooldown() {
        let mut health = SourceHealth::default();
        let start = Instant::now();
        let error = PontemeshError::NoSourceAvailable;
        health.record_failure_at(&source("a", SourceType::Peer), &error, start);

        assert_eq!(
            ids(health.prioritize_at(candidates(), start)),
            ["b", "origin", "a"]
        );
        assert_eq!(
            ids(health.prioritize_at(candidates(), start + FAILURE_COOLDOWN)),
            ["a", "b", "origin"]
        );
    }

    #[test]
    fn corrupted_peer_is_never_used_again() {
        let mut health = SourceHealth::default();
        let start = Instant::now();
        let peer = source("a", SourceType::Peer);
        health.record_failure_at(&peer, &PontemeshError::HashMismatch("bad".into()), start);
        health.record_failure_at(&peer, &PontemeshError::NoSourceAvailable, start);

        assert_eq!(
            ids(health.prioritize_at(candidates(), start + FAILURE_COOLDOWN)),
            ["b", "origin"]
        );
    }

    #[test]
    fn only_peers_are_penalized() {
        let mut health = SourceHealth::default();
        health.record_failure(
            &source("origin", SourceType::Origin),
            &PontemeshError::NoSourceAvailable,
        );

        assert_eq!(ids(health.prioritize(candidates())), ["a", "b", "origin"]);
    }
}
