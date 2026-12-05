//! What the terms read off the cards and the board, shared by both arms:
//! what a run costs to break and whether the rig can, the trap and ambush
//! recognisers (read off a card's text, never its name), the rig's
//! coverage of the three ICE subtypes, and the fort's ICE. Nothing here
//! is a weight; every function is a fact a term prices.

use super::*;

/// Whether the Runner can pay to break every pending subroutine on each
/// rezzed ICE it has not yet passed, out of its own credits plus the run's
/// bad-publicity pool. ICE before `run.position` is already behind the
/// Runner; unrezzed ICE is treated as passable (see `ACTIVE_RUN_WEIGHT`).
/// One rezzed ICE no rig card can break makes the whole run unbreakable —
/// a run that stops at the third ICE is worth no more than one that stops
/// at the first.
pub(super) fn run_is_breakable(state: &GameState, run: &RunState, registry: &CardRegistry) -> bool {
    remaining_break_cost(state, run, registry).is_some_and(|total| total <= run_pool(state, run))
}

/// The credits the Runner can put towards breaking in `run`: its own,
/// the run's bad-publicity pool, and the credits the card that began the
/// run brought with it (Phase 5 §31) — Overclock's "you get 5[credit] to
/// spend during that run", `RunState::bonus_run_credits`. The last are
/// counted only when the card lets them pay for a break: the run's own
/// word (`run_credits_pay_for`) is read the way the engine reads it, with
/// no word meaning anything. Before this the leaf read the Runner's own
/// credits and nothing else, so an Overclock run through ICE the Runner
/// could not otherwise afford read as unbreakable — the card's one
/// reason — and the planner played it in 0 of 192 games.
pub(super) fn run_pool(state: &GameState, run: &RunState) -> u32 {
    state.runner.resources.credits.0 + run.bad_publicity_credits + run_credits_for_breaking(run)
}

/// What `run_pool` counts of the run's own credits: all of them when
/// they pay for anything or for using icebreakers, none otherwise.
pub(super) fn run_credits_for_breaking(run: &RunState) -> u32 {
    use netrunner_core::dsl::PaysFor;
    match &run.run_credits_pay_for {
        None | Some(PaysFor::Using(netrunner_core::dsl::CardFilter::Icebreaker)) => run.bonus_run_credits,
        Some(_) => 0,
    }
}

/// Whether a run-ending prevention a card armed stands over `run` and
/// would hold the first "end the run" off (Phase 5 §31): Shred's "the
/// first time the Corp would end that run, prevent the run from ending
/// unless the Corp reveals and trashes X cards from HQ at random", read
/// as the engine resolves it (`prevention::run_ending`) — nothing is
/// prevented over an empty root, because X is then nothing to pay. Over a
/// root with a card in it the Corp either pays in cards from HQ or the
/// run goes on, and this reading takes the run as going on: the Corp's
/// HQ paying for a run it could not otherwise have stopped is the other
/// thing the card is for.
pub(super) fn run_ending_prevented(state: &GameState, run: &RunState) -> bool {
    use netrunner_core::rules::lingering::Lingering;
    use netrunner_core::rules::InstallSlot;
    state.lingering.iter().any(|effect| matches!(effect.what, Lingering::PreventRunEnding(_)) && effect.holds(state))
        && state.corp.installed.iter().any(|card| card.server == run.server && card.slot == InstallSlot::Root)
}

/// The run's next encounters a card has already said will be bypassed
/// (Phase 5 §65): Inside Job's "the first time you encounter a piece of
/// ice during that run, bypass it", waiting on the table as a delayed
/// ability (`GameState::delayed`) once the event resolves. Each is one
/// piece of ice, the next one met, that costs nothing to get past; one
/// that waits for a particular piece (Always Have a Backup Plan's) is
/// not counted.
fn bypasses_waiting(state: &GameState) -> usize {
    state
        .delayed
        .iter()
        .filter(|delayed| !delayed.every_time && delayed.filter.is_none() && delayed.when == Trigger::OnEncounter)
        .filter(|delayed| matches!(delayed.effect, Effect::BypassEncounteredIce))
        .count()
}

/// The first encounter of the run the card that began it bypasses
/// (Phase 5 §72): S-Dobrado's "the first time you encounter a piece of
/// ice during that run, bypass it" is a trigger on the event, asked
/// against the run's encounters (`EncountersThisRun` under 2), not a
/// delayed ability as Inside Job's is (`bypasses_waiting`), so the run it
/// began was priced at every piece. One while the run has met nothing.
fn starter_bypasses(registry: &CardRegistry, run: &RunState) -> usize {
    use netrunner_core::dsl::EffectRequirement;
    if run.encounters > 0 {
        return 0;
    }
    let first = Some(EffectRequirement::Not(Box::new(EffectRequirement::AmountAtLeast(Amount::EncountersThisRun, 2))));
    let Some(def) = run.initiated_by.as_ref().and_then(|card| registry.get(card)) else { return 0 };
    usize::from(def.triggers.iter().any(|trigger| trigger.trigger == Trigger::OnEncounter && trigger.requirement == first && trigger.effects == [Effect::BypassEncounteredIce]))
}

/// The credits still to be spent breaking this run's rezzed ICE, or
/// `None` when one of them no rig card can break. Split out of
/// `run_is_breakable` so the same number both gates the run and pays for
/// it: what the Runner can afford to trash at the end is what it has
/// left **after** breaking in, not the credits it starts the run with.
/// Before this the Runner could break in and arrive unable to trash the
/// asset it came for.
///
/// **Charging the run for those credits as well was measured and
/// rejected** (Phase 5 §20). Subtracting `remaining_break_cost ×
/// own_credit_weight` from the run's value makes one hidden access lose
/// to 3[c] of ICE, and the Runner stopped running: 17.2 runs a game →
/// 14.6, and the Corp won 0.239 → 0.259 over the whole pool (three seeds
/// × 192) and +0.029 on the trap decks (six seeds × 216, t 4.4). A
/// breach is worth more than the credits it costs, because the credits
/// come back and the agenda does not.
///
/// **One piece no rig card can break is passed for nothing when a
/// run-ending prevention stands** (`run_ending_prevented`, Shred): the
/// first "end the run" is held off once, so the first such piece stops
/// nothing — its other subroutines fire, which the encounter's own terms
/// price when the run gets there — and a second is unbreakable as ever.
pub(super) fn remaining_break_cost(state: &GameState, run: &RunState, registry: &CardRegistry) -> Option<u32> {
    let mut total = 0;
    let mut stock = fresh_stock(state);
    let mut prevention = run_ending_prevented(state, run);
    let mut bypassed = bypasses_waiting(state) + starter_bypasses(registry, run);
    for ice in run.ice.iter().skip(run.position).filter(|ice| ice.rezzed) {
        if bypassed > 0 {
            bypassed -= 1;
            continue;
        }
        match cheapest_break_cost(state, ice, registry, &mut stock) {
            Some(cost) => total += cost,
            None if prevention => prevention = false,
            None => return None,
        }
    }
    Some(total)
}

/// How much of each rig card's stock — the counters a break removes, the
/// hosted copies it turns facedown — a server's pricing has spent so far,
/// one count per rig position: the ledger `cheapest_break_cost` draws on
/// and adds to as it walks a server's ICE, so that one hosted copy of
/// Matryoshka does not price a two-ICE server as breakable twice over.
/// Greedy, ICE by ICE in the order the run meets them: the cheapest card
/// for the first piece may be the only card that could have taken the
/// second, and a server of two or three pieces does not need better. Each
/// card holds one kind of stock (no card in the pool pays in both counters
/// and copies), so one count a card is enough.
pub(super) type Stock = Vec<u32>;

/// A ledger with nothing spent, for one server's pricing.
pub(super) fn fresh_stock(state: &GameState) -> Stock {
    vec![0; state.runner.rig.len()]
}

/// What the rig would spend to break every *rezzed* piece of ice
/// protecting `server` outright, or `None` when one of them no rig card
/// can break — `remaining_break_cost`'s reading taken off the table
/// instead of a run, so a diagnostic can set the Runner's credits against
/// the price of the Corp's scoring remote at the moment the Corp scores
/// (Phase 5 §25 precept 2, the taxing window) and at each Runner turn
/// start. Each piece is read as a run would first meet it: every printed
/// subroutine pending, nothing gained. Unrezzed ice costs nothing here,
/// as it costs nothing in a run, which is the same optimism `run_is_
/// breakable` has and the same reason: a rez is the Corp's to make.
pub fn server_break_cost(state: &GameState, server: netrunner_core::rules::ServerId, registry: &CardRegistry) -> Option<u32> {
    use netrunner_core::rules::InstallSlot;
    let mut total = 0;
    let mut stock = fresh_stock(state);
    for installed in state.corp.installed.iter().filter(|c| c.server == server && c.slot == InstallSlot::Ice && c.rezzed) {
        let def = registry.get(&installed.card)?;
        let Some(ice) = as_first_met(installed, def) else { continue };
        total += cheapest_break_cost(state, &ice, registry, &mut stock)?;
    }
    Some(total)
}

/// `installed` as a run first meets it — rezzed, every printed
/// subroutine pending, nothing gained — or `None` for a card that is no
/// piece of ice.
pub(super) fn as_first_met(installed: &InstalledCard, def: &CardDefinition) -> Option<netrunner_core::rules::RunIce> {
    use netrunner_core::rules::{EncounteredSubroutine, RunIce};
    let CardType::Ice(ice_type) = def.card_type else { return None };
    Some(RunIce {
        card_id: installed.card.clone(),
        install_id: installed.install_id,
        ice_type,
        subroutines: def
            .subroutines
            .iter()
            .enumerate()
            .map(|(id, definition)| EncounteredSubroutine { id, definition: definition.clone(), status: SubroutineStatus::Pending, gained: false })
            .collect(),
        rezzed: true,
    })
}

/// What the advancement tokens on a piece of ice add to the rig's price
/// of breaking it (Phase 5 §63) — Ice Wall's, Hadrian's Wall's, Shadow's
/// and Colossus's "+1 strength for each advancement token", which the
/// rig pays to pump past. Read as the cheapest break with the tokens
/// against the same break with none, by the rig on the table, so a token
/// is worth what this Runner pays for it and nothing against a rig that
/// cannot break the piece at all (the subtype term already prices that).
/// `Unbreakable` when the tokens carry it past every breaker that could
/// break it bare: a fixed-strength breaker's ceiling.
///
/// **Only strength.** Colossus's and Hortum's "if there are 3 or more
/// hosted advancement counters" change the subroutines rather than the
/// price, and are not read here.
pub(super) fn advancement_tax(state: &GameState, installed: &InstalledCard, registry: &CardRegistry) -> AdvancementTax {
    if installed.advancement_tokens == 0 || state.runner.rig.is_empty() {
        return AdvancementTax::Credits(0);
    }
    let Some(ice) = registry.get(&installed.card).and_then(|def| as_first_met(installed, def)) else { return AdvancementTax::Credits(0) };
    let mut bare = state.clone();
    if let Some(card) = bare.corp.installed.iter_mut().find(|card| card.install_id == installed.install_id) {
        card.advancement_tokens = 0;
    }
    let with = cheapest_break_cost(state, &ice, registry, &mut fresh_stock(state));
    let without = cheapest_break_cost(&bare, &ice, registry, &mut fresh_stock(&bare));
    match (without, with) {
        (Some(without), Some(with)) => AdvancementTax::Credits(with.saturating_sub(without)),
        (Some(_), None) => AdvancementTax::Unbreakable,
        (None, _) => AdvancementTax::Credits(0),
    }
}

/// What `advancement_tax` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdvancementTax {
    /// The credits a break costs more than it would bare.
    Credits(u32),
    /// No breaker in the rig reaches the strength the tokens give.
    Unbreakable,
}

/// The damage a known trap would do if accessed now: its fixed damage,
/// plus a point per hosted token for the kind that grows (Urtica
/// Cipher), and a paid trap's (Snare!, Byte!) only when the Corp holds
/// its price. Read off the same effects `punishes_access_with_damage`
/// recognises, so a trap the recogniser admits has a number here.
pub(super) fn trap_damage(state: &GameState, installed: &InstalledCard, def: &CardDefinition) -> usize {
    let mut damage = 0usize;
    let mut count = |effect: &Effect| match effect {
        Effect::DealDamage(_, n) => damage += *n,
        Effect::DealDamageAmount(_, Amount::HostedAdvancementTokens) => damage += installed.advancement_tokens as usize,
        _ => {}
    };
    for trigger in def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnAccessed) {
        for effect in &trigger.effects {
            effect.for_each_effect(&mut count);
        }
    }
    if let Some(access) = &def.interactive_on_access {
        let affordable = match access.cost {
            netrunner_core::dsl::Cost::Credits(price) => state.corp.resources.credits.0 >= price,
            _ => true,
        };
        if affordable {
            for effect in &access.effects {
                effect.for_each_effect(&mut count);
            }
        }
    }
    damage
}

/// Unrezzed ICE still ahead of the Runner that the Corp could rez right
/// now and no rig card could then break. The counterpart to
/// `run_is_breakable`, which deliberately looks only at rezzed ICE — see
/// `UNREZZED_THREAT_WEIGHT` for why this is a separate weighted term
/// rather than a wider predicate.
///
/// **This is the evaluator's one window onto hidden information.** In a
/// determinized state `ice.card_id` is the *sampled* card, so two samples
/// that put different ICE behind the same install disagree here and
/// nowhere else. In a real `GameState` it is the true card, which is
/// correct for the Corp's own reasoning and is why the gym's shaped
/// reward should not turn this on for a Runner it computes from the
/// authoritative state.
///
/// Rez affordability is the printed cost against the Corp's credits,
/// ignoring what is added to it (`continuous::rez_cost_delta` — Tread
/// Lightly's +3, Fransofia Ward's +1) and any discount: over-estimating
/// what the Corp can pay only makes the Runner one ICE more cautious,
/// the same direction `breaker_savings_shortfall` already errs in.
pub(super) fn unbreakable_unrezzed_ice(state: &GameState, run: &RunState, registry: &CardRegistry) -> usize {
    run.ice.iter().skip(run.position).filter(|ice| is_unrezzed_threat(state, ice, registry)).count()
}

/// Whether this one ICE is what `unbreakable_unrezzed_ice` counts:
/// unrezzed, affordable to the Corp at its printed cost, breakable by
/// nothing in the rig, **and carrying a subroutine that ends the run**.
///
/// That last clause is ROADMAP Phase 2 §5 item 39 and it halves what the
/// term counts. `cheapest_break_cost` returning `None` says no rig card
/// can break the ICE, which is not the same claim as "it stops you": an
/// ICE that tags, or does damage, or drains credits costs the Runner
/// something and then lets the run continue. Measured over six 96-game
/// legs, of the counted ICE the Corp rezzed, the run stopped there
/// **0.904** of the time with an ETR subroutine and **0.077** without,
/// and the two classes were an even split of what was counted. Item 38
/// read that null as a missing *probability* — how likely the Corp is to
/// rez — and item 39 measured the rez rate at 0.937 against the Corp
/// actually seated, which left nothing to discount.
///
/// Public because `diag rez-rate` measures how often a real Corp rezzes
/// exactly the ICE this predicate flags, and a copy of the predicate in
/// the CLI would be free to drift from the one the evaluator uses — the
/// whole point of that measurement is that it prices *this* term.
pub fn is_unrezzed_threat(state: &GameState, ice: &RunIce, registry: &CardRegistry) -> bool {
    if ice.rezzed {
        return false;
    }
    let Some(definition) = registry.get(&ice.card_id) else { return false };
    definition.cost <= state.corp.resources.credits.0
        // Every subroutine of an unrezzed ICE is `Pending` by
        // construction, so this reads the same set `cheapest_break_cost`
        // prices.
        && ice.subroutines.iter().any(|subroutine| subroutine.definition.effect.can_end_the_run())
        && cheapest_break_cost(state, ice, registry, &mut fresh_stock(state)).is_none()
}

/// The fewest credits any rig card needs to pump up to `ice`'s strength
/// and break all of its pending subroutines, with what it has left of its
/// stock after `stock` says what this server's earlier ICE took; `None`
/// when no rig card can. The card chosen has its spend added to the
/// ledger. Ties go to the card that spends the least stock, so a plain
/// credit breaker is used ahead of a counter it could save. An ICE with
/// nothing pending costs nothing whatever the rig holds.
pub(super) fn cheapest_break_cost(state: &GameState, ice: &RunIce, registry: &CardRegistry, stock: &mut Stock) -> Option<u32> {
    if pending_on(ice) == 0 {
        return Some(0);
    }
    let alone = state
        .runner
        .rig
        .iter()
        .enumerate()
        .filter_map(|(position, card)| {
            let already = stock.get(position).copied().unwrap_or(0);
            break_cost(state, card, ice, registry, already).map(|spend| (spend.credits, spend.stock, position))
        })
        .min_by_key(|(credits, spent, _)| (*credits, *spent));
    let alone = alone.map(|(credits, spent, position)| (credits, vec![(position, spent)]));
    let (credits, spends) = [alone, finished(state, ice, registry, stock)].into_iter().flatten().min_by_key(|(credits, spends)| (*credits, spends.iter().map(|(_, spent)| spent).sum::<u32>()))?;
    for (position, spent) in spends {
        if let Some(slot) = stock.get_mut(position) {
            *slot += spent;
        }
    }
    Some(credits)
}

/// The cheapest way through `ice` that takes two rig cards: one breaks a
/// subroutine and another, whose break reads "use this ability only if
/// you have already broken a subroutine during this encounter", the rest
/// (Poison Vial; Phase 5 §75). `(credits, [(position, stock drawn)])`, or
/// `None` when the rig has no such finisher or nothing to start it with.
/// Only a finisher is paired: two breakers splitting one piece is a
/// pump paid twice, never cheaper than the better of them alone, and
/// pricing every pair would cost the search for nothing. Before this the
/// requirement was not read, so the vial was worth nothing to a run and
/// the planner never installed it.
fn finished(state: &GameState, ice: &RunIce, registry: &CardRegistry, stock: &Stock) -> Option<(u32, Vec<(usize, u32)>)> {
    use netrunner_core::dsl::EffectRequirement;
    let first = ice.subroutines.iter().position(|s| s.status == SubroutineStatus::Pending)?;
    if pending_on(ice) < 2 {
        return None;
    }
    let finisher = |def: &CardDefinition| def.abilities.iter().any(|ability| ability.requirement == Some(EffectRequirement::SubroutineBrokenThisEncounter));
    // The piece with only its first pending subroutine left for the
    // starter, and with that one broken for the finisher.
    let mut one = ice.clone();
    for (index, subroutine) in one.subroutines.iter_mut().enumerate() {
        if index != first && subroutine.status == SubroutineStatus::Pending {
            subroutine.status = SubroutineStatus::Resolved;
        }
    }
    let mut rest = ice.clone();
    rest.subroutines[first].status = SubroutineStatus::Broken;
    let already = |position: usize| stock.get(position).copied().unwrap_or(0);
    let (rig, one, already) = (&state.runner.rig, &one, &already);
    rig.iter()
        .enumerate()
        .filter(|(_, card)| registry.get(&card.card).is_some_and(finisher))
        .filter_map(|(f, card)| break_cost(state, card, &rest, registry, already(f)).map(|end| (f, end)))
        .flat_map(|(f, end)| {
            rig.iter().enumerate().filter(move |(s, _)| *s != f).filter_map(move |(s, card)| {
                break_cost(state, card, one, registry, already(s)).map(|start| (start.credits + end.credits, vec![(s, start.stock), (f, end.stock)]))
            })
        })
        .min_by_key(|(credits, _)| *credits)
}

/// What a rig card spends breaking one piece of ICE: credits, and the
/// units of its stock the activations draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Spend {
    pub credits: u32,
    pub stock: u32,
}

/// What one activation of a breaker's ability costs, and how many times
/// the card can pay it right now — `None` for a cost this reading does
/// not price, which skips the ability as an unpriced cost always has.
struct Price {
    credits: u32,
    /// How many activations the card's stock covers: counters for
    /// `RemoveCounters`, faceup hosted copies for `TurnHostedFacedown`;
    /// `None` for a cost with no stock, payable as often as the credits
    /// allow.
    stock: Option<u32>,
}

/// A printed cost read the way the engine would charge it, for a break of
/// `pending` subroutines (Phase 5 §28). Every cost shape a breaker in the
/// pool prints is here, and what each one charges:
///
/// - `Credits(c)`: `c`.
/// - `CreditsX`: the X of "X[credit]: Break X subroutines" is chosen to
///   cover them all, so one activation costs `pending` (Matryoshka,
///   Lobisomem).
/// - `CreditsAmount`: the table's number (Tremolo's "3[credit], 1 less for
///   each installed cybernetic hardware"), read by the engine's own
///   `amount_on_table`.
/// - `RemoveCounters(n)`: free, and only as many times as the card's
///   counters cover (Audrey v2's break, Hantu's pump).
/// - `TurnHostedFacedown`: free, and only as many times as the card has a
///   copy still faceup (Matryoshka) — `faceup_hosted`, never every hosted
///   copy: one turned facedown on the turn's first run is not back until
///   the Runner's next turn begins.
/// - `TrashSelf`: once, at the card's install cost — the card is what is
///   spent (Boomerang, Revolver's "[trash]").
/// - `AllOf`: the credits summed, the tightest stock.
///
/// Before this, only `Credits` was priced and every other break was
/// skipped, so Matryoshka with a copy hosted and Lobisomem with a counter
/// read as breaking nothing — and a hosted copy, which the evaluator
/// could not see paying for anything, was never worth the click that
/// hosts it. Audrey v2's pump pays in a grip card, which is not priced.
fn price_of(cost: Option<&Cost>, card: &InstalledRunnerCard, pending: u32, state: &GameState, registry: &CardRegistry) -> Option<Price> {
    Some(match cost {
        None => Price { credits: 0, stock: None },
        Some(Cost::Credits(credits)) => Price { credits: *credits, stock: None },
        Some(Cost::CreditsX { .. }) => Price { credits: pending, stock: None },
        Some(Cost::CreditsAmount(amount)) => Price { credits: netrunner_core::rules::amount_on_table(amount, state, registry), stock: None },
        Some(Cost::RemoveCounters(each)) => Price { credits: 0, stock: Some(card.counters / (*each).max(1)) },
        Some(Cost::TurnHostedFacedown) => Price { credits: 0, stock: Some(card.faceup_hosted()) },
        // The card is spent: once, at what it cost to install (Boomerang,
        // Revolver's last break).
        Some(Cost::TrashSelf) => Price { credits: registry.get(&card.card).map_or(0, |def| def.cost), stock: Some(1) },
        Some(Cost::AllOf(parts)) => {
            let mut price = Price { credits: 0, stock: None };
            for part in parts {
                let part = price_of(Some(part), card, pending, state, registry)?;
                price.credits += part.credits;
                price.stock = match (price.stock, part.stock) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            price
        }
        Some(_) => return None,
    })
}

/// Whether `card` could pay `cost` at least once right now, as far as its
/// stock goes — a break whose copies are all facedown, or whose counters
/// are gone, is a break the card does not have.
fn stocked(cost: Option<&Cost>, card: &InstalledRunnerCard, pending: u32, state: &GameState, registry: &CardRegistry) -> bool {
    price_of(cost, card, pending, state, registry).is_some_and(|price| price.stock.is_none_or(|stock| stock > 0))
}

/// What `card` would spend to break `ice` outright: pump credits to close
/// any strength shortfall, then break credits for every pending
/// subroutine, both read off its `Paid` abilities and each cost priced by
/// `price_of`, with `already` units of the card's stock spent on this
/// server's earlier ICE. `None` if the card has no break matching `ice`'s
/// subtype, a shortfall and no pump, or too little stock left for the
/// activations it would take. A requirement on an outright break is read
/// by `unconditional_reach` (Poison Vial's "only if you have already
/// broken a subroutine" off the piece, which `finished` sets up). The
/// pump and the break are bounded by the same stock separately, which is
/// exact while no card pays for both out of one pool. `BoostStrengthAmount`
/// (Unity's +X) is priced as +1 per activation: X counts Unity itself so
/// it is at least 1, and over-estimating a cost only makes the Runner save
/// one click longer.
pub(super) fn break_cost(state: &GameState, card: &InstalledRunnerCard, ice: &RunIce, registry: &CardRegistry, already: u32) -> Option<Spend> {
    let def = registry.get(&card.card)?;
    let pending = pending_on(ice);
    // The number the break contest uses — a pump bought inside the search
    // and what the table adds (Echelon, Rising Tide) included.
    let shortfall = (continuous::ice_strength(state, registry, ice) - continuous::breaker_strength(state, registry, card)).max(0) as u32;
    let mut cheapest_break: Option<(u32, u32)> = None;
    let mut cheapest_pump: Option<(u32, u32)> = None;
    // A break with no strength contest and no subtype, which needs no pump
    // (`Effect::BreakSubroutinesUnconditionally`).
    let mut cheapest_outright: Option<(u32, u32)> = None;
    let keep_min = |slot: &mut Option<(u32, u32)>, cost: (u32, u32)| *slot = Some(slot.map_or(cost, |c| c.min(cost)));
    for ability in def.abilities.iter().filter(|a| a.trigger == Trigger::Paid) {
        let Some(price) = price_of(ability.cost.as_ref(), card, pending, state, registry) else { continue };
        let left = price.stock.map(|stock| stock.saturating_sub(already));
        // `(credits, stock drawn)` for `activations` of this ability, or
        // nothing when the stock does not cover them.
        let spend = |activations: u32| -> Option<(u32, u32)> {
            if left.is_some_and(|left| left < activations) {
                return None;
            }
            Some((price.credits * activations, if price.stock.is_some() { activations } else { 0 }))
        };
        ability.effect.for_each_effect(&mut |effect| match effect {
            Effect::BreakSubroutines { count, restrict_to } if restrict_to.is_none_or(|r| ice_is(state, ice, r, registry)) => {
                let activations = match count {
                    SubroutineBreakCount::Fixed(n) => pending.div_ceil((*n).max(1)),
                    // X is chosen to cover them all (`price_of`).
                    SubroutineBreakCount::All | SubroutineBreakCount::ChosenNumber => 1,
                    // Clears the ice only when the last is all that is left.
                    SubroutineBreakCount::Last if pending > 1 => return,
                    SubroutineBreakCount::Last => 1,
                    // Never clears the ice: one is always left.
                    SubroutineBreakCount::AllButOne => return,
                    // Clears it only if every pending subroutine is an
                    // "End the run.", which a count does not say.
                    SubroutineBreakCount::EndTheRun(_) => return,
                };
                if let Some(cost) = spend(activations) {
                    keep_min(&mut cheapest_break, cost);
                }
            }
            Effect::BreakSubroutinesUnconditionally { count } if unconditional_reach(ability.requirement.as_ref(), state, card, ice, registry) => {
                let activations = match count {
                    SubroutineBreakCount::Fixed(n) => pending.div_ceil((*n).max(1)),
                    SubroutineBreakCount::All | SubroutineBreakCount::ChosenNumber => 1,
                    // Clears the ice only when the last is all that is left.
                    SubroutineBreakCount::Last if pending > 1 => return,
                    SubroutineBreakCount::Last => 1,
                    // Never clears the ice: one is always left.
                    SubroutineBreakCount::AllButOne => return,
                    // Clears it only if every pending subroutine is an
                    // "End the run.", which a count does not say.
                    SubroutineBreakCount::EndTheRun(_) => return,
                };
                if let Some(cost) = spend(activations) {
                    keep_min(&mut cheapest_outright, cost);
                }
            }
            Effect::BoostStrength { amount, .. } => {
                if let Some(cost) = spend(shortfall.div_ceil((*amount).max(1))) {
                    keep_min(&mut cheapest_pump, cost);
                }
            }
            Effect::BoostStrengthAmount { .. } => {
                if let Some(cost) = spend(shortfall) {
                    keep_min(&mut cheapest_pump, cost);
                }
            }
            _ => {}
        });
    }
    let contested = cheapest_break.and_then(|(break_credits, break_stock)| {
        let (pump_credits, pump_stock) = if shortfall == 0 { (0, 0) } else { cheapest_pump? };
        Some((break_credits + pump_credits, break_stock + pump_stock))
    });
    let (credits, stock) = [contested, cheapest_outright, bypass(state, card, def, ice, registry, already)].into_iter().flatten().min()?;
    Some(Spend { credits, stock })
}

/// The credits `card` spends pumping its strength up to `ice`'s with its
/// cheapest boost, `break_cost`'s pump read alone, and whether that boost
/// already lasts the run (Gordian Blade's "+1 strength for the remainder of
/// this run"): `Some((0, false))` when it needs none, `None` when it needs
/// one and prints no boost this reading prices. Stock is not drawn on: a
/// pump paid in counters reads as free, as `break_cost` reads it. What a
/// boost made to last the run saves on the next piece is the pump of one
/// that does not (System Seizure, `currents::boosts_kept`).
pub(super) fn pump_cost(state: &GameState, card: &InstalledRunnerCard, ice: &RunIce, registry: &CardRegistry) -> Option<(u32, bool)> {
    use netrunner_core::dsl::EffectDuration;
    let def = registry.get(&card.card)?;
    let shortfall = (continuous::ice_strength(state, registry, ice) - continuous::breaker_strength(state, registry, card)).max(0) as u32;
    if shortfall == 0 {
        return Some((0, false));
    }
    let mut cheapest: Option<(u32, bool)> = None;
    for ability in def.abilities.iter().filter(|a| a.trigger == Trigger::Paid) {
        let Some(price) = price_of(ability.cost.as_ref(), card, pending_on(ice), state, registry) else { continue };
        ability.effect.for_each_effect(&mut |effect| {
            let (activations, lasts) = match effect {
                Effect::BoostStrength { amount, duration } => (shortfall.div_ceil((*amount).max(1)), *duration != EffectDuration::Encounter),
                Effect::BoostStrengthAmount { duration, .. } => (shortfall, *duration != EffectDuration::Encounter),
                _ => return,
            };
            let pump = (price.credits * activations, lasts);
            // The cheaper pump, and of two at one price the one that lasts.
            cheapest = Some(cheapest.map_or(pump, |c| if (pump.0, !pump.1) < (c.0, !c.1) { pump } else { c }));
        });
    }
    cheapest
}

/// The cheapest way `card` has around `ice` rather than through it — a
/// bypass, which is a break of every subroutine at once (Phase 5 §65):
/// Femme Fatale's "whenever you encounter the chosen ice, you may pay
/// 1[credit] for each subroutine it has. If you do, bypass that ice",
/// Laser Pointer's "[trash]" against an AP, destroyer or observer piece,
/// Malandragem's counter, Physarum Entangler's host, Abagnale's
/// "[trash]: Bypass the code gate you are encountering". `(credits,
/// stock drawn)` as `break_cost` counts them, priced by `price_of`, and
/// `None` when the card has none for this piece.
///
/// Read off an `OnEncounter` trigger whose `when` admits the piece and
/// whose requirement `bypass_reach` knows, with its bypass either the
/// effect itself or what a paid choice buys; and off a paid ability, as a
/// break is. An effect behind a condition (`EffectIf`) and a requirement
/// this does not know are not priced, the cheaper direction, as a break's
/// are not. Before this a bypass was nothing to the evaluator, so a rig
/// that could only bypass a piece read as one that could not get past it
/// — and nine bypass cards were on the blind list.
fn bypass(state: &GameState, card: &InstalledRunnerCard, def: &CardDefinition, ice: &RunIce, registry: &CardRegistry, already: u32) -> Option<(u32, u32)> {
    let ice_def = registry.get(&ice.card_id);
    let bypasses = |effect: &Effect| {
        let mut found = false;
        effect.for_each_effect(&mut |effect| found |= matches!(effect, Effect::BypassEncounteredIce));
        found
    };
    let priced = |cost: Option<&Cost>| -> Option<(u32, u32)> {
        let price = match cost {
            // "1[credit] for each subroutine it has", read off the piece:
            // the table's number is the encounter's, and there is none.
            Some(Cost::CreditsAmount(Amount::EncounteredIceSubroutines)) => Price { credits: ice.subroutines.len() as u32, stock: None },
            cost => price_of(cost, card, pending_on(ice), state, registry)?,
        };
        let left = price.stock.map(|stock| stock.saturating_sub(already));
        (left != Some(0)).then_some((price.credits, u32::from(price.stock.is_some())))
    };
    let mut ways: Vec<(u32, u32)> = Vec::new();
    for trigger in def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnEncounter) {
        let admitted = match &trigger.when {
            None => true,
            Some(netrunner_core::dsl::EventFilter::Card(filter)) => ice_def.is_some_and(|ice_def| netrunner_core::dsl::card_matches_filter(ice_def, filter)),
            Some(_) => false,
        };
        if !admitted || !bypass_reach(trigger.requirement.as_ref(), state, card, ice, registry) {
            continue;
        }
        for effect in &trigger.effects {
            // A bypass behind a condition the piece answers — Backstitching's
            // "during a run on your mark" (Phase 5 §75) — is read as the
            // bypass when `bypass_reach` says the condition holds.
            let effect = match effect {
                Effect::EffectIf { condition, effect, .. } if bypass_reach(Some(condition), state, card, ice, registry) => effect.as_ref(),
                effect => effect,
            };
            match effect {
                Effect::BypassEncounteredIce => ways.push((0, 0)),
                Effect::OfferPaidChoice { cost, if_paid, .. } if bypasses(if_paid) => ways.extend(priced(Some(cost))),
                _ => {}
            }
        }
    }
    for ability in def.abilities.iter().filter(|ability| ability.trigger == Trigger::Paid && bypasses(&ability.effect)) {
        if bypass_reach(ability.requirement.as_ref(), state, card, ice, registry) {
            ways.extend(priced(ability.cost.as_ref()));
        }
    }
    ways.into_iter().min()
}

/// Whether a bypass's requirement admits an encounter with `ice`, read
/// for the piece as `unconditional_reach` reads a break's, and with the
/// words the bypass cards add: the card's own counters (Curupira's three,
/// Malandragem's one), a type the piece must not be (Physarum
/// Entangler's "if it is not a barrier"), a strength it must stay under
/// (Malandragem's "strength 3 or less"), and "once per turn", read as
/// unspent. Anything else is not priced.
fn bypass_reach(requirement: Option<&EffectRequirement>, state: &GameState, card: &InstalledRunnerCard, ice: &RunIce, registry: &CardRegistry) -> bool {
    match requirement {
        Some(EffectRequirement::ThisCardCountersAtLeast(n)) => card.counters >= *n,
        Some(EffectRequirement::OncePerTurn) => true,
        Some(EffectRequirement::Not(inner)) => match inner.as_ref() {
            EffectRequirement::Encountering(subtype) => !ice_is(state, ice, *subtype, registry),
            EffectRequirement::AmountAtLeast(Amount::EncounteredIceStrength, n) => continuous::ice_strength(state, registry, ice) < *n as i32,
            _ => false,
        },
        Some(EffectRequirement::And(a, b)) => bypass_reach(Some(a), state, card, ice, registry) && bypass_reach(Some(b), state, card, ice, registry),
        // "During a run on your mark" (Backstitching; Phase 5 §75): the
        // run is on the server the piece protects, which is the run the
        // piece is priced for, and the mark is the one identified.
        Some(EffectRequirement::DuringRunOn(server)) => state.find_corp_install(ice.install_id).is_some_and(|installed| installed.server == *server),
        Some(EffectRequirement::MarkIs(server)) => netrunner_core::rules::lingering::mark(state) == Some(*server),
        requirement => unconditional_reach(requirement, state, card, ice, registry),
    }
}

/// Whether an unconditional break's requirement admits an encounter with
/// `ice` — read for the ICE, not for the moment, since a break is priced
/// ahead of the encounter. The requirement *is* such a break's reach: it
/// has no subtype and no strength, so "use this only during encounters
/// with that ice" (Boomerang) and "break 1 subroutine on host ice"
/// (Botulus) are what keep it off every other piece. A requirement this
/// does not know — Quetzal's "once per turn" — is not priced, the cheaper
/// direction, as an unpriced cost always has been.
///
/// **Why** (Phase 5 §57). `break_cost` read only `BreakSubroutines`, so
/// Boomerang, Botulus, Endurance and Poison Vial broke nothing to the
/// evaluator: on a pass of the pool (seed 2, 391 games) random seats used
/// Boomerang 7 times and the planner never did, and Botulus 82 to 6. Read
/// here, the planner uses them 7 and 74 times.
fn unconditional_reach(requirement: Option<&EffectRequirement>, state: &GameState, card: &InstalledRunnerCard, ice: &RunIce, registry: &CardRegistry) -> bool {
    match requirement {
        None | Some(EffectRequirement::DuringEncounter) => true,
        Some(EffectRequirement::EncounteringHostIce) => card.hosted_on_ice == Some(ice.install_id),
        Some(EffectRequirement::EncounteringChosenIce) => netrunner_core::rules::lingering::chosen_card(state, card.install_id) == Some(ice.install_id),
        Some(EffectRequirement::EncounteringChosenIceIfAny) => netrunner_core::rules::lingering::chosen_card(state, card.install_id).is_none_or(|chosen| chosen == ice.install_id),
        Some(EffectRequirement::Encountering(subtype)) => ice_is(state, ice, *subtype, registry),
        // Poison Vial's "only if you have already broken a subroutine
        // during this encounter", read off the piece (Phase 5 §75):
        // `finished` hands it one with a subroutine broken.
        Some(EffectRequirement::SubroutineBrokenThisEncounter) => ice.subroutines.iter().any(|s| s.status == SubroutineStatus::Broken),
        Some(EffectRequirement::And(a, b)) => unconditional_reach(Some(a), state, card, ice, registry) && unconditional_reach(Some(b), state, card, ice, registry),
        Some(_) => false,
    }
}

/// Subroutines on `ice` still waiting to be broken or resolved.
pub(super) fn pending_on(ice: &RunIce) -> u32 {
    ice.subroutines.iter().filter(|s| s.status == SubroutineStatus::Pending).count() as u32
}

/// How far the strongest rig breaker able to break the encountered ICE's
/// subtype falls short of its strength — zero when a breaker matches or
/// exceeds it, when no breaker matches at all (there is nothing to pump),
/// or outside an encounter.
pub(super) fn strength_shortfall(state: &GameState, run: &RunState, registry: &CardRegistry) -> i32 {
    if run.phase != RunPhase::EncounterIce {
        return 0;
    }
    let Some(ice) = run.ice.get(run.position) else { return 0 };
    let best = state
        .runner
        .rig
        .iter()
        .filter(|card| breaks_subtype(state, card, ice, registry))
        .map(|card| continuous::breaker_strength(state, registry, card))
        .max();
    best.map_or(0, |strength| (continuous::ice_strength(state, registry, ice) - strength).max(0))
}

/// Whether `ice` is a `subtype` right now: the one it prints, or one the
/// table gives it (a hosted GAMEDRAGON™ Pro's "host ice gains barrier"),
/// and not one it lost (Changeling's) — `BreakSubroutines`' own test
/// (`continuous::ice_is`), so a break the engine would accept is one this
/// prices.
pub(super) fn ice_is(state: &GameState, ice: &RunIce, subtype: IceType, registry: &CardRegistry) -> bool {
    continuous::ice_is(state, registry, ice.install_id, ice.ice_type, subtype)
}

/// Whether `card`'s abilities include a `BreakSubroutines` that applies to
/// `ice` — restricted to a subtype it has, or unrestricted — **that the
/// card could pay for right now** (`stocked`): a Matryoshka with every
/// copy facedown matches nothing, so there is nothing to pump.
pub(super) fn breaks_subtype(state: &GameState, card: &netrunner_core::rules::InstalledRunnerCard, ice: &RunIce, registry: &CardRegistry) -> bool {
    let Some(def) = registry.get(&card.card) else { return false };
    let mut found = false;
    for ability in def.abilities.iter().filter(|ability| stocked(ability.cost.as_ref(), card, pending_on(ice), state, registry)) {
        ability.effect.for_each_effect(&mut |effect| {
            if let Effect::BreakSubroutines { restrict_to, .. } = effect
                && restrict_to.is_none_or(|r| ice_is(state, ice, r, registry))
            {
                found = true;
            }
        });
    }
    found
}

/// Subroutines on the currently encountered ICE that have neither been
/// broken nor resolved. Zero outside an encounter.
pub(super) fn pending_subroutines(run: &RunState) -> usize {
    if run.phase != RunPhase::EncounterIce {
        return 0;
    }
    run.ice.get(run.position).map_or(0, |ice| pending_on(ice) as usize)
}

/// Every effect the card declares anywhere — triggers, abilities and its
/// access interaction — so the recognisers below read a card's *text*
/// rather than its name. That distinction is the whole point: a card
/// named here would be a preference, and `personality` forbids those; a
/// shape recognised here values the next card with the same text for
/// free.
pub(super) fn for_each_declared_effect(def: &CardDefinition, f: &mut impl FnMut(&Effect)) {
    let declared = def
        .triggers
        .iter()
        .flat_map(|trigger| trigger.effects.iter())
        .chain(def.abilities.iter().map(|ability| &ability.effect))
        .chain(def.interactive_on_access.iter().flat_map(|access| access.effects.iter()));
    for effect in declared {
        effect.for_each_effect(f);
    }
}

/// An ambush that grows: its damage *is* its advancement-token count.
pub fn damage_grows_with_advancement(def: &CardDefinition) -> bool {
    let mut found = false;
    for_each_declared_effect(def, &mut |effect| {
        if matches!(effect, Effect::DealDamageAmount(_, Amount::HostedAdvancementTokens)) {
            found = true;
        }
    });
    found
}

/// An ambush at all: a non-agenda that answers being accessed with
/// damage, whether through an `OnAccessed` trigger (*Urtica Cipher*) or
/// a paid access interaction (*Snare!*).
pub fn punishes_access_with_damage(def: &CardDefinition) -> bool {
    // An agenda that hurts on access is not an ambush — the Runner takes
    // the points anyway — and an identity is never an install, so neither
    // is a card this term should price.
    if matches!(def.card_type, CardType::Agenda | CardType::Identity) {
        return false;
    }
    let deals_damage = |effect: &Effect| matches!(effect, Effect::DealDamage(..) | Effect::DealDamageAmount(..));
    let mut found = false;
    let on_access = def
        .triggers
        .iter()
        .filter(|trigger| trigger.trigger == Trigger::OnAccessed)
        .flat_map(|trigger| trigger.effects.iter())
        .chain(def.interactive_on_access.iter().flat_map(|access| access.effects.iter()));
    for effect in on_access {
        effect.for_each_effect(&mut |e| found |= deals_damage(e));
    }
    found
}

/// What a program hosted on a piece of ice does to its host on a count of
/// its own counters (Phase 5 §54): Tranquilizer's "When you install this
/// program and when your turn begins, place 1 virus counter on this
/// program. Then, if there are 3 or more hosted virus counters, derez host
/// ice." The counters placed on install and at each turn start, and the
/// count at which the host is derezzed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HostDerez {
    pub on_install: u32,
    pub per_turn: u32,
    pub at: u32,
}

/// `HostDerez` read off a card's triggers, `None` for a card that
/// derezzes its host on no count — a program that does not install on ice
/// among them.
pub(super) fn host_derez(def: &CardDefinition) -> Option<HostDerez> {
    use netrunner_core::dsl::{CardTarget, EffectRequirement};
    if !def.installs_on_ice {
        return None;
    }
    let (mut on_install, mut per_turn, mut at) = (0, 0, None);
    for trigger in &def.triggers {
        let mut counters = 0;
        for effect in &trigger.effects {
            effect.for_each_effect(&mut |effect| match effect {
                Effect::AddCounters(Amount::Fixed(n)) => counters += *n,
                Effect::EffectIf { condition: EffectRequirement::ThisCardCountersAtLeast(n), effect, .. } => {
                    let mut derezzes = false;
                    effect.for_each_effect(&mut |inner| derezzes |= matches!(inner, Effect::DerezCard(CardTarget::HostIce)));
                    if derezzes {
                        at = Some(*n);
                    }
                }
                _ => {}
            });
        }
        match trigger.trigger {
            Trigger::OnInstall => on_install += counters,
            Trigger::OnTurnStart => per_turn += counters,
            _ => {}
        }
    }
    at.map(|at| HostDerez { on_install, per_turn, at })
}

/// The grip cards an access ability that trashes the card being accessed
/// asks for — Carnivore's "Access, once per turn → Trash 2 cards from your
/// grip: Trash the card you are accessing." — or `None` for a card with
/// no such ability (Phase 5 §52). Read off the ability: a `Paid` ability
/// flagged `access`, whose effect holds `Effect::TrashCurrentlyAccessedCard`,
/// with a `Cost::Trash` from the grip; any other cost is read as free.
pub(super) fn access_trash_cards(def: &CardDefinition) -> Option<u32> {
    def.abilities.iter().filter(|ability| ability.trigger == Trigger::Paid && ability.access).find_map(|ability| {
        let mut trashes = false;
        ability.effect.for_each_effect(&mut |effect| trashes |= matches!(effect, Effect::TrashCurrentlyAccessedCard));
        trashes.then_some(match &ability.cost {
            Some(Cost::Trash { from: netrunner_core::dsl::CardZoneRef::OwnGrip, count: netrunner_core::dsl::Amount::Fixed(count), .. }) => *count,
            _ => 0,
        })
    })
}

/// A trap the Corp plays like an agenda: it can be advanced and its
/// damage is its token count (Urtica Cipher). `fort_value` counts a remote
/// holding an unseen one as the fort.
pub fn is_lure_trap(def: &CardDefinition) -> bool {
    punishes_access_with_damage(def) && def.advancement_requirement.is_some() && damage_grows_with_advancement(def)
}

/// A trap that belongs in HQ and R&D: it punishes access but cannot take
/// a token, so a remote gives it nothing (Snare!, Byte!). See
/// `HELD_TRAP_WEIGHT`.
pub fn is_hand_trap(def: &CardDefinition) -> bool {
    punishes_access_with_damage(def) && !is_lure_trap(def) && !is_root_trap(def)
}

/// A trap that works only while it is installed (Mr. Hendrik's "when the
/// Runner accesses this upgrade while it is installed"; Phase 5 §76):
/// every access trigger it has asks `ThisCardIsInstalled`. Held in HQ it
/// does nothing, so it is no hand trap — it was one, and the held-trap
/// term kept it in HQ for good — and `held_traps` counts it face down in
/// a root instead, where the Runner meets it.
pub fn is_root_trap(def: &CardDefinition) -> bool {
    use netrunner_core::dsl::EffectRequirement;
    let mut on_access = def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnAccessed).peekable();
    punishes_access_with_damage(def)
        && def.interactive_on_access.is_none()
        && on_access.peek().is_some()
        && on_access.all(|trigger| trigger.requirement == Some(EffectRequirement::ThisCardIsInstalled))
}

/// How many of the three ICE subtypes the rig can break: a rig card whose
/// abilities contain `Effect::BreakSubroutines` covers its `restrict_to`
/// subtype, or all three when unrestricted (an AI breaker).
///
/// Public for the same reason `is_unrezzed_threat` is: `netrunner_cli diag
/// tempo` reports how far along its rig the Runner is when it starts
/// running, and a diagnostic that re-derived "coverage" itself would be
/// measuring its own copy rather than the term the Runner actually reads.
pub fn breaker_coverage(state: &GameState, registry: &CardRegistry) -> usize {
    rig_coverage(state, registry).iter().filter(|c| **c).count()
}

/// The subtypes the rig can break, as `covers` flags OR-ed over every rig
/// card.
pub(super) fn rig_coverage(state: &GameState, registry: &CardRegistry) -> [bool; 3] {
    let mut covered = [false; 3];
    for card in &state.runner.rig {
        let Some(def) = registry.get(&card.card) else { continue };
        for (slot, flag) in covers(def).into_iter().enumerate() {
            covered[slot] |= flag;
        }
    }
    covered
}

/// Which ICE subtypes `def` can break — indexed Barrier, Code Gate,
/// Sentry. `IceType` is not `Hash`, and three flags say it more plainly
/// than a set would anyway. Shared with `observation`'s rig and coverage
/// blocks so the network is shown exactly what this evaluator counts.
pub fn covers(def: &CardDefinition) -> [bool; 3] {
    let mut covered = [false; 3];
    for ability in &def.abilities {
        ability.effect.for_each_effect(&mut |effect| {
            if let Effect::BreakSubroutines { restrict_to, .. } = effect {
                match restrict_to {
                    Some(subtype) => {
                        if let Some(slot) = subtype_slot(*subtype) {
                            covered[slot] = true;
                        }
                    }
                    None => covered = [true; 3],
                }
            }
        });
    }
    covered
}

/// A subtype's index into a `covers`/`rig_coverage` flag array. Shared so
/// that the Corp's `UNBREAKABLE_ICE_WEIGHT` indexes the same array the
/// Runner's `BREAKER_COVERAGE_WEIGHT` fills, rather than each end keeping
/// its own copy of the order. `None` for ice that prints none of the three
/// (`IceType::Other`), which has no flag of its own: the observation shares
/// these arrays and a fourth flag would move `OBS_SIZE` for one card.
pub(super) fn subtype_slot(subtype: IceType) -> Option<usize> {
    match subtype {
        IceType::Barrier => Some(0),
        IceType::CodeGate => Some(1),
        IceType::Sentry => Some(2),
        IceType::Other => None,
    }
}

/// What a card's declared text pays its owner, read off the DSL the way
/// the trap recognisers are — never off the card's name (Phase 5 §25
/// Stage 5). One reading serves three questions: what a play is worth
/// (`play_value`), what an installed economy card will still pay over the
/// turns left (`future_credits`), and so what the card is worth in hand.
///
/// A card *declares* an economy; it does not declare an income schedule,
/// so the schedule here is the one a person reads off the same words:
/// "when your turn begins, gain 1[c]" is a credit a turn; "[click]: take
/// 3[c] from this asset" is a click's use a turn, worth what it takes
/// over the credit the click would have bought; counters the credits are
/// taken from are the stock and bound the total; "[trash]: gain 2[c] for
/// each hosted counter" is the counters cashed once. Everything read is
/// a `Fixed` amount: a computed `Amount` is counted as nothing, the
/// cheaper direction.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Income {
    /// Credits a play nets its owner — the gains its "when you play"
    /// text declares less its play cost — for an event or operation.
    pub play_credits: i32,
    /// Cards the play draws.
    pub play_cards: u32,
    /// Clicks the play gives (Nanomanagement) or takes (Creative
    /// Commission), the click spent playing it not counted.
    pub play_clicks: i32,
    /// Credits each of its owner's turn starts pays while the card is
    /// active, recurring credits included.
    pub turn_credits: u32,
    /// Cards each turn start draws.
    pub turn_cards: u32,
    /// Credits one use of the card's own click ability takes (or, on a
    /// card whose turn starts pay off its counters, the counters one use
    /// places), and the clicks that use costs.
    pub click_credits: u32,
    pub click_cost: u32,
    /// Hosted counters one use of the click ability removes as its cost
    /// (Dr. Nuka Vrolyck's "[click], hosted power counter: Draw 3 cards"),
    /// which bound the uses as the stock does; zero when it removes none.
    pub click_counters: u32,
    /// The click ability trashes the card: one use, not one a turn.
    pub click_trashes: bool,
    /// The click ability places the credits on the card for its turn
    /// starts to pay off (Smartware Distributor) rather than taking them:
    /// the click is priced by the stock it adds when it is taken, so the
    /// future counts the stock and not the clicks.
    pub click_places: bool,
    /// The click ability begins a run (Red Team's "[click]: Run a central
    /// server … if successful, take 3[credit]"), so its click buys the run
    /// and is not charged against what the rider pays: the Runner makes
    /// more than one run a turn (18.6 runs in 13.1 turns, the planner's
    /// casual pass at Phase 5 §31), and a run it began by this card is one
    /// it would have made anyway. `click_credits` is then the rider's.
    pub click_runs: bool,
    /// Credits each successful run pays while the card is active, taken
    /// at one successful run a turn (the planner's casual pass: 11.6 in
    /// 13.1 turns, startup 10.2 in 12.6): a trigger on any successful run
    /// that gains credits, or that places counters on a card whose text
    /// cashes them (Pennyshaver's "whenever you make a successful run,
    /// place 1[credit] on this hardware"). Only a trigger about every
    /// successful run, with no condition — one narrowed to a server
    /// (Gabriel Santiago's HQ) or to this card's (Stowaway) is not a run
    /// a turn and is counted as nothing, the cheaper direction.
    pub run_credits: u32,
    /// Cards each successful run draws, at a run a turn as `run_credits`
    /// is (DreamNet's "the first time each turn you make a successful
    /// run, draw 1 card").
    pub run_cards: u32,
    /// Credits per hosted counter a trash-and-cash ability pays.
    pub cashout_per_counter: u32,
    /// Credits the card pays once its own installs have placed
    /// `install_payout_at` counters on it (Phase 5 §71): Environmental
    /// Testing's "whenever you install a program or piece of hardware,
    /// place 1 power counter … then if there are 4 or more, trash this
    /// resource and gain 9[credit]". Taken at an install a turn.
    pub install_payout: u32,
    pub install_payout_at: u32,
    /// What the card pays, once, when the Corp scores and it trashes
    /// itself (Phase 5 §72): Word on the Street's "when the Corp scores an
    /// agenda they did not install this turn, trash this resource, gain
    /// 4[credit], and draw 1 card" — credits and cards alike.
    pub score_payout: u32,
    /// The credits come off hosted counters, so the counters bound them;
    /// `printed_stock` is what the card places on itself when it arrives.
    pub stocked: bool,
    pub printed_stock: u32,
    /// Cards a use of the card's sabotage takes from the Corp (Phase 5
    /// §60), at a use a turn: Nga's "the first time each turn you make a
    /// successful run, you may remove 1 hosted power counter to sabotage
    /// 1", Cacophony's "when your action phase ends, … remove 2 hosted
    /// power counters to sabotage 3". Read only off a trigger that comes
    /// once a turn — a turn's beginning, its action phase's end, every
    /// successful run — so Marrow's "whenever the Corp scores an agenda"
    /// and Avgustina Ivanovskaya's virus install are nothing here, the
    /// cheaper direction.
    pub sabotage: u32,
    /// The hosted counters a use of the sabotage removes; zero when it
    /// costs none.
    pub sabotage_counters: u32,
    /// Counters the card places on itself a turn from a trigger that is
    /// not its arrival — Cacophony's "the first time each turn you trash a
    /// card … or steal an agenda, place 1 power counter": one a turn
    /// however many such triggers it prints, since neither is promised.
    pub counters_per_turn: u32,
}

/// What one effect adds up to for `side`: credits, cards, clicks and
/// counters, and the cashout rate if it names one. A `Sequence` is the
/// sum; an `EffectIf` is taken as if its condition held (the card is
/// read for what it can do); a `PresentChoice` is the best option when
/// `side` chooses and the worst when the opponent does (Wildcat Strike
/// is the Corp's to answer). Anything else is nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Tally {
    credits: i32,
    cards: i32,
    clicks: i32,
    counters: i32,
    cashout_per_counter: u32,
    /// Credits per piece of ice the run passed, for a rider read at a
    /// run's end (Bravado's "plus 1[credit] for each piece of ice you
    /// passed during that run", `Amount::IcePassedLastRun`; Phase 5 §53).
    per_ice_passed: i32,
    /// Bad publicity the Corp takes, read for the Runner (Phase 5 §69):
    /// Take a Dive's "the Corp takes 1 bad publicity". Always the Corp's
    /// to take (`Effect::GiveBadPublicity` names no side), so a tally for
    /// the Corp reads it as nothing — its own term prices the Corp's.
    bad_publicity: i32,
}

impl Tally {
    fn add(self, other: Tally) -> Tally {
        Tally {
            credits: self.credits + other.credits,
            cards: self.cards + other.cards,
            clicks: self.clicks + other.clicks,
            counters: self.counters + other.counters,
            cashout_per_counter: self.cashout_per_counter.max(other.cashout_per_counter),
            per_ice_passed: self.per_ice_passed + other.per_ice_passed,
            bad_publicity: self.bad_publicity + other.bad_publicity,
        }
    }

    /// The order two options of a choice are compared in: credits,
    /// cards and clicks alike, each about a click's worth.
    fn worth(self) -> i32 {
        self.credits + self.cards + self.clicks + self.bad_publicity
    }
}

/// A list of effects read as one sentence, as a `Sequence` or a
/// trigger's `effects` resolves: the sum, with "the Corp loses 1[credit].
/// If they do, gain 1[credit]" (PAN-Weave; Phase 5 §72) read as the gain
/// of what the sentence before it took.
fn tally_list(effects: &[Effect], side: Side) -> Tally {
    let lost: i32 = effects.iter().map(|effect| if let Effect::LoseCredits(s, n) = effect && *s != side { *n as i32 } else { 0 }).sum();
    effects.iter().fold(Tally::default(), |sum, effect| {
        sum.add(match effect {
            Effect::GainCreditsAmount(s, Amount::CreditsLostThisResolution) if *s == side => Tally { credits: lost, ..Default::default() },
            effect => tally(effect, side),
        })
    })
}

fn tally(effect: &Effect, side: Side) -> Tally {
    let own = |s: &Side| *s == side;
    match effect {
        Effect::GainCredits(s, n) if own(s) => Tally { credits: *n as i32, ..Default::default() },
        Effect::LoseCredits(s, n) if own(s) => Tally { credits: -(*n as i32), ..Default::default() },
        Effect::GainCreditsAmount(s, amount) if own(s) => {
            let (credits, per_ice_passed) = credits_amount(amount);
            Tally { credits, per_ice_passed, ..Default::default() }
        }
        Effect::DrawCards(s, n) if own(s) => Tally { cards: *n as i32, ..Default::default() },
        Effect::GainClicks(s, n) if own(s) => Tally { clicks: *n as i32, ..Default::default() },
        Effect::LoseClicks(n) => Tally { clicks: -(*n as i32), ..Default::default() },
        Effect::AddCounters(Amount::Fixed(n)) => Tally { counters: *n as i32, ..Default::default() },
        Effect::GiveBadPublicity(Amount::Fixed(n)) if side == Side::Runner => Tally { bad_publicity: *n as i32, ..Default::default() },
        Effect::RemoveCounters(Amount::Fixed(n)) => Tally { counters: -(*n as i32), ..Default::default() },
        Effect::GainCreditsPerCounter { side: s, credits_per_counter } if own(s) => {
            Tally { cashout_per_counter: *credits_per_counter, ..Default::default() }
        }
        Effect::TakeAllCountersAsCredits(s) if own(s) => Tally { cashout_per_counter: 1, ..Default::default() },
        Effect::Sequence(effects) => tally_list(effects, side),
        Effect::EffectIf { effect, .. } => tally(effect, side),
        // "When that run ends" said inside a success rider — Dirty
        // Laundry's "if successful, gain 5[credit]" registers the gain
        // for the run's end once the run succeeds (Phase 5 §64). Tallied
        // as what it registers: read as nothing, the rider paid nothing,
        // and a run event whose whole payout is one was never played.
        Effect::SetRunEndedEffect(effect) => tally(effect, side),
        Effect::PresentChoice { chooser, options, .. } => {
            let tallies = options.iter().map(|option| tally(option, side));
            if *chooser == side { tallies.max_by_key(|t| t.worth()) } else { tallies.min_by_key(|t| t.worth()) }
                .unwrap_or_default()
        }
        // "Resolve 2 of the following" (Bahia Bands; Phase 5 §56): the
        // chooser's best `count` options by worth, summed — the opponent's
        // worst. An option that reads as nothing here (a tag removed, run
        // credits for trash costs) is simply not among the best.
        Effect::ResolveSomeOf { chooser, count, options, .. } => {
            let mut tallies: Vec<Tally> = options.iter().map(|option| tally(option, side)).collect();
            tallies.sort_by_key(|t| if *chooser == side { -t.worth() } else { t.worth() });
            tallies.into_iter().take(*count as usize).fold(Tally::default(), Tally::add)
        }
        // "Install 1 card from your grip, paying N[credit] less" (Bahia
        // Bands): the install's click saved and the discount, read as a
        // click and N credits whether or not the grip holds one — the
        // tally reads text, not the table.
        Effect::PromptChooseCards { then: Some(then), .. } if matches!(then.as_ref(), Effect::InstallRunnerCardFromGripWithDiscount(_)) => {
            let credits = match then.as_ref() {
                Effect::InstallRunnerCardFromGripWithDiscount(netrunner_core::dsl::Discount::Credits(n)) => *n as i32,
                _ => 0,
            };
            Tally { credits, clicks: 1, ..Default::default() }
        }
        _ => Tally::default(),
    }
}

/// A credit amount as a flat number and a number per piece of ice the
/// run passed: `Fixed`, `Increased` summed, `IcePassedLastRun` (and
/// `IcePassedThisRun`) one per piece; any other count is nothing here.
fn credits_amount(amount: &Amount) -> (i32, i32) {
    match amount {
        Amount::Fixed(n) => (*n as i32, 0),
        Amount::Increased { amount, by } => {
            let (a, p) = credits_amount(amount);
            let (b, q) = credits_amount(by);
            (a + b, p + q)
        }
        Amount::IcePassedLastRun | Amount::IcePassedThisRun => (0, 1),
        _ => (0, 0),
    }
}

/// What the riders set to resolve when `run` ends pay `side`, succeed or
/// not (`RunState::on_end`, `Effect::SetRunEndedEffect`; Phase 5 §53),
/// with `passed` the pieces of ice the run will have passed by then —
/// Bravado's "When that run ends, gain 6[credit] plus 1[credit] for each
/// piece of ice you passed during that run", Raindrops Cut Stone's draw.
/// Tallied as `rider_income` tallies a success rider, and like it read
/// only off a run the search itself began: `determinize` leaves a run in
/// progress no riders.
pub(super) fn run_end_income(run: &RunState, side: Side, passed: u32) -> (i32, u32) {
    let sum = run.on_end.iter().map(|rider| tally(&rider.effect, side)).fold(Tally::default(), Tally::add);
    (sum.credits + sum.per_ice_passed * passed as i32, sum.cards.max(0) as u32)
}

/// What the rider on `run` pays `side` when the run succeeds (Phase 5
/// §31): the credits and cards its `on_success_effect` declares, tallied
/// as a play is (`tally`: a `Sequence` summed, an `EffectIf` as if its
/// condition held, the opponent's choice at its worst) — Clean Getaway's
/// "if successful, gain 6[credit]", Red Team's "take 3[credit] from this
/// resource", Jailbreak's and Joy Ride's draws. A rider that pays in
/// anything else is nothing here; the accesses it adds are
/// `rider_accesses`. The clicks are what a rider saves — an install
/// from the grip without its click (Bahia Bands; §56). The rider is
/// seeded onto the run by the card that began it and is read here only
/// off a run the search itself began, so it is never a sampled guess: a
/// run in progress when the view was taken carries none (`determinize`
/// leaves it `None`).
pub(super) fn rider_income(run: &RunState, side: Side) -> (i32, u32, u32) {
    let sum = run.on_success_effect.as_deref().map(|effect| tally(effect, side)).unwrap_or_default();
    (sum.credits, sum.cards.max(0) as u32, sum.clicks.max(0) as u32)
}

/// The bad publicity the rider on `run` gives the Corp when the run
/// succeeds (Phase 5 §69), tallied as `rider_income` tallies credits:
/// Take a Dive's "if a subroutine resolved during this run, the Corp
/// takes 1 bad publicity", its condition taken as holding, as every
/// `EffectIf` in a tally is.
pub(super) fn rider_bad_publicity(run: &RunState) -> u32 {
    run.on_success_effect.as_deref().map_or(0, |effect| tally(effect, Side::Runner).bad_publicity.max(0) as u32)
}

/// The accesses the rider on `run` adds to a breach of `server` beyond
/// the first — Jailbreak's "access 1 additional card" (`Effect::
/// AddAdditionalAccess`, rewritten to the chosen server when the run was
/// begun). Read off the rider because the run's own count
/// (`additional_hq_access`, `additional_rd_access`) is written only when
/// the run succeeds.
pub(super) fn rider_accesses(run: &RunState, server: netrunner_core::rules::ServerId) -> u32 {
    let mut count = 0;
    if let Some(effect) = run.on_success_effect.as_deref() {
        effect.for_each_effect(&mut |effect| {
            if let Effect::AddAdditionalAccess { server: added, count: n } = effect
                && *added == server
            {
                count += *n;
            }
        });
    }
    count
}

/// What a breach replaced gives the Runner instead (Phase 5 §66): the
/// credits and cards the replacement pays, and the cards of R&D it looks
/// at to take one of — Stargate's "reveal the top 3 cards of R&D. Trash 1
/// of the revealed cards", Khusyuk's "access 1 of the set-aside cards".
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Instead {
    pub credits: i32,
    pub cards: i32,
    pub looks: u32,
}

impl Instead {
    fn add(self, other: Instead) -> Instead {
        Instead { credits: self.credits + other.credits, cards: self.cards + other.cards, looks: self.looks.max(other.looks) }
    }

    /// The order the numbers a replacement lets its Runner choose are
    /// compared in, each about a click's worth as `Tally::worth` reads.
    fn worth(self) -> i32 {
        self.credits + self.cards + self.looks as i32
    }
}

/// `Instead` for a replacement `effect` that resolves as a card hosting
/// `hosted` counters. A number the Runner chooses is read at its best
/// (`Effect::with_chosen_number` over its range, as the engine writes it
/// in): Bank Job's "take any number of credits from this resource" is
/// every credit on it, Khusyuk's install cost the one most of the rig was
/// installed at. **Why it is read at all:** the run leaf priced every run
/// by its breach, so a run whose breach is replaced read as the breach it
/// never makes — Khusyuk as an R&D run for 3[c], Stargate as a program
/// that runs R&D for a click, Bank Job as a remote run — and the planner
/// played none of them (`diag precepts --sweep-decks`, random seats 8, 14
/// and 9 plays in 630 games).
pub(super) fn instead_of_breach(effect: &Effect, state: &GameState, registry: &CardRegistry, hosted: u32) -> Instead {
    let mut set_aside = 0;
    instead(effect, state, registry, hosted, &mut set_aside)
}

fn instead(effect: &Effect, state: &GameState, registry: &CardRegistry, hosted: u32, set_aside: &mut u32) -> Instead {
    use netrunner_core::dsl::{CardFilter, CardZoneRef};
    let amount = |amount: &Amount| replacement_amount(amount, state, registry, hosted);
    match effect {
        Effect::GainCredits(Side::Runner, n) => Instead { credits: *n as i32, ..Default::default() },
        Effect::GainCreditsAmount(Side::Runner, n) => Instead { credits: amount(n) as i32, ..Default::default() },
        Effect::DrawCards(Side::Runner, n) => Instead { cards: *n as i32, ..Default::default() },
        Effect::Sequence(effects) => effects.iter().fold(Instead::default(), |sum, effect| sum.add(instead(effect, state, registry, hosted, set_aside))),
        Effect::EffectIf { effect, .. } => instead(effect, state, registry, hosted, set_aside),
        Effect::SetAsideFromTopUntil { deck: Side::Corp, count, .. } => {
            *set_aside += count;
            Instead::default()
        }
        Effect::Repeat { times, effect } => {
            if let Effect::SetAsideFromTopUntil { deck: Side::Corp, count, .. } = effect.as_ref() {
                *set_aside += amount(times) * count;
            }
            Instead::default()
        }
        Effect::Access { from: CardZoneRef::OpponentSetAside, .. } => Instead { looks: *set_aside, ..Default::default() },
        // "Instead of breaching HQ, breach R&D. When you do, access 1
        // additional card" (Beatriz Friere Gonzalez; Phase 5 §79): a breach
        // of R&D is its one access, and each card added to it one more.
        // The added cards are counted ahead of the breach they join, as
        // set-aside cards are ahead of their access: looks are a `max` in
        // a sequence, because Stargate's look and its trash are one card.
        Effect::Breach(netrunner_core::rules::ServerId::RnD) => Instead { looks: 1 + *set_aside, ..Default::default() },
        Effect::AddAdditionalAccess { server: netrunner_core::rules::ServerId::RnD, count } => {
            *set_aside += count;
            Instead::default()
        }
        Effect::PromptChooseCards { source: CardZoneRef::OpponentDeck, filter: CardFilter::TopOfZone(n), .. } => {
            Instead { looks: (*n).min(state.corp.r_and_d.len() as u32), ..Default::default() }
        }
        Effect::ChooseNumber { chooser: Side::Runner, min, max, then, .. } => (amount(min)..=amount(max).min(MOST_A_NUMBER_IS_READ_AT))
            .map(|n| {
                let mut set_aside = *set_aside;
                instead(&then.as_ref().clone().with_chosen_number(n), state, registry, hosted, &mut set_aside)
            })
            .max_by_key(|instead| instead.worth())
            .unwrap_or_default(),
        _ => Instead::default(),
    }
}

/// The largest number `instead_of_breach` tries a choice at: Khusyuk's
/// range is printed as 10, and no replacement in the pool asks for more.
const MOST_A_NUMBER_IS_READ_AT: u32 = 20;

/// An amount a replacement names, as it would resolve: what the card
/// hosts, and the Runner's installed cards a filter counts.
fn replacement_amount(amount: &Amount, state: &GameState, registry: &CardRegistry, hosted: u32) -> u32 {
    use netrunner_core::dsl::CardZoneRef;
    match amount {
        Amount::Fixed(n) => *n,
        Amount::HostedCounters => hosted,
        Amount::Reduced { amount, by } => replacement_amount(amount, state, registry, hosted).saturating_sub(replacement_amount(by, state, registry, hosted)),
        Amount::Increased { amount, by } => replacement_amount(amount, state, registry, hosted) + replacement_amount(by, state, registry, hosted),
        Amount::InZone { zone: CardZoneRef::OwnInstalled, filter } => state
            .runner
            .rig
            .iter()
            .filter_map(|card| registry.get(&card.card))
            .filter(|def| netrunner_core::dsl::card_matches_filter(def, filter))
            .count() as u32,
        _ => 0,
    }
}

/// The replacement on `run`'s breach of `server` and whether the Runner
/// may decline it: the one the run carries (a run event's, Stargate's —
/// set when the run began, so read only off a run the search began, as a
/// rider is), else one the rig sets when the run succeeds (Bank Job's "whenever you make a
/// successful run on a remote server, instead of breaching that server").
/// Read as `Instead` with the counters of the card it resolves as.
pub(super) fn breach_replacement(state: &GameState, run: &RunState, registry: &CardRegistry, server: netrunner_core::rules::ServerId) -> Option<(Instead, bool)> {
    use netrunner_core::dsl::{EventFilter, Subject};
    let hosted = |install: Option<netrunner_core::rules::InstallId>| {
        install.and_then(|install| state.runner.rig.iter().find(|card| card.install_id == install)).map_or(0, |card| card.counters)
    };
    if let Some((replaced, effect, optional)) = &run.access_replacement
        && *replaced == server
    {
        return Some((instead_of_breach(effect, state, registry, hosted(run.access_replacement_install)), *optional));
    }
    state
        .runner
        .rig
        .iter()
        .filter_map(|card| registry.get(&card.card).map(|def| (card, def)))
        .flat_map(|(card, def)| def.triggers.iter().map(move |trigger| (card, trigger)))
        .filter(|(_, trigger)| trigger.trigger == Trigger::OnSuccessfulRun && trigger.subject != Some(Subject::This) && trigger.requirement.is_none())
        .filter(|(_, trigger)| match &trigger.when {
            None => true,
            Some(EventFilter::Server(servers)) => servers.contains(&server),
            Some(EventFilter::ServerKind(kind)) => kind.admits(server),
            Some(_) => false,
        })
        .flat_map(|(card, trigger)| trigger.effects.iter().map(move |effect| (card, effect)))
        .filter_map(|(card, effect)| match effect {
            Effect::SetAccessReplacement { server: None, effect, optional } => Some((instead_of_breach(effect, state, registry, card.counters), *optional)),
            _ => None,
        })
        .max_by_key(|(instead, _)| instead.worth())
}

/// `Income` for `def`, read as the struct's docs say.
pub(super) fn declared_income(def: &CardDefinition) -> Income {
    let side = def.side;
    let mut income = Income::default();
    if matches!(def.card_type, CardType::Event | CardType::Operation) {
        let play = def
            .triggers
            .iter()
            .filter(|trigger| trigger.trigger == Trigger::OnPlay)
            .flat_map(|trigger| trigger.effects.iter())
            .fold(Tally::default(), |sum, effect| sum.add(tally(effect, side)));
        income.play_credits = play.credits - def.cost as i32;
        income.play_cards = play.cards.max(0) as u32;
        income.play_clicks = play.clicks;
        return income;
    }
    // Counters every successful run places, cashed below if the card's
    // text cashes them.
    let mut run_counters = 0;
    for trigger in &def.triggers {
        let sum = tally_list(&trigger.effects, side);
        match trigger.trigger {
            Trigger::OnTurnStart => {
                // "You may remove 1 hosted power counter to draw 1 card"
                // (Solidarity Badge, Amanuensis; Phase 5 §77): what the
                // counter pays, out of the stock — a paid choice's cost is
                // not an effect, so the tally read it as nothing.
                let sum = trigger.effects.iter().fold(sum, |sum, effect| match effect {
                    Effect::OfferPaidChoice { side: payer, cost: Cost::RemoveCounters(n), if_paid, .. } if *payer == side => {
                        sum.add(tally(if_paid, side)).add(Tally { counters: -(*n as i32), ..Default::default() })
                    }
                    _ => sum,
                });
                income.turn_credits += sum.credits.max(0) as u32;
                income.turn_cards += sum.cards.max(0) as u32;
                if sum.counters < 0 {
                    income.stocked = true;
                }
            }
            Trigger::OnRez | Trigger::OnInstall => income.printed_stock += sum.counters.max(0) as u32,
            Trigger::OnCardInstalled if sum.counters > 0 => {
                for effect in &trigger.effects {
                    if let Effect::EffectIf { condition: netrunner_core::dsl::EffectRequirement::ThisCardCountersAtLeast(at), effect, .. } = effect {
                        let pays = tally(effect, side).credits;
                        if pays > 0 {
                            income.install_payout = pays as u32;
                            income.install_payout_at = at.div_ceil(sum.counters as u32);
                        }
                    }
                }
            }
            // "The first time each turn you take the basic action to draw 1
            // card, instead draw 2 cards" (Verbal Plasticity; Phase 5 §72):
            // a card a turn, at the rate a turn's draw is read.
            Trigger::OnBasicDrawAction if trigger.first_each_turn => income.turn_cards += sum.cards.max(0) as u32,
            Trigger::OnAgendaScored if side == Side::Runner && trigger.effects.iter().any(|effect| matches!(effect, Effect::TrashCard(netrunner_core::dsl::CardTarget::ThisCard))) => {
                income.score_payout += (sum.credits.max(0) + sum.cards.max(0)) as u32;
            }
            Trigger::OnSuccessfulRun if about_every_run(trigger) => {
                income.run_credits += sum.credits.max(0) as u32;
                income.run_cards += sum.cards.max(0) as u32;
                run_counters += sum.counters.max(0) as u32;
            }
            Trigger::OnTrashedFromAccess | Trigger::OnAgendaStolen if sum.counters > 0 => income.counters_per_turn = 1,
            // "The first time each turn you trash a Corp card" by any means
            // (Solidarity Badge's second trigger, Phase 5 §77), as the
            // access trash is read.
            Trigger::OnCardTrashed if sum.counters > 0 && trigger.first_each_turn => income.counters_per_turn = 1,
            // "Instead of breaching that server, you may take any number
            // of credits from this resource" (Bank Job; Phase 5 §66): its
            // counters cash at a credit apiece, on the runs that take them.
            Trigger::OnSuccessfulRun if trigger.effects.iter().any(cashes_counters_instead_of_breaching) => {
                income.cashout_per_counter = income.cashout_per_counter.max(1);
            }
            _ => {}
        }
        if matches!(trigger.trigger, Trigger::OnTurnStart | Trigger::OnActionPhaseEnd)
            || (trigger.trigger == Trigger::OnSuccessfulRun && about_every_run(trigger))
        {
            for effect in &trigger.effects {
                if let Some((cards, counters)) = sabotage_use(effect)
                    && cards > income.sabotage
                {
                    income.sabotage = cards;
                    income.sabotage_counters = counters;
                }
            }
        }
    }
    // An X[recurring-credit] (Pheromones) is read as nothing: X is the
    // card's counters, which a reading of the card alone does not have.
    income.turn_credits += def.recurring_credits.and_then(netrunner_core::dsl::RecurringCredits::printed).unwrap_or(0);
    for ability in def.abilities.iter().filter(|ability| ability.trigger == Trigger::Paid) {
        // "Hosted virus counter: the ice you are encountering gets −1
        // strength for the remainder of this encounter" (Leech,
        // Datasucker; Phase 5 §73): a counter is a pump the breaker does
        // not buy, a credit of strength apiece, so the counters the card's
        // runs place cash at that rate.
        if let (Some(Cost::RemoveCounters(1)), Effect::ModifyStrength { delta, .. }) = (ability.cost.as_ref(), &ability.effect)
            && *delta < 0
        {
            income.cashout_per_counter = income.cashout_per_counter.max(delta.unsigned_abs());
            continue;
        }
        let (clicks, trashes) = click_cost(ability.cost.as_ref());
        if clicks == 0 && !trashes {
            continue;
        }
        // A run the ability begins pays what its rider declares on
        // success (`run_rider`); the ability's own text around the run is
        // tallied as any other.
        let rider = run_rider(&ability.effect);
        let sum = tally(&ability.effect, side).add(rider.flatten().map(|rider| tally(rider, side)).unwrap_or_default());
        if sum.cashout_per_counter > 0 {
            income.cashout_per_counter = income.cashout_per_counter.max(sum.cashout_per_counter);
            continue;
        }
        // Credits the click takes off the card (Regolith, Telework), or
        // counters it places that the card's own turn starts pay off
        // (Smartware Distributor): either is credits for a click. The
        // cards it draws are credits too, a card at a credit as a turn
        // start's are, and the credits its cost asks besides the click are
        // taken off (Phase 5 §62): Professional Contacts' "[click]: Gain
        // 1[credit] and draw 1 card" was a credit for a click, nothing,
        // and the planner never installed it.
        let gained = sum.credits.max(0) + sum.cards.max(0) - cost_credits(ability.cost.as_ref()) as i32;
        let credits = if sum.credits > 0 || sum.cards > 0 {
            if gained <= 0 {
                continue;
            }
            gained as u32
        } else if sum.counters > 0 && income.stocked && income.turn_credits > 0 {
            sum.counters as u32
        } else {
            continue;
        };
        if credits > income.click_credits {
            income.click_credits = credits;
            income.click_cost = clicks;
            income.click_trashes = trashes;
            income.click_places = sum.credits <= 0 && sum.cards <= 0;
            income.click_runs = rider.is_some();
            income.click_counters = cost_counters(ability.cost.as_ref());
            if sum.counters < 0 || income.click_counters > 0 {
                income.stocked = true;
            }
        }
    }
    income.run_credits += run_counters * income.cashout_per_counter;
    income
}

/// Whether `effect` replaces a breach with credits taken from the card's
/// own counters (Bank Job's "take any number of credits from this
/// resource"): a number up to what it hosts, gained as credits.
fn cashes_counters_instead_of_breaching(effect: &Effect) -> bool {
    let Effect::SetAccessReplacement { effect, .. } = effect else { return false };
    let mut cashes = false;
    effect.for_each_effect(&mut |effect| {
        if let Effect::ChooseNumber { max: Amount::HostedCounters, then, .. } = effect {
            then.for_each_effect(&mut |effect| {
                if matches!(effect, Effect::GainCreditsAmount(Side::Runner, Amount::ChosenNumber)) {
                    cashes = true;
                }
            });
        }
    });
    cashes
}

/// The cards one use of `effect` sabotages and the hosted counters it
/// removes to do it: a bare `Sabotage`, or the Runner's offer to pay
/// counters for one (Nga, Cacophony). `None` for anything else.
fn sabotage_use(effect: &Effect) -> Option<(u32, u32)> {
    match effect {
        Effect::Sabotage(n) => Some((*n, 0)),
        Effect::Sequence(effects) => effects.iter().find_map(sabotage_use),
        Effect::OfferPaidChoice { side: Side::Runner, cost, if_paid, .. } => {
            let counters = match cost {
                Cost::RemoveCounters(n) => *n,
                _ => return None,
            };
            sabotage_use(if_paid).map(|(cards, _)| (cards, counters))
        }
        _ => None,
    }
}

/// Whether a trigger on a successful run pays a run a turn: any run's, on
/// any server, with no condition to meet. "The first time each turn" is
/// one of those — it is exactly a run a turn, which is the rate every
/// such trigger is read at — so DreamNet's draw is read, where it was
/// counted as nothing and the planner never installed the card (Phase 5
/// §57: 0 → 19 uses on a pass of the pool, random seats 8).
///
/// **The first time each turn on a central server is one too** (Phase 5
/// §72): PAN-Weave's "the first time each turn you make a successful run
/// on HQ" and Zenit Chip's "on a central server" are a run a turn as long
/// as the Runner runs that server once a turn, which a central is run for
/// its own sake (`Hq`, `RnD`, `Archives` — never a remote, which may not
/// be there). Without the "first time" a filter on the server stays out:
/// Datasucker's counter on every central run is not a run a turn's.
fn about_every_run(trigger: &netrunner_core::dsl::TriggeredEffect) -> bool {
    use netrunner_core::dsl::{EventFilter, Subject};
    use netrunner_core::rules::ServerId;
    let when = match &trigger.when {
        None => true,
        Some(EventFilter::Server(servers)) => {
            let central = servers.iter().all(|server| matches!(server, ServerId::Hq | ServerId::RnD | ServerId::Archives));
            // Every central (Leech's, Datasucker's "whenever you make a
            // successful run on a central server") is a run a turn too
            // (§73): a central is where a run a turn is made.
            central && (trigger.first_each_turn || servers.len() == 3)
        }
        Some(_) => false,
    };
    trigger.subject != Some(Subject::This) && when && trigger.requirement.is_none()
}

/// The rider a click ability's run pays on success, if the ability begins
/// a run: `Some(Some(_))` for `PromptChooseServer`'s `on_success` (Red
/// Team's "take 3[credit] from this resource"), `Some(None)` for a run
/// with no rider (`InitiateRun`, Conduit's — whose accesses are read as
/// accesses, not income), `None` for an ability that begins no run.
fn run_rider(effect: &Effect) -> Option<Option<&Effect>> {
    match effect {
        Effect::PromptChooseServer { on_success, .. } => Some(on_success.as_deref()),
        Effect::InitiateRun(_) => Some(None),
        Effect::Sequence(effects) => {
            let riders: Vec<_> = effects.iter().filter_map(run_rider).collect();
            if riders.is_empty() { None } else { Some(riders.into_iter().flatten().next()) }
        }
        Effect::EffectIf { effect, .. } => run_rider(effect),
        _ => None,
    }
}

/// The credits a cost takes besides its clicks (Virtual Intelligence:
/// P.I.'s "[click], 1[credit]: Draw 1 card").
fn cost_credits(cost: Option<&Cost>) -> u32 {
    match cost {
        Some(Cost::Credits(n)) => *n,
        Some(Cost::AllOf(parts)) => parts.iter().map(|part| cost_credits(Some(part))).sum(),
        _ => 0,
    }
}

/// The hosted counters a cost removes.
fn cost_counters(cost: Option<&Cost>) -> u32 {
    match cost {
        Some(Cost::RemoveCounters(n)) => *n,
        Some(Cost::AllOf(parts)) => parts.iter().map(|part| cost_counters(Some(part))).sum(),
        _ => 0,
    }
}

/// The clicks a cost takes and whether it trashes the card.
fn click_cost(cost: Option<&Cost>) -> (u32, bool) {
    match cost {
        None => (0, false),
        Some(Cost::Clicks(n)) => (*n, false),
        Some(Cost::TrashSelf) => (0, true),
        Some(Cost::AllOf(parts)) => parts.iter().fold((0, false), |(clicks, trashes), part| {
            let (c, t) = click_cost(Some(part));
            (clicks + c, trashes || t)
        }),
        Some(_) => (0, false),
    }
}

/// Credits an active card will still pay over `horizon` more of its
/// owner's turns, net of the clicks its uses cost: its turn-start credits
/// and cards (a card at a credit), its click ability used once a turn
/// for what it takes over the credit the click would have bought, both
/// bounded by the stock when the credits come off counters (`hosted`, or
/// the printed stock for a card not yet on the table), and its counters
/// cashed at the rate its text names. What a successful run pays it is a
/// run a turn's, and a click ability that begins a run is not charged its
/// click (Phase 5 §32: Pennyshaver, Red Team). Zero for a card that
/// declares no economy.
pub(super) fn future_credits(income: &Income, hosted: Option<u32>, horizon: u32) -> f64 {
    let stock = if income.stocked { Some(hosted.unwrap_or(income.printed_stock)) } else { None };
    let turn = (income.turn_credits + income.turn_cards) * horizon;
    // The stock a turn's use draws on grows by what the card places on
    // itself a turn (Solidarity Badge's counter a trash; Phase 5 §77).
    let turn = stock.map_or(turn, |stock| turn.min(stock + income.counters_per_turn * horizon));
    // A run's credits are a run a turn's (`Income::run_credits`), and the
    // stock they are placed into is not printed, so nothing bounds them.
    let run = (income.run_credits + income.run_cards) * horizon;
    // A click that begins a run buys the run (`Income::click_runs`).
    let charged = if income.click_runs { 0 } else { income.click_cost };
    let click = if income.click_credits > charged && !income.click_places {
        let net = income.click_credits - charged;
        if income.click_trashes {
            net
        } else {
            let per_use = if income.click_counters > 0 { income.click_counters } else { income.click_credits.max(1) };
            let uses = stock.map_or(horizon, |stock| horizon.min(stock / per_use));
            net * uses
        }
    } else {
        0
    };
    let cashout = income.cashout_per_counter * hosted.unwrap_or(income.printed_stock);
    f64::from(turn + run + click + cashout + sabotaged(income, hosted, horizon) + income.score_payout) + install_payout(income, hosted, horizon)
}

/// The credits `effect` gives `side`, as `tally` reads them.
pub(super) fn effect_credits(effect: &Effect, side: Side) -> i32 {
    tally(effect, side).credits
}

/// The share of a payout on the card's counters (`Income::install_payout`)
/// the horizon reaches, at an install a turn: the whole of it once the
/// installs still owed fit in the turns left, a share of it before.
fn install_payout(income: &Income, hosted: Option<u32>, horizon: u32) -> f64 {
    if income.install_payout == 0 {
        return 0.0;
    }
    let owed = income.install_payout_at.saturating_sub(hosted.unwrap_or(0)).max(1);
    f64::from(income.install_payout) * (f64::from(horizon) / f64::from(owed)).min(1.0)
}

/// The cards the card's sabotage will take from the Corp over `horizon`
/// more turns, a card at a credit as a draw is (Phase 5 §60): a use a
/// turn, bounded by the counters the uses remove — what it hosts (or
/// prints, for a card not yet on the table) and what it gains a turn.
pub(super) fn sabotaged(income: &Income, hosted: Option<u32>, horizon: u32) -> u32 {
    if income.sabotage == 0 {
        return 0;
    }
    let uses = match income.sabotage_counters {
        0 => horizon,
        per_use => horizon.min((hosted.unwrap_or(income.printed_stock) + income.counters_per_turn * horizon) / per_use),
    };
    uses * income.sabotage
}

/// What a Corp card's turn trigger saves in installs from HQ over
/// `horizon` more of the Corp's turns, in credits: each turn one card the
/// trigger may choose is installed without the click it would cost (a
/// click a credit, the guide's rate) and at `discount` credits less, for
/// as many turns as HQ holds such a card now — Mercia B4LL4RD's "when your
/// action phase ends, you may install 1 piece of ice from HQ, paying 1[c]
/// less", Warm Reception's "when your turn begins, you may install 1 card
/// from HQ" (Phase 5 §43). Read off the trigger — a `PromptChooseCards`
/// from HQ whose `then` installs from HQ, on a turn's beginning or the end
/// of its action phase — so it names no card. Zero for a card with none.
///
/// **Why.** `declared_income` reads what a card pays, and an install is
/// not a payment, so Mercia was worth what any rezzed upgrade is (2.0 at
/// the planner's weights), and LEO Construction's end-the-run, which
/// trashes a rezzed bioroid, traded her for runs that threatened about
/// that much — while she installs a piece of ice a turn out of an Agency
/// deck that holds sixteen of them in forty-nine cards.
pub(super) fn turn_installs(state: &GameState, def: &CardDefinition, registry: &CardRegistry, horizon: u32) -> f64 {
    let mut per_turn = 0;
    for trigger in def.triggers.iter().filter(|trigger| matches!(trigger.trigger, Trigger::OnTurnStart | Trigger::OnActionPhaseEnd)) {
        for effect in &trigger.effects {
            effect.for_each_effect(&mut |effect| {
                if let Effect::PromptChooseCards { source: CardZoneRef::OwnHq, filter, then: Some(then), .. } = effect {
                    let mut discount = None;
                    then.for_each_effect(&mut |effect| {
                        if let Effect::PromptInstallCorpCard { origin_zone: CardZoneRef::OwnHq, discount: d, .. } = effect {
                            discount = Some(*d);
                        }
                    });
                    if let Some(discount) = discount {
                        let held = state.corp.hq.iter().filter_map(|card| registry.get(card)).filter(|card| card_matches_filter(card, filter)).count() as u32;
                        per_turn += (1 + discount) * horizon.min(held);
                    }
                }
            });
        }
    }
    f64::from(per_turn)
}

/// The Corp's rez reserve: the printed cost of the dearest unrezzed piece
/// of ICE it has installed, on any server — the one rez that stops a run
/// (the strategy guide: "they can afford the expensive run, or the rez
/// that stops it"). Zero with nothing face down. Printed cost, ignoring
/// what the table adds or takes off it, as `is_unrezzed_threat` reads it.
pub(super) fn rez_reserve(state: &GameState, registry: &CardRegistry) -> u32 {
    use netrunner_core::rules::InstallSlot;
    state
        .corp
        .installed
        .iter()
        .filter(|card| card.slot == InstallSlot::Ice && !card.rezzed)
        .filter_map(|card| registry.get(&card.card))
        .map(|def| def.cost)
        .max()
        .unwrap_or(0)
}

/// Unrezzed ICE the Corp could not rez right now at its printed cost —
/// the installs that are a promise the bank does not cover. See
/// `UNAFFORDABLE_ICE_WEIGHT`.
pub(super) fn unaffordable_ice(state: &GameState, registry: &CardRegistry) -> usize {
    use netrunner_core::rules::InstallSlot;
    let credits = state.corp.resources.credits.0;
    state
        .corp
        .installed
        .iter()
        .filter(|card| card.slot == InstallSlot::Ice && !card.rezzed)
        .filter_map(|card| registry.get(&card.card))
        .filter(|def| def.cost > credits)
        .count()
}

/// The credits stealing the installed agenda `agenda` would cost the
/// Runner on top of the break (`continuous::steal_price`), `None` when the
/// price holds something other than credits and clicks — taken as
/// unpayable, as the Runner's `can_pay_to_steal` takes it. Phase 5 §68:
/// NAPD Cordon's "4[credit] plus 2[credit] for each advancement counter
/// on that agenda" is reckoned as the agenda is accessed (CR 1.16.2b) and
/// reads the counters of the card under access, so the price is asked of
/// a copy of the board with this agenda under access; a board no card
/// taxes is never copied.
pub(super) fn steal_credits(state: &GameState, registry: &CardRegistry, agenda: &netrunner_core::rules::InstalledCard) -> Option<u32> {
    use netrunner_core::rules::continuous::steal_price;
    use netrunner_core::rules::{AccessState, RunState};
    let Some(def) = registry.get(&agenda.card) else { return Some(0) };
    if steal_price(state, registry, def).is_none() {
        return Some(0);
    }
    let mut accessing = state.clone();
    let mut run = accessing.active_run.take().unwrap_or_else(|| RunState { server: agenda.server, ..RunState::default() });
    run.access_state = Some(AccessState { server: agenda.server, pending_install: Some(agenda.install_id), ..AccessState::default() });
    accessing.active_run = Some(run);
    steal_price(&accessing, registry, def).map_or(Some(0), |cost| price_credits(&cost))
}

/// The credits the table adds to running `server` (`continuous::run_costs`,
/// CR 6.3.2b), `None` when a cost is something other than credits and
/// clicks, taken as unpayable as `steal_credits` takes one. Phase 5 §70:
/// Earth Station: SEA Headquarters flipped makes a run on a remote cost
/// 6[credit], which is the identity's whole point.
pub(super) fn run_credits(state: &GameState, registry: &CardRegistry, server: netrunner_core::rules::ServerId) -> Option<u32> {
    netrunner_core::rules::continuous::run_costs(state, registry, server).iter().try_fold(0, |sum, cost| price_credits(cost).map(|n| sum + n))
}

/// A cost in credits, clicks counted as none; `None` for anything else.
fn price_credits(cost: &netrunner_core::dsl::Cost) -> Option<u32> {
    use netrunner_core::dsl::Cost;
    match cost {
        Cost::Credits(n) => Some(*n),
        Cost::Clicks(_) => Some(0),
        Cost::AllOf(parts) => parts.iter().try_fold(0, |sum, part| price_credits(part).map(|n| sum + n)),
        _ => None,
    }
}

/// What the rig would spend to break into `server` if the Corp rezzed what
/// it can afford: `server_break_cost`'s reading with the unrezzed ICE the
/// Corp's credits cover added, taken in the order the Runner meets it,
/// each piece's rez paid out of one budget. `None` when a piece the Corp
/// could turn face up is one no rig card breaks. The Corp's reading of
/// its own taxing window, which it can make because the face-down ICE is
/// its own; the Runner's reading is `server_break_cost`, rezzed only.
pub(super) fn taxing_cost(state: &GameState, server: netrunner_core::rules::ServerId, registry: &CardRegistry) -> Option<u32> {
    use netrunner_core::rules::{EncounteredSubroutine, InstallSlot, RunIce};
    let mut total = 0;
    let mut budget = state.corp.resources.credits.0;
    let mut stock = fresh_stock(state);
    for installed in state.corp.installed.iter().filter(|c| c.server == server && c.slot == InstallSlot::Ice) {
        let def = registry.get(&installed.card)?;
        if !installed.rezzed {
            if def.cost > budget {
                continue;
            }
            budget -= def.cost;
        }
        let CardType::Ice(ice_type) = def.card_type else { continue };
        let ice = RunIce {
            card_id: installed.card.clone(),
            install_id: installed.install_id,
            ice_type,
            subroutines: def
                .subroutines
                .iter()
                .enumerate()
                .map(|(id, definition)| EncounteredSubroutine { id, definition: definition.clone(), status: SubroutineStatus::Pending, gained: false })
                .collect(),
            rezzed: true,
        };
        total += cheapest_break_cost(state, &ice, registry, &mut stock)?;
    }
    Some(total)
}

// ---------------------------------------------------------------------
// The Corp's plans (Stage 6): what the Corp reads about its own board
// and hand, and the Runner's public state, for the plan terms.
// ---------------------------------------------------------------------

/// The agenda points a breach of `run`'s server would reach, as the Corp
/// can count them: the agenda in a remote's root, HQ's agenda points at
/// one access over its size, R&D's at the deck's agenda density (the
/// Corp's own deck, whose order it does not know), and every agenda in
/// Archives, which a breach accesses whole. One access a run; the cards
/// a run event adds are not read. See `RUN_STAKES_WEIGHT`.
pub(super) fn run_stakes(state: &GameState, run: &RunState, registry: &CardRegistry) -> f64 {
    server_stakes(state, run.server, registry)
}

/// `run_stakes` for a run on `server`, asked between runs too (Phase 5
/// §61: what a lockdown that denies a breach takes from the Runner's next
/// run).
pub(super) fn server_stakes(state: &GameState, server: netrunner_core::rules::ServerId, registry: &CardRegistry) -> f64 {
    use netrunner_core::rules::{InstallSlot, ServerId};
    let points = |card: &netrunner_core::dsl::CardId| registry.get(card).and_then(|def| def.agenda_points).map_or(0.0, f64::from);
    let density = |cards: &[netrunner_core::dsl::CardId]| if cards.is_empty() { 0.0 } else { cards.iter().map(points).sum::<f64>() / cards.len() as f64 };
    match server {
        ServerId::Hq => density(&state.corp.hq),
        ServerId::RnD => density(&state.corp.r_and_d),
        ServerId::Archives => state.corp.archives.iter().map(|card| points(&card.card)).sum(),
        ServerId::Remote(_) => state
            .corp
            .installed
            .iter()
            .filter(|card| card.server == server && card.slot == InstallSlot::Root)
            .map(|card| points(&card.card))
            .sum(),
    }
}

/// The advancement tokens the Corp could place next turn: one a click
/// and a credit, and what the operations in HQ declare
/// (`PlaceAdvancementCounters` in an `OnPlay`, Seamless Launch's two
/// for a click and a credit, Touch-ups' two for a click and two), the
/// declared ones first, within three clicks and the credits it holds.
/// The never-advance line's arithmetic: "Next turn, Seamless Launch
/// places 2 advancement counters on a card you did not install this
/// turn, and one more advance scores a 3-advancement agenda". See
/// `NEVER_ADVANCE_WEIGHT`.
pub(super) fn next_turn_advancements(state: &GameState, registry: &CardRegistry) -> u32 {
    let mut declared: Vec<(u32, u32)> = state
        .corp
        .hq
        .iter()
        .filter_map(|card| registry.get(card))
        .filter(|def| def.card_type == CardType::Operation)
        .filter_map(|def| {
            let mut tokens = 0;
            for trigger in def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnPlay) {
                for effect in &trigger.effects {
                    effect.for_each_effect(&mut |effect| {
                        if let Effect::PlaceAdvancementCounters(Amount::Fixed(n)) = effect {
                            tokens += *n;
                        }
                    });
                }
            }
            (tokens > 0).then_some((tokens, def.cost))
        })
        .collect();
    declared.sort_by_key(|&(tokens, _)| std::cmp::Reverse(tokens));
    let mut clicks = CORP_CLICKS_A_TURN;
    let mut credits = state.corp.resources.credits.0;
    let mut tokens = 0;
    for (placed, cost) in declared {
        if clicks == 0 {
            break;
        }
        if cost <= credits {
            clicks -= 1;
            credits -= cost;
            tokens += placed;
        }
    }
    tokens + clicks.min(credits)
}

/// The Corp's clicks a turn, for a reading of what next turn can do.
const CORP_CLICKS_A_TURN: u32 = 3;

/// The fixed damage the operations in HQ could deal next turn — each
/// `DealDamage` in an `OnPlay` whose play requirement and trigger
/// requirement are met now (none, or "if the Runner is tagged"), the
/// largest first, within three clicks and the credits the Corp holds.
/// Scorched Earth's four against a tagged Runner; nothing for an
/// operation whose damage reads the turn (Neurospike), which the
/// planner's own line prices when it scores. See `LETHAL_THREAT_WEIGHT`.
pub(super) fn damage_in_reach(state: &GameState, registry: &CardRegistry) -> u32 {
    use netrunner_core::dsl::EffectRequirement;
    let met = |requirement: &Option<EffectRequirement>| match requirement {
        None => true,
        Some(EffectRequirement::IsTagged) => state.runner.tags > 0,
        Some(_) => false,
    };
    let mut held: Vec<(u32, u32)> = state
        .corp
        .hq
        .iter()
        .filter_map(|card| registry.get(card))
        .filter(|def| def.card_type == CardType::Operation && met(&def.play_requirement))
        .filter_map(|def| {
            let mut damage = 0;
            for trigger in def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnPlay && met(&trigger.requirement)) {
                for effect in &trigger.effects {
                    effect.for_each_effect(&mut |effect| {
                        if let Effect::DealDamage(_, n) = effect {
                            damage += *n as u32;
                        }
                    });
                }
            }
            (damage > 0).then_some((damage, def.cost))
        })
        .collect();
    held.sort_by_key(|&(damage, _)| std::cmp::Reverse(damage));
    let mut clicks = CORP_CLICKS_A_TURN;
    let mut credits = state.corp.resources.credits.0;
    let mut damage = 0;
    for (dealt, cost) in held {
        if clicks == 0 {
            break;
        }
        if cost <= credits {
            clicks -= 1;
            credits -= cost;
            damage += dealt;
        }
    }
    damage
}

/// The face-down ICE the Corp could rez at its printed cost in the
/// server the Runner is running — the rezzes it is holding — and none
/// with no run on. See `REZ_HELD_WEIGHT`.
pub(super) fn held_rezzes(state: &GameState, registry: &CardRegistry) -> usize {
    use netrunner_core::rules::InstallSlot;
    let Some(run) = &state.active_run else { return 0 };
    let credits = state.corp.resources.credits.0;
    state
        .corp
        .installed
        .iter()
        .filter(|card| card.server == run.server && card.slot == InstallSlot::Ice && !card.rezzed)
        .filter_map(|card| registry.get(&card.card))
        .filter(|def| def.cost <= credits)
        .count()
}

/// A card whose text asks for a tag on the Runner: "play only if the
/// Runner is tagged" (Scorched Earth, Retribution), a trigger with it as
/// the requirement, or an effect conditioned on it (Orbital
/// Superiority's scored half). Read off the DSL, as every recogniser
/// here is. See `TAG_LEVERAGE_WEIGHT`.
pub fn punishes_tags(def: &CardDefinition) -> bool {
    use netrunner_core::dsl::EffectRequirement;
    if matches!(def.play_requirement, Some(EffectRequirement::IsTagged))
        || def.triggers.iter().any(|trigger| matches!(trigger.requirement, Some(EffectRequirement::IsTagged)))
    {
        return true;
    }
    let mut found = false;
    for_each_declared_effect(def, &mut |effect| {
        if let Effect::EffectIf { condition: EffectRequirement::IsTagged, .. } = effect {
            found = true;
        }
    });
    found
}

/// Whether the Corp holds, in HQ, a card that punishes a tag.
pub(super) fn holds_tag_punishment(state: &GameState, registry: &CardRegistry) -> bool {
    state.corp.hq.iter().filter_map(|card| registry.get(card)).any(punishes_tags)
}

/// Adjacent pairs of ICE on one server, outermost first, where the outer
/// piece cannot end the run and the inner piece can — the taxing piece
/// outside the stopping one, which the guide's habit puts the other way
/// round. Every piece, face down or not: the Corp knows its own ICE.
/// See `ICE_ORDER_WEIGHT`.
pub(super) fn ice_out_of_order(state: &GameState, registry: &CardRegistry) -> usize {
    use netrunner_core::rules::InstallSlot;
    let ends_the_run = |card: &InstalledCard| {
        registry.get(&card.card).is_some_and(|def| def.subroutines.iter().any(|sub| sub.effect.can_end_the_run()))
    };
    let mut servers: Vec<netrunner_core::rules::ServerId> = Vec::new();
    for card in state.corp.installed.iter().filter(|card| card.slot == InstallSlot::Ice) {
        if !servers.contains(&card.server) {
            servers.push(card.server);
        }
    }
    servers
        .into_iter()
        .map(|server| {
            let stops: Vec<bool> = state
                .corp
                .installed
                .iter()
                .filter(|card| card.server == server && card.slot == InstallSlot::Ice)
                .map(ends_the_run)
                .collect();
            stops.windows(2).filter(|pair| !pair[0] && pair[1]).count()
        })
        .sum()
}

/// Whether the Runner has beaten the wall: their rig breaks every
/// subtype of ICE, and their credits cover what breaking into `fort` would
/// cost with the Corp's affordable rezzes made (`taxing_cost`; nothing
/// with no fort). "Once the Runner has spent everything building a rig
/// that beats the wall, score the last points from hand, where that rig
/// is no use." See `Weights::fort_until_beaten`.
///
/// **Read off the Runner's side, so the Corp cannot unbeat it** (§45).
/// It was the rig covering the pieces the fort has, once there were at
/// least the fort's depth of them — and so a count the Corp moves itself:
/// one piece too few was no wall anyone beat, and the whole of the fort
/// terms came back. LEO Construction's trash of its own Bumi 1.0 at a
/// run's initiation scored +13.0 for that (10.0 of it the central ICE),
/// and adding the piece that made the depth read as losing it. Every
/// subtype is what a Corp could still put in front of the rig; the
/// credits are the one part the wall moves, and that part only one way —
/// another piece costs more to break. The depth rule was there because a
/// remote with no ICE had been "covered" (nothing to cover) the turn it
/// was made, which a rig that breaks every subtype is not.
pub(super) fn fort_beaten(state: &GameState, fort: Option<netrunner_core::rules::ServerId>, registry: &CardRegistry) -> bool {
    rig_coverage(state, registry).iter().all(|covered| *covered)
        && fort.map_or(Some(0), |fort| taxing_cost(state, fort, registry)).is_some_and(|cost| cost <= state.runner.resources.credits.0)
}

// ---------------------------------------------------------------------
// The Runner's plans, and the identity both chairs read (Stage 7): what
// the Runner reads off the Corp's identity, the ICE the Corp has shown,
// and the public count of what the Corp has drawn and not played.
// ---------------------------------------------------------------------

/// The Corp's faction, read off its identity — public in every view.
/// `None` in a fixture with no identity.
pub(super) fn corp_faction(state: &GameState, registry: &CardRegistry) -> Option<netrunner_core::card::Faction> {
    state.corp.identity.as_ref().and_then(|id| registry.get(id)).and_then(|def| def.faction)
}

/// Whether a Corp of `faction` is one the guide says punishes runs:
/// "Jinteki with its net damage, NBN with its tags." Shared with `diag
/// precepts`, whose last-click line bins by the same two.
pub fn punishes_runs(faction: Option<netrunner_core::card::Faction>) -> bool {
    use netrunner_core::card::Faction;
    matches!(faction, Some(Faction::Jinteki | Faction::Nbn))
}

/// Whether the Corp across the table punishes runs: by its identity
/// (`punishes_runs`), or by what it has shown — a rezzed piece of ICE
/// whose subroutines deal damage or give tags. Either is public. See
/// `LAST_CLICK_RUN_WEIGHT`.
pub(super) fn corp_punishes_runs(state: &GameState, registry: &CardRegistry) -> bool {
    use netrunner_core::rules::InstallSlot;
    if punishes_runs(corp_faction(state, registry)) {
        return true;
    }
    state
        .corp
        .installed
        .iter()
        .filter(|card| card.slot == InstallSlot::Ice && card.rezzed)
        .filter_map(|card| registry.get(&card.card))
        .any(|def| {
            let mut punishes = false;
            for sub in &def.subroutines {
                sub.effect.for_each_effect(&mut |effect| {
                    if matches!(effect, Effect::DealDamage(..) | Effect::DealDamageAmount(..) | Effect::GiveTags(_)) {
                        punishes = true;
                    }
                });
            }
            punishes
        })
}

/// Whether `run` has something unknown in the way: face-down ICE still
/// ahead of the Runner, or a card the breach would show it for the
/// first time — HQ's and R&D's are always unknown, a remote's or
/// Archives' only while face down and never accessed. What there is to
/// fear on a last-click run; a run through rezzed ICE into cards the
/// Runner has already seen fears nothing.
pub(super) fn unknown_ahead(state: &GameState, run: &RunState) -> bool {
    use netrunner_core::rules::{InstallSlot, ServerId};
    if run.ice.iter().skip(run.position).any(|ice| !ice.rezzed) {
        return true;
    }
    match run.server {
        ServerId::Hq | ServerId::RnD => true,
        ServerId::Archives => state.corp.archives.iter().any(|card| card.facedown),
        ServerId::Remote(_) => state
            .corp
            .installed
            .iter()
            .any(|card| card.server == run.server && card.slot == InstallSlot::Root && !card.rezzed && !card.seen_by_runner),
    }
}

/// Whether the Runner has just begun a run on its last click: its own
/// action phase, no clicks left, and the run still at its initiation —
/// the state the planner prices a run's line at, and no state a
/// jack-out is offered in (the first movement phase comes after, CR
/// 6.6.3), so the term this reads for is paid on starting the run and
/// never on staying in it. See `LAST_CLICK_RUN_WEIGHT`.
pub(super) fn last_click_run(state: &GameState) -> bool {
    state.phase == GamePhase::Action(Side::Runner)
        && state.runner.resources.clicks.0 == 0
        && state.active_run.as_ref().is_some_and(|run| run.phase == RunPhase::Initiation)
}

/// The most damage one access is feared to deal: the largest a known
/// trap would do now — rezzed or seen on the table (`trap_damage`), or
/// face up in Archives — and, against a Jinteki Corp, at least
/// `TYPICAL_NET_DAMAGE`, because "a threat of flatline behind every
/// face-down card" is that faction's chapter. A face-down card never
/// seen is not read: its identity in a sample is a guess. See
/// `FEARED_FLATLINE_WEIGHT`.
pub(super) fn damage_feared(state: &GameState, registry: &CardRegistry) -> usize {
    use netrunner_core::card::Faction;
    let mut feared = if corp_faction(state, registry) == Some(Faction::Jinteki) { TYPICAL_NET_DAMAGE } else { 0 };
    for installed in state.corp.installed.iter().filter(|card| card.rezzed || card.seen_by_runner) {
        if let Some(def) = registry.get(&installed.card)
            && punishes_access_with_damage(def)
        {
            feared = feared.max(trap_damage(state, installed, def));
        }
    }
    for archived in state.corp.archives.iter().filter(|card| !card.facedown) {
        if let Some(def) = registry.get(&archived.card)
            && punishes_access_with_damage(def)
        {
            let fixed = InstalledCard { card: archived.card.clone(), ..Default::default() };
            feared = feared.max(trap_damage(state, &fixed, def));
        }
    }
    feared
}

/// The ICE subtypes the Corp has shown the Runner, as `rig_coverage`'s
/// flags: a piece rezzed on the table, one once rezzed and face down
/// again (`seen_by_runner`, set at the rez), or one face up in
/// Archives. "Install breakers for the ICE the Corp has actually
/// rezzed." See `UNSHOWN_BREAKER_WEIGHT`.
pub(super) fn ice_shown(state: &GameState, registry: &CardRegistry) -> [bool; 3] {
    use netrunner_core::rules::InstallSlot;
    let mut shown = [false; 3];
    let mut show = |card: &netrunner_core::dsl::CardId| {
        if let Some(CardType::Ice(subtype)) = registry.get(card).map(|def| &def.card_type)
            && let Some(slot) = subtype_slot(*subtype)
        {
            shown[slot] = true;
        }
    };
    for installed in state.corp.installed.iter().filter(|card| card.slot == InstallSlot::Ice && (card.rezzed || card.seen_by_runner)) {
        show(&installed.card);
    }
    for archived in state.corp.archives.iter().filter(|card| !card.facedown) {
        show(&archived.card);
    }
    shown
}

/// The subtypes the rig covers that the Corp has not shown — a breaker
/// installed for ICE the Corp might have.
pub(super) fn unshown_coverage(state: &GameState, registry: &CardRegistry) -> usize {
    let shown = ice_shown(state, registry);
    rig_coverage(state, registry).into_iter().zip(shown).filter(|(covered, shown)| *covered && !shown).count()
}

/// The agenda points one access is expected to find in the Corp's hand
/// and in its deck, as the Runner can count them: `(hq, rd)`, each per
/// card. The deck must hold the points its size demands (CR 1.4.6: 18
/// at 40–44 cards, 20 at 45–49, two more for each five over), and the
/// Runner counts the deck by every Corp card it can see a place for.
/// R&D is at the deck's density — its order is nobody's to know. HQ is
/// what the Corp has drawn less what is accounted for: the points it
/// scored, the points the Runner stole, the agendas face up in Archives
/// and the installed agendas the Runner has seen; whatever is left of
/// the drawn share is somewhere the Runner has not looked — HQ, a
/// face-down card in Archives, a face-down root it has not accessed —
/// and is spread over those cards evenly, HQ's share at most the hand's
/// cards at the pool's dearest point value. (Attributed to HQ alone it
/// was every agenda the Corp had installed in a remote, and the Runner
/// ran HQ for the cards on the table.) "HQ when the Corp is holding
/// cards without scoring." See `RUNNER_STAKES_WEIGHT`.
pub(super) fn agenda_points_expected(state: &GameState, registry: &CardRegistry) -> (f64, f64) {
    let points = |card: &netrunner_core::dsl::CardId| registry.get(card).and_then(|def| def.agenda_points).map_or(0.0, f64::from);
    let counted = state.corp.r_and_d.len() + state.corp.hq.len() + state.corp.archives.len() + state.corp.installed.len()
        + state.corp.scored_agendas.len()
        + state.runner.scored_agendas.len();
    if counted == 0 {
        return (0.0, 0.0);
    }
    // No legal deck is under forty cards (CR 1.4.3: the identity's
    // minimum, and every identity in the pool prints 40 or more), so a fixture's
    // handful is read as the smallest deck there is, not as a deck
    // that is half agendas.
    let deck = counted.max(SMALLEST_CORP_DECK);
    let required = f64::from(2 * (deck as u32 / 5) + 2);
    let density = required / deck as f64;
    let drawn = (counted - state.corp.r_and_d.len()) as f64;
    let accounted = f64::from(state.corp.resources.agenda_points.0.max(0)) + f64::from(state.runner.resources.agenda_points.0.max(0))
        + state.corp.archives.iter().filter(|card| !card.facedown).map(|card| points(&card.card)).sum::<f64>()
        + state.corp.installed.iter().filter(|card| card.seen_by_runner).map(|card| points(&card.card)).sum::<f64>();
    let unaccounted = (drawn * density - accounted).max(0.0);
    let unseen = state.corp.hq.len()
        + state.corp.archives.iter().filter(|card| card.facedown).count()
        + state.corp.installed.iter().filter(|card| card.slot == netrunner_core::rules::InstallSlot::Root && !card.rezzed && !card.seen_by_runner).count();
    let hq = if unseen == 0 { 0.0 } else { (unaccounted / unseen as f64).min(DEAREST_AGENDA_POINTS) };
    (hq, density)
}

/// The most points one agenda in the pool is worth, which bounds what
/// a hand of `n` cards can hold.
const DEAREST_AGENDA_POINTS: f64 = 3.0;
/// The fewest cards a Corp deck may have: the least any identity in the
/// pool prints as its minimum (CR 1.4.3).
const SMALLEST_CORP_DECK: usize = 40;

/// The R&D accesses `def` declares beyond the first: a fixed count
/// (`AddAdditionalAccess` on R&D — The Maker's Eye's two, Devadatta
/// Drone's one) and a count read off its hosted counters
/// (`AddAdditionalAccessAmount` — Conduit's), at `counters` when the
/// card is on the table and at what it places on itself when it is in
/// hand. See `RD_ACCESS_WEIGHT`.
///
/// **The counters its own successful runs place are promised too**
/// (Phase 5 §32): Conduit's "whenever a successful run on R&D ends, you
/// may place 1 virus counter on this program" grows the count every run
/// it makes, at a run a turn over `horizon` — the rate `Income::
/// run_credits` reads a run at. Before, Conduit in hand promised what it
/// places on itself on install, nothing, and the rig plan never
/// installed it; the growth is read on the table as in hand, so the
/// install takes nothing the hand had.
pub(super) fn rd_accesses(def: &CardDefinition, counters: Option<u32>, horizon: u32) -> u32 {
    use netrunner_core::rules::ServerId;
    let mut fixed = 0;
    let mut per_counter = false;
    for_each_declared_effect(def, &mut |effect| match effect {
        Effect::AddAdditionalAccess { server: ServerId::RnD, count } => fixed += *count,
        Effect::AddAdditionalAccessAmount { server: ServerId::RnD, amount: Amount::HostedCounters } => per_counter = true,
        // "You may remove up to 3 hosted power counters to access that
        // many additional cards" (Wake Implant v2A-JRJ; Phase 5 §81): the
        // number chosen is of the counters it hosts, so it reads as they
        // do, where the chosen number had read as no access at all.
        Effect::ChooseNumber { of: Some(Amount::HostedCounters), then, .. } => then.for_each_effect(&mut |effect| {
            per_counter |= matches!(effect, Effect::AddAdditionalAccessAmount { server: ServerId::RnD, amount: Amount::ChosenNumber });
        }),
        _ => {}
    });
    let hosted = if per_counter { counters.unwrap_or_else(|| declared_income(def).printed_stock) } else { 0 };
    // A counter placed on a successful run, the "you may" taken: a
    // choice's options are compared by what they pay (`Tally::worth`),
    // which a counter is not, so the placement is looked for outright.
    let grows = per_counter
        // And a counter placed the first time each turn something happens
        // (The Twinning's "the first time each turn you spend credits from
        // an installed card"; Phase 5 §81), read as a counter a turn — the
        // decks that hold it hold the cards it is spent from.
        && def.triggers.iter().filter(|trigger| (trigger.trigger == Trigger::OnSuccessfulRun || trigger.first_each_turn) && trigger.requirement.is_none()).any(|trigger| {
            let mut places = false;
            for effect in &trigger.effects {
                effect.for_each_effect(&mut |effect| places |= matches!(effect, Effect::AddCounters(Amount::Fixed(n)) if *n > 0));
            }
            places
        });
    fixed + hosted + if grows { horizon } else { 0 }
}

/// The R&D accesses the rig promises: `rd_accesses` summed over the
/// Runner's installed cards, each at its own counters.
pub(super) fn rig_rd_accesses(state: &GameState, registry: &CardRegistry, horizon: u32) -> u32 {
    state.runner.rig.iter().filter_map(|card| registry.get(&card.card).map(|def| rd_accesses(def, Some(card.counters), horizon))).sum()
}

/// The accesses beyond the first the rig adds when the run on `server`
/// breaches it (Phase 5 §32): a rig card's trigger on a breach or a
/// successful run of that server whose text adds accesses outright —
/// Docklands Pass's "the first time each turn you breach HQ, access 1
/// additional card". Its "first time" is read off the turn log, as the
/// engine judges it (`TriggeredEffect::first_each_turn`): a run on HQ
/// after the turn's first HQ breach gets nothing. Counted only where the
/// access is free and certain: a trigger with a condition (Manuel Lattes
/// de Moura's tag, Pretty Mary da Silva's access limit) or an access
/// behind a cost (Rotary's tag, Devadatta Drone's counter, Cupellation's
/// trash) is nothing here, the cheaper direction. The run leaf prices a
/// run before its breach, so without this the card that pays at the
/// breach was worth nothing to the run it pays on, and the planner never
/// installed it.
pub(super) fn rig_breach_accesses(state: &GameState, registry: &CardRegistry, server: netrunner_core::rules::ServerId) -> u32 {
    use netrunner_core::dsl::{EventFilter, Subject};
    use netrunner_core::rules::ServerId;
    use netrunner_core::rules::turn_log::ServerClass;
    let class = match server {
        ServerId::Hq => ServerClass::Hq,
        ServerId::RnD => ServerClass::RnD,
        // A breach of Archives or a remote accesses every card already.
        ServerId::Archives | ServerId::Remote(_) => return 0,
    };
    fn outright(effect: &Effect, server: ServerId) -> u32 {
        match effect {
            Effect::AddAdditionalAccess { server: added, count } if *added == server => *count,
            Effect::Sequence(effects) => effects.iter().map(|effect| outright(effect, server)).sum(),
            Effect::EffectIf { effect, .. } => outright(effect, server),
            _ => 0,
        }
    }
    state
        .runner
        .rig
        .iter()
        .filter_map(|card| registry.get(&card.card))
        .flat_map(|def| def.triggers.iter())
        .filter(|trigger| matches!(trigger.trigger, Trigger::OnBreach | Trigger::OnSuccessfulRun))
        .filter(|trigger| trigger.subject != Some(Subject::This) && trigger.requirement.is_none())
        .filter(|trigger| match &trigger.when {
            None => true,
            Some(EventFilter::Server(servers)) => servers.contains(&server),
            Some(_) => false,
        })
        .filter(|trigger| !trigger.first_each_turn || state.this_turn.times_on(trigger.trigger, class) == 0)
        .map(|trigger| trigger.effects.iter().map(|effect| outright(effect, server)).sum::<u32>())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bypass is a way past the piece (Phase 5 §65): Physarum Entangler
    /// on an Enigma pays a credit for each of its two subroutines, and on
    /// a barrier (which it does not bypass) is nothing; Malandragem
    /// bypasses the Enigma (strength 2, under its 4) on a counter, and
    /// with none left does not.
    #[test]
    fn a_bypass_is_a_way_past_the_piece() {
        use netrunner_core::rules::{InstallId, InstallSlot, InstalledCard, InstalledRunnerCard, ServerId};
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let mut state = GameState::new(0);
        state.runner.resources.credits = Credits(10);
        state.corp.installed = vec![
            InstalledCard { card: CardId("enigma".to_string()), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, rezzed: true, ..Default::default() },
            InstalledCard { card: CardId("ice_wall".to_string()), install_id: InstallId(2), server: ServerId::RnD, slot: InstallSlot::Ice, rezzed: true, ..Default::default() },
        ];
        let price = |state: &GameState, install: u32| {
            let installed = state.corp.installed.iter().find(|card| card.install_id == InstallId(install)).expect("installed");
            let ice = as_first_met(installed, pool.get(&installed.card).expect("ice")).expect("ice");
            cheapest_break_cost(state, &ice, &pool, &mut fresh_stock(state))
        };
        assert_eq!(price(&state, 1), None, "an empty rig");
        let physarum = |host| InstalledRunnerCard { card: CardId("physarum_entangler".to_string()), install_id: InstallId(10), hosted_on_ice: Some(InstallId(host)), ..Default::default() };
        state.runner.rig = vec![physarum(1)];
        assert_eq!(price(&state, 1), Some(2), "a credit a subroutine");
        state.runner.rig = vec![physarum(2)];
        assert_eq!(price(&state, 2), None, "not a barrier");
        state.runner.rig = vec![InstalledRunnerCard { card: CardId("malandragem".to_string()), install_id: InstallId(10), counters: 2, ..Default::default() }];
        assert_eq!(price(&state, 1), Some(0), "a counter");
        state.runner.rig[0].counters = 0;
        assert_eq!(price(&state, 1), None, "no counter left");

        // Backstitching: "during a run on your mark", at the card.
        use netrunner_core::rules::lingering::{Lingering, LingeringEffect, On, Until};
        state.runner.rig = vec![InstalledRunnerCard { card: CardId("backstitching".to_string()), install_id: InstallId(10), ..Default::default() }];
        assert_eq!(price(&state, 1), None, "no mark");
        state.lingering.push(LingeringEffect { what: Lingering::Mark(ServerId::Hq), on: On::Player(Side::Runner), until: Until::EndOfTurn(state.turn), source: CardId("backstitching".to_string()) });
        assert_eq!(price(&state, 1), Some(2), "the mark's ice, for the card");
        assert_eq!(price(&state, 2), None, "not the mark");
    }

    /// The card that began a run bypasses its first encounter (Phase 5
    /// §72): S-Dobrado's run on HQ past an Enigma the rig cannot break is
    /// a run the rig gets through, until it has met a piece.
    #[test]
    fn the_card_that_began_the_run_bypasses_its_first_encounter() {
        use netrunner_core::rules::{InstallId, InstallSlot, InstalledCard, ServerId};
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let mut state = GameState::new(0);
        state.corp.installed = vec![InstalledCard { card: CardId("enigma".to_string()), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, rezzed: true, ..Default::default() }];
        let ice = as_first_met(&state.corp.installed[0], pool.get(&CardId("enigma".to_string())).expect("ice")).expect("ice");
        let run = |by: Option<&str>, encounters: u32| RunState { server: ServerId::Hq, ice: vec![ice.clone()], initiated_by: by.map(|id| CardId(id.to_string())), encounters, ..Default::default() };
        assert_eq!(remaining_break_cost(&state, &run(None, 0), &pool), None, "an empty rig");
        assert_eq!(remaining_break_cost(&state, &run(Some("s_dobrado"), 0), &pool), Some(0));
        assert_eq!(remaining_break_cost(&state, &run(Some("s_dobrado"), 1), &pool), None, "its first encounter is spent");
        assert_eq!(remaining_break_cost(&state, &run(Some("sure_gamble"), 0), &pool), None);
    }

    /// A replaced breach is read as what replaces it (Phase 5 §66):
    /// Stargate's run looks at the top 3 cards of R&D, Khusyuk's at as
    /// many as the rig has cards of one install cost (two Corroders and a
    /// Cleaver: 2), and Bank Job, on a run on a remote server only, pays
    /// every credit it hosts — which the Runner may decline.
    #[test]
    fn a_replaced_breach_is_read_as_what_replaces_it() {
        use netrunner_core::rules::{InstallId, InstalledRunnerCard, ServerId};
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let mut state = GameState::new(0);
        state.corp.r_and_d = vec![CardId("hedge_fund".to_string()); 10];
        let replacement = |card: &str| {
            let def = pool.get(&CardId(card.to_string())).expect("card");
            let mut found = None;
            for effect in def.triggers.iter().flat_map(|trigger| trigger.effects.iter()).chain(def.abilities.iter().map(|ability| &ability.effect)) {
                effect.for_each_effect(&mut |effect| {
                    if let Effect::SetAccessReplacement { effect, .. } = effect {
                        found = Some((**effect).clone());
                    }
                });
            }
            found.expect("a replacement")
        };
        assert_eq!(instead_of_breach(&replacement("stargate"), &state, &pool, 0), Instead { looks: 3, ..Default::default() });
        let rig = |card: &str, id: u32| InstalledRunnerCard { card: CardId(card.to_string()), install_id: InstallId(id), ..Default::default() };
        state.runner.rig = vec![rig("corroder", 1), rig("corroder", 2), rig("cleaver", 3)];
        assert_eq!(instead_of_breach(&replacement("khusyuk"), &state, &pool, 0), Instead { looks: 2, ..Default::default() });
        state.runner.rig = vec![InstalledRunnerCard { counters: 8, ..rig("bank_job", 4) }];
        let run = |server| RunState { server, ..Default::default() };
        assert_eq!(breach_replacement(&state, &run(ServerId::Remote(0)), &pool, ServerId::Remote(0)), Some((Instead { credits: 8, ..Default::default() }, true)));
        assert_eq!(breach_replacement(&state, &run(ServerId::Hq), &pool, ServerId::Hq), None, "a central's breach is not Bank Job's");
        let bank_job = declared_income(pool.get(&CardId("bank_job".to_string())).expect("Bank Job"));
        assert_eq!(future_credits(&bank_job, None, 5), 8.0, "held, Bank Job is the 8[credit] it loads");
    }

    /// A rider that resolves some of its options is read as the chooser's
    /// best of them (Phase 5 §56): Bahia Bands' "resolve 2 of the
    /// following" — draw 2, install from the grip for 1[c] less, remove a
    /// tag, 4[c] for trash costs — reads as two cards, a click and a
    /// credit, the draw and the install; the tag and the trash credits
    /// are nothing here and so not among the best.
    #[test]
    fn a_rider_that_resolves_some_of_its_options_is_read_as_the_best_of_them() {
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let bahia = pool.get(&CardId("bahia_bands".to_string())).expect("Bahia Bands");
        let rider = bahia
            .triggers
            .iter()
            .flat_map(|trigger| trigger.effects.iter())
            .find_map(|effect| match effect {
                Effect::PromptChooseServer { on_success: Some(on_success), .. } => Some((**on_success).clone()),
                _ => None,
            })
            .expect("Bahia Bands begins a run with a rider");
        let run = RunState { server: netrunner_core::rules::ServerId::Hq, on_success_effect: Some(Box::new(rider)), ..Default::default() };
        assert_eq!(rider_income(&run, Side::Runner), (1, 2, 1));
        assert_eq!(rider_income(&run, Side::Corp), (0, 0, 0));
    }

    /// A trojan's derez of its host is read off its triggers (Phase 5
    /// §54): Tranquilizer places one counter on install and one a turn
    /// and derezzes at three; Carnivore, no trojan, reads none.
    #[test]
    fn a_trojans_derez_is_read_off_its_counters() {
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let tranquilizer = pool.get(&CardId("tranquilizer".to_string())).expect("Tranquilizer");
        assert_eq!(host_derez(tranquilizer), Some(HostDerez { on_install: 1, per_turn: 1, at: 3 }));
        assert_eq!(host_derez(pool.get(&CardId("carnivore".to_string())).expect("Carnivore")), None);
    }

    /// An access ability that trashes the card being accessed is read off
    /// the card (Phase 5 §52): Carnivore's, at two grip cards; Madani, a
    /// console with none, reads none.
    #[test]
    fn an_access_trash_is_read_off_the_card() {
        let mut pool = CardRegistry::new();
        netrunner_core::cards::register_playable_cards(&mut pool);
        let carnivore = pool.get(&CardId("carnivore".to_string())).expect("Carnivore");
        let madani = pool.get(&CardId("madani".to_string())).expect("Madani");
        assert_eq!(access_trash_cards(carnivore), Some(2));
        assert_eq!(access_trash_cards(madani), None);
    }
    use crate::eval::test_support::*;
    use netrunner_core::dsl::{CardDefinition, CardId, DamageType, Trigger, TriggeredEffect};
    use netrunner_core::rules::{Credits, GameState, InstalledRunnerCard};

    /// The whole point of the breaker term: a first breaker for a subtype
    /// is worth installing over a credit; a second for the same subtype
    /// adds nothing.
    #[test]
    fn breaker_coverage_counts_each_ice_subtype_once() {
        let registry = CardRegistry::from_cards(vec![
            breaker("cleaver", Some(IceType::Barrier)),
            breaker("corroder", Some(IceType::Barrier)),
            breaker("carmen", Some(IceType::Sentry)),
            breaker("mayfly", None),
        ]);
        let mut state = GameState::new(0);
        assert_eq!(breaker_coverage(&state, &registry), 0);
        state.runner.rig = vec![rig_card("cleaver")];
        assert_eq!(breaker_coverage(&state, &registry), 1);
        state.runner.rig.push(rig_card("corroder"));
        assert_eq!(breaker_coverage(&state, &registry), 1, "a second Barrier breaker covers nothing new");
        state.runner.rig.push(rig_card("carmen"));
        assert_eq!(breaker_coverage(&state, &registry), 2);
        state.runner.rig.push(rig_card("mayfly"));
        assert_eq!(breaker_coverage(&state, &registry), 3, "an AI breaker covers everything");
    }

    /// The ambush recogniser reads a card's *text*, so it must fire on a
    /// card that grows its damage and not on one that merely deals it.
    #[test]
    fn an_ambush_is_recognised_by_its_text_and_a_plain_damage_card_is_not() {
        let mut growing = ice("urtica", 0);
        growing.card_type = CardType::Asset;
        growing.advancement_requirement = Some(0);
        growing.triggers = vec![TriggeredEffect {
            subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
            text: None,
            trigger: Trigger::OnAccessed,
            effects: vec![Effect::DealDamageAmount(DamageType::Net, Amount::HostedAdvancementTokens)],
            requirement: None,
        }];
        assert!(damage_grows_with_advancement(&growing));
        assert!(punishes_access_with_damage(&growing));

        let mut flat = growing.clone();
        flat.triggers[0].effects = vec![Effect::DealDamage(DamageType::Net, 3)];
        assert!(!damage_grows_with_advancement(&flat), "a fixed amount does not grow");
        assert!(punishes_access_with_damage(&flat), "but it is still an ambush");

        let mut elsewhere = growing.clone();
        elsewhere.triggers[0].trigger = Trigger::OnTurnStart;
        assert!(damage_grows_with_advancement(&elsewhere));
        assert!(!punishes_access_with_damage(&elsewhere), "damage on your own turn is not an access punish");

        let mut agenda = growing.clone();
        agenda.card_type = CardType::Agenda;
        assert!(!punishes_access_with_damage(&agenda), "an agenda that hurts on access is not an ambush to install");
    }

    /// The evaluator's one window onto hidden information. Everything
    /// else it reads is public, the searching side's own zones, or a
    /// count `determinize` preserves — see ROADMAP Phase 2 §5 item 36.
    #[test]
    fn unbreakable_unrezzed_ice_counts_what_the_corp_can_rez_and_the_rig_cannot_break() {
        use netrunner_core::rules::ServerId;
        fn ice_card(id: &str, ice_type: IceType, cost: u32) -> CardDefinition {
            CardDefinition {
                id: CardId(id.to_string()),
                title: id.to_string(),
                side: Side::Corp,
                card_type: CardType::Ice(ice_type),
                cost,
                strength: Some(5),
                ..CardDefinition::default()
            }
        }
        let registry = CardRegistry::from_cards(vec![
            ice_card("ice", IceType::Sentry, 4),
            priced_breaker("carmen", Some(IceType::Sentry), (1, 2), (2, 1)),
        ]);
        let run = |rezzed, position| RunState {
            server: ServerId::Hq,
            ice: vec![RunIce { card_id: CardId("ice".to_string()), ..run_ice(5, IceType::Sentry, 1, rezzed) }],
            position,
            ..Default::default()
        };

        let mut state = GameState::new(0);
        state.corp.resources.credits = Credits(4);
        assert_eq!(unbreakable_unrezzed_ice(&state, &run(false, 0), &registry), 1, "rezzable and unbreakable");

        state.corp.resources.credits = Credits(3);
        assert_eq!(unbreakable_unrezzed_ice(&state, &run(false, 0), &registry), 0, "an ICE the Corp cannot pay to rez is not a threat");

        state.corp.resources.credits = Credits(4);
        assert_eq!(unbreakable_unrezzed_ice(&state, &run(true, 0), &registry), 0, "a rezzed ICE is `run_is_breakable`'s job, not this one");
        assert_eq!(unbreakable_unrezzed_ice(&state, &run(false, 1), &registry), 0, "ICE the run has already passed is behind the Runner");

        // A breaker that covers the subtype and can reach the strength
        // makes it breakable at a price, so it stops being a threat.
        state.runner.rig = vec![InstalledRunnerCard { base_strength: 5, ..rig_card("carmen") }];
        assert_eq!(unbreakable_unrezzed_ice(&state, &run(false, 0), &registry), 0, "the rig covers it");

        // ROADMAP Phase 2 §5 item 39: unbreakable is not the same claim
        // as "it stops you". An ICE the rig cannot touch, that the Corp
        // can afford, whose subroutine only tags, is a toll and not a
        // wall — and counting it was half of what this term counted.
        state.runner.rig = Vec::new();
        let mut tagging = run(false, 0);
        tagging.ice[0].subroutines[0].definition.effect = Effect::GiveTags(Amount::Fixed(1));
        assert_eq!(unbreakable_unrezzed_ice(&state, &tagging, &registry), 0, "no subroutine ends the run");
        tagging.ice[0].subroutines[0].definition.effect =
            Effect::Sequence(vec![Effect::GiveTags(Amount::Fixed(1)), Effect::EndTheRun]);
        assert_eq!(unbreakable_unrezzed_ice(&state, &tagging, &registry), 1, "buried in a sequence still ends it");

        // The term is off by default, so none of this moves a score
        // until a `Weights` says otherwise.
        assert_eq!(Weights::default().unrezzed_threat_weight, 0.0);
    }

    /// An unrestricted (AI) breaker prices a run over any subtype; a
    /// breaker short on strength with no pump cannot break at any price.
    #[test]
    fn an_ai_breaker_covers_any_subtype_and_a_pumpless_shortfall_is_unbreakable() {
        let registry = CardRegistry::from_cards(vec![breaker("mayfly", None)]);
        let sentry = || vec![run_ice(1, IceType::Sentry, 2, true)];
        let mayfly = |strength| vec![InstalledRunnerCard { base_strength: strength, ..rig_card("mayfly") }];
        assert_eq!(run_term(mayfly(1), 0, sentry(), 0, &registry), ACTIVE_RUN_WEIGHT, "a free AI break costs nothing");
        assert_eq!(run_term(mayfly(0), 9, sentry(), 0, &registry), 0.0, "one point short and no pump ability");
    }

    /// The first basic draw each turn drawing one more is a card a turn
    /// (Phase 5 §72): Verbal Plasticity.
    #[test]
    fn a_draw_on_the_first_basic_draw_each_turn_is_a_card_a_turn() {
        let pool = pool();
        assert_eq!(declared_income(&printed(&pool, "verbal_plasticity")).turn_cards, 1);
        assert_eq!(future_credits(&declared_income(&printed(&pool, "verbal_plasticity")), None, 5), 5.0);
    }

    /// A payout when the Corp scores, on a card that trashes itself, is
    /// income once (Phase 5 §72): Word on the Street's 4[credit] and card.
    #[test]
    fn a_payout_on_the_corps_score_is_income_once() {
        let pool = pool();
        assert_eq!(declared_income(&printed(&pool, "word_on_the_street")).score_payout, 5);
        assert_eq!(future_credits(&declared_income(&printed(&pool, "word_on_the_street")), None, 2), 5.0);
        assert_eq!(declared_income(&printed(&pool, "pantograph")).score_payout, 0, "one that stays pays each score, not read here");
    }

    /// A payout on the card's own counters is income once the installs
    /// that place them fit the horizon (Phase 5 §71): Environmental
    /// Testing pays 9[credit] at its fourth program or hardware install —
    /// all of it over four turns or more, a share over fewer, and the rest
    /// of it sooner for the counters it already holds.
    #[test]
    fn a_payout_on_install_counters_is_income_within_the_horizon() {
        let pool = pool();
        let income = declared_income(&printed(&pool, "environmental_testing"));
        assert_eq!((income.install_payout, income.install_payout_at), (9, 4));
        assert_eq!(future_credits(&income, None, 9), 9.0);
        assert_eq!(future_credits(&income, None, 2), 4.5);
        assert_eq!(future_credits(&income, Some(2), 2), 9.0);
        assert_eq!(declared_income(&printed(&pool, "sure_gamble")).install_payout, 0);
    }

    /// The economy is read off the pool's own cards, as printed: what
    /// each play nets, what each install pays a turn, and what stock the
    /// credits come off. A card that declares no economy reads as
    /// nothing.
    #[test]
    fn declared_income_reads_the_pools_economy_cards_as_printed() {
        let pool = pool();
        let income = |id: &str| declared_income(&printed(&pool, id));
        let hedge = income("hedge_fund");
        assert_eq!((hedge.play_credits, hedge.play_cards, hedge.play_clicks), (4, 0, 0), "5 for 9");
        assert_eq!(income("diesel").play_cards, 3);
        assert_eq!(income("nanomanagement").play_clicks, 2);
        let commission = income("creative_commission");
        assert_eq!((commission.play_credits, commission.play_clicks), (4, -1));
        // A choice the Corp makes for the Runner is read at its worst
        // option; one the owner makes at its best.
        assert_eq!(income("wildcat_strike").play_cards, 4, "the Corp gives the cards, not the six credits");
        let planogram = income("predictive_planogram");
        assert!(planogram.play_credits == 3 || planogram.play_cards == 3, "one of the two, the Corp's choice: {planogram:?}");

        let pad = income("pad_campaign");
        assert_eq!((pad.turn_credits, pad.stocked), (1, false), "a credit a turn, for as long as it stands");
        let regolith = income("regolith_mining_license");
        assert_eq!((regolith.click_credits, regolith.click_cost, regolith.stocked, regolith.printed_stock), (3, 1, true, 15));
        let telework = income("telework_contract");
        assert_eq!((telework.click_credits, telework.stocked, telework.printed_stock), (3, true, 9));
        let nico = income("nico_campaign");
        assert_eq!((nico.turn_credits, nico.stocked, nico.printed_stock), (3, true, 9));
        let smartware = income("smartware_distributor");
        assert_eq!((smartware.turn_credits, smartware.stocked, smartware.click_credits, smartware.click_places), (1, true, 3, true), "a click places three credits its turns pay off");
        assert!(!regolith.click_places);
        let fermenter = income("fermenter");
        assert_eq!((fermenter.cashout_per_counter, fermenter.printed_stock), (2, 1));
        // A counter a trash, spent on a card a turn (Phase 5 §77): nothing
        // in hand without a stock, a card a turn as the trashes place them.
        let badge = income("solidarity_badge");
        assert_eq!((badge.turn_cards, badge.stocked, badge.counters_per_turn, badge.printed_stock), (1, true, 1, 0));
        assert!((future_credits(&badge, None, 5) - 5.0).abs() < 1e-9, "a card a turn over five turns");
        let rioters = income("rent_rioters");
        assert_eq!((rioters.click_credits, rioters.click_cost, rioters.click_trashes), (9, 3, true));

        let wall = income("palisade");
        assert_eq!(wall, Income::default(), "ICE declares no economy");
        assert_eq!(income("offworld_office").turn_credits, 0, "an agenda's text is read once it is scored, not here");
    }

    /// A turn trigger that installs from HQ saves a click and its
    /// discount a turn, for as many turns as HQ holds a card it may
    /// choose (§43): Mercia B4LL4RD's piece of ice at 1[c] less, Warm
    /// Reception's card at no discount. A card with no such trigger
    /// saves nothing.
    /// A sabotage a turn is cards off the Corp, bounded by the counters
    /// its uses remove (§60): Nga's three, Cacophony's one a turn at two a
    /// use; Marrow's, on the Corp's score, is not a turn's and reads as
    /// nothing.
    #[test]
    fn a_sabotage_a_turn_is_read_as_the_cards_its_counters_buy() {
        let pool = pool();
        let income = |id: &str| declared_income(&printed(&pool, id));
        assert_eq!(sabotaged(&income("nga"), None, 5), 3, "three counters, a sabotage 1 each");
        assert_eq!(sabotaged(&income("nga"), Some(1), 5), 1);
        assert_eq!(sabotaged(&income("cacophony"), None, 4), 6, "a counter a turn, two a sabotage 3");
        assert_eq!(sabotaged(&income("cacophony"), Some(2), 1), 3, "two hosted pay for one now");
        assert_eq!(sabotaged(&income("marrow"), None, 5), 0);
        assert!(future_credits(&income("cacophony"), None, 4) > 0.0, "the install is worth something");
    }

    /// A click ability's draws are income, a card at a credit, less the
    /// credits its cost asks, and bounded by the counters a use removes
    /// (§62): Professional Contacts a card and a credit for a click,
    /// Dr. Nuka Vrolyck three cards for a click and one of two counters,
    /// Virtual Intelligence: P.I.'s draw for a click and a credit nothing.
    #[test]
    fn a_click_abilitys_draws_are_income() {
        let pool = pool();
        let future = |id: &str, hosted: Option<u32>, horizon: u32| future_credits(&declared_income(&printed(&pool, id)), hosted, horizon);
        assert_eq!(future("professional_contacts", None, 4), 4.0, "a card and a credit for a click, a turn");
        assert_eq!(future("dr_nuka_vrolyck", None, 4), 4.0, "two counters, three cards less the click each");
        assert_eq!(future("dr_nuka_vrolyck", Some(1), 4), 2.0);
        assert_eq!(future("calvin_b4l3y", None, 3), 3.0, "two cards for a click");
        assert_eq!(future("virtual_intelligence_p_i_you_can_call_me_vic", None, 4), 0.0);
    }

    #[test]
    fn a_turn_trigger_that_installs_from_hq_saves_a_click_and_its_discount() {
        let pool = pool();
        let mut state = GameState::new(0);
        state.corp.hq = ["bran_1_0", "semak_samun", "syailendra", "hedge_fund", "otto_campaign"].map(|id| CardId(id.to_string())).to_vec();
        let installs = |id: &str, horizon: u32| turn_installs(&state, &printed(&pool, id), &pool, horizon);
        assert_eq!(installs("mercia_b4ll4rd", 9), 6.0, "three pieces of ice in HQ, a click and a credit each");
        assert_eq!(installs("mercia_b4ll4rd", 2), 4.0, "two turns left");
        assert_eq!(installs("warm_reception", 9), 4.0, "three pieces of ice and a campaign, a click each");
        assert_eq!(installs("pad_campaign", 9), 0.0);
        state.corp.hq.clear();
        assert_eq!(turn_installs(&state, &printed(&pool, "mercia_b4ll4rd"), &pool, 9), 0.0, "nothing in HQ to install");
    }

    /// What an active card will still pay: a turn's income over the
    /// horizon, bounded by the stock where the credits come off counters;
    /// a click's use once a turn for what it takes over the credit the
    /// click would have bought; a cashout at the printed rate.
    #[test]
    fn future_credits_are_bounded_by_the_stock_and_the_horizon() {
        let pool = pool();
        let future = |id: &str, hosted: Option<u32>, horizon: u32| future_credits(&declared_income(&printed(&pool, id)), hosted, horizon);
        assert_eq!(future("pad_campaign", None, 9), 9.0);
        assert_eq!(future("pad_campaign", None, 2), 2.0);
        assert_eq!(future("nico_campaign", Some(9), 9), 9.0, "three turns of three, then the card is gone");
        assert_eq!(future("nico_campaign", Some(3), 9), 3.0, "one turn left on it");
        assert_eq!(future("regolith_mining_license", Some(15), 9), 10.0, "five uses of 3 for a click: 2 net each");
        assert_eq!(future("regolith_mining_license", Some(15), 2), 4.0, "two uses in the turns left");
        assert_eq!(future("regolith_mining_license", None, 9), 10.0, "in hand, at its printed stock");
        assert_eq!(future("telework_contract", Some(9), 9), 6.0, "three uses, one a turn");
        assert_eq!(future("smartware_distributor", Some(0), 9), 0.0, "nothing placed, nothing paid");
        assert_eq!(future("smartware_distributor", Some(3), 9), 3.0);
        assert_eq!(future("fermenter", Some(4), 9), 8.0, "cashed at 2 a counter");
        assert_eq!(future("rent_rioters", None, 9), 6.0, "9 for three clicks, once");
        assert_eq!(future("palisade", None, 9), 0.0);
    }

    /// A card that pays on a run (Phase 5 §32). Red Team's click begins a
    /// run whose rider takes 3[credit] off its twelve: the rider's credits
    /// are the click's, the click is not charged because it buys the run,
    /// and the counters bound it to four uses. Pennyshaver's successful
    /// runs place a credit each, cashed by its click: a credit a turn,
    /// unbounded. A trigger narrowed to this card's server is not a run a
    /// turn, nor one narrowed to a server without "the first time each turn", and a run ability with no rider pays nothing.
    #[test]
    fn a_card_that_pays_on_a_run_is_read_at_a_run_a_turn() {
        let pool = pool();
        let income = |id: &str| declared_income(&printed(&pool, id));
        let future = |id: &str, hosted: Option<u32>, horizon: u32| future_credits(&income(id), hosted, horizon);
        let red_team = income("red_team");
        assert_eq!((red_team.click_credits, red_team.click_runs, red_team.stocked, red_team.printed_stock), (3, true, true, 12));
        assert_eq!(future("red_team", None, 9), 12.0, "four runs of 3, the click buying the run");
        assert_eq!(future("red_team", Some(3), 9), 3.0, "one run left on it");
        assert_eq!(future("red_team", None, 2), 6.0, "two runs in the turns left");
        let penny = income("pennyshaver");
        assert_eq!((penny.run_credits, penny.cashout_per_counter), (1, 1));
        assert_eq!(future("pennyshaver", None, 9), 9.0, "a credit a successful run, a run a turn");
        assert_eq!(future("pennyshaver", Some(3), 5), 8.0, "and what it holds, cashed");
        assert_eq!(income("stowaway").run_credits, 0, "a run on its own server is not a run a turn");
        // Read as nothing here until §72, which reads the first time each
        // turn on a central as a run a turn (`about_every_run`).
        assert_eq!(income("gabriel_santiago_consummate_professional").run_credits, 2, "the first on HQ each turn is");
        // Its counters were read as cashed by nothing until §73, which reads
        // a counter spent for −1 strength as a credit of pumping.
        assert_eq!(income("leech").run_credits, 1, "a counter a central run, a strength point apiece");
        assert_eq!(income("medium").run_credits, 0, "counters nothing cashes are not credits");
        let dreamnet = income("dreamnet");
        assert_eq!((dreamnet.run_credits, dreamnet.run_cards), (1, 1), "the first successful run each turn is a run a turn: a card and, read for what it can do, a credit");
        assert_eq!(future("dreamnet", None, 4), 8.0);
        assert_eq!(income("baker"), Income::default(), "a run with no rider pays nothing");
        assert_eq!(future("regolith_mining_license", None, 9), 10.0, "a click that begins no run is still charged");
    }

    /// The accesses the rig adds at the breach are the run's (Phase 5
    /// §32): Docklands Pass's on HQ, the first time each turn, and on no
    /// other server; a condition or a cost in the way counts nothing.
    #[test]
    fn the_rigs_breach_accesses_are_the_runs_the_first_time_each_turn() {
        use netrunner_core::rules::turn_log::Class;
        use netrunner_core::rules::ServerId;
        let pool = pool();
        let mut state = GameState::new(0);
        state.runner.rig = vec![InstalledRunnerCard { card: CardId("docklands_pass".to_string()), ..Default::default() }];
        assert_eq!(rig_breach_accesses(&state, &pool, ServerId::Hq), 1);
        assert_eq!(rig_breach_accesses(&state, &pool, ServerId::RnD), 0);
        assert_eq!(rig_breach_accesses(&state, &pool, ServerId::Archives), 0);
        // The turn's first HQ breach, counted as the engine counts it (on
        // a table with nothing to hear it).
        let mut breached = GameState::new(0);
        netrunner_core::rules::dispatch_event(&mut breached, &pool, &netrunner_core::rules::GameEvent::BreachBegun { server: ServerId::Hq }).expect("a breach nobody hears");
        let hq = netrunner_core::rules::turn_log::ServerClass::Hq;
        assert_eq!(breached.this_turn.times_about(Trigger::OnBreach, Class::Server(hq)), 1);
        breached.runner.rig = state.runner.rig.clone();
        assert_eq!(rig_breach_accesses(&breached, &pool, ServerId::Hq), 0, "the turn's second HQ breach");
        for id in ["rotary", "manuel_lattes_de_moura", "devadatta_drone", "cupellation", "pretty_mary_da_silva"] {
            state.runner.rig = vec![InstalledRunnerCard { card: CardId(id.to_string()), ..Default::default() }];
            assert_eq!(rig_breach_accesses(&state, &pool, ServerId::Hq) + rig_breach_accesses(&state, &pool, ServerId::RnD), 0, "{id}: behind a condition or a cost");
        }
    }

    /// The rez reserve is the dearest face-down piece, wherever it is;
    /// the taxing cost counts the face-down ICE the Corp's credits cover,
    /// in the order the Runner meets it.
    #[test]
    fn the_rez_reserve_and_the_taxing_cost_read_the_corps_own_ice() {
        use netrunner_core::rules::{InstallSlot, ServerId};
        let registry = CardRegistry::from_cards(vec![
            with_etr(ice("cheap", 2)),
            with_etr(ice("dear", 6)),
            priced_breaker("cleaver", Some(IceType::Barrier), (1, 2), (2, 1)),
        ]);
        let piece = |id: &str, n: u32, server: ServerId, rezzed: bool| InstalledCard {
            card: CardId(id.to_string()),
            install_id: netrunner_core::rules::InstallId(n),
            server,
            slot: InstallSlot::Ice,
            rezzed,
            ..Default::default()
        };
        let mut state = GameState::new(0);
        state.runner.rig = vec![InstalledRunnerCard { base_strength: 3, ..rig_card("cleaver") }];
        state.corp.installed = vec![piece("cheap", 1, ServerId::Hq, true), piece("dear", 2, ServerId::Remote(0), false), piece("cheap", 3, ServerId::Remote(0), false)];
        assert_eq!(rez_reserve(&state, &registry), 6);
        state.corp.installed[1].rezzed = true;
        assert_eq!(rez_reserve(&state, &registry), 2, "the dear one is face up now");
        state.corp.installed[1].rezzed = false;

        // Each piece breaks for 1[c] once rezzed. With no credits the
        // Corp rezzes nothing on the remote; with 6 it rezzes the dear
        // piece it meets first and cannot afford the cheap one after.
        state.corp.resources.credits = Credits(0);
        assert_eq!(taxing_cost(&state, ServerId::Remote(0), &registry), Some(0));
        assert_eq!(taxing_cost(&state, ServerId::Hq, &registry), Some(1), "rezzed ICE is priced whatever the Corp holds");
        state.corp.resources.credits = Credits(6);
        assert_eq!(taxing_cost(&state, ServerId::Remote(0), &registry), Some(1));
        state.corp.resources.credits = Credits(8);
        assert_eq!(taxing_cost(&state, ServerId::Remote(0), &registry), Some(2));
        state.runner.rig.clear();
        assert_eq!(taxing_cost(&state, ServerId::Remote(0), &registry), None, "no rig card breaks it at any price");
    }

    fn with_etr(mut ice: CardDefinition) -> CardDefinition {
        ice.subroutines = vec![netrunner_core::dsl::SubroutineDef { text: String::new(), effect: Effect::EndTheRun, only_breakable_by: None }];
        ice
    }

    /// A break paid in hosted copies (Matryoshka, Phase 5 §28) is priced
    /// at the X it names and bounded by the copies still faceup: with
    /// none hosted the card breaks nothing, one copy breaks one piece of
    /// ICE at a credit a subroutine, and a server of two pieces needs two
    /// copies — the ledger carries the first piece's spend to the second.
    #[test]
    fn a_break_paid_in_hosted_copies_is_priced_and_bounded_by_them() {
        let pool = pool();
        let registry = CardRegistry::from_cards(vec![printed(&pool, "matryoshka")]);
        let copies = |hosted: usize, facedown: u32| InstalledRunnerCard {
            base_strength: 2,
            hosted_cards: vec![CardId("matryoshka".to_string()); hosted],
            turned_facedown: facedown,
            ..rig_card("matryoshka")
        };
        let ice = run_ice(2, IceType::Sentry, 2, true);
        let registry = with_printed_ice(&registry, std::slice::from_ref(&ice));
        let mut state = GameState::new(0);
        let price = |state: &GameState| cheapest_break_cost(state, &ice, &registry, &mut fresh_stock(state));

        state.runner.rig = vec![copies(0, 0)];
        assert_eq!(price(&state), None, "nothing hosted, nothing to turn facedown");
        state.runner.rig = vec![copies(1, 0)];
        assert_eq!(price(&state), Some(2), "X[c] for X subroutines, one copy turned");
        state.runner.rig = vec![copies(1, 1)];
        assert_eq!(price(&state), None, "a copy already turned facedown is not back until the turn begins");
        state.runner.rig = vec![copies(2, 1)];
        assert_eq!(price(&state), Some(2));

        // Two pieces in one server: one copy prices the first and is
        // spent; the second is unbreakable until a second copy is hosted.
        let two = |state: &GameState| {
            let mut stock = fresh_stock(state);
            let first = cheapest_break_cost(state, &ice, &registry, &mut stock);
            let second = cheapest_break_cost(state, &ice, &registry, &mut stock);
            (first, second)
        };
        state.runner.rig = vec![copies(1, 0)];
        assert_eq!(two(&state), (Some(2), None));
        state.runner.rig = vec![copies(2, 0)];
        assert_eq!(two(&state), (Some(2), Some(2)));

        // The same reading through a run: `remaining_break_cost` prices
        // the whole server, so the planner's run leaf sees it.
        let run = |ice: Vec<RunIce>| RunState { server: netrunner_core::rules::ServerId::Hq, ice, position: 0, ..Default::default() };
        state.runner.rig = vec![copies(1, 0)];
        assert_eq!(remaining_break_cost(&state, &run(vec![ice.clone()]), &registry), Some(2));
        assert_eq!(remaining_break_cost(&state, &run(vec![ice.clone(), ice.clone()]), &registry), None);
        state.runner.rig = vec![copies(2, 0)];
        assert_eq!(remaining_break_cost(&state, &run(vec![ice.clone(), ice.clone()]), &registry), Some(4));

        // A pump against a stockless card has nothing to pump: the
        // break the card cannot pay for is not a break it has.
        let tall = run_ice(4, IceType::Sentry, 1, true);
        let registry = with_printed_ice(&registry, std::slice::from_ref(&tall));
        state.runner.rig = vec![copies(0, 0)];
        assert!(!breaks_subtype(&state, &state.runner.rig[0], &tall, &registry));
        state.runner.rig = vec![copies(1, 0)];
        assert!(breaks_subtype(&state, &state.runner.rig[0], &tall, &registry));
        assert_eq!(cheapest_break_cost(&state, &tall, &registry, &mut fresh_stock(&state)), Some(3), "two pumps at 1[c] and one subroutine at 1[c]");
    }

    /// Every other cost shape a breaker in the pool prints, read as the
    /// engine charges it: a counter a break (Audrey v2) and a counter a
    /// pump (Hantu), each bounded by the counters; X[c] with a counter
    /// (Lobisomem); and a credit cost the table reduces (Tremolo).
    #[test]
    fn counter_and_reduced_costs_are_priced_as_the_engine_charges_them() {
        use netrunner_core::dsl::CardSubtype;
        let pool = pool();
        let registry = CardRegistry::from_cards(vec![
            printed(&pool, "audrey_v2"),
            printed(&pool, "hantu"),
            printed(&pool, "lobisomem"),
            printed(&pool, "tremolo"),
            CardDefinition { subtypes: vec![CardSubtype::Cybernetic], ..printed(&pool, "t400_memory_diamond") },
        ]);
        let with_counters = |id: &str, counters: u32, strength: i32| InstalledRunnerCard { counters, base_strength: strength, ..rig_card(id) };
        let price = |state: &GameState, ice: &RunIce| {
            let registry = with_printed_ice(&registry, std::slice::from_ref(ice));
            cheapest_break_cost(state, ice, &registry, &mut fresh_stock(state))
        };
        let mut state = GameState::new(0);

        // Audrey v2: a counter breaks up to two; three subroutines take
        // two counters and no credits.
        let three = run_ice(0, IceType::Barrier, 3, true);
        state.runner.rig = vec![with_counters("audrey_v2", 1, 0)];
        assert_eq!(price(&state, &three), None, "one counter covers two of three");
        state.runner.rig = vec![with_counters("audrey_v2", 2, 0)];
        assert_eq!(price(&state, &three), Some(0));

        // Hantu: 1[c] a subroutine, a counter for +2; strength 4 against
        // its 2 takes one counter.
        let sentry = run_ice(4, IceType::Sentry, 1, true);
        state.runner.rig = vec![with_counters("hantu", 0, 2)];
        assert_eq!(price(&state, &sentry), None, "no counter to pump with");
        state.runner.rig = vec![with_counters("hantu", 1, 2)];
        assert_eq!(price(&state, &sentry), Some(1));

        // Lobisomem: X[c] and a power counter for X barrier subroutines.
        let barrier = run_ice(2, IceType::Barrier, 3, true);
        state.runner.rig = vec![with_counters("lobisomem", 0, 2)];
        assert_eq!(price(&state, &barrier), None);
        state.runner.rig = vec![with_counters("lobisomem", 1, 2)];
        assert_eq!(price(&state, &barrier), Some(3));

        // Tremolo: 3[c] for up to two, 1[c] less per cybernetic hardware.
        let two = run_ice(2, IceType::Barrier, 2, true);
        state.runner.rig = vec![with_counters("tremolo", 0, 2)];
        assert_eq!(price(&state, &two), Some(3));
        state.runner.rig.push(rig_card("t400_memory_diamond"));
        assert_eq!(price(&state, &two), Some(2), "one cybernetic hardware installed");
    }

    /// A break with no strength contest is priced where its requirement
    /// reaches: Botulus breaks a subroutine on its host ice for a hosted
    /// counter and nothing elsewhere; Boomerang breaks two on the ice it
    /// chose, once, at the card itself; Poison Vial's "only if you have
    /// already broken a subroutine" reaches a piece with one broken.
    #[test]
    fn an_unconditional_break_is_priced_on_the_ice_its_requirement_reaches() {
        use netrunner_core::rules::lingering::{Lingering, LingeringEffect, On, Until};
        use netrunner_core::rules::InstallId;
        let pool = pool();
        let registry = CardRegistry::from_cards(vec![printed(&pool, "botulus"), printed(&pool, "boomerang"), printed(&pool, "poison_vial"), printed(&pool, "mimic")]);
        let price = |state: &GameState, ice: &RunIce| {
            let registry = with_printed_ice(&registry, std::slice::from_ref(ice));
            cheapest_break_cost(state, ice, &registry, &mut fresh_stock(state))
        };
        let on = |id: u32, subroutines: usize| RunIce { install_id: InstallId(id), ..run_ice(5, IceType::Sentry, subroutines, true) };
        let mut state = GameState::new(0);

        state.runner.rig = vec![InstalledRunnerCard { counters: 1, hosted_on_ice: Some(InstallId(7)), ..rig_card("botulus") }];
        assert_eq!(price(&state, &on(7, 1)), Some(0), "a counter breaks the host's one subroutine, whatever its strength");
        assert_eq!(price(&state, &on(7, 2)), None, "one counter, two subroutines");
        assert_eq!(price(&state, &on(8, 1)), None, "not the host");

        state.runner.rig = vec![InstalledRunnerCard { install_id: InstallId(20), ..rig_card("boomerang") }];
        assert_eq!(price(&state, &on(7, 2)), None, "no ice chosen");
        state.lingering.push(LingeringEffect { what: Lingering::ChosenCard(InstallId(7)), on: On::Install(InstallId(20)), until: Until::WhileInstalled(InstallId(20)), source: CardId("boomerang".to_string()) });
        assert_eq!(price(&state, &on(7, 2)), Some(2), "two on the chosen ice, for the card");
        assert_eq!(price(&state, &on(7, 3)), None, "one use breaks two of three");
        assert_eq!(price(&state, &on(8, 2)), None, "not the chosen ice");

        state.runner.rig = vec![InstalledRunnerCard { counters: 3, ..rig_card("poison_vial") }];
        assert_eq!(price(&state, &on(7, 2)), None, "nothing breaks the first subroutine");
        let mut started = on(7, 3);
        started.subroutines[0].status = SubroutineStatus::Broken;
        assert_eq!(price(&state, &started), Some(0), "one broken, a counter breaks the other two");

        let weak = |subroutines: usize| RunIce { install_id: InstallId(9), ..run_ice(2, IceType::Sentry, subroutines, true) };
        state.runner.resources.credits = Credits(10);
        state.runner.rig = vec![InstalledRunnerCard { base_strength: 3, install_id: InstallId(30), ..rig_card("mimic") }];
        assert_eq!(price(&state, &weak(3)), Some(3), "Mimic alone, a credit a subroutine");
        state.runner.rig.push(InstalledRunnerCard { counters: 1, install_id: InstallId(31), ..rig_card("poison_vial") });
        assert_eq!(price(&state, &weak(3)), Some(1), "Mimic starts, a counter finishes the other two");
        let mut stock = fresh_stock(&state);
        let registry = with_printed_ice(&registry, &[weak(3)]);
        assert_eq!(cheapest_break_cost(&state, &weak(3), &registry, &mut stock), Some(1));
        assert_eq!(cheapest_break_cost(&state, &weak(3), &registry, &mut stock), Some(3), "the counter is spent on the first piece");
    }
}
