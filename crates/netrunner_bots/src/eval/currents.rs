//! A current in play, read as what it adds to the prices both players
//! pay for as long as it lasts (Phase 5 §83).
//!
//! **Why.** A current is played for what it does on later turns — the
//! Runner's first run each turn costs 1[credit] more, each resource costs
//! 2[credit] more to install — and the line a seat plans ends with its
//! own turn, so a current read as its price and a click spent for
//! nothing: over the whole pool's pass on two seeds (13 November 2026)
//! random seats played the twenty-three currents on the blind list 5 to
//! 63 times each and the planner none of them, on either chair. Nothing
//! read the Runner's play area at all (`RunnerState::in_play`), and the
//! Corp's was read for a lockdown's run triggers and its ice strength
//! only (§58, §79).
//!
//! **A price is asked of the table with the current and without it**, as
//! `corp::lockdown_break_tax` asks a break's: the engine's own questions
//! (`continuous::run_costs`, `install_cost_of`, `play_cost_of`,
//! `advancement_requirement`, `rez_costs`), so a current is never matched
//! by name and one that prints a price this module has no question for
//! reads as nothing rather than as a guess. Both tables are asked as of a
//! turn that has not begun: Service Outage's "the first run each turn"
//! read off the turn under way would be worth nothing from the Runner's
//! first run to the end of its turn, and a run would read as buying the
//! current off.
//!
//! **Both chairs read one toll.** An evaluation is one side's, not a
//! difference of two, so a current is worth to its owner what it takes
//! from the other chair and costs the other chair what it takes — and
//! playing a current over the opponent's is worth the toll that leaves
//! with it, which no term has to say.
//!
//! **A Corp current's triggers are read over its life too** (§85, stage
//! 2): Manhunt's trace on the turn's first successful run, Kill Switch's
//! on an agenda accessed and on each the Corp has installed to score
//! (§86), Death and Taxes' credit and Housekeeping's grip
//! trash on the Runner's installs (`triggered`). This is the standing
//! part, asked of a turn that has not begun; the run being priced at a
//! leaf hears the same trigger as its own cost (`identities::run_
//! success`), which is the margin of this turn's run on top of the turns
//! to come, not the same toll twice.
//!
//! **Stage 3** (§87) read what the first two had no word for: a Runner's
//! event (Rolling Brownout's credit), a Runner current's trigger at the
//! steals to come (Another Day, Another Paycheck), an identity a current
//! blanks (Employee Strike, Cerebral Static: what it would have printed
//! about a run and a steal, its own credits, its prices), the damage a
//! current adds (Defective Brainchips), a boost kept for the run (System
//! Seizure), bad publicity the Corp is considered to have (Corporate
//! Scandal), the Corp's hand size (Itinerant Protesters), the cards the
//! Corp holds as installs to come (Traffic Jam, Hacktivist Meeting), and
//! a text a current gained (Media Blitz).
//!
//! **A run's inside** (§89): Interdiction's "cannot rez non-ice cards
//! during the Runner's turn", Surveillance Sweep's "the Runner must spend
//! credits first for each trace attempt during a run" and Government
//! Investigations' limit on a secret spend change what the Corp's cards do
//! inside a run, which `identities::corp_cards_on_a_run` reads; a current
//! that moves one (`moves_a_run`) is worth that reading with it less
//! without, on a run a turn shared between the servers the Runner runs.

use super::Weights;
use netrunner_core::cards::CardRegistry;
use netrunner_core::dsl::{CardDefinition, CardId, CardSubtype, CardType, ContinuousKind, Cost, DamageType, Effect, RecurringCredits};
use netrunner_core::rules::continuous;
use netrunner_core::rules::turn_log::TurnLog;
use netrunner_core::rules::{CorpState, GameState, InstallSlot, InstalledCard, RunnerState, ServerId, Side};

/// The turns of its opponent's a current is in play for: until that
/// opponent steals or scores an agenda, or the game ends. One number for
/// both chairs, because two measurements of planner seats disagree on
/// which chair's lasts longer and agree on about four. Over the whole
/// pool's pass (2,508 games a seed, seeds 2 and 3, 13 November 2026) a
/// game is 14.1 Runner turns and 3.0 steals, 3.5 Runner turns to a steal
/// or the end, and 14.5 Corp turns and 1.8 scores, 5.2 Corp turns to a
/// score or the end. Over the first 50 Standard matchups on seed 2,
/// counted from every turn of every game to the agenda that would end a
/// current played on it, 4.9 Runner turns for a Corp current and 3.9
/// Corp turns for a Runner one. A rival current ends one sooner, which
/// neither could hold — no planner played one — so this is the long side
/// of the truth.
const CURRENT_LIFE: u32 = 4;

/// The cards a player draws a turn while a current lasts, for what it
/// adds to the price of cards not yet held: the Corp's mandatory draw,
/// and a Runner who draws less than a card a turn has nothing left to
/// install. A floor, so a current is not played for cards its opponent
/// may never see.
const DRAWS_A_TURN: f64 = 1.0;

/// The Runner turns a steal takes, for the steals a Runner current is
/// heard at (Another Day, Another Paycheck) and a blanked identity would
/// have been: over the whole pool's pass `CURRENT_LIFE` is read from, 14.1
/// Runner turns a game and 3.0 steals.
const RUNNER_TURNS_A_STEAL: f64 = 4.7;

/// What the currents in play take from each player over the turns they
/// are expected to last, in the units the players pay in. A positive
/// number is taken from that player; a negative one is given.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Toll {
    pub runner_credits: f64,
    pub runner_clicks: f64,
    pub corp_credits: f64,
    pub corp_clicks: f64,
    /// Cards out of HQ (Hacktivist Meeting's "trash 1 card from HQ at
    /// random" to rez).
    pub corp_cards: f64,
    /// The part of `runner_credits` that is the installs in the grip. The
    /// Runner's own chair leaves it out: `runner::held_price` already
    /// prices a held install on the table as it is, current and all, so
    /// read here too it was charged twice (found in review of §83).
    pub runner_held_installs: f64,
    /// The part of `corp_credits` and of `corp_clicks` that is installed
    /// agendas' added advancements. The Corp's own chair leaves it out
    /// for the same reason: its terms ask
    /// `continuous::advancement_requirement` of the table as it is.
    pub corp_advances: f64,
    /// What the currents take off the Corp's maximum hand size (Itinerant
    /// Protesters' "−1 maximum hand size for each bad publicity"), read as
    /// the Runner's is (`fundamentals::runner_hand_size_lost`): at the
    /// weight of the core damage that would take as much.
    pub corp_hand_size: f64,
    /// Core damage the currents add to what the Corp's cards will do
    /// (Defective Brainchips' "the first time each turn the Runner would
    /// suffer core damage, increase that damage by 1").
    pub runner_core_damage: f64,
}

fn definition<'a>(registry: &'a CardRegistry, id: &CardId) -> Option<&'a CardDefinition> {
    registry.get(id).filter(|def| def.subtypes.contains(&CardSubtype::Current))
}

/// The texts a current in play speaks with: its own, and the one it gained
/// (Media Blitz's agenda, `PlayedOperation::text_of`), which the engine's
/// questions already read as the current's. Nothing for a card that is not
/// a current.
fn texts<'a>(registry: &'a CardRegistry, played: &'a netrunner_core::rules::PlayedOperation) -> impl Iterator<Item = &'a CardDefinition> + 'a {
    let current = definition(registry, &played.card);
    let gained = current.and(played.text_of.as_ref()).and_then(|id| registry.get(id));
    current.into_iter().chain(gained)
}

/// Whether `def` prints a price one of this module's questions asks, or
/// credits of its own — so a board whose current prints neither is read
/// without a copy of the state.
fn prices(def: &CardDefinition) -> bool {
    def.recurring_credits.is_some()
        || def.continuous.iter().any(|effect| {
            matches!(
                effect.kind,
                ContinuousKind::RunCost(_)
                    | ContinuousKind::InstallCost(_)
                    | ContinuousKind::PlayCost(_)
                    | ContinuousKind::AdvancementRequirement(_)
                    | ContinuousKind::AdditionalRezCost(_)
                    | ContinuousKind::BadPublicity(_)
                    | ContinuousKind::HandSize(_)
                    | ContinuousKind::DamageDone { .. }
                    // A blanked card's prices (Kate "Mac" McCaffrey's
                    // discount under Cerebral Static) are the table's.
                    | ContinuousKind::LosesAbilities
            )
        })
}

/// `state` as a turn that has not begun, for a price that is "the first
/// each turn".
fn as_a_new_turn(state: &GameState) -> GameState {
    GameState { this_turn: TurnLog::default(), ..state.clone() }
}

/// `state` with no current in either play area; a lockdown stays.
fn without_currents(state: &GameState, registry: &CardRegistry) -> GameState {
    let keep = |played: &&netrunner_core::rules::PlayedOperation| definition(registry, &played.card).is_none();
    GameState {
        corp: CorpState { play_area: state.corp.play_area.iter().filter(keep).cloned().collect(), ..state.corp.clone() },
        runner: RunnerState { in_play: state.runner.in_play.iter().filter(keep).cloned().collect(), ..state.runner.clone() },
        ..state.clone()
    }
}

/// What a run on `server` costs beside its ice: credits and clicks. A
/// cost in anything else is not one this reading prices.
fn run_price(state: &GameState, registry: &CardRegistry, server: ServerId) -> (u32, u32) {
    fn add(cost: &Cost, sum: &mut (u32, u32)) {
        match cost {
            Cost::Credits(n) => sum.0 += n,
            Cost::Clicks(n) => sum.1 += n,
            Cost::AllOf(parts) => parts.iter().for_each(|part| add(part, sum)),
            _ => {}
        }
    }
    let mut sum = (0, 0);
    continuous::run_costs(state, registry, server).iter().for_each(|cost| add(cost, &mut sum));
    sum
}

/// What `card` costs its owner to install or play on `state`'s table, or
/// `None` for a card that is neither installed for its printed cost nor
/// played (Corp installs are rezzed, not paid for).
fn price(state: &GameState, registry: &CardRegistry, card: &CardDefinition) -> Option<u32> {
    match card.card_type {
        CardType::Event | CardType::Operation => Some(continuous::play_cost_of(state, registry, card)),
        CardType::Program | CardType::Hardware | CardType::Resource => Some(continuous::install_cost_of(state, registry, card)),
        _ => None,
    }
}

/// What the currents add to the price of each of `cards`, one by one.
fn added<'a>(with: &'a GameState, bare: &'a GameState, registry: &'a CardRegistry, cards: &'a [CardId]) -> impl Iterator<Item = f64> + 'a {
    cards.iter().filter_map(move |id| {
        let def = registry.get(id)?;
        Some(f64::from(price(with, registry, def)?) - f64::from(price(bare, registry, def)?))
    })
}

/// The toll of the currents in play, or `None` when none in play prints a
/// price. `horizon` is the turns the stage expects (`stage::horizon`); a
/// current lasts no longer than the game.
pub(super) fn toll(state: &GameState, registry: &CardRegistry, horizon: u32) -> Option<Toll> {
    let corp = state.corp.play_area.iter().flat_map(|played| texts(registry, played)).map(|def| (Side::Corp, def));
    let runner = state.runner.in_play.iter().flat_map(|played| texts(registry, played)).map(|def| (Side::Runner, def));
    let currents: Vec<(Side, &CardDefinition)> = corp.chain(runner).filter(|(_, def)| prices(def)).collect();
    if currents.is_empty() {
        return None;
    }
    let life = f64::from(horizon.min(CURRENT_LIFE));
    let with = as_a_new_turn(state);
    let bare = without_currents(&with, registry);
    let mut toll = Toll::default();

    // A run a turn, on the central that costs the Runner least to run:
    // the run is the Runner's to aim (`identities::lockdowns_on_the_
    // next_run`).
    let (credits, clicks) = [ServerId::Hq, ServerId::RnD]
        .into_iter()
        .map(|server| {
            let (with, bare) = (run_price(&with, registry, server), run_price(&bare, registry, server));
            (f64::from(with.0) - f64::from(bare.0), f64::from(with.1) - f64::from(bare.1))
        })
        .min_by(|a, b| (a.0 + a.1).total_cmp(&(b.0 + b.1)))
        .unwrap_or_default();
    toll.runner_credits += credits * life;
    toll.runner_clicks += clicks * life;

    // Bad publicity the Corp is considered to have (Corporate Scandal): a
    // credit to the Runner for each run it makes (CR 6.9.1b), a run a turn,
    // as `runner::bad_publicity_worth` reads the Corp's own over the
    // horizon.
    toll.runner_credits -= f64::from(continuous::bad_publicity(&with, registry)) * life - f64::from(continuous::bad_publicity(&bare, registry)) * life;

    // The Corp's maximum hand size. The Runner's is the evaluator's own
    // term (`fundamentals::runner_hand_size_lost`), which reads the table
    // as it is, current and all, so it is not read twice here.
    toll.corp_hand_size = f64::from(continuous::hand_size(&bare, registry, Side::Corp) - continuous::hand_size(&with, registry, Side::Corp)).max(0.0);

    // Core damage the Corp's cards will do: once for each card it has
    // installed or holds that does any, and on no more turns than the
    // current lasts, at what the currents add to a point of it. A first
    // time each turn is asked of a turn that has not begun, as every price
    // here is.
    let more = continuous::damage_done(&with, registry, Side::Corp, DamageType::Brain) - continuous::damage_done(&bare, registry, Side::Corp, DamageType::Brain);
    if more != 0 {
        let sources = state.corp.installed.iter().map(|installed| &installed.card).chain(&state.corp.hq).filter(|id| registry.get(id).is_some_and(deals_core_damage)).count();
        toll.runner_core_damage = f64::from(more) * (sources as f64).min(life);
    }

    // Its own credits, a turn (Net Celebrity's 1[recurring-credit]).
    for (side, def) in &currents {
        let credits = f64::from(def.recurring_credits.and_then(RecurringCredits::printed).unwrap_or(0)) * life;
        match side {
            Side::Corp => toll.corp_credits -= credits,
            Side::Runner => toll.runner_credits -= credits,
        }
    }

    // The cards each player holds, and the cards it will draw while the
    // current lasts at what its deck averages.
    let mean = |cards: &[CardId]| if cards.is_empty() { 0.0 } else { added(&with, &bare, registry, cards).sum::<f64>() / cards.len() as f64 };
    let installs: Vec<CardId> = state.runner.grip.iter().filter(|id| registry.get(id).is_some_and(|def| !matches!(def.card_type, CardType::Event))).cloned().collect();
    toll.runner_held_installs = added(&with, &bare, registry, &installs).sum();
    toll.runner_credits += added(&with, &bare, registry, &state.runner.grip).sum::<f64>() + mean(&state.runner.stack) * DRAWS_A_TURN * life;
    toll.corp_credits += added(&with, &bare, registry, &state.corp.hq).sum::<f64>() + mean(&state.corp.r_and_d) * DRAWS_A_TURN * life;

    for installed in &state.corp.installed {
        let (more, cards) = corp_install_toll(&with, &bare, registry, installed);
        toll.corp_credits += more;
        toll.corp_clicks += more;
        toll.corp_advances += more;
        toll.corp_cards += cards;
    }
    // The agendas, assets and upgrades the Corp holds are installs to come
    // while the current lasts, each asked as if it were on the table: an
    // agenda Traffic Jam lengthens is one the Corp has yet to install as
    // often as one it has, and so is an asset Hacktivist Meeting taxes. The
    // Corp's own chair reads none of it as `corp_advances`, since its
    // terms ask the table it will have when the card is installed.
    if currents.iter().any(|(_, def)| def.continuous.iter().any(|effect| matches!(effect.kind, ContinuousKind::AdvancementRequirement(_) | ContinuousKind::AdditionalRezCost(_)))) {
        for card in &state.corp.hq {
            if registry.get(card).is_some_and(|def| matches!(def.card_type, CardType::Agenda | CardType::Asset | CardType::Upgrade)) {
                let (with, bare, installed) = (as_installed(&with, card), as_installed(&bare, card), held_install(&with, card));
                let (more, cards) = corp_install_toll(&with, &bare, registry, &installed);
                toll.corp_credits += more;
                toll.corp_clicks += more;
                toll.corp_cards += cards;
            }
        }
    }
    Some(toll)
}

/// Whether `def` does core damage anywhere in its text: a subroutine, an
/// ability or a trigger (Neural Katana's "do 3 core damage", an
/// ambush's).
fn deals_core_damage(def: &CardDefinition) -> bool {
    let mut found = false;
    let mut see = |effect: &Effect| found |= matches!(effect, Effect::DealDamage(DamageType::Brain, _));
    def.triggers.iter().flat_map(|trigger| &trigger.effects).for_each(|effect| effect.for_each_effect(&mut see));
    def.abilities.iter().for_each(|ability| ability.effect.for_each_effect(&mut see));
    def.subroutines.iter().for_each(|subroutine| subroutine.effect.for_each_effect(&mut see));
    found
}

/// What the currents add to one Corp install's price: the advancements
/// an agenda needs beyond its printed requirement (Traffic Jam), each a
/// click and a credit, and the cards out of HQ its rez costs if it is not
/// ice and not yet rezzed (Hacktivist Meeting). An agenda is never rezzed,
/// so it never pays the second.
fn corp_install_toll(with: &GameState, bare: &GameState, registry: &CardRegistry, installed: &InstalledCard) -> (f64, f64) {
    let mut more = 0.0;
    if let (Some(with), Some(bare)) = (continuous::advancement_requirement(with, registry, installed.install_id), continuous::advancement_requirement(bare, registry, installed.install_id)) {
        more = f64::from(with) - f64::from(bare);
    }
    let agenda = registry.get(&installed.card).is_some_and(|def| def.card_type == CardType::Agenda);
    let mut cards = 0.0;
    if !installed.rezzed && installed.slot != InstallSlot::Ice && !agenda {
        let trashed = |state: &GameState| -> f64 {
            continuous::rez_costs(state, registry, installed.install_id)
                .iter()
                .map(|(cost, ..)| match cost {
                    Cost::TrashRandomFromHq { count, .. } => f64::from(*count),
                    _ => 0.0,
                })
                .sum()
        };
        cards = trashed(with) - trashed(bare);
    }
    (more, cards)
}

/// The install a held Corp card would be: unrezzed, in the root of a
/// remote of its own, under the next handle `state` would mint — so the
/// same handle on the table with the current and without it.
fn held_install(state: &GameState, card: &CardId) -> InstalledCard {
    let remote = state.corp.installed.iter().filter_map(|installed| match installed.server {
        ServerId::Remote(n) => Some(n + 1),
        _ => None,
    });
    InstalledCard {
        card: card.clone(),
        install_id: netrunner_core::rules::InstallId(state.next_install_id),
        server: ServerId::Remote(remote.max().unwrap_or(0)),
        slot: InstallSlot::Root,
        ..Default::default()
    }
}

/// `state` with `card` from HQ installed as `held_install` says, for the
/// engine's own questions about an install it does not have yet.
fn as_installed(state: &GameState, card: &CardId) -> GameState {
    let mut installed = state.clone();
    installed.corp.installed.push(held_install(state, card));
    installed.next_install_id += 1;
    installed
}

/// What the currents in play are worth to `side`: what they take from the
/// other chair at the rate `side` reads that chair's credits, a click of
/// either chair's at a click, less what they take from `side` — its own
/// credits at the rate of a credit it is yet to have
/// (`future_credit_weight`), and a card of the Corp's at a click on either
/// chair.
/// Zero at the default weights, as every reading over the horizon is.
pub(super) fn value(state: &GameState, registry: &CardRegistry, side: Side, w: &Weights, horizon: u32) -> f64 {
    if w.future_credit_weight == 0.0 || (state.corp.play_area.is_empty() && state.runner.in_play.is_empty()) {
        return 0.0;
    }
    let triggered = triggered(state, registry, horizon, side, w);
    let Some(toll) = toll(state, registry, horizon) else { return triggered };
    triggered + match side {
        Side::Corp => {
            toll.runner_credits * w.opponent_credit_weight + toll.runner_clicks * w.click_weight
                - (toll.corp_credits - toll.corp_advances) * w.future_credit_weight
                - (toll.corp_clicks - toll.corp_advances + toll.corp_cards) * w.click_weight
                - toll.corp_hand_size * w.core_damage_weight
                + toll.runner_core_damage * w.core_damage_weight
        }
        Side::Runner => {
            // A card out of HQ at a click, as the Corp's own chair reads
            // it: a click is what draws one back. At the Corp's credits'
            // rate (`opponent_credit_weight`, half a click) Hacktivist
            // Meeting's random trash on each rez read below its own price
            // on every board (§88).
            toll.corp_credits * w.opponent_credit_weight + (toll.corp_clicks + toll.corp_cards) * w.click_weight
                + toll.corp_hand_size * w.core_damage_weight
                - toll.runner_core_damage * w.core_damage_weight
                - (toll.runner_credits - toll.runner_held_installs) * w.future_credit_weight
                - toll.runner_clicks * w.click_weight
        }
    }
}

/// What the Corp's currents print as triggers is worth to `side` over the
/// turns they are expected to last (stage 2 of the currents): a turn's
/// run read as a lockdown's is (`identities::currents_on_a_runner_turn`),
/// once a turn; an agenda access once — the access that ends a Corp
/// current, since a steal is what trashes it (`CURRENT_LIFE`); and a
/// Runner install as many times as the Runner is expected to install
/// (`runner_installs`), a "first time each turn" once a turn at most. The Corp
/// reads the pays at a lockdown's rates (`Pays::to_corp`), the Runner as
/// its own run's (`Pays::to_runner`, damage at a trap's rate).
///
/// Asked of a turn that has not begun, as the prices are, so Manhunt's
/// "the first time each turn" reads the same before the Runner's first
/// successful run and after it. Kill Switch's "or scored" is read for
/// each agenda the Corp has installed (`corp_scores`).
fn triggered(state: &GameState, registry: &CardRegistry, horizon: u32, side: Side, w: &Weights) -> f64 {
    let speaks = |played: &netrunner_core::rules::PlayedOperation| texts(registry, played).any(|def| !def.triggers.is_empty());
    let (corp, runner) = (state.corp.play_area.iter().any(speaks), state.runner.in_play.iter().any(speaks));
    let blanks = blanked_identities(state, registry);
    if !corp && !runner && blanks == [false, false] && !moves_a_run(state, registry) {
        return 0.0;
    }
    let life = horizon.min(CURRENT_LIFE);
    if life == 0 {
        return 0.0;
    }
    let new_turn = as_a_new_turn(state);
    let (run, access) = super::identities::currents_on_a_runner_turn(&new_turn, registry);
    let (first_install, each_install) = super::identities::currents_on_a_runner_install(&new_turn, registry);
    // The seat's own credits at the rate of a credit it is yet to have
    // (`future_credit_weight`), as `value` reads a toll's: they are paid
    // on turns to come, and a trigger's credits are worth no more than a
    // price's (found in review: Manhunt's 2[credit] read at the rate of a
    // credit in hand outweighed Service Outage's at the same distance).
    let worth = |pays: super::identities::Pays| match side {
        // A card or a click of the Runner's at a click, as `value` reads
        // a toll's: `to_corp` is a lockdown's, which takes neither.
        Side::Corp => {
            pays.to_corp(w) - f64::from(pays.runner_cards + pays.runner_clicks) * w.click_weight
                + f64::from(pays.corp_credits) * (w.future_credit_weight - w.own_credit_weight)
        }
        Side::Runner => {
            pays.to_runner(w) - f64::from(pays.damage - pays.core_damage) * w.known_trap_damage_weight
                + f64::from(pays.runner_credits) * (w.future_credit_weight - w.own_credit_weight)
        }
    };
    let life = f64::from(life);
    // The Runner's installs while the current lasts: the ones it holds,
    // and its draws' share of them at what its stack averages — the cards
    // `toll` prices an install cost on. A "first time each turn" is heard
    // on no more turns than that. Its events the same way (Rolling
    // Brownout's "the first time the Runner plays an event each turn").
    let installs = runner_cards(state, registry, life, &|kind| matches!(kind, CardType::Program | CardType::Hardware | CardType::Resource));
    let events = runner_cards(state, registry, life, &|kind| *kind == CardType::Event);
    let (first_event, each_event) = super::identities::currents_on_a_runner_event(&new_turn, registry);
    let score = super::identities::currents_on_a_corp_score(&new_turn, registry);
    let mut sum = worth(run) * life
        + worth(access)
        + worth(first_install) * installs.min(life)
        + worth(each_install) * installs
        + worth(first_event) * events.min(life)
        + worth(each_event) * events
        + worth(score) * corp_scores(state, registry, life);
    // The Runner's currents: what they print about a steal, on the steals
    // the Runner is expected to make while one lasts (Another Day, Another
    // Paycheck).
    if runner {
        sum += worth(super::identities::runner_currents_on_a_steal(&new_turn, registry)) * life / RUNNER_TURNS_A_STEAL;
        // A boost that lasts the run (System Seizure): the pumps it saves
        // on a run a turn, the Runner's credits to come.
        let kept = boosts_kept(state, registry);
        if kept > 0.0 {
            sum += kept * life * match side {
                Side::Runner => w.future_credit_weight,
                Side::Corp => -w.opponent_credit_weight,
            };
        }
    }
    // A current that changes what happens inside a run (Interdiction,
    // Surveillance Sweep, Government Investigations): what the Corp's cards
    // on a server do to a run on it with the currents and without, a run a
    // turn, on the server where the current makes the most difference — of
    // HQ, R&D and each remote with a card in its root — as a boost kept is
    // read (`boosts_kept`): the Runner chooses where to run, and a share of
    // every server read Interdiction at most 0.53 against its price of 0.8
    // (§89, found in review).
    if moves_a_run(state, registry) {
        let bare = without_currents(&new_turn, registry);
        let mut servers = vec![ServerId::Hq, ServerId::RnD];
        for card in &state.corp.installed {
            if matches!(card.server, ServerId::Remote(_)) && card.slot == InstallSlot::Root && !servers.contains(&card.server) {
                servers.push(card.server);
            }
        }
        let read = |table: &GameState, server: ServerId| -> f64 {
            let stakes = super::read::server_stakes(table, server, registry);
            super::identities::corp_cards_on_a_run(table, registry, server, w).worth(side, stakes, w)
        };
        let most = servers.iter().map(|&server| read(&new_turn, server) - read(&bare, server)).max_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap_or(0.0);
        sum += most * life;
    }
    // An identity a current blanks: what it would have printed about each
    // of the Runner's turns while the current lasts, and the steals in
    // them, taken from its owner (Employee Strike, Cerebral Static). Read on
    // the table without the currents, where it speaks.
    if blanks != [false, false] {
        let bare = without_currents(&new_turn, registry);
        for (blank, owner) in blanks.into_iter().zip([Side::Corp, Side::Runner]) {
            if blank {
                let (run, steal) = super::identities::identity_on_a_runner_turn(&bare, registry, owner);
                // Its own credits a turn (NBN: Making News'
                // 2[recurring-credit]), refilled on each turn it is blank.
                let identity = match owner {
                    Side::Corp => state.corp.identity.as_ref(),
                    Side::Runner => state.runner.identity.as_ref(),
                };
                let own = identity.and_then(|id| registry.get(id)).and_then(|def| def.recurring_credits).and_then(RecurringCredits::printed).unwrap_or(0) as i32;
                let own = match owner {
                    Side::Corp => super::identities::Pays { corp_credits: own, ..Default::default() },
                    Side::Runner => super::identities::Pays { runner_credits: own, ..Default::default() },
                };
                sum -= (worth(run) + worth(own)) * life + worth(steal) * life / RUNNER_TURNS_A_STEAL;
            }
        }
    }
    sum
}

/// What a Runner current that makes an icebreaker's boosts last the run
/// saves on one run (System Seizure's "the first time each turn you would
/// increase the strength of an icebreaker, for the remainder of the run
/// that icebreaker gains 'Abilities that increase this program's strength
/// last for the remainder of the run'"), or 0 with no such current in
/// play: on the server where it saves most, the pumps one icebreaker pays
/// for the rezzed pieces it can break there less the one it keeps — a
/// boost that lasts is paid once, to the strongest. Read off the trigger's
/// effect (`Effect::BoostsLastTheRun`), never the card, and a run a turn
/// on the server it would make the most difference to, since the Runner
/// chooses where to run and a run through one piece saves nothing.
fn boosts_kept(state: &GameState, registry: &CardRegistry) -> f64 {
    use netrunner_core::rules::InstallSlot;
    let keeps = |def: &CardDefinition| def.triggers.iter().flat_map(|trigger| &trigger.effects).any(|effect| matches!(effect, Effect::BoostsLastTheRun));
    if !state.runner.in_play.iter().any(|played| definition(registry, &played.card).is_some_and(keeps)) {
        return 0.0;
    }
    let mut servers: Vec<ServerId> = state.corp.installed.iter().filter(|card| card.slot == InstallSlot::Ice && card.rezzed).map(|card| card.server).collect();
    servers.sort_by_key(|server| format!("{server:?}"));
    servers.dedup();
    let mut best = 0u32;
    for server in servers {
        let ice: Vec<netrunner_core::rules::RunIce> = state
            .corp
            .installed
            .iter()
            .filter(|card| card.server == server && card.slot == InstallSlot::Ice && card.rezzed)
            .filter_map(|card| super::read::as_first_met(card, registry.get(&card.card)?))
            .collect();
        for card in &state.runner.rig {
            let pumps: Vec<(u32, bool)> = ice
                .iter()
                .filter(|piece| super::read::break_cost(state, card, piece, registry, 0).is_some())
                .filter_map(|piece| super::read::pump_cost(state, card, piece, registry))
                .collect();
            // A breaker whose pump already lasts the run (Gordian Blade)
            // keeps it with or without the current.
            if pumps.iter().any(|(_, lasts)| *lasts) {
                continue;
            }
            let pumps: Vec<u32> = pumps.into_iter().map(|(credits, _)| credits).collect();
            let saved = pumps.iter().sum::<u32>() - pumps.iter().copied().max().unwrap_or(0);
            best = best.max(saved);
        }
    }
    f64::from(best)
}

/// Whether a current in play changes what happens inside a run, in a word
/// `identities::corp_cards_on_a_run` reads: the Corp's rez of a card that
/// is not ice (Interdiction), who spends first in a trace (Surveillance
/// Sweep), or how much a secret spend may be (Government Investigations).
fn moves_a_run(state: &GameState, registry: &CardRegistry) -> bool {
    use netrunner_core::dsl::Prohibition;
    state.corp.play_area.iter().chain(&state.runner.in_play).flat_map(|played| texts(registry, played)).any(|def| {
        def.continuous.iter().any(|effect| matches!(effect.kind, ContinuousKind::RunnerSpendsFirst | ContinuousKind::BidAtMost(_) | ContinuousKind::Cannot(Prohibition::Rez)))
    })
}

/// Which identities — the Corp's, then the Runner's — have their
/// abilities on the table without the currents and lose them to one.
fn blanked_identities(state: &GameState, registry: &CardRegistry) -> [bool; 2] {
    if state.corp.play_area.is_empty() && state.runner.in_play.is_empty() {
        return [false, false];
    }
    let blanked = |side: Side| {
        !netrunner_core::rules::identity_has_abilities(state, registry, side)
            && netrunner_core::rules::identity_has_abilities(&without_currents(state, registry), registry, side)
    };
    [blanked(Side::Corp), blanked(Side::Runner)]
}

/// The scores the Corp is expected to make while a current lasts: an
/// agenda installed is one it is advancing toward a score, and no more
/// than one a turn. An agenda still in HQ or R&D is not read — when it
/// would be installed and advanced is past what this reading can say —
/// and neither is the steal that would take an installed one, which
/// would end the current anyway.
///
/// **Why.** Kill Switch's "or scored" was heard by nothing (§85): a score
/// is the Corp's own action, inside the line it plans, so the line's own
/// score is answered there (`planner::Search::runners_bid_to_beat`) —
/// but a current is played on the turn before a score as often as on
/// it, and an agenda scored in the line leaves the installed count as it
/// enters the score area, so the two readings never count one score
/// twice.
fn corp_scores(state: &GameState, registry: &CardRegistry, life: f64) -> f64 {
    let agendas = state.corp.installed.iter().filter(|card| registry.get(&card.card).is_some_and(|def| def.card_type == CardType::Agenda)).count();
    (agendas as f64).min(life)
}

/// The cards of the types `kind` admits that the Runner is expected to
/// install or play over `life` turns: the ones in its grip, and their share
/// of its stack at `DRAWS_A_TURN`.
fn runner_cards(state: &GameState, registry: &CardRegistry, life: f64, kind: &dyn Fn(&CardType) -> bool) -> f64 {
    let admitted = |id: &CardId| registry.get(id).is_some_and(|def| kind(&def.card_type));
    let held = state.runner.grip.iter().filter(|id| admitted(id)).count() as f64;
    let stack = &state.runner.stack;
    let share = if stack.is_empty() { 0.0 } else { stack.iter().filter(|id| admitted(id)).count() as f64 / stack.len() as f64 };
    held + share * DRAWS_A_TURN * life
}

/// The installs the Runner is expected to make over `life` turns: the
/// cards in its grip that are installed rather than played, and the share
/// of them in its stack at `DRAWS_A_TURN`.
#[cfg(test)]
fn runner_installs(state: &GameState, registry: &CardRegistry, life: f64) -> f64 {
    runner_cards(state, registry, life, &|kind| matches!(kind, CardType::Program | CardType::Hardware | CardType::Resource))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::test_support::*;
    use netrunner_core::rules::{InstallId, InstalledCard, PlayedOperation};

    fn id(name: &str) -> CardId {
        CardId(name.to_string())
    }

    fn corp_current(state: &mut GameState, name: &str) {
        state.corp.play_area = vec![PlayedOperation { card: id(name), handle: InstallId(900), counters: 0, text_of: None }];
    }

    fn runner_current(state: &mut GameState, name: &str) {
        state.runner.in_play = vec![PlayedOperation { card: id(name), handle: InstallId(900), counters: 0, text_of: None }];
    }

    /// No current, or one that prints no price, is read as nothing — and
    /// a lockdown is not a current.
    #[test]
    fn a_board_with_no_priced_current_has_no_toll() {
        let pool = pool();
        let mut state = GameState::new(0);
        assert_eq!(toll(&state, &pool, 9), None);
        corp_current(&mut state, "manhunt");
        assert_eq!(toll(&state, &pool, 9), None, "a trigger is `triggered`'s, not a price");
        corp_current(&mut state, "next_activation_command");
        assert_eq!(toll(&state, &pool, 9), None, "a lockdown");
        assert_eq!(value(&state, &pool, Side::Corp, &guide(), 9), 0.0);
    }

    /// Service Outage: "the Runner must pay 1[credit] as an additional
    /// cost to make the first run each turn" — a credit a turn for the
    /// turns it lasts, whether or not the Runner has run this turn.
    #[test]
    fn a_run_cost_is_a_credit_a_turn_and_does_not_flicker_with_the_turn() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "service_outage");
        let early = toll(&state, &pool, 9).expect("priced");
        assert_eq!(early, Toll { runner_credits: f64::from(CURRENT_LIFE), ..Toll::default() });
        assert_eq!(toll(&state, &pool, 2).expect("priced").runner_credits, 2.0, "no longer than the game");
        let w = guide();
        let worth = value(&state, &pool, Side::Corp, &w, 9);
        assert!((worth - f64::from(CURRENT_LIFE) * w.opponent_credit_weight).abs() < 1e-9);
        assert!((value(&state, &pool, Side::Runner, &w, 9) + f64::from(CURRENT_LIFE) * w.future_credit_weight).abs() < 1e-9);
        assert_eq!(value(&state, &pool, Side::Corp, &Weights::default(), 9), 0.0, "zero at the default weights");
        // The Runner has made its first run this turn: the reading stands.
        let mut ran = state.clone();
        netrunner_core::rules::dispatch_event(&mut ran, &pool, &netrunner_core::rules::GameEvent::RunInitiated { server: ServerId::Hq }).expect("dispatched");
        assert!(ran.this_turn.times(netrunner_core::dsl::Trigger::OnRunStart) > 0, "the turn holds a run");
        assert_eq!(toll(&ran, &pool, 9), Some(early));
    }

    /// Enhanced Login Protocol: "the first time each turn the Runner
    /// takes the basic action to make a run, they must spend [click] as
    /// an additional cost" — a click a turn.
    #[test]
    fn a_run_click_is_a_click_a_turn() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "enhanced_login_protocol");
        assert_eq!(toll(&state, &pool, 9), Some(Toll { runner_clicks: f64::from(CURRENT_LIFE), ..Toll::default() }));
    }

    /// Scarcity of Resources: "the install cost of each resource is
    /// increased by 2[credit]" — on the resources the Runner holds, and
    /// on the ones it will draw at its stack's share of them.
    #[test]
    fn an_install_cost_is_read_on_the_grip_and_the_draws_to_come() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "scarcity_of_resources");
        state.runner.grip = vec![id("daily_casts"), id("sure_gamble")];
        state.runner.stack = vec![id("daily_casts"), id("corroder"), id("corroder"), id("corroder")];
        let toll = toll(&state, &pool, 9).expect("priced");
        assert!((toll.runner_credits - (2.0 + 0.5 * f64::from(CURRENT_LIFE))).abs() < 1e-9, "{toll:?}");
        assert_eq!(toll.runner_held_installs, 2.0);
        assert_eq!(toll.corp_credits, 0.0);
    }

    /// The Runner's own chair reads a held install's price on the table
    /// as it is (`runner::held_price`), so the current's value to the
    /// Runner charges the draws to come and not the grip a second time;
    /// the Corp, which has no such term for the Runner's grip, reads all
    /// of it.
    #[test]
    fn a_held_install_is_not_charged_twice_on_its_own_chair() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "scarcity_of_resources");
        state.runner.grip = vec![id("daily_casts")];
        let w = Weights::default().at_the_guides_rate();
        assert_eq!(value(&state, &pool, Side::Runner, &w, 9), 0.0, "nothing to draw, and the grip is the held term's");
        assert!((value(&state, &pool, Side::Corp, &w, 9) - 2.0 * w.opponent_credit_weight).abs() < 1e-9);
    }

    /// Rolling Brownout: "the play cost of each operation and event is
    /// increased by 1[credit]" — both players'.
    #[test]
    fn a_play_cost_is_read_on_both_hands() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "rolling_brownout");
        state.runner.grip = vec![id("sure_gamble"), id("corroder")];
        state.corp.hq = vec![id("hedge_fund"), id("hedge_fund"), id("ice_wall")];
        let toll = toll(&state, &pool, 9).expect("priced");
        assert_eq!((toll.runner_credits, toll.corp_credits), (1.0, 2.0));
    }

    /// Net Celebrity: "1[recurring-credit]. Use this credit during runs"
    /// — a credit a turn to the Runner, which the Corp reads as taken
    /// from it at nothing and the Runner as its own.
    #[test]
    fn a_runner_currents_own_credits_are_a_credit_a_turn() {
        let pool = pool();
        let mut state = GameState::new(0);
        runner_current(&mut state, "net_celebrity");
        assert_eq!(toll(&state, &pool, 9), Some(Toll { runner_credits: -f64::from(CURRENT_LIFE), ..Toll::default() }));
        let w = guide();
        assert!(value(&state, &pool, Side::Runner, &w, 9) > 0.0);
        assert!(value(&state, &pool, Side::Corp, &w, 9) < 0.0, "and playing a current over it is worth what leaves with it");
    }

    /// Hacktivist Meeting: "as an additional cost to rez a non-ice card,
    /// the Corp must trash 1 card from HQ at random" — a card for each
    /// install it has yet to rez that is not ice.
    #[test]
    fn a_rez_cost_in_cards_is_read_on_what_is_yet_to_be_rezzed() {
        let pool = pool();
        let mut state = GameState::new(0);
        runner_current(&mut state, "hacktivist_meeting");
        let install = |n: u32, card: &str, slot, rezzed| InstalledCard { card: id(card), install_id: InstallId(n), server: ServerId::Remote(0), slot, rezzed, ..Default::default() };
        state.corp.installed = vec![
            install(1, "pad_campaign", InstallSlot::Root, false),
            install(2, "pad_campaign", InstallSlot::Root, true),
            install(3, "ice_wall", InstallSlot::Ice, false),
            install(4, "hostile_takeover", InstallSlot::Root, false),
        ];
        assert_eq!(toll(&state, &pool, 9), Some(Toll { corp_cards: 1.0, ..Toll::default() }));
    }

    /// The Corp card in a server's root, as `corp_cards_on_a_run` finds it.
    fn in_root(server: ServerId, n: u32, card: &str, rezzed: bool) -> InstalledCard {
        InstalledCard { card: id(card), install_id: InstallId(n), server, slot: InstallSlot::Root, rezzed, ..Default::default() }
    }

    /// Interdiction: "the Corp cannot rez non-ice cards during the Runner's
    /// turn" — Bernice Mai's trace on a successful run, which the Corp
    /// could rez for nothing, is taken off a run on HQ; one already rezzed
    /// is not (§89).
    #[test]
    fn an_upgrade_the_corp_cannot_rez_is_taken_off_the_run() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.corp.resources.credits.0 = 5;
        state.runner.resources.credits.0 = 0;
        runner_current(&mut state, "interdiction");
        state.corp.installed = vec![in_root(ServerId::Hq, 1, "bernice_mai", false)];
        // A run a turn on HQ, the server it changes: the tag a broke Runner
        // cannot beat Trace[5] for, over four turns.
        let taken = value(&state, &pool, Side::Runner, &w, 9);
        assert!((taken - 4.0 * w.tag_weight).abs() < 1e-9, "{taken}");
        state.corp.installed = vec![in_root(ServerId::Hq, 1, "bernice_mai", true)];
        assert!(value(&state, &pool, Side::Runner, &w, 9).abs() < 1e-9, "a rezzed upgrade is not Interdiction's");
    }

    /// Government Investigations: "while secretly spending credits, players
    /// cannot spend 2[credit]" — Snowflake's psi game, which the rig cannot
    /// break, ends a run on HQ one time in two rather than six in nine.
    #[test]
    fn a_limit_on_a_secret_spend_is_the_psi_games_chance() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.corp.hq = vec![id("hostile_takeover"), id("hedge_fund")];
        state.corp.installed = vec![InstalledCard { card: id("snowflake"), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, rezzed: true, ..Default::default() }];
        assert!((super::super::identities::psi_differ(&state, &pool) - 6.0 / 9.0).abs() < 1e-9);
        runner_current(&mut state, "government_investigations");
        assert!((super::super::identities::psi_differ(&state, &pool) - 0.5).abs() < 1e-9);
        let stakes = super::super::read::server_stakes(&state, ServerId::Hq, &pool);
        let kept = value(&state, &pool, Side::Runner, &w, 9);
        assert!((kept - (6.0 / 9.0 - 0.5) * stakes * w.run_stakes_weight * 4.0).abs() < 1e-9, "{kept}");
    }

    /// Surveillance Sweep: "the Runner must spend credits first for each
    /// trace attempt during a run" — the Corp answers the Runner's spend
    /// with its pool, so Hunter's Trace[3], which the rig cannot break and
    /// the Runner would beat for 3[credit], gives the tag.
    #[test]
    fn a_runner_who_spends_first_meets_the_corps_whole_pool() {
        use super::super::identities::corp_cards_on_a_run;
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.corp.resources.credits.0 = 5;
        state.runner.resources.credits.0 = 6;
        state.corp.installed = vec![InstalledCard { card: id("hunter"), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, rezzed: true, ..Default::default() }];
        let bare = corp_cards_on_a_run(&state, &pool, ServerId::Hq, &w);
        assert!((bare.runner + 3.0 * w.own_credit_weight).abs() < 1e-9, "the Runner beats it: {bare:?}");
        corp_current(&mut state, "surveillance_sweep");
        let swept = corp_cards_on_a_run(&state, &pool, ServerId::Hq, &w);
        assert!((swept.runner + w.tag_weight).abs() < 1e-9, "the Corp outspends it: {swept:?}");
        // To the Corp, the tag at what the Runner pays to be rid of it over
        // the 3[credit] it would have spent, a run a turn over four turns.
        let gained = value(&state, &pool, Side::Corp, &w, 9);
        let expected = (w.click_weight + 2.0 * w.opponent_credit_weight - 3.0 * w.opponent_credit_weight) * 4.0;
        assert!((gained - expected).abs() < 1e-9, "{gained} against {expected}");
        assert!(value(&state, &pool, Side::Runner, &w, 9) < 0.0);
    }

    /// Hacktivist Meeting's card out of HQ is a click to both chairs: at
    /// the Corp's credits' rate on the Runner's it read below its own price
    /// on every board, and the planner never played it (§88).
    #[test]
    fn a_card_out_of_hq_is_a_click_to_either_chair() {
        let pool = pool();
        let w = Weights::default().at_the_guides_rate();
        let mut state = GameState::new(0);
        runner_current(&mut state, "hacktivist_meeting");
        state.corp.installed = vec![InstalledCard { card: id("pad_campaign"), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, ..Default::default() }];
        let horizon = 9;
        assert!((value(&state, &pool, Side::Runner, &w, horizon) - w.click_weight).abs() < 1e-9);
        assert!((value(&state, &pool, Side::Corp, &w, horizon) + w.click_weight).abs() < 1e-9);
    }

    /// Traffic Jam: "the advancement requirement of each agenda is
    /// increased by 1 for each copy of that agenda in the Corp's score
    /// area" — a click and a credit for each advancement it adds to an
    /// installed agenda.
    #[test]
    fn an_advancement_requirement_is_a_click_and_a_credit() {
        use netrunner_core::rules::ScoredAgenda;
        let pool = pool();
        let mut state = GameState::new(0);
        runner_current(&mut state, "traffic_jam");
        state.corp.installed = vec![InstalledCard { card: id("hostile_takeover"), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, ..Default::default() }];
        assert_eq!(toll(&state, &pool, 9), Some(Toll::default()), "no copy scored, nothing added");
        state.corp.scored_agendas = vec![ScoredAgenda { card: id("hostile_takeover"), install_id: InstallId(7), agenda_counters: 0, scored_on_turn: 0, installed_on_scoring_turn: false, advanced_on_scoring_turn: false, as_agenda: None }];
        assert_eq!(toll(&state, &pool, 9), Some(Toll { corp_credits: 1.0, corp_clicks: 1.0, corp_advances: 1.0, ..Toll::default() }));
        // The Corp's own terms already ask the requirement of the table as
        // it is, so its chair reads nothing more here; the Runner's reads
        // the click and the credit.
        let w = Weights::default().at_the_guides_rate();
        assert_eq!(value(&state, &pool, Side::Corp, &w, 9), 0.0);
        assert!((value(&state, &pool, Side::Runner, &w, 9) - (w.opponent_credit_weight + w.click_weight)).abs() < 1e-9);
    }

    /// Manhunt: "the first time the Runner makes a successful run each
    /// turn, Trace[2]. If successful, give the Runner 1 tag." Read at the
    /// Corp's opening spend of nothing, a Runner with no link and the
    /// credits to meet it spends 2[credit] a turn rather than take the
    /// tag; one that cannot takes the tag; link 2 meets it for nothing.
    #[test]
    fn manhunt_is_a_trace_a_turn() {
        use crate::eval::identities::{currents_on_a_runner_turn, Pays};
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "manhunt");
        state.runner.resources.credits = netrunner_core::rules::Credits(5);
        assert_eq!(currents_on_a_runner_turn(&state, &pool), (Pays { runner_credits: -2, ..Pays::default() }, Pays::default()));
        let w = guide();
        let worth = value(&state, &pool, Side::Corp, &w, 9);
        assert!((worth - 2.0 * f64::from(CURRENT_LIFE) * w.opponent_credit_weight).abs() < 1e-9, "{worth}");
        assert!(value(&state, &pool, Side::Runner, &w, 9) < 0.0);
        assert_eq!(value(&state, &pool, Side::Corp, &Weights::default(), 9), 0.0, "zero at the default weights");

        state.runner.resources.credits = netrunner_core::rules::Credits(1);
        assert_eq!(currents_on_a_runner_turn(&state, &pool).0, Pays { tags: 1, ..Pays::default() }, "a trace it cannot meet succeeds");
        assert!((value(&state, &pool, Side::Corp, &w, 9) - f64::from(CURRENT_LIFE) * (w.click_weight + 2.0 * w.opponent_credit_weight)).abs() < 1e-9);

        // The Runner's first successful run this turn does not spend it.
        let mut ran = GameState::new(0);
        netrunner_core::rules::dispatch_event(&mut ran, &pool, &netrunner_core::rules::GameEvent::RunSucceeded { server: ServerId::Hq }).expect("dispatched");
        assert!(ran.this_turn.times(netrunner_core::dsl::Trigger::OnSuccessfulRun) > 0, "the turn holds a successful run");
        ran.runner.resources.credits = state.runner.resources.credits;
        corp_current(&mut ran, "manhunt");
        assert_eq!(value(&ran, &pool, Side::Corp, &w, 9), value(&state, &pool, Side::Corp, &w, 9));
    }

    /// Kill Switch: "whenever an agenda is accessed or scored, Trace[3].
    /// If successful, do 1 core damage." The access is read once over the
    /// current's life — the steal that ends it — and the run not at all.
    #[test]
    fn kill_switch_is_a_trace_on_the_access_that_ends_it() {
        use crate::eval::identities::{currents_on_a_runner_turn, Pays};
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "kill_switch");
        state.runner.resources.credits = netrunner_core::rules::Credits(5);
        assert_eq!(currents_on_a_runner_turn(&state, &pool), (Pays::default(), Pays { runner_credits: -3, ..Pays::default() }));
        state.runner.resources.credits = netrunner_core::rules::Credits(2);
        assert_eq!(currents_on_a_runner_turn(&state, &pool).1, Pays { damage: 1, core_damage: 1, ..Pays::default() });
        let w = guide();
        assert!((value(&state, &pool, Side::Corp, &w, 9) - w.core_damage_weight).abs() < 1e-9);
    }

    /// Kill Switch's "or scored": a trace for each agenda the Corp has
    /// installed, no more than one a turn of the current's life, and
    /// none for an installed card that is not an agenda.
    #[test]
    fn kill_switch_is_a_trace_on_each_score_to_come() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        corp_current(&mut state, "kill_switch");
        state.runner.resources.credits = netrunner_core::rules::Credits(2);
        let access = value(&state, &pool, Side::Corp, &w, 9);
        let agenda = |handle: u32| InstalledCard { card: id("priority_requisition"), install_id: InstallId(handle), server: ServerId::Remote(1), slot: InstallSlot::Root, ..Default::default() };
        state.corp.installed = vec![agenda(30)];
        assert!((value(&state, &pool, Side::Corp, &w, 9) - access - w.core_damage_weight).abs() < 1e-9, "one installed agenda, one score's trace");
        state.corp.installed = (30..36).map(agenda).collect();
        let most = value(&state, &pool, Side::Corp, &w, 9) - access;
        assert!((most - f64::from(CURRENT_LIFE) * w.core_damage_weight).abs() < 1e-9, "a score a turn at most: {most}");
        state.corp.installed = vec![InstalledCard { card: id("hedge_fund"), ..agenda(30) }];
        assert!((value(&state, &pool, Side::Corp, &w, 9) - access).abs() < 1e-9, "a card that is not an agenda is not a score");
    }

    /// A lockdown's run reading leaves a current to this module, so
    /// Manhunt is not read twice.
    #[test]
    fn a_current_is_not_read_as_a_lockdown() {
        let pool = pool();
        let mut state = GameState::new(0);
        corp_current(&mut state, "manhunt");
        assert_eq!(crate::eval::identities::lockdowns_on_the_next_run(&state, &pool), crate::eval::identities::Pays::default());
    }

    /// Death and Taxes: "whenever the Runner installs a card … you may gain
    /// 1[credit]" — a credit for each install the Runner holds and for its
    /// draws' share of installs. Housekeeping: "the first time each turn
    /// the Runner installs a card, they trash 1 card from the grip" — a
    /// card on each turn the Runner installs, no more than once a turn.
    #[test]
    fn a_runner_install_is_heard_as_often_as_the_runner_installs() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.runner.grip = vec![id("daily_casts"), id("corroder"), id("sure_gamble")];
        state.runner.stack = vec![id("sure_gamble"), id("corroder")];
        let installs = 2.0 + 0.5 * f64::from(CURRENT_LIFE);
        assert!((runner_installs(&state, &pool, f64::from(CURRENT_LIFE)) - installs).abs() < 1e-9);

        corp_current(&mut state, "death_and_taxes");
        let worth = value(&state, &pool, Side::Corp, &w, 9);
        assert!((worth - installs * w.future_credit_weight).abs() < 1e-9, "{worth}");

        corp_current(&mut state, "housekeeping");
        let tidy = value(&state, &pool, Side::Runner, &w, 9);
        assert!((tidy + f64::from(CURRENT_LIFE) * w.click_weight).abs() < 1e-9, "a card a turn, four turns: {tidy}");
        assert!((value(&state, &pool, Side::Corp, &w, 9) + tidy).abs() < 1e-9, "and the Corp reads the same cards");
        state.runner.grip.clear();
        state.runner.stack.clear();
        assert_eq!(value(&state, &pool, Side::Runner, &w, 9), 0.0, "nothing to install, nothing heard");
    }

    /// Corporate Scandal: "the Corp is considered to have 1 additional bad
    /// publicity" — a credit to the Runner for each run, a run a turn.
    #[test]
    fn a_considered_bad_publicity_is_a_credit_a_run() {
        let pool = pool();
        let mut state = GameState::new(0);
        runner_current(&mut state, "corporate_scandal");
        assert_eq!(toll(&state, &pool, 9), Some(Toll { runner_credits: -f64::from(CURRENT_LIFE), ..Toll::default() }));
        let w = guide();
        assert!(value(&state, &pool, Side::Runner, &w, 9) > 0.0);
        assert!(value(&state, &pool, Side::Corp, &w, 9) < 0.0);
    }

    /// Itinerant Protesters: "the Corp gets −1 maximum hand size for each
    /// bad publicity they have" — nothing on a Corp with none, a point of
    /// hand size for each it has, read at the core damage's weight.
    #[test]
    fn the_corps_hand_size_is_read_as_the_runners_is() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        runner_current(&mut state, "itinerant_protesters");
        assert_eq!(toll(&state, &pool, 9), Some(Toll::default()));
        state.corp.bad_publicity = 2;
        assert_eq!(toll(&state, &pool, 9), Some(Toll { corp_hand_size: 2.0, ..Toll::default() }));
        assert!((value(&state, &pool, Side::Runner, &w, 9) - 2.0 * w.core_damage_weight).abs() < 1e-9);
        assert!((value(&state, &pool, Side::Corp, &w, 9) + 2.0 * w.core_damage_weight).abs() < 1e-9);
    }

    /// Traffic Jam and Hacktivist Meeting are read on the cards the Corp
    /// holds too, each asked as if it were installed: an agenda whose copy
    /// is scored needs one more advancement, an asset costs a card to rez,
    /// and an operation is neither.
    #[test]
    fn a_held_corp_card_is_asked_as_an_install_to_come() {
        use netrunner_core::rules::ScoredAgenda;
        let pool = pool();
        let mut state = GameState::new(0);
        runner_current(&mut state, "traffic_jam");
        state.corp.hq = vec![id("hostile_takeover"), id("hedge_fund")];
        assert_eq!(toll(&state, &pool, 9), Some(Toll::default()), "no copy scored");
        state.corp.scored_agendas = vec![ScoredAgenda { card: id("hostile_takeover"), install_id: InstallId(7), agenda_counters: 0, scored_on_turn: 0, installed_on_scoring_turn: false, advanced_on_scoring_turn: false, as_agenda: None }];
        assert_eq!(toll(&state, &pool, 9), Some(Toll { corp_credits: 1.0, corp_clicks: 1.0, ..Toll::default() }), "the Corp's own chair reads it: nothing is installed yet");

        let mut state = GameState::new(0);
        runner_current(&mut state, "hacktivist_meeting");
        state.corp.hq = vec![id("pad_campaign"), id("hedge_fund"), id("ice_wall")];
        assert_eq!(toll(&state, &pool, 9), Some(Toll { corp_cards: 1.0, ..Toll::default() }));
    }

    /// Rolling Brownout: "the first time the Runner plays an event each
    /// turn, gain 1[credit]" — a credit on each turn the Runner is expected
    /// to play one.
    #[test]
    fn a_runner_event_is_heard_as_often_as_the_runner_plays_one() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        corp_current(&mut state, "rolling_brownout");
        let quiet = value(&state, &pool, Side::Corp, &w, 9);
        state.runner.grip = vec![id("corroder")];
        state.runner.stack = vec![id("corroder")];
        assert!((value(&state, &pool, Side::Corp, &w, 9) - quiet).abs() < 1e-9, "no event to play, nothing heard");
        state.runner.grip = vec![id("sure_gamble"), id("sure_gamble")];
        let heard = value(&state, &pool, Side::Corp, &w, 9) - quiet;
        // Two events held: two turns of the first event, a credit each at
        // the rate of a credit to come, beside the toll's credit more on
        // each event's play cost.
        assert!((heard - 2.0 * w.future_credit_weight - 2.0 * w.opponent_credit_weight).abs() < 1e-9, "{heard}");
    }

    /// Another Day, Another Paycheck: "whenever you steal an agenda, force
    /// the Corp to Trace[0]. If unsuccessful, the Runner gains credits equal
    /// to the number of agenda points in both players' score areas" — read
    /// at the Corp's opening spend of nothing, on the steals to come.
    #[test]
    fn a_runner_current_is_heard_at_the_steals_to_come() {
        use crate::eval::identities::{runner_currents_on_a_steal, Pays};
        use netrunner_core::rules::AgendaPoints;
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        runner_current(&mut state, "another_day_another_paycheck");
        state.corp.resources.agenda_points = AgendaPoints(2);
        state.runner.resources.agenda_points = AgendaPoints(3);
        assert_eq!(runner_currents_on_a_steal(&state, &pool), Pays { runner_credits: 5, ..Pays::default() });
        let worth = value(&state, &pool, Side::Runner, &w, 9);
        assert!((worth - 5.0 * w.future_credit_weight * f64::from(CURRENT_LIFE) / RUNNER_TURNS_A_STEAL).abs() < 1e-9, "{worth}");
    }

    /// Cerebral Static and Employee Strike blank an identity: what it
    /// prints about a Runner turn's run and steal is taken from its owner
    /// while the current lasts, and a blanked identity is heard at no
    /// moment.
    #[test]
    fn a_blanked_identity_is_what_it_would_have_printed() {
        use crate::eval::identities::{identity_on_a_runner_turn, Pays};
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.runner.identity = Some(id("gabriel_santiago_consummate_professional"));
        assert_eq!(identity_on_a_runner_turn(&state, &pool, Side::Runner).0, Pays { runner_credits: 2, ..Pays::default() }, "his first successful run on HQ");
        corp_current(&mut state, "cerebral_static");
        assert_eq!(identity_on_a_runner_turn(&state, &pool, Side::Runner), (Pays::default(), Pays::default()), "blanked, he prints nothing");
        let worth = value(&state, &pool, Side::Corp, &w, 9);
        assert!((worth - 2.0 * w.opponent_credit_weight * f64::from(CURRENT_LIFE)).abs() < 1e-9, "{worth}");
        assert!(value(&state, &pool, Side::Runner, &w, 9) < 0.0);

        let mut state = GameState::new(0);
        state.corp.identity = Some(id("jinteki_personal_evolution"));
        assert_eq!(identity_on_a_runner_turn(&state, &pool, Side::Corp).1, Pays { damage: 1, ..Pays::default() }, "net damage on a steal");
        runner_current(&mut state, "employee_strike");
        assert!(value(&state, &pool, Side::Runner, &w, 9) > 0.0);
        assert!(value(&state, &pool, Side::Corp, &w, 9) < 0.0);
    }

    /// Defective Brainchips: "the first time each turn the Runner would
    /// suffer core damage, increase that damage by 1" — a point for each
    /// card the Corp has that does core damage, no more than one a turn.
    #[test]
    fn a_damage_the_current_adds_is_read_on_the_cards_that_do_it() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        corp_current(&mut state, "defective_brainchips");
        state.corp.hq = vec![id("hedge_fund")];
        assert_eq!(toll(&state, &pool, 9), Some(Toll::default()), "nothing that does core damage");
        state.corp.hq = vec![id("janus_1_0"), id("hedge_fund")];
        state.corp.installed = vec![InstalledCard { card: id("heimdall_1_0"), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, ..Default::default() }];
        assert_eq!(toll(&state, &pool, 9), Some(Toll { runner_core_damage: 2.0, ..Toll::default() }));
        assert!((value(&state, &pool, Side::Corp, &w, 9) - 2.0 * w.core_damage_weight).abs() < 1e-9);
        assert_eq!(toll(&state, &pool, 1).expect("priced").runner_core_damage, 1.0, "no more than the turns it lasts");
    }

    /// System Seizure: a boost that lasts the run is paid once, to the
    /// strongest piece an icebreaker meets on a server, so the pumps it
    /// saves are the rest — Corroder against Wall of Static (one pump) and
    /// Bastion (two) saves the one.
    #[test]
    fn a_boost_that_lasts_the_run_saves_the_pumps_after_the_strongest() {
        use netrunner_core::rules::InstalledRunnerCard;
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.runner.rig = vec![InstalledRunnerCard { card: id("corroder"), install_id: InstallId(50), base_strength: 2, ..Default::default() }];
        let ice = |n: u32, card: &str| InstalledCard { card: id(card), install_id: InstallId(n), server: ServerId::Remote(0), slot: InstallSlot::Ice, rezzed: true, ..Default::default() };
        state.corp.installed = vec![ice(1, "wall_of_static"), ice(2, "bastion")];
        assert_eq!(boosts_kept(&state, &pool), 0.0, "no current in play");
        runner_current(&mut state, "system_seizure");
        assert_eq!(boosts_kept(&state, &pool), 1.0);
        let worth = value(&state, &pool, Side::Runner, &w, 9);
        assert!((worth - f64::from(CURRENT_LIFE) * w.future_credit_weight).abs() < 1e-9, "{worth}");
        state.runner.rig = vec![InstalledRunnerCard { card: id("gordian_blade"), install_id: InstallId(50), base_strength: 2, ..Default::default() }];
        state.corp.installed = vec![ice(1, "tollbooth"), ice(2, "tollbooth")];
        assert_eq!(boosts_kept(&state, &pool), 0.0, "Gordian Blade's pump lasts the run already");
        state.runner.rig = vec![InstalledRunnerCard { card: id("corroder"), install_id: InstallId(50), base_strength: 2, ..Default::default() }];
        state.corp.installed = vec![ice(1, "wall_of_static")];
        assert_eq!(boosts_kept(&state, &pool), 0.0, "one piece, nothing kept for the next");
    }

    /// A blanked identity's prices and its own credits are what it would
    /// have given: Kate "Mac" McCaffrey's discount on a held program under
    /// Cerebral Static, NBN: Making News' 2[recurring-credit] under
    /// Employee Strike.
    #[test]
    fn a_blanked_identitys_prices_and_credits_are_taken_too() {
        let pool = pool();
        let w = guide();
        let mut state = GameState::new(0);
        state.runner.identity = Some(id("kate_mac_mccaffrey_digital_tinker"));
        state.runner.grip = vec![id("corroder")];
        corp_current(&mut state, "cerebral_static");
        let toll = toll(&state, &pool, 9).expect("priced");
        assert_eq!((toll.runner_credits, toll.runner_held_installs), (1.0, 1.0), "{toll:?}");

        let mut state = GameState::new(0);
        state.corp.identity = Some(id("nbn_making_news"));
        runner_current(&mut state, "employee_strike");
        let worth = value(&state, &pool, Side::Runner, &w, 9);
        assert!((worth - 2.0 * w.opponent_credit_weight * f64::from(CURRENT_LIFE)).abs() < 1e-9, "{worth}");
    }
}
