//! Ephemeral first-pass identities. Only durable dispositions resolve an offered core.
use super::ingest::Source;
use audio_capture::live_wire::MAX_LIVE_SOURCES;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Key {
    pub source: u16,
    pub first: u64,
}

#[derive(Default)]
pub(super) struct Hypotheses {
    // At most one attempt per source can await its durable disposition. The
    // recognizer mailbox further limits in-flight computation to one per interval.
    by_source: [Option<u64>; MAX_LIVE_SOURCES],
}

impl Hypotheses {
    pub fn pending(&self, source: u16) -> bool {
        self.by_source[usize::from(source)].is_some()
    }

    pub fn offered(&mut self, key: Key) {
        let slot = &mut self.by_source[usize::from(key.source)];
        debug_assert!(slot.is_none());
        *slot = Some(key.first);
    }

    pub fn current(&self, key: Key, tracks: &[Source]) -> bool {
        let source = usize::from(key.source);
        self.by_source[source] == Some(key.first) && tracks[source].growing(key.first)
    }

    pub fn resolve(&mut self, source: usize, first: u64, end: u64) -> Option<Key> {
        // An aggregated backlog gap can cover the key without starting at it.
        let slot = &mut self.by_source[source];
        if slot.is_some_and(|key| (first..end).contains(&key)) {
            slot.take().map(|first| Key {
                source: source as u16,
                first,
            })
        } else {
            None
        }
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Key> + '_ {
        self.by_source
            .iter_mut()
            .enumerate()
            .filter_map(|(source, slot)| {
                slot.take().map(|first| Key {
                    source: source as u16,
                    first,
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::ingest::{CHUNK, RATE};

    #[test]
    fn closed_or_sealed_pcm_rejects_a_late_first_pass_before_final_reply() {
        let key = Key {
            source: 0,
            first: 41,
        };
        for length in [CHUNK, 2 * RATE + 731] {
            let pcm = vec![11; length];
            let mut tracks = [Source::new(0, key.first, false)];
            let mut pieces = Vec::new();
            tracks[0]
                .audio(key.first, &pcm[..2 * RATE], &mut pieces)
                .unwrap();
            let mut hypotheses = Hypotheses::default();
            hypotheses.offered(key);
            assert!(hypotheses.current(key, &tracks));

            tracks[0]
                .audio(key.first + (2 * RATE) as u64, &pcm[2 * RATE..], &mut pieces)
                .unwrap();
            if length < CHUNK {
                tracks[0].seal(&mut pieces);
            }
            assert!(!hypotheses.current(key, &tracks));
            let final_piece = &pieces[0];
            assert_eq!(
                hypotheses.resolve(final_piece.source, final_piece.first, final_piece.end),
                Some(key)
            );
            assert_eq!(
                hypotheses.resolve(final_piece.source, final_piece.first, final_piece.end),
                None
            );
        }
    }

    #[test]
    fn a_backlog_gap_or_interval_cancel_retracts_only_its_own_keys() {
        let first = 41;
        let app = Key { source: 0, first };
        let mic = Key { source: 1, first };
        let mut hypotheses = Hypotheses::default();
        hypotheses.offered(app);
        hypotheses.offered(mic);
        assert_eq!(hypotheses.resolve(0, first - 5, first), None);
        assert_eq!(hypotheses.resolve(0, first - 5, first + 5), Some(app));
        assert_eq!(hypotheses.drain().collect::<Vec<_>>(), [mic]);
        assert!(hypotheses.drain().next().is_none());
    }
}
