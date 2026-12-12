//! Recent public attacks, shared by construction and defense.
use std::collections::{BTreeMap, BTreeSet};

use arena_core::event::{Event, EventKind};
use arena_core::types::{Faction, PortalId};

#[derive(Default)]
pub struct ThreatIndex {
    pub any_threat: bool,
    // Portal -> (hits since the last ownership change, first hit round).
    sieges: BTreeMap<PortalId, (u32, u32)>,
}

impl ThreatIndex {
    pub fn build(events: &[Event], round: u32, enemy: Faction, window: u32) -> Self {
        let mut index = Self::default();
        let mut last_change = BTreeMap::new();
        let mut attacked = BTreeSet::new();
        // The observation contains the full, chronological event history.
        let start = events.partition_point(|e| e.round < round.saturating_sub(window));
        for event in &events[start..] {
            match event.kind {
                EventKind::PortalCaptured { portal, .. }
                | EventKind::PortalNeutralized { portal, .. } => {
                    last_change.insert(portal, event.round);
                    attacked.remove(&portal);
                    index.sieges.remove(&portal);
                }
                EventKind::PortalAttacked {
                    faction, portal, ..
                } if faction == enemy && event.round < round => {
                    // A hit after a capture triggers defense immediately, but
                    // only full rounds of ownership count toward damage rate.
                    attacked.insert(portal);
                    if last_change.get(&portal) != Some(&event.round) {
                        let (hits, _) = index.sieges.entry(portal).or_insert((0, event.round));
                        *hits += 1;
                    }
                }
                _ => {}
            }
        }
        index.any_threat = !attacked.is_empty();
        index
    }

    pub fn under_siege(&self, portal: PortalId) -> bool {
        self.sieges.contains_key(&portal)
    }

    /// Assume one hit per round for a damaged but quiet anchor.
    pub fn damage_per_round(&self, portal: PortalId, round: u32, attack_damage: u32) -> u128 {
        let (hits, elapsed) = self
            .sieges
            .get(&portal)
            .map_or((1, 1), |&(hits, first)| (hits, round - first));
        (hits as u128 * attack_damage as u128)
            .div_ceil(elapsed as u128)
            .max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arena_core::types::AgentId;

    #[test]
    fn pressure_expires_and_recapture_resets_damage() {
        let enemy = Faction::Res;
        let portal = PortalId(0);
        let hit = Event {
            seq: 0,
            round: 4,
            kind: EventKind::PortalAttacked {
                faction: enemy,
                agent_id: AgentId(1),
                portal,
                damage: 20,
                hp_after: 80,
            },
        };
        let capture = Event {
            seq: 1,
            round: 5,
            kind: EventKind::PortalCaptured {
                faction: Faction::Enl,
                agent_id: AgentId(0),
                portal,
            },
        };
        let events = [hit, capture];
        let active = ThreatIndex::build(&events[..1], 6, enemy, 2);
        assert!(active.any_threat);
        assert_eq!(active.damage_per_round(portal, 6, 20), 10);
        assert!(!ThreatIndex::build(&events[..1], 7, enemy, 2).any_threat);
        let reset = ThreatIndex::build(&events, 6, enemy, 2);
        assert!(!reset.any_threat);
        assert!(!reset.under_siege(portal));
    }
}
