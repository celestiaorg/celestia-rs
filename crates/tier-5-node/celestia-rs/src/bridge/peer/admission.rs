//! Stream and large response limits shared by every connection of a DA peer.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// A Go DAS worker opens a stream per sample. Allow a batch while leaving
// at least half the admissions for other peers, across all connections.
const MAX_STREAMS: usize = 64;
const MAX_STREAMS_PER_PEER: usize = MAX_STREAMS / 2;

struct PeerSlots {
    streams: Arc<Semaphore>,
    large_response: Semaphore,
}

pub(super) struct Admission {
    _global: OwnedSemaphorePermit,
    _stream: OwnedSemaphorePermit,
    peer: Arc<PeerSlots>,
}

impl Admission {
    pub(super) fn large_response(&self) -> &Semaphore {
        &self.peer.large_response
    }
}

pub(super) struct Admissions {
    global: Arc<Semaphore>,
    peers: HashMap<libp2p::PeerId, Weak<PeerSlots>>,
}

impl Admissions {
    pub(super) fn new() -> Self {
        Self {
            global: Arc::new(Semaphore::new(MAX_STREAMS)),
            peers: HashMap::new(),
        }
    }

    pub(super) fn try_acquire(&mut self, id: libp2p::PeerId) -> Option<Admission> {
        let global = self.global.clone().try_acquire_owned().ok()?;
        let peer = self
            .peers
            .get(&id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                // Each live entry owns at least one global permit.
                self.peers.retain(|_, peer| peer.strong_count() > 0);
                let slots = Arc::new(PeerSlots {
                    streams: Arc::new(Semaphore::new(MAX_STREAMS_PER_PEER)),
                    large_response: Semaphore::new(1),
                });
                self.peers.insert(id, Arc::downgrade(&slots));
                slots
            });
        let stream = peer.streams.clone().try_acquire_owned().ok()?;
        Some(Admission {
            _global: global,
            _stream: stream,
            peer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};

    // A full batch from one peer leaves stream and large-response capacity
    // for another. Finishing streams must also retire their peer entries.
    #[test]
    fn stream_slots_are_shared_across_connections_per_peer() -> Result<()> {
        let mut admissions = Admissions::new();
        let id = libp2p::PeerId::random();
        let batch = (0..MAX_STREAMS_PER_PEER)
            .map(|_| admissions.try_acquire(id).context("sample admission"))
            .collect::<Result<Vec<_>>>()?;
        assert!(admissions.try_acquire(id).is_none());
        let other = admissions
            .try_acquire(libp2p::PeerId::random())
            .context("other peer")?;
        let large = batch[0].large_response().try_acquire()?;
        assert!(batch[1].large_response().try_acquire().is_err());
        assert!(other.large_response().try_acquire().is_ok());
        drop(large);
        drop((batch, other));
        assert_eq!(admissions.global.available_permits(), MAX_STREAMS);
        assert!(admissions.try_acquire(id).is_some());
        assert_eq!(admissions.peers.len(), 1);
        Ok(())
    }
}
