//! Field planning and capture estimates share the same undirected link geometry.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use arena_core::config::GameConfig;
use arena_core::geometry::area2;
use arena_core::observe::{LinkPublic, Observation, PortalPublic};
use arena_core::types::{Faction, PortalId};

use crate::common::{links_allow_path, map_allows_link, owners, portal};
use crate::value::FieldCandidate;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Blocked,
    Open,
    Owned,
}

/// Positions, faction and range are fixed for the match. Ownership changes
/// affect which vertices we can use, so filter those on each query.
#[derive(Default)]
pub struct LinkGeometry {
    paths: Vec<(PortalId, PortalId)>,
    links: Vec<LinkPublic>,
    edges: Vec<Vec<Edge>>,
}

impl LinkGeometry {
    pub fn refresh(&mut self, obs: &Observation, faction: Faction, cfg: &GameConfig) {
        let n = obs.portals.len();
        if self.edges.is_empty() {
            self.edges = vec![vec![Edge::Blocked; n]; n];
            for (i, a) in obs.portals.iter().enumerate() {
                for b in &obs.portals[i + 1..] {
                    if map_allows_link(obs, cfg, a, b) {
                        self.paths.push((a.id, b.id));
                    }
                }
            }
        } else if self.links == obs.links {
            return;
        }

        self.links.clone_from(&obs.links);
        for &(a, b) in &self.paths {
            let edge = if links_allow_path(obs, portal(obs, a), portal(obs, b)) {
                Edge::Open
            } else {
                Edge::Blocked
            };
            self.edges[a.0 as usize][b.0 as usize] = edge;
            self.edges[b.0 as usize][a.0 as usize] = edge;
        }
        for link in &obs.links {
            if link.faction == faction {
                let (a, b) = (link.id.min.0 as usize, link.id.max.0 as usize);
                self.edges[a][b] = Edge::Owned;
                self.edges[b][a] = Edge::Owned;
            }
        }
    }

    fn edge(&self, a: PortalId, b: PortalId) -> Edge {
        self.edges[a.0 as usize][b.0 as usize]
    }

    pub fn is_active(&self, obs: &Observation, faction: Faction, plan: &FieldCandidate) -> bool {
        let enemy = owners(faction).1;
        let [a, b, c] = plan.vertices;
        let edges = [self.edge(a, b), self.edge(a, c), self.edge(b, c)];
        !edges.contains(&Edge::Blocked)
            && edges.contains(&Edge::Open)
            && plan.vertices.iter().all(|&v| portal(obs, v).owner != enemy)
    }

    fn eligible(obs: &Observation, faction: Faction) -> impl Iterator<Item = &PortalPublic> {
        let enemy = owners(faction).1;
        obs.portals.iter().filter(move |p| p.owner != enemy)
    }

    /// Keep only the best unfinished fields, preferring more existing
    /// edges, larger area, then smaller vertex IDs. The heap root is worst.
    pub fn field_candidates(
        &self,
        obs: &Observation,
        faction: Faction,
        limit: usize,
    ) -> Vec<FieldCandidate> {
        let eligible: Vec<_> = Self::eligible(obs, faction).collect();
        let mut best = BinaryHeap::new();
        for (i, a) in eligible.iter().enumerate() {
            for (j, b) in eligible.iter().enumerate().skip(i + 1) {
                let ab = self.edge(a.id, b.id);
                if ab == Edge::Blocked {
                    continue;
                }
                for c in &eligible[j + 1..] {
                    let edges = [ab, self.edge(a.id, c.id), self.edge(b.id, c.id)];
                    if edges.contains(&Edge::Blocked) || edges == [Edge::Owned; 3] {
                        continue;
                    }
                    let area = area2(a.position, b.position, c.position);
                    if area == 0 {
                        continue;
                    }
                    let completed = edges.iter().filter(|&&e| e == Edge::Owned).count();
                    let key = (Reverse(completed), Reverse(area), [a.id, b.id, c.id]);
                    if best.len() < limit {
                        best.push(key);
                    } else if best.peek().is_some_and(|worst| key < *worst) {
                        *best.peek_mut().unwrap() = key;
                    }
                }
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|(_, Reverse(area2), vertices)| FieldCandidate { vertices, area2 })
            .collect()
    }

    /// Capture gain counts only triangles with three new links.
    pub fn capture_area(&self, obs: &Observation, faction: Faction, target: PortalId) -> u64 {
        let center = portal(obs, target).position;
        let neighbors: Vec<_> = Self::eligible(obs, faction)
            .filter(|p| self.edge(target, p.id) == Edge::Open)
            .collect();
        let mut best = 0;
        for (i, a) in neighbors.iter().enumerate() {
            for b in &neighbors[i + 1..] {
                if self.edge(a.id, b.id) == Edge::Open {
                    best = best.max(area2(center, a.position, b.position));
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arena_core::types::{Coord, LinkId, Owner};

    #[test]
    fn ranked_fields_follow_link_and_owner_changes() {
        let cfg = GameConfig::default();
        let faction = Faction::Enl;
        let mut obs = Observation {
            round: 1,
            portals: [(0, 0), (10_000, 0), (10_000, 10_000), (0, 10_000)]
                .into_iter()
                .enumerate()
                .map(|(i, (x, y))| PortalPublic {
                    id: PortalId(i as u32),
                    position: Coord::new(x, y),
                    owner: Owner::Enl,
                    hp: cfg.portal_max_hp,
                })
                .collect(),
            links: vec![],
            fields: vec![],
            events: vec![],
            scores: Default::default(),
            own_agents: vec![],
        };
        let mut geometry = LinkGeometry::default();
        geometry.refresh(&obs, faction, &cfg);
        // Four equal triangles. The vertex order decides the cutoff.
        let first = geometry.field_candidates(&obs, faction, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].vertices, [0, 1, 2].map(PortalId));

        // The other diagonal blocks the first plan and can itself be reused.
        obs.links.push(LinkPublic {
            id: LinkId::new(PortalId(1), PortalId(3)).unwrap(),
            faction,
        });
        geometry.refresh(&obs, faction, &cfg);
        assert!(!geometry.is_active(&obs, faction, &first[0]));
        let fields = geometry.field_candidates(&obs, faction, 4);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].vertices, [0, 1, 3].map(PortalId));

        obs.links.clear();
        geometry.refresh(&obs, faction, &cfg);
        assert!(geometry.is_active(&obs, faction, &first[0]));
        obs.portals[0].owner = Owner::Res;
        geometry.refresh(&obs, faction, &cfg);
        assert!(!geometry.is_active(&obs, faction, &first[0]));
        assert_eq!(geometry.field_candidates(&obs, faction, 4).len(), 1);
        assert_eq!(
            geometry.capture_area(&obs, faction, PortalId(0)),
            100_000_000
        );
    }
}
