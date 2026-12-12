//! Integer estimates for field income, attack denial, and extra income from rescue.
//! These are bounded heuristics over legal observations, not optimal-play guarantees.

use std::collections::BTreeSet;

use crate::opponent::ThreatIndex;
use arena_core::config::GameConfig;
use arena_core::geometry::{ceil_integer_sqrt, dist2};
use arena_core::observe::{AgentPrivate, Observation, PortalPublic};
use arena_core::types::{AgentId, Coord, Faction, LinkId, PortalId};

use crate::common::owners;

/// Integer heuristic weights and search bounds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ValueParams {
    /// Income horizon cap (rounds): no candidate is credited with more
    /// future income than this, even early in a long match.
    pub horizon_cap_rounds: u32,
    /// How recent (rounds, inclusive) an enemy attack must be to count as
    /// pressure on a portal.
    pub threat_window_rounds: u32,
    /// Income-rounds discounted per candidate vertex under recent enemy
    /// attack (loss risk).
    pub risk_rounds_per_threatened_vertex: u32,
    /// An own anchor is defense-urgent below this share (permille) of
    /// `PORTAL_MAX_HP` (or under attack inside the threat window).
    pub defend_hp_permille: u32,
    /// Share (permille) of the best new own field through a portal
    /// credited as capture gain.
    pub capture_gain_share_permille: u32,
    /// Cost of one unit of Supply spent on RECHARGE, in permille of one
    /// round of opportunity income.
    pub supply_cost_permille: u32,
    /// Compute bound: how many ranked field candidates one decision keeps.
    pub max_field_candidates: usize,
}

impl Default for ValueParams {
    fn default() -> Self {
        ValueParams {
            horizon_cap_rounds: 100,
            threat_window_rounds: 8,
            risk_rounds_per_threatened_vertex: 10,
            defend_hp_permille: 500,
            capture_gain_share_permille: 500,
            supply_cost_permille: 500,
            max_field_candidates: 24,
        }
    }
}

/// The shared conversion terms every opportunity-cost deduction goes
/// through: how many rounds of income the model still credits, and how
/// much score2 one round of an agent's time is worth against its best
/// forgone alternative.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Economy {
    /// Remaining income horizon (rounds) the model credits.
    pub horizon_rounds: u32,
    /// Score2 forgone per round of agent time (the best pending build
    /// option's per-round income).
    pub opportunity_per_round: u64,
}

impl Economy {
    /// Derives the economy at `round`: the horizon is the remaining match
    /// length capped by `params.horizon_cap_rounds` (never zero before the
    /// final round settles); the opportunity rate is the caller's best
    /// pending own field area2 (score2 per round).
    pub fn for_round(
        cfg: &GameConfig,
        round: u32,
        params: &ValueParams,
        best_pending_own_area2: u64,
    ) -> Economy {
        Economy {
            horizon_rounds: horizon_rounds(cfg, round, params),
            opportunity_per_round: best_pending_own_area2,
        }
    }
}

/// A viable own-faction field candidate: three distinct portals whose
/// three link pairs are all buildable this round (the frozen
/// `search_triangle` edge definition) with the triangle's exact integer
/// `area2`. Vertices are canonical ascending.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct FieldCandidate {
    pub vertices: [PortalId; 3],
    pub area2: u64,
}

// ---------------------------------------------------------------------
// Small shared helpers (all integer, all saturating)
// ---------------------------------------------------------------------

/// Clamps an i128 intermediate into the i64 score domain.
fn sat_i64(value: i128) -> i64 {
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Whole rounds an agent needs to cover `from -> to` at one round's
/// MOVE_BUDGET (ceil of the exact integer distance). Public: the builder
/// core and policy overlays reuse the same travel estimate.
pub fn travel_rounds_between(from: Coord, to: Coord, budget_cm: u32) -> u32 {
    if budget_cm == 0 {
        return u32::MAX; // GameConfig::validate rejects this; stay total
    }
    let distance = ceil_integer_sqrt(dist2(from, to).max(0) as u64);
    distance.div_ceil(budget_cm as u64).min(u32::MAX as u64) as u32
}

/// The position view of `portal` in `obs` (portals are dense by map
/// construction; `None` only for a caller-side id bug).
fn view(obs: &Observation, portal: PortalId) -> Option<&PortalPublic> {
    obs.portals.get(portal.0 as usize)
}

/// Minimum whole rounds any own agent needs to reach `portal` (u32::MAX
/// when the faction has no agents or the portal is unknown — a candidate
/// no agent can reach scores accordingly).
pub fn travel_rounds_to(obs: &Observation, cfg: &GameConfig, portal: PortalId) -> u32 {
    let Some(target) = view(obs, portal) else {
        return u32::MAX;
    };
    obs.own_agents
        .iter()
        .map(|agent| travel_rounds_between(agent.position, target.position, cfg.move_budget_cm))
        .min()
        .unwrap_or(u32::MAX)
}

/// The binding travel estimate of a candidate: the rounds until EVERY
/// station can be occupied — the max over vertices of the per-vertex
/// nearest-agent travel.
pub fn travel_rounds_to_triangle(
    obs: &Observation,
    cfg: &GameConfig,
    vertices: &[PortalId; 3],
) -> u32 {
    vertices
        .iter()
        .map(|&v| travel_rounds_to(obs, cfg, v))
        .max()
        .unwrap_or(u32::MAX)
}

/// Key-acquisition cost (rounds): the field plan consumes one Key of each
/// vertex as a link target; every vertex no own agent currently holds a
/// Key of costs one HACK cooldown period (the conservative yield-1
/// estimate over the public inventory only).
pub fn key_rounds(
    obs: &Observation,
    _faction: Faction,
    cfg: &GameConfig,
    candidate: &FieldCandidate,
) -> u32 {
    let mut rounds = 0u32;
    for &vertex in &candidate.vertices {
        let held = obs
            .own_agents
            .iter()
            .any(|agent| agent.keys.get(&vertex).copied().unwrap_or(0) >= 1);
        if !held {
            rounds = rounds.saturating_add(cfg.hack_cooldown_rounds);
        }
    }
    rounds
}

/// Link-ordering cost (rounds): every link pair with a vertex not yet
/// owned by `faction` has to wait for that Capture before its Link can be
/// emitted (a link requires both portals owned).
pub fn link_order_rounds(obs: &Observation, faction: Faction, candidate: &FieldCandidate) -> u32 {
    let (own, _) = owners(faction);
    let [a, b, c] = candidate.vertices;
    let mut waiting = 0u32;
    for (x, y) in [(a, b), (a, c), (b, c)] {
        let own_both = [x, y]
            .iter()
            .all(|&v| view(obs, v).is_some_and(|p| p.owner == own));
        if !own_both {
            waiting += 1;
        }
    }
    waiting
}

/// The income horizon at `round`: the remaining match length (this round
/// inclusive) capped by the recorded parameter.
pub fn horizon_rounds(cfg: &GameConfig, round: u32, params: &ValueParams) -> u32 {
    let remaining = cfg.total_rounds.saturating_sub(round) + 1;
    params.horizon_cap_rounds.min(remaining)
}

/// Whole attacks needed to bring a portal from `hp` to zero at the current
/// ATTACK_DAMAGE.
pub fn attacks_needed(hp: u32, cfg: &GameConfig) -> u32 {
    hp.div_ceil(cfg.attack_damage.max(1))
}

/// The actual approach cost of one prospective attacker.
#[derive(Clone, Copy, Debug)]
pub struct AttackArrival {
    pub agent: AgentId,
    pub movement_rounds: u32,
}

impl AttackArrival {
    pub fn for_agent(
        agent: &AgentPrivate,
        target: Coord,
        cfg: &GameConfig,
        horizon: u32,
    ) -> Option<Self> {
        crate::common::movement_rounds_to_within(
            agent.position,
            target,
            cfg.portal_operation_range_cm,
            cfg.move_budget_cm,
            horizon,
        )
        .map(|movement_rounds| Self {
            agent: agent.id,
            movement_rounds,
        })
    }

    pub fn first_attack_delay(self) -> u32 {
        self.movement_rounds.saturating_sub(1)
    }
}

/// The same whole-team estimate is used before and after allocation.
/// None means the team cannot finish in time or contains a late member
/// who contributes no necessary damage. Non-positive net value cannot
/// justify spending these agents instead of their building opportunity.
pub fn strike_value(
    economy: &Economy,
    income_per_round: u128,
    needed: u32,
    team: &[AttackArrival],
) -> Option<i128> {
    let finish = (0..economy.horizon_rounds).find(|&round| {
        team.iter()
            .map(|agent| {
                round
                    .saturating_add(1)
                    .saturating_sub(agent.first_attack_delay()) as u64
            })
            .sum::<u64>()
            >= needed as u64
    })?;
    if team.iter().any(|agent| agent.first_attack_delay() > finish) {
        return None;
    }
    let travel: u128 = team.iter().map(|agent| agent.movement_rounds as u128).sum();
    Some(
        income_per_round as i128 * (economy.horizon_rounds - finish) as i128
            - (travel + needed as u128) as i128 * economy.opportunity_per_round as i128,
    )
}

// ---------------------------------------------------------------------
// Field candidate generation
// ---------------------------------------------------------------------

/// Rank the shortlisted fields by expected income and break ties by vertex IDs.
pub fn rank_field_candidates(
    geometry: &crate::geometry::LinkGeometry,
    threats: &ThreatIndex,
    obs: &Observation,
    faction: Faction,
    cfg: &GameConfig,
    params: &ValueParams,
) -> Vec<(i64, FieldCandidate)> {
    let mut ranked: Vec<(i64, FieldCandidate)> = geometry
        .field_candidates(obs, faction, params.max_field_candidates)
        .into_iter()
        .map(|candidate| {
            (
                field_value(obs, faction, cfg, params, threats, &candidate),
                candidate,
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.vertices.cmp(&b.1.vertices)));
    ranked
}

// ---------------------------------------------------------------------
// Task value estimates
// ---------------------------------------------------------------------

/// FIELD value: the candidate's expected area-time income — `area2` times
/// the horizon net of every setup deduction, each deduction expressed as
/// rounds of the candidate's own income:
///
/// - travel ([`travel_rounds_to_triangle`]): rounds until every station
///   can be occupied;
/// - key acquisition ([`key_rounds`]): HACK cooldowns for missing target
///   keys;
/// - link ordering ([`link_order_rounds`]): link pairs waiting on
///   captures;
/// - loss risk: income-rounds discounted per vertex
///   under recent enemy attack (public event history).
///
/// May be negative: a candidate whose setup outlasts its horizon destroys
/// income, and ranks below every candidate that does not.
pub fn field_value(
    obs: &Observation,
    faction: Faction,
    cfg: &GameConfig,
    params: &ValueParams,
    threats: &ThreatIndex,
    candidate: &FieldCandidate,
) -> i64 {
    let risk = candidate
        .vertices
        .iter()
        .filter(|&&v| threats.under_siege(v))
        .count() as u32
        * params.risk_rounds_per_threatened_vertex;
    let horizon = horizon_rounds(cfg, obs.round, params) as i64;
    let [a, b, c] = candidate.vertices;
    let pending: Vec<_> = [(a, b), (a, c), (b, c)]
        .into_iter()
        .filter(|&(s, t)| {
            !obs.links
                .iter()
                .any(|link| link.faction == faction && link.id == LinkId::new(s, t).unwrap())
        })
        .collect();
    if let [(source, target)] = pending.as_slice() {
        let delay = obs
            .own_agents
            .iter()
            .flat_map(|agent| {
                [(*source, *target), (*target, *source)]
                    .into_iter()
                    .filter_map(move |(s, t)| {
                        crate::common::link_completion_delay(
                            obs,
                            owners(faction).0,
                            cfg,
                            agent,
                            s,
                            t,
                        )
                    })
            })
            .min();
        if let Some(delay) = delay {
            let saved_rounds = horizon
                .saturating_sub(delay as i64)
                .saturating_sub(risk as i64);
            return sat_i64(candidate.area2 as i128 * saved_rounds as i128);
        }
    }
    let setup = [
        travel_rounds_to_triangle(obs, cfg, &candidate.vertices),
        key_rounds(obs, faction, cfg, candidate),
        link_order_rounds(obs, faction, candidate),
        risk,
    ]
    .iter()
    .fold(0i64, |sum, rounds| sum.saturating_add(*rounds as i64));
    sat_i64(candidate.area2 as i128 * horizon.saturating_sub(setup) as i128)
}

/// Income denied or unlocked for each round after neutralization.
pub fn attack_income_per_round(
    obs: &Observation,
    faction: Faction,
    geometry: &crate::geometry::LinkGeometry,
    params: &ValueParams,
    portal: PortalId,
) -> u128 {
    let denied: u128 = obs
        .fields
        .iter()
        .filter(|field| field.faction == faction.opposite() && field.id.contains(portal))
        .map(|field| field.area2 as u128)
        .sum();
    denied
        + geometry.capture_area(obs, faction, portal) as u128
            * params.capture_gain_share_permille as u128
            / 1000
}

/// Scores the actual prospective defender, including remote Key access,
/// Supply and its own arrival deadline. The event index is shared across
/// every candidate in one observation; the allocator never substitutes
/// another agent's shorter journey for the executor's journey.
pub struct DefenseModel<'a> {
    obs: &'a Observation,
    faction: Faction,
    cfg: &'a GameConfig,
    params: &'a ValueParams,
    economy: &'a Economy,
    threats: &'a ThreatIndex,
}

impl<'a> DefenseModel<'a> {
    pub fn new(
        obs: &'a Observation,
        faction: Faction,
        cfg: &'a GameConfig,
        params: &'a ValueParams,
        economy: &'a Economy,
        threats: &'a ThreatIndex,
    ) -> Self {
        Self {
            obs,
            faction,
            cfg,
            params,
            economy,
            threats,
        }
    }

    pub fn value(&self, agent: &AgentPrivate, portal: PortalId) -> i64 {
        let Some(target) = view(self.obs, portal) else {
            return i64::MIN;
        };
        if target.owner != owners(self.faction).0
            || target.hp >= self.cfg.portal_max_hp
            || agent.supply < self.cfg.recharge_cost_supply
        {
            return 0;
        }
        let preserved_area: u128 = self
            .obs
            .fields
            .iter()
            .filter(|f| f.faction == self.faction && f.id.contains(portal))
            .map(|f| f.area2 as u128)
            .sum();
        if preserved_area == 0 {
            return 0;
        }
        let hp_low = target.hp as u64 * 1000
            < self.cfg.portal_max_hp as u64 * self.params.defend_hp_permille as u64;
        if !hp_low && !self.threats.under_siege(portal) {
            return 0;
        }
        let travel = if agent.keys.get(&portal).copied().unwrap_or(0) > 0 {
            0
        } else {
            let Some(moves) = crate::common::movement_rounds_to_within(
                agent.position,
                target.position,
                self.cfg.portal_operation_range_cm,
                self.cfg.move_budget_cm,
                self.cfg.total_rounds.saturating_sub(self.obs.round) + 1,
            ) else {
                return 0;
            };
            moves
        };
        // Move is auxiliary: reaching operation range permits Recharge in
        // the same stream, exactly as for Attack. Only earlier moves delay it.
        let delay = travel.saturating_sub(1);
        let arrival = delay.saturating_add(1);
        // Credit only the extra lifetime bought by THIS Recharge. Under
        // observed pressure use its settled damage rate; a damaged, quiet
        // anchor uses one attack per round as a conservative reserve value.
        let damage = self
            .threats
            .damage_per_round(portal, self.obs.round, self.cfg.attack_damage);
        let arrival_hp = (target.hp as u128).saturating_sub(damage * delay as u128);
        if arrival_hp == 0 {
            return 0;
        }
        // Arrival may be the nominal collapse round: a defender acting
        // first can still rescue it. Evaluate initiative at that round,
        // after charging the damage received during earlier movement.
        let acts_first =
            (self.obs.round.saturating_add(delay) % 2 == 1) == (self.faction == Faction::Enl);
        if !acts_first
            && self.threats.under_siege(portal)
            && arrival_hp <= self.cfg.attack_damage as u128
        {
            return 0;
        }
        let remaining = self.economy.horizon_rounds.saturating_sub(delay) as u128;
        let unassisted = arrival_hp.saturating_sub(1) / damage;
        let heal = (self.cfg.recharge_amount as u128)
            .min((self.cfg.portal_max_hp as u128).saturating_sub(arrival_hp));
        let assisted = (arrival_hp + heal).saturating_sub(1) / damage;
        let preserved = preserved_area
            * assisted
                .min(remaining)
                .saturating_sub(unassisted.min(remaining));
        let action_cost = arrival as u128 * self.economy.opportunity_per_round as u128;
        let supply_cost = self.cfg.recharge_cost_supply as u128
            * self.params.supply_cost_permille as u128
            * self.economy.opportunity_per_round as u128
            / 1000;
        sat_i64((preserved as i128 - action_cost as i128 - supply_cost as i128) / arrival as i128)
    }

    /// Net value of one explicitly coordinated same-round rescue. This is
    /// one batch of Recharge actions, not a promise of free future upkeep.
    /// Remote Keys or one Move must make every member available now. Heals
    /// are interleaved with estimated pressure using faction initiative
    /// and an attack-first enemy queue (the actual future queue is unknown);
    /// a dead anchor cannot be revived. Capacity is also bounded by the
    /// observed missing HP: predicted hits are not guaranteed to occur
    /// between allies (or at all), so they cannot justify a redundant heal.
    pub fn coordinated_value(&self, agents: &[AgentId], portal: PortalId) -> i64 {
        if self.cfg.attack_damage == 0 || self.cfg.recharge_amount == 0 {
            return 0;
        }
        if agents.len() == 1 {
            return self
                .obs
                .own_agents
                .iter()
                .find(|a| a.id == agents[0])
                .map_or(0, |agent| self.value(agent, portal));
        }
        let Some(target) = view(self.obs, portal) else {
            return 0;
        };
        if agents.is_empty()
            || target.owner != owners(self.faction).0
            || target.hp >= self.cfg.portal_max_hp
        {
            return 0;
        }
        let missing_hp = self.cfg.portal_max_hp.saturating_sub(target.hp) as u128;
        if (agents.len() - 1) as u128 * self.cfg.recharge_amount as u128 >= missing_hp {
            return 0;
        }
        let hp_low = target.hp as u64 * 1000
            < self.cfg.portal_max_hp as u64 * self.params.defend_hp_permille as u64;
        if !hp_low && !self.threats.under_siege(portal) {
            return 0;
        }
        if agents.iter().any(|id| {
            self.obs
                .own_agents
                .iter()
                .find(|a| a.id == *id)
                .is_none_or(|a| !self.available_now(a, portal))
        }) {
            return 0;
        }
        if agents.iter().copied().collect::<BTreeSet<_>>().len() != agents.len() {
            return 0;
        }
        let area: u128 = self
            .obs
            .fields
            .iter()
            .filter(|f| f.faction == self.faction && f.id.contains(portal))
            .map(|f| f.area2 as u128)
            .sum();
        if area == 0 {
            return 0;
        }
        let damage = self
            .threats
            .damage_per_round(portal, self.obs.round, self.cfg.attack_damage);
        let own_first = (self.obs.round % 2 == 1) == (self.faction == Faction::Enl);
        if !own_first && self.threats.under_siege(portal) && target.hp <= self.cfg.attack_damage {
            return 0;
        }
        let mut hp = target.hp as u128;
        let mut pending_damage = damage;
        let mut healed = 0;
        let mut own_turn = own_first;
        while pending_damage > 0 || healed < agents.len() {
            if own_turn && healed < agents.len() {
                let next =
                    (hp + self.cfg.recharge_amount as u128).min(self.cfg.portal_max_hp as u128);
                if next == hp {
                    return 0;
                }
                hp = next;
                healed += 1;
            } else if !own_turn && pending_damage > 0 {
                let hit = pending_damage.min(self.cfg.attack_damage as u128);
                hp = hp.saturating_sub(hit);
                pending_damage -= hit;
                if hp == 0 {
                    return 0;
                }
            }
            own_turn = !own_turn;
        }
        let horizon = self.economy.horizon_rounds as u128;
        let unassisted = (target.hp as u128).saturating_sub(1) / damage;
        let assisted = 1 + hp.saturating_sub(1) / damage;
        let gained = assisted
            .min(horizon)
            .saturating_sub(unassisted.min(horizon));
        let actions = agents.len() as u128 * self.economy.opportunity_per_round as u128;
        let supply = actions
            * self.cfg.recharge_cost_supply as u128
            * self.params.supply_cost_permille as u128
            / 1000;
        sat_i64((area * gained) as i128 - actions as i128 - supply as i128)
    }

    pub fn available_now(&self, agent: &AgentPrivate, portal: PortalId) -> bool {
        let Some(target) = view(self.obs, portal) else {
            return false;
        };
        agent.supply >= self.cfg.recharge_cost_supply
            && (agent.keys.get(&portal).copied().unwrap_or(0) > 0
                || crate::common::movement_rounds_to_within(
                    agent.position,
                    target.position,
                    self.cfg.portal_operation_range_cm,
                    self.cfg.move_budget_cm,
                    1,
                )
                .is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Unit-level pins of the helpers the integration fixtures exercise
    // only through rankings.

    #[test]
    fn travel_rounds_use_exact_integer_ceil_sqrt() {
        // 30_000 cm at a 20_000 cm budget: ceil(sqrt(900_000_000)/20_000)
        // = ceil(30_000/20_000) = 2 rounds.
        assert_eq!(
            travel_rounds_between(Coord::new(0, 0), Coord::new(40_000, 0), 20_000),
            2
        );
        // The exact budget distance is one round (closed range).
        assert_eq!(
            travel_rounds_between(Coord::new(0, 0), Coord::new(20_000, 0), 20_000),
            1
        );
        // Diagonals use the exact integer root, not axis sums.
        assert_eq!(
            travel_rounds_between(Coord::new(0, 0), Coord::new(20_000, 20_000), 20_000),
            2 // sqrt(8)*10_000 = 28_284 -> 2 rounds
        );
        assert_eq!(
            travel_rounds_between(Coord::new(5, 7), Coord::new(5, 7), 20_000),
            0
        );
    }

    #[test]
    fn attacks_needed_is_the_ceil_of_hp_over_damage() {
        let mut cfg = GameConfig::default();
        cfg.attack_damage = 20;
        assert_eq!(attacks_needed(100, &cfg), 5);
        assert_eq!(attacks_needed(101, &cfg), 6);
        assert_eq!(attacks_needed(1, &cfg), 1);
        assert_eq!(attacks_needed(0, &cfg), 0);
        cfg.attack_damage = 0; // GameConfig::validate rejects this
        assert_eq!(attacks_needed(100, &cfg), 100, "defensive nonzero divisor");
    }

    #[test]
    fn horizon_never_reaches_zero_before_settlement() {
        let cfg = GameConfig::default();
        let mut params = ValueParams::default();
        params.horizon_cap_rounds = cfg.total_rounds + 1;
        assert_eq!(horizon_rounds(&cfg, 1, &params), cfg.total_rounds);
        assert_eq!(horizon_rounds(&cfg, cfg.total_rounds, &params), 1);
        assert_eq!(
            horizon_rounds(&cfg, cfg.total_rounds + 1, &params),
            1,
            "saturates, never 0"
        );
        params.horizon_cap_rounds = 3;
        assert_eq!(horizon_rounds(&cfg, 1, &params), 3);
    }
}
