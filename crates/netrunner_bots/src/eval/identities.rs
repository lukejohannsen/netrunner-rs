//! The two identities, read at the moments a term prices ahead of time
//! (Phase 5 §34). An identity is never installed, trashed or played, so
//! what its text pays *now* lands in the state the planner's line
//! produces — Topan's install, Weyland Consortium: Built to Last's 2[credit]
//! on an advance, Synapse Global's click — once the sample carries it
//! (§33). What it pays at a moment the line does not reach is what this
//! module reads: a run is priced as a leaf at its initiation, so what the
//! identities print about the run's success, its breach, its accesses and
//! its end had no reader, on either chair, and every identity read as a
//! blank card at the one moment most of them are about.
//!
//! **The reading is the engine's, at a moment that has not happened.** A
//! trigger is read off the identity's DSL — never its name — as the
//! listener scan would hear it: its `when` against the server, "the first
//! time each turn" against the turn's log, its intervening "if" through
//! the engine's own `check_requirement`. The one difference is the moment
//! itself: the leaf stands at the run's initiation, so a condition about
//! the run that has not finished is answered for the run being priced
//! (`At`) — "the last run was on HQ or R&D" is this run's server, "a card
//! was accessed" is the breach's count, "breaching HQ" is the server the
//! run will breach, and "accessing an installed card" is the card the
//! access would find. Anything else is the table as it stands, which is
//! what the engine will read too (Dewi Subrotoputri's full memory, a "once
//! per turn" spent).
//!
//! **What is counted is what a click is weighed against**: credits and
//! cards to either side, accesses added to the breach, damage and tags to
//! the Runner. A choice is its chooser's best option; a selection's
//! `then` (Pravdivost Consulting's counter, Ryō "Phoenix" Ōno's discard)
//! and a flip are not read — the cheaper direction.
//!
//! **A steal and a tag are moments too** (Phase 5 §36). Jinteki: Personal
//! Evolution's net damage and Thule Subsea's core damage on a steal,
//! Poétrï Luxury Brands' install from HQ when one is stolen, and NBN:
//! Reality Plus's 2[credit] for the turn's first tag happen inside a run,
//! after the leaf that prices it. A "do 1 core damage unless they spend [click] and 2[credit]"
//! is its payer's cheaper side, and the side they can afford; a selection
//! whose `then` installs a Corp card is an install when its zone holds a
//! card the selection would offer (`eligible_positions`, the engine's own
//! question). Tāo Salonga's swap is read as nothing: what two pieces of
//! ICE are worth in each other's places is a reading of where each one
//! stands against the rig, which no term makes off a run.
//!
//! **A hosted counter is worth what spending it buys** (Phase 5 §37).
//! AU Co.'s "remove 2 hosted power counters to look at the top 3 cards of
//! R&D", Epiphany Analytica's "[click], hosted power counter: … you may
//! install 1 of those cards" and the scored agendas whose counters search
//! or install (Off the Books, Project Ingatan) or advance (Sericulture
//! Expansion) are read off the use that spends them — the same reading a
//! trigger's pays are, at the evaluator's own rates — and a held counter is
//! worth half of it (`COUNTER_USE_SHARE`). Issuaq Adaptics' counters are
//! not spent: they are points, which the evaluator reads through the
//! engine's `continuous::points_to_win`, and what a score places on the
//! identity is read here (`counters_on_score`). Haas-Bioroid: Precision
//! Design's "+1 maximum hand size" needed no reader: the discard it spares
//! is the engine's, asked of `continuous::hand_size` at the turn's end, a
//! step of the planned line since §35. Kate "Mac" McCaffrey's discount is
//! the engine's price of a held card (`runner::held_price`).

use super::*;
use netrunner_core::dsl::{CardId, ContinuousKind, Cost, DamageType, EffectRequirement, EventFilter, Subject, TriggeredEffect};
use netrunner_core::rules::turn_log::ServerClass;
use netrunner_core::rules::{amount_on_table, check_requirement, eligible_positions, identity_has_abilities, InstallId, ResolutionContext, ServerId};

/// What the identities' text pays at a moment, to each side.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Pays {
    pub runner_credits: i32,
    pub runner_cards: i32,
    /// Clicks the Runner spends (Thule Subsea's "unless they spend [click]
    /// and 2[credit]").
    pub runner_clicks: i32,
    pub corp_credits: i32,
    pub corp_cards: i32,
    /// Cards the Corp's text installs (Poétrï's "you may install 1
    /// non-agenda card from HQ", Synapse Global's "install 1 card from HQ,
    /// ignoring all costs").
    pub corp_installs: i32,
    /// Advancement counters the Corp's text places on a card of its choice
    /// (Sericulture Expansion's "place 2 advancement counters on 1
    /// installed card").
    pub corp_advancements: u32,
    /// Cards the breach accesses beyond the ones the run already makes
    /// (Mercury Chrome's "access 1 additional card").
    pub accesses: u32,
    /// Damage and tags the Runner takes (BANGUN's "do 2 meat damage and
    /// give the Runner 1 tag").
    pub damage: u32,
    /// Of `damage`, the points that are core damage: each discards a card
    /// as the rest do and lowers the hand size for good besides.
    pub core_damage: u32,
    pub tags: u32,
}

impl Pays {
    fn add(self, other: Pays) -> Pays {
        Pays {
            runner_credits: self.runner_credits + other.runner_credits,
            runner_cards: self.runner_cards + other.runner_cards,
            runner_clicks: self.runner_clicks + other.runner_clicks,
            corp_credits: self.corp_credits + other.corp_credits,
            corp_cards: self.corp_cards + other.corp_cards,
            corp_installs: self.corp_installs + other.corp_installs,
            corp_advancements: self.corp_advancements + other.corp_advancements,
            accesses: self.accesses + other.accesses,
            damage: self.damage + other.damage,
            core_damage: self.core_damage + other.core_damage,
            tags: self.tags + other.tags,
        }
    }

    /// How a chooser compares two options of a choice, in credits: a
    /// credit, a card, a click, an access, an install and a point of
    /// damage about one each, for the side they help, as `Tally::worth`
    /// compares a play's — and a tag and a point of core damage what the
    /// evaluator prices them at over a credit, so a payer who can spend a
    /// click and 2[credit] to keep their hand size does (Thule Subsea).
    fn worth(self, side: Side) -> f64 {
        let tag = TAG_WEIGHT / OWN_CREDIT_WEIGHT;
        let core = CORE_DAMAGE_WEIGHT / OWN_CREDIT_WEIGHT;
        let runner = f64::from(self.runner_credits + self.runner_cards + self.runner_clicks) + f64::from(self.accesses)
            - f64::from(self.damage)
            - f64::from(self.tags) * tag
            - f64::from(self.core_damage) * core;
        let corp = f64::from(self.corp_credits + self.corp_cards + self.corp_installs) + f64::from(self.corp_advancements);
        match side {
            Side::Runner => runner - corp,
            Side::Corp => corp - runner,
        }
    }

    /// What these pays are worth to the Runner at `w`'s rates, its damage
    /// aside — the caller counts that toward the flatline it can be, with
    /// a trap's. A card and a click at the click's rate, the Corp's
    /// credits, cards and installs at the rate the Runner reads the
    /// Corp's credits, a tag and a point of core damage at their weights.
    pub fn to_runner(self, w: &Weights) -> f64 {
        f64::from(self.runner_credits) * w.own_credit_weight + f64::from(self.runner_cards + self.runner_clicks) * w.click_weight
            - f64::from(self.corp_credits + self.corp_cards + self.corp_installs) * w.opponent_credit_weight
            - f64::from(self.tags) * w.tag_weight
            - f64::from(self.core_damage) * w.core_damage_weight
    }
}

impl Pays {
    /// What these pays are worth to the Corp at `w`'s rates, as a
    /// lockdown's are read (`corp::lockdown_tax`, §58): the Runner's
    /// credits at the rate the Corp reads them, a point of damage at the
    /// rate the Runner fears a trap's, a point of core damage at its
    /// weight, and a tag at what the Runner pays to be rid of it, a click
    /// and 2[credit] (CR 5.2.7g, the basic action).
    pub fn to_corp(self, w: &Weights) -> f64 {
        let tag = w.click_weight + 2.0 * w.opponent_credit_weight;
        -f64::from(self.runner_credits) * w.opponent_credit_weight
            + f64::from(self.corp_credits) * w.own_credit_weight
            + f64::from(self.damage - self.core_damage) * w.known_trap_damage_weight
            + f64::from(self.core_damage) * w.core_damage_weight
            + f64::from(self.tags) * tag
    }
}

/// The moment a reading is asked about: the server the run breaches, the
/// cards its breach accesses, and the card being accessed if the moment
/// is one access.
struct At {
    server: ServerId,
    accesses: u32,
    accessing: Option<Accessing>,
    /// What the Runner will have to pay a cost the moment offers it — the
    /// run's credits after its breaks, at a leaf.
    runner_credits: u32,
    /// Whose card the moment is about, where a reading knows it (a Runner
    /// install, for Death and Taxes' "whenever the Runner installs a
    /// card"). `None` everywhere else, and a `when` that asks is not met.
    whose: Option<Side>,
    /// The type of the card the moment is about, where a reading knows it
    /// (an event the Runner plays, for Rolling Brownout's "the first time
    /// the Runner plays an event each turn"). An agenda being accessed is
    /// `accessing`'s to say.
    card_type: Option<CardType>,
}

#[derive(Clone, Copy)]
struct Accessing {
    agenda: bool,
    installed: bool,
    rezzed: bool,
}

/// What both identities print about `run` succeeding, as the leaf prices
/// it: the breach first (what it adds to the accesses), then the success
/// and the run's end, read with the breach's whole count — Zahya
/// Sadeghi's "gain 1[credit] for each time you accessed a card during
/// that run" is paid on accesses Mercury Chrome or Docklands Pass added.
/// The breach is of the server the run will approach (`redirect_on_
/// approach`), as `access_prospect` reads it.
pub(super) fn run_success(state: &GameState, registry: &CardRegistry, run: &RunState) -> Pays {
    let server = run.redirect_on_approach.unwrap_or(run.server);
    let promised = rider_accesses(run, server) + rig_breach_accesses(state, registry, server);
    let credits = state.runner.resources.credits.0;
    let breach = heard(state, registry, &[Trigger::OnBreach], &At { server, accesses: breach_accesses(state, run, server, promised), accessing: None, runner_credits: credits, whose: None, card_type: None });
    let accesses = breach_accesses(state, run, server, promised + breach.accesses);
    let after = heard(state, registry, &[Trigger::OnSuccessfulRun, Trigger::OnRunEnded], &At { server, accesses, accessing: None, runner_credits: credits, whose: None, card_type: None });
    // The breach's own added accesses are the reading's; what its triggers
    // pay besides is counted with the rest.
    breach.add(after)
}

/// What the Corp's lockdowns in play take from the Runner's next run
/// (Phase 5 §58): what they print about a run beginning and succeeding,
/// read for a run on HQ and for one on R&D — the servers a Runner's run
/// is most often on — and the cheaper of the two for the Corp, since the
/// run is the Runner's to aim. A run a turn, the rate every reading of a
/// run's trigger is taken at (`about_every_run`). SYNC Rerouting's "give
/// the Runner 1 tag unless they pay 4[credit]" is the Runner's cheaper
/// side, as any "unless" is (`paid`).
///
/// **Why.** A lockdown pays on the Runner's turn, past the end of the
/// turn the Corp's line plans, so it was priced as a click spent for
/// nothing and the planner never played SYNC Rerouting or Argus
/// Crackdown on a pass of the full pool, where random seats did.
///
/// A current in the play area is not read here: it lasts for turns, not
/// for one run, and `currents_on_a_runner_turn` reads it over its life
/// (stage 2 of the currents).
pub(super) fn lockdowns_on_the_next_run(state: &GameState, registry: &CardRegistry) -> Pays {
    on_the_next_run(state, registry, false)
}

/// What the Corp's currents in play print about one turn of the Runner's
/// (stage 2 of the currents): the Runner's run that turn, read as
/// `lockdowns_on_the_next_run` reads a lockdown's — on HQ and on R&D, the
/// cheaper of the two for the Corp — and an agenda accessed.
///
/// **Why.** Manhunt's "the first time the Runner makes a successful run
/// each turn, Trace[2]" was heard by the lockdown reading and priced at
/// nothing, because nothing priced a trace; read as a lockdown it would
/// have been one run's worth for a card that lasts four turns. Kill
/// Switch's "whenever an agenda is accessed, Trace[3]" listens to an
/// access, which no standing reading asked about at all.
///
/// The access is returned apart, because how often it comes is not a
/// turn's question: a Corp current lasts until the Runner steals an
/// agenda, so the access that ends it is an agenda access, and the caller
/// reads one over the current's life. `state` should be a turn that has
/// not begun, as `currents::toll` asks its prices, so "the first time each
/// turn" does not read as spent from the Runner's first run to its turn's
/// end.
pub(super) fn currents_on_a_runner_turn(state: &GameState, registry: &CardRegistry) -> (Pays, Pays) {
    if !state.corp.play_area.iter().any(|played| is_current(registry, &played.card)) {
        return (Pays::default(), Pays::default());
    }
    let run = on_the_next_run(state, registry, true);
    let at = At {
        server: ServerId::RnD,
        accesses: 1,
        accessing: Some(Accessing { agenda: true, installed: false, rezzed: false }),
        runner_credits: state.runner.resources.credits.0,
        whose: None,
        card_type: None,
    };
    let currents = corp_currents(state, registry);
    let access = heard_from(state, registry, currents, &[Trigger::OnAccessed], &at);
    (run, access)
}

/// What the Corp's currents in play print about one install of the
/// Runner's: the triggers heard the first time each turn apart from the
/// ones heard at every install, since how many of each a turn holds is
/// the caller's to read (`currents::triggered`). Death and Taxes' "whenever
/// the Runner installs a card … you may gain 1[credit]" and Housekeeping's
/// "the first time each turn the Runner installs a card, they trash 1 card
/// from the grip".
pub(super) fn currents_on_a_runner_install(state: &GameState, registry: &CardRegistry) -> (Pays, Pays) {
    let at = At { server: ServerId::Hq, accesses: 0, accessing: None, runner_credits: state.runner.resources.credits.0, whose: Some(Side::Runner), card_type: None };
    let currents = || corp_currents(state, registry);
    let first = heard_where(state, registry, currents(), &[Trigger::OnInstall], &at, &|trigger| trigger.first_each_turn);
    let each = heard_where(state, registry, currents(), &[Trigger::OnInstall], &at, &|trigger| !trigger.first_each_turn);
    (first, each)
}

/// What the Corp's currents in play print about one agenda the Corp
/// scores: Kill Switch's "whenever an agenda is accessed or scored,
/// Trace[3]", heard by the score half (`Trigger::OnAgendaScored`). How
/// many scores the current lasts for is the caller's to read
/// (`currents::triggered`).
pub(super) fn currents_on_a_corp_score(state: &GameState, registry: &CardRegistry) -> Pays {
    let at = At { server: ServerId::Hq, accesses: 0, accessing: None, runner_credits: state.runner.resources.credits.0, whose: Some(Side::Corp), card_type: None };
    let currents = corp_currents(state, registry);
    heard_from(state, registry, currents, &[Trigger::OnAgendaScored], &at)
}

/// What the Corp's currents in play print about one event the Runner
/// plays, the triggers heard the first time each turn apart from the ones
/// heard at every event (`currents_on_a_runner_install`'s split): Rolling
/// Brownout's "the first time the Runner plays an event each turn, gain
/// 1[credit]".
pub(super) fn currents_on_a_runner_event(state: &GameState, registry: &CardRegistry) -> (Pays, Pays) {
    let at = At { server: ServerId::Hq, accesses: 0, accessing: None, runner_credits: state.runner.resources.credits.0, whose: Some(Side::Runner), card_type: Some(CardType::Event) };
    let currents = || corp_currents(state, registry);
    let first = heard_where(state, registry, currents(), &[Trigger::OnCardPlayed], &at, &|trigger| trigger.first_each_turn);
    let each = heard_where(state, registry, currents(), &[Trigger::OnCardPlayed], &at, &|trigger| !trigger.first_each_turn);
    (first, each)
}

/// What the Runner's currents in play print about one agenda the Runner
/// steals: Another Day, Another Paycheck's "whenever you steal an agenda,
/// force the Corp to Trace[0]", whose failure pays the Runner the points
/// in both score areas. How many steals the current lasts for is the
/// caller's (`currents::triggered`); the steal a run is priced for hears it
/// through `on_steal`, as every current is heard at its moment.
pub(super) fn runner_currents_on_a_steal(state: &GameState, registry: &CardRegistry) -> Pays {
    let at = At { server: ServerId::Hq, accesses: 1, accessing: None, runner_credits: state.runner.resources.credits.0, whose: Some(Side::Runner), card_type: Some(CardType::Agenda) };
    let currents = runner_currents(state).filter(|(id, _)| is_current(registry, id));
    heard_from(state, registry, currents, &[Trigger::OnAgendaStolen], &at)
}

/// What `side`'s identity prints about one turn of the Runner's, if it has
/// its abilities: a run, on HQ or on R&D — whichever the Runner would
/// rather make with the identity speaking, since the run is the Runner's
/// to aim — read at its start, breach, success and end, as `run_success`
/// reads it at a leaf; and one steal. What a current that blanks the
/// identity takes from its owner a turn (`currents::blanked`): Gabriel
/// Santiago's 2[credit] on his first successful run on HQ under Cerebral
/// Static, Jinteki: Personal Evolution's net damage on a steal under
/// Employee Strike. What an identity prints about anything else — an
/// install's price, a turn's start, the Corp's own actions — is not read,
/// the cheaper direction.
pub(super) fn identity_on_a_runner_turn(state: &GameState, registry: &CardRegistry, side: Side) -> (Pays, Pays) {
    if !identity_has_abilities(state, registry, side) {
        return (Pays::default(), Pays::default());
    }
    let identity = || match side {
        Side::Corp => state.corp.identity.as_ref(),
        Side::Runner => state.runner.identity.as_ref(),
    }
    .map(|id| (id, None))
    .into_iter();
    let credits = state.runner.resources.credits.0;
    let run = [ServerId::Hq, ServerId::RnD]
        .into_iter()
        .map(|server| {
            let at = At { server, accesses: 1, accessing: None, runner_credits: credits, whose: None, card_type: None };
            heard_from(state, registry, identity(), &[Trigger::OnRunStart, Trigger::OnBreach, Trigger::OnSuccessfulRun, Trigger::OnRunEnded], &at)
        })
        .max_by(|a, b| a.worth(Side::Runner).total_cmp(&b.worth(Side::Runner)))
        .unwrap_or_default();
    let at = At { server: ServerId::Hq, accesses: 1, accessing: None, runner_credits: credits, whose: Some(Side::Runner), card_type: Some(CardType::Agenda) };
    let steal = heard_from(state, registry, identity(), &[Trigger::OnAgendaStolen], &at);
    (run, steal)
}

/// The Corp's currents in play, each with its copy's handle, and the text
/// a copy gained beside it under the same handle — Media Blitz's "gains
/// the text of that agenda", heard as the current, as the engine hears it
/// (`PlayedOperation::text_of`).
fn corp_currents<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = (&'a CardId, Option<InstallId>)> + 'a {
    state
        .corp
        .play_area
        .iter()
        .filter(move |played| is_current(registry, &played.card))
        .flat_map(|played| std::iter::once(&played.card).chain(played.text_of.iter()).map(move |card| (card, Some(played.handle))))
}

fn is_current(registry: &CardRegistry, id: &CardId) -> bool {
    registry.get(id).is_some_and(|def| def.subtypes.contains(&netrunner_core::dsl::CardSubtype::Current))
}

/// The run reading of the Corp's play area: its lockdowns, or its
/// currents.
fn on_the_next_run(state: &GameState, registry: &CardRegistry, currents: bool) -> Pays {
    if state.corp.play_area.is_empty() {
        return Pays::default();
    }
    let credits = state.runner.resources.credits.0;
    [ServerId::Hq, ServerId::RnD]
        .into_iter()
        .map(|server| {
            let at = At { server, accesses: 1, accessing: None, runner_credits: credits, whose: None, card_type: None };
            let triggers = [Trigger::OnRunStart, Trigger::OnSuccessfulRun];
            if currents {
                heard_from(state, registry, corp_currents(state, registry), &triggers, &at)
            } else {
                heard_from(state, registry, lockdowns(state).filter(|(id, _)| !is_current(registry, id)), &triggers, &at)
            }
        })
        .min_by(|a, b| a.worth(Side::Corp).total_cmp(&b.worth(Side::Corp)))
        .unwrap_or_default()
}

/// The chance a successful run on `server` loses its breach to what the
/// lockdowns in play print about it (Phase 5 §61): Hyoubu Precog
/// Manifold's "whenever the Runner makes a successful run on the chosen
/// server, play a Psi Game" whose differing bids end the run. Each bid is
/// 0, 1 or 2 credits (CR 10.14.6b), and a bid neither side can read is
/// one of the three at a third each, so two bids differ six times in
/// nine (`psi_differ`); two such games deny a breach unless both
/// match.
///
/// **Why.** §58 heard Hyoubu's psi game and priced nothing for it,
/// because what it takes from the Runner is a breach the run has already
/// earned, which `Pays` has no word for; the planner never played it.
pub(super) fn breach_denied(state: &GameState, registry: &CardRegistry, server: ServerId) -> f64 {
    let mut kept = 1.0;
    for (id, handle) in lockdowns(state) {
        let Some(def) = registry.get(id) else { continue };
        for trigger in def.triggers.iter().filter(|trigger| trigger.trigger == Trigger::OnSuccessfulRun && trigger.subject != Some(Subject::This)) {
            let at = At { server, accesses: 1, accessing: None, runner_credits: state.runner.resources.credits.0, whose: None, card_type: None };
            if admits(state, trigger, &at, id, handle) {
                kept *= trigger.effects.iter().map(|effect| 1.0 - denies(state, registry, effect)).product::<f64>();
            }
        }
    }
    1.0 - kept
}

/// The chance two psi bids differ: each bid is one of 0, 1 or 2 credits
/// (CR 10.14.6b), no more than the engine's limit on what that player may
/// secretly spend (`continuous::bid_limit`, Government Investigations'
/// "players cannot spend 2[credit]"), and a bid neither side can read is
/// any of its choices alike — so two bids of 0 to 2 differ six times in
/// nine and two of 0 to 1 twice in four (Phase 5 §89). What a player
/// holds is not read: a broke Corp still bids, the cheaper direction.
pub(super) fn psi_differ(state: &GameState, registry: &CardRegistry) -> f64 {
    let most = |side: Side| f64::from(netrunner_core::rules::continuous::bid_limit(state, registry, side).unwrap_or(2).min(2));
    let (corp, runner) = (most(Side::Corp), most(Side::Runner));
    1.0 - (corp.min(runner) + 1.0) / ((corp + 1.0) * (runner + 1.0))
}

/// The chance `effect` ends the run it resolves in: a psi game whose
/// differing bids end it, at `psi_differ`.
fn denies(state: &GameState, registry: &CardRegistry, effect: &Effect) -> f64 {
    let ends = |effect: &Effect| matches!(effect, Effect::EndTheRun) || matches!(effect, Effect::Sequence(effects) if effects.iter().any(|e| matches!(e, Effect::EndTheRun)));
    match effect {
        Effect::PsiGame { on_differ, guess: None, .. } if ends(on_differ) => psi_differ(state, registry),
        Effect::Sequence(effects) => 1.0 - effects.iter().map(|effect| 1.0 - denies(state, registry, effect)).product::<f64>(),
        _ => 0.0,
    }
}

/// What the Corp's cards on a server do to one run the Runner makes on
/// it, at the evaluator's rates: what it pays each side, and the chance
/// the run ends before its breach (Phase 5 §89).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct RunRead {
    /// Worth to the Runner, at `Pays::to_runner` and a point of damage at
    /// a trap's rate.
    pub runner: f64,
    /// Worth to the Corp, at `Pays::to_corp`.
    pub corp: f64,
    /// The chance the run is ended.
    pub ends: f64,
}

impl RunRead {
    fn and(self, other: RunRead) -> RunRead {
        RunRead { runner: self.runner + other.runner, corp: self.corp + other.corp, ends: 1.0 - (1.0 - self.ends) * (1.0 - other.ends) }
    }

    fn mix(self, chance: f64, other: RunRead) -> RunRead {
        RunRead {
            runner: self.runner * chance + other.runner * (1.0 - chance),
            corp: self.corp * chance + other.corp * (1.0 - chance),
            ends: self.ends * chance + other.ends * (1.0 - chance),
        }
    }

    /// What the run is worth to `side`: its pays, and the breach it loses
    /// at the server's stakes (`read::server_stakes`, at
    /// `run_stakes_weight`, as a lockdown that denies one is read).
    pub fn worth(self, side: Side, stakes: f64, w: &Weights) -> f64 {
        let lost = self.ends * stakes * w.run_stakes_weight;
        match side {
            Side::Runner => self.runner - lost,
            Side::Corp => self.corp + lost,
        }
    }
}

/// What the Corp's cards print about one run on `server`, read inside the
/// run as no other reading is (Phase 5 §89): the cards in the server's
/// root that are rezzed, or that the Corp could rez during the Runner's
/// turn — it may and it can afford the printed price — at the run's
/// start, its approach to the server, its passing the last ice and its
/// success; and the subroutines of each rezzed piece of ice protecting it
/// that no card of the rig breaks, which resolve; and what the identities
/// print about the run's start, its approach and its success. A psi game is its
/// chance (`psi_differ`), a trace its payer's cheaper side as `paid`
/// reads one, and the Runner spends first where the engine says it must
/// (`continuous::runner_spends_first`, Surveillance Sweep), so the Corp
/// answers the Runner's spend with all it has.
///
/// **Why.** Interdiction's "the Corp cannot rez non-ice cards during the
/// Runner's turn", Surveillance Sweep's "the Runner must spend credits
/// first for each trace attempt during a run" and Government
/// Investigations' limit on a secret spend are about what happens inside
/// a run, which no reading had a word for: the planner prices a run as a
/// leaf at its start, and a run's own encounters are one ply each, so the
/// three were worth nothing to the bot that holds them and were never
/// played (§87, §88). This reading is asked by the currents only, as the
/// difference they make (`currents::triggered`); a run's own price is
/// unchanged.
///
/// `state` is read as the Runner's turn with a run on `server` under way,
/// so a "while" about either holds as it will. A paid ability (Marcus
/// Batty's) and an access's moments are not read, the cheaper direction.
pub(super) fn corp_cards_on_a_run(state: &GameState, registry: &CardRegistry, server: ServerId, w: &Weights) -> RunRead {
    use netrunner_core::dsl::Prohibition;
    use netrunner_core::rules::{continuous, GamePhase, InstallSlot, RunState};
    let state = &GameState { phase: GamePhase::Action(Side::Runner), active_run: Some(RunState { server, ..Default::default() }), ..state.clone() };
    let credits = state.runner.resources.credits.0;
    let at = At { server, accesses: 1, accessing: None, runner_credits: credits, whose: None, card_type: None };
    let iced = state.corp.installed.iter().any(|card| card.server == server && card.slot == InstallSlot::Ice);
    let mut read = RunRead::default();
    for installed in state.corp.installed.iter().filter(|card| card.server == server) {
        let Some(def) = registry.get(&installed.card) else { continue };
        let ctx = ResolutionContext::for_card(Some(&installed.card));
        if installed.slot == InstallSlot::Ice {
            // A rezzed piece the rig cannot break resolves its subroutines.
            if !installed.rezzed {
                continue;
            }
            let Some(piece) = super::read::as_first_met(installed, def) else { continue };
            if state.runner.rig.iter().any(|card| super::read::break_cost(state, card, &piece, registry, 0).is_some()) {
                continue;
            }
            for subroutine in &def.subroutines {
                read = read.and(outcome(state, registry, &ctx, &subroutine.effect, &at, w));
            }
            continue;
        }
        if !installed.rezzed {
            let rezzable = def.card_type != CardType::Agenda
                && !continuous::cannot_install(state, registry, Prohibition::Rez, installed.install_id)
                && i64::from(def.cost) + i64::from(continuous::rez_cost_delta(state, registry, installed.install_id)) <= i64::from(state.corp.resources.credits.0);
            if !rezzable {
                continue;
            }
        }
        // The run's own moments, and an access of the card itself: a
        // successful run on the server accesses every card in its root
        // (Intake's "when the Runner accesses this upgrade").
        let moments = [Trigger::OnRunStart, Trigger::OnApproachServer, Trigger::OnIcePassed, Trigger::OnSuccessfulRun, Trigger::OnAccessed];
        for trigger in def.triggers.iter().filter(|trigger| moments.contains(&trigger.trigger)) {
            // "This server" is the server the card is in; any other `when`
            // is about the run's server and the ice protecting it.
            if trigger.trigger == Trigger::OnAccessed && (trigger.subject != Some(Subject::This) || installed.slot != InstallSlot::Root) {
                continue;
            }
            let admitted = trigger.subject == Some(Subject::This) || trigger.when.as_ref().is_none_or(|when| on_a_run(state, when, &at, iced, &installed.card, Some(installed.install_id)));
            if !admitted || (trigger.first_each_turn && spent(state, trigger)) {
                continue;
            }
            if let Some(requirement) = &trigger.requirement
                && !met(state, registry, def.side, &ctx, requirement, &at)
            {
                continue;
            }
            for effect in &trigger.effects {
                read = read.and(outcome(state, registry, &ctx, effect, &at, w));
            }
        }
    }
    // What the identities print about the run. A lockdown is left out: it
    // lasts one turn, not a current's life, and `corp::breach_denial`
    // already reads Hyoubu Precog Manifold's psi game at the live
    // `psi_differ` (found in review); a current is the caller's.
    for (id, handle) in identities(state, registry) {
        let Some(def) = registry.get(id) else { continue };
        let ctx = ResolutionContext::for_card(Some(id));
        let moments = [Trigger::OnRunStart, Trigger::OnApproachServer, Trigger::OnSuccessfulRun];
        for trigger in def.triggers.iter().filter(|trigger| moments.contains(&trigger.trigger) && trigger.subject != Some(Subject::This)) {
            if !trigger.when.as_ref().is_none_or(|when| on_a_run(state, when, &at, iced, id, handle)) || (trigger.first_each_turn && spent(state, trigger)) {
                continue;
            }
            if let Some(requirement) = &trigger.requirement
                && !met(state, registry, def.side, &ctx, requirement, &at)
            {
                continue;
            }
            for effect in &trigger.effects {
                read = read.and(outcome(state, registry, &ctx, effect, &at, w));
            }
        }
    }
    read
}

/// `admits_filter` for a moment inside a run on `at.server`: the ice
/// protecting it is met when there is any (Caprice Nisei's "passes all of
/// the ice protecting this server").
fn on_a_run(state: &GameState, when: &EventFilter, at: &At, iced: bool, card: &CardId, handle: Option<InstallId>) -> bool {
    match when {
        EventFilter::Ice(_) | EventFilter::ProtectingThisServer | EventFilter::InOrProtectingThisServer | EventFilter::ProtectedByIce => iced,
        EventFilter::All(parts) => parts.iter().all(|part| on_a_run(state, part, at, iced, card, handle)),
        other => admits_filter(state, other, at, card, handle),
    }
}

/// What one effect of a Corp card does inside a run: an end of the run, a
/// psi game at its chance, a trace at its payer's cheaper side, and
/// anything else what `paid` reads it to pay.
fn outcome(state: &GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>, effect: &Effect, at: &At, w: &Weights) -> RunRead {
    match effect {
        Effect::EndTheRun => RunRead { ends: 1.0, ..RunRead::default() },
        Effect::Sequence(effects) => effects.iter().fold(RunRead::default(), |read, effect| read.and(outcome(state, registry, ctx, effect, at, w))),
        Effect::PsiGame { on_match, on_differ, guess: None } => {
            outcome(state, registry, ctx, on_differ, at, w).mix(psi_differ(state, registry), outcome(state, registry, ctx, on_match, at, w))
        }
        // As `paid` reads a trace, with the Corp's whole pool added to the
        // base when the Runner must spend first: the Corp answers a spend
        // it has seen.
        Effect::Trace { base: Amount::Fixed(base), on_success, on_failure } => {
            let failed = on_failure.as_deref().map(|effect| outcome(state, registry, ctx, effect, at, w)).unwrap_or_default();
            let raised = if netrunner_core::rules::continuous::runner_spends_first(state, registry) { state.corp.resources.credits.0 } else { 0 };
            let short = (base + raised).saturating_sub(netrunner_core::rules::continuous::trace_link(state, registry));
            if short == 0 {
                return failed;
            }
            let succeeded = outcome(state, registry, ctx, on_success, at, w);
            if short > at.runner_credits {
                return succeeded;
            }
            let stakes = super::read::server_stakes(state, at.server, registry);
            let beaten = RunRead { runner: failed.runner - f64::from(short) * w.own_credit_weight, corp: failed.corp + f64::from(short) * w.opponent_credit_weight, ends: failed.ends };
            if beaten.worth(Side::Runner, stakes, w) >= succeeded.worth(Side::Runner, stakes, w) { beaten } else { succeeded }
        }
        other => {
            let pays = paid(state, registry, Side::Corp, ctx, other, at);
            RunRead { runner: pays.to_runner(w) - f64::from(pays.damage - pays.core_damage) * w.known_trap_damage_weight, corp: pays.to_corp(w), ends: 0.0 }
        }
    }
}

/// What both identities print about the Runner accessing `installed` in
/// `server`'s root: BANGUN's "whenever the Runner accesses a faceup
/// installed agenda, do 2 meat damage and give the Runner 1 tag".
pub(super) fn on_access(state: &GameState, registry: &CardRegistry, server: ServerId, def: &CardDefinition, installed: &InstalledCard) -> Pays {
    let accessing = Accessing { agenda: def.card_type == CardType::Agenda, installed: true, rezzed: installed.rezzed };
    heard(state, registry, &[Trigger::OnAccessed], &At { server, accesses: 1, accessing: Some(accessing), runner_credits: state.runner.resources.credits.0, whose: None, card_type: None })
}

/// What both identities print about the Runner trashing a card it is
/// accessing in `server`: René "Loup" Arcemont's "the first time each turn
/// you trash a card you are accessing, gain 1[credit] and draw 1 card".
pub(super) fn on_trash_while_accessing(state: &GameState, registry: &CardRegistry, server: ServerId) -> Pays {
    heard(state, registry, &[Trigger::OnTrashedFromAccess], &At { server, accesses: 1, accessing: None, runner_credits: state.runner.resources.credits.0, whose: None, card_type: None })
}

/// What both identities print about the Runner stealing an agenda in
/// `server` with `credits` to pay what the steal asks: Jinteki: Personal
/// Evolution's "whenever an agenda is scored or stolen, do 1 net damage",
/// Thule Subsea's "do 1 core damage unless they spend [click] and
/// 2[credit]" (the Runner's cheaper side, if it can pay at all), and
/// Poétrï's "you may install 1 non-agenda card from HQ".
pub(super) fn on_steal(state: &GameState, registry: &CardRegistry, server: ServerId, credits: u32) -> Pays {
    heard(state, registry, &[Trigger::OnAgendaStolen], &At { server, accesses: 1, accessing: None, runner_credits: credits, whose: None, card_type: None })
}

/// What both identities print about the Runner taking tags at a moment in
/// `server`, when `tags` is any: NBN: Reality Plus's "the first time each
/// turn the Runner takes a tag, gain 2[credit] or draw 2 cards".
pub(super) fn on_tags(state: &GameState, registry: &CardRegistry, server: ServerId, tags: u32) -> Pays {
    if tags == 0 {
        return Pays::default();
    }
    heard(state, registry, &[Trigger::OnTagsGiven], &At { server, accesses: 0, accessing: None, runner_credits: state.runner.resources.credits.0, whose: None, card_type: None })
}

/// The cards a breach of `server` accesses: one from HQ or R&D and every
/// card the run and its cards add (`promised`), never more than the
/// server holds; every card in Archives; every card in a remote's root.
fn breach_accesses(state: &GameState, run: &RunState, server: ServerId, promised: u32) -> u32 {
    use netrunner_core::rules::InstallSlot;
    let held = |count: usize| count as u32;
    match server {
        ServerId::Hq => (1 + run.additional_hq_access + promised).min(held(state.corp.hq.len())),
        ServerId::RnD => (1 + run.additional_rd_access + promised).min(held(state.corp.r_and_d.len())),
        ServerId::Archives => held(state.corp.archives.len()),
        ServerId::Remote(_) => held(state.corp.installed.iter().filter(|card| card.server == server && card.slot == InstallSlot::Root).count()),
    }
}

/// Every trigger of either identity, and of a lockdown in the Corp's play
/// area, on one of `triggers` that would be heard at `at`, summed.
///
/// **A lockdown is read as an identity is** (Phase 5 §58): it is active
/// where it lies (CR 3.5.1c) and is never installed, rezzed or trashed in
/// the Runner's turn, so what it prints about the Runner's runs —
/// Argus Crackdown's "do 2 meat damage" on a successful run on a server
/// protected by ice — happens at a moment the line does not reach, which
/// is exactly what this module reads. Its "the chosen server" is the
/// choice the copy made (`lingering::chosen_server`), as the listener scan
/// asks it.
fn heard(state: &GameState, registry: &CardRegistry, triggers: &[Trigger], at: &At) -> Pays {
    heard_from(state, registry, identities(state, registry).chain(lockdowns(state)).chain(runner_currents(state)), triggers, at)
}

/// The identities that have their abilities (`identity_has_abilities`):
/// one a current or Direct Access has blanked prints nothing, and was read
/// as speaking at every moment until Employee Strike and Cerebral Static
/// were read (stage 3 of the currents).
fn identities<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = (&'a CardId, Option<InstallId>)> + 'a {
    [(Side::Corp, state.corp.identity.as_ref()), (Side::Runner, state.runner.identity.as_ref())]
        .into_iter()
        .filter(|(side, _)| identity_has_abilities(state, registry, *side))
        .filter_map(|(_, id)| id.map(|id| (id, None)))
}

/// The Runner's currents in play (`RunnerState::in_play`), each with its
/// copy's handle: Another Day, Another Paycheck's "whenever you steal an
/// agenda" is heard at the steal a run is priced for, as the Corp's
/// currents are heard at an access.
fn runner_currents(state: &GameState) -> impl Iterator<Item = (&CardId, Option<InstallId>)> {
    state.runner.in_play.iter().map(|played| (&played.card, Some(played.handle)))
}

/// The Corp's lockdowns in play, each with its copy's handle.
fn lockdowns(state: &GameState) -> impl Iterator<Item = (&CardId, Option<InstallId>)> {
    state.corp.play_area.iter().map(|played| (&played.card, Some(played.handle)))
}

/// `heard` over the cards `sources` names.
fn heard_from<'a>(state: &GameState, registry: &CardRegistry, sources: impl Iterator<Item = (&'a CardId, Option<InstallId>)>, triggers: &[Trigger], at: &At) -> Pays {
    heard_where(state, registry, sources, triggers, at, &|_| true)
}

/// `heard_from`, of the entries `keep` admits.
fn heard_where<'a>(state: &GameState, registry: &CardRegistry, sources: impl Iterator<Item = (&'a CardId, Option<InstallId>)>, triggers: &[Trigger], at: &At, keep: &dyn Fn(&TriggeredEffect) -> bool) -> Pays {
    let mut pays = Pays::default();
    for (id, handle) in sources {
        let Some(def) = registry.get(id) else { continue };
        let ctx = ResolutionContext::for_card(Some(id));
        for trigger in def.triggers.iter().filter(|trigger| triggers.contains(&trigger.trigger) && trigger.subject != Some(Subject::This) && keep(trigger)) {
            if !admits(state, trigger, at, id, handle) || (trigger.first_each_turn && spent(state, trigger)) {
                continue;
            }
            if let Some(requirement) = &trigger.requirement
                && !met(state, registry, def.side, &ctx, requirement, at)
            {
                continue;
            }
            for effect in &trigger.effects {
                pays = pays.add(paid(state, registry, def.side, &ctx, effect, at));
            }
        }
    }
    pays
}

/// Whether a trigger's `when` admits the moment: the servers it names, a
/// server protected by ice and the server the listening copy chose, as
/// the listener scan judges them (`listeners`), and "an agenda" of the
/// card the moment accesses (Kill Switch's "whenever an agenda is
/// accessed"). A condition on anything else is not one this reading can
/// answer ahead of the moment, and is taken as not met.
fn admits(state: &GameState, trigger: &TriggeredEffect, at: &At, card: &CardId, handle: Option<InstallId>) -> bool {
    trigger.when.as_ref().is_none_or(|when| admits_filter(state, when, at, card, handle))
}

/// `admits` for one filter: "an agenda" and "an event" of the card the
/// moment is about, and every part of an `All` (Rolling Brownout's "the
/// Runner plays an event").
fn admits_filter(state: &GameState, when: &EventFilter, at: &At, card: &CardId, handle: Option<InstallId>) -> bool {
    use netrunner_core::rules::InstallSlot;
    let server = at.server;
    match when {
        EventFilter::Card(CardFilter::CardType(CardType::Agenda)) => at.accessing.is_some_and(|card| card.agenda) || at.card_type == Some(CardType::Agenda),
        EventFilter::Card(CardFilter::CardType(kind)) => at.card_type.as_ref() == Some(kind),
        EventFilter::Whose(side) => at.whose == Some(*side),
        EventFilter::Server(servers) => servers.contains(&server),
        EventFilter::ProtectedByIce => state.corp.installed.iter().any(|card| card.server == server && card.slot == InstallSlot::Ice),
        EventFilter::ChosenServer => netrunner_core::rules::lingering::chosen_server(state, card, handle) == Some(server),
        EventFilter::All(parts) => parts.iter().all(|part| admits_filter(state, part, at, card, handle)),
        _ => false,
    }
}

/// Whether the turn has already held what a "first time each turn"
/// entry listens for: its moment about any of the servers its `when`
/// names, or about anything when it names none — the count the engine
/// judges the entry by (`rig_breach_accesses` reads Docklands Pass's the
/// same way).
fn spent(state: &GameState, trigger: &TriggeredEffect) -> bool {
    match &trigger.when {
        Some(EventFilter::Server(servers)) => servers.iter().any(|server| {
            let class = match server {
                ServerId::Hq => ServerClass::Hq,
                ServerId::RnD => ServerClass::RnD,
                ServerId::Archives => ServerClass::Archives,
                ServerId::Remote(_) => ServerClass::Remote,
            };
            state.this_turn.times_on(trigger.trigger, class) > 0
        }),
        _ => state.this_turn.times(trigger.trigger) > 0,
    }
}

/// An identity's intervening "if", answered at `at`: the conditions about
/// the run the moment ends and the card it accesses are answered for the
/// moment being priced, and every other is the engine's, on the table as
/// it stands.
fn met(state: &GameState, registry: &CardRegistry, side: Side, ctx: &ResolutionContext<'_>, requirement: &EffectRequirement, at: &At) -> bool {
    match requirement {
        EffectRequirement::And(a, b) => met(state, registry, side, ctx, a, at) && met(state, registry, side, ctx, b, at),
        EffectRequirement::Not(a) => !met(state, registry, side, ctx, a, at),
        EffectRequirement::LastRunWasOn(servers) => servers.contains(&at.server),
        EffectRequirement::AccessedAnyCardDuringLastRun => at.accesses > 0,
        EffectRequirement::Breaching(server) => *server == at.server,
        EffectRequirement::CurrentlyAccessingNonAgenda => at.accessing.is_some_and(|card| !card.agenda),
        EffectRequirement::CurrentlyAccessingInstalledCard { rezzed_only } => {
            at.accessing.is_some_and(|card| card.installed && (card.rezzed || !rezzed_only))
        }
        other => check_requirement(state, other, side, ctx, registry).is_ok(),
    }
}

/// What one effect of an identity's trigger pays at `at`.
fn paid(state: &GameState, registry: &CardRegistry, side: Side, ctx: &ResolutionContext<'_>, effect: &Effect, at: &At) -> Pays {
    let credits = |to: Side, n: i32| match to {
        Side::Runner => Pays { runner_credits: n, ..Pays::default() },
        Side::Corp => Pays { corp_credits: n, ..Pays::default() },
    };
    match effect {
        Effect::GainCredits(to, n) => credits(*to, *n as i32),
        Effect::LoseCredits(to, n) => credits(*to, -(*n as i32)),
        Effect::GainCreditsAmount(to, Amount::CardsAccessedLastRun) => credits(*to, at.accesses as i32),
        // Any other amount as the table holds it (Another Day, Another
        // Paycheck's "the number of agenda points in both players' score
        // areas"); one that reads the resolving card or the resolution is
        // 0 there, the cheaper direction.
        Effect::GainCreditsAmount(to, amount) => credits(*to, amount_on_table(amount, state, registry) as i32),
        Effect::DrawCards(Side::Runner, n) => Pays { runner_cards: *n as i32, ..Pays::default() },
        Effect::DrawCards(Side::Corp, n) => Pays { corp_cards: *n as i32, ..Pays::default() },
        Effect::AddAdditionalAccess { server, count } if *server == at.server => Pays { accesses: *count, ..Pays::default() },
        Effect::DealDamage(DamageType::Brain, n) => Pays { damage: *n as u32, core_damage: *n as u32, ..Pays::default() },
        Effect::DealDamage(_, n) => Pays { damage: *n as u32, ..Pays::default() },
        Effect::GiveTags(Amount::Fixed(n)) => Pays { tags: *n, ..Pays::default() },
        Effect::Sequence(effects) => effects.iter().fold(Pays::default(), |sum, effect| sum.add(paid(state, registry, side, ctx, effect, at))),
        // A trace (CR 10.8) read at the Corp's opening spend of nothing:
        // the Runner beats it by spending what its link leaves short of
        // the base (CR 10.8.4, a tie is the Runner's), or lets it succeed
        // — the payer's cheaper side of the ones it can afford, as an
        // "unless" is read below. The Corp spends first and openly (CR
        // 10.8.2), so it could raise the trace past what the Runner
        // holds; reading it as never raising is the cheaper direction,
        // and a trace the Runner meets for nothing pays only what an
        // unsuccessful one prints. A base this reading cannot count is
        // read as nothing.
        Effect::Trace { base: Amount::Fixed(base), on_success, on_failure } => {
            let failed = on_failure.as_deref().map(|effect| paid(state, registry, side, ctx, effect, at)).unwrap_or_default();
            let short = base.saturating_sub(netrunner_core::rules::continuous::trace_link(state, registry));
            if short == 0 {
                return failed;
            }
            let succeeded = paid(state, registry, side, ctx, on_success, at);
            match price(state, Side::Runner, &Cost::Credits(short), at) {
                Some(price) => {
                    let beaten = price.add(failed);
                    if beaten.worth(Side::Runner) >= succeeded.worth(Side::Runner) { beaten } else { succeeded }
                }
                None => succeeded,
            }
        }
        Effect::Unpreventable(effect) => paid(state, registry, side, ctx, effect, at),
        Effect::EffectIf { condition, effect, .. } if met(state, registry, side, ctx, condition, at) => paid(state, registry, side, ctx, effect, at),
        Effect::EffectIf { otherwise: Some(otherwise), .. } => paid(state, registry, side, ctx, otherwise, at),
        Effect::PresentChoice { chooser, options, .. } => options
            .iter()
            .map(|option| paid(state, registry, side, ctx, option, at))
            .max_by(|a, b| a.worth(*chooser).total_cmp(&b.worth(*chooser)))
            .unwrap_or_default(),
        // "Unless they spend": the payer's cheaper side, of the ones it
        // can take — a cost it cannot pay leaves it the other.
        Effect::OfferPaidChoice { side: payer, cost, if_paid, if_declined, .. } => {
            let declined = paid(state, registry, side, ctx, if_declined, at);
            match price(state, *payer, cost, at) {
                Some(price) => {
                    let accepted = price.add(paid(state, registry, side, ctx, if_paid, at));
                    if accepted.worth(*payer) >= declined.worth(*payer) { accepted } else { declined }
                }
                None => declined,
            }
        }
        // The Runner trashing cards from its own grip (Housekeeping's
        // "they trash 1 card from the grip"): the fewest it must, of the
        // cards it holds.
        Effect::PromptChooseCards { side: Side::Runner, source: CardZoneRef::OwnGrip, min, destination: Some(CardZoneRef::OwnHeap), then: None, .. } => {
            Pays { runner_cards: -((*min as usize).min(state.runner.grip.len()) as i32), ..Pays::default() }
        }
        // A selection of the Corp's, when its zone holds a card it would
        // offer: "you may install 1 card from HQ" is an install, "place 2
        // advancement counters on 1 installed card" those counters, and
        // cards it takes into HQ from R&D or Archives are cards, with
        // whatever its `then` does after (AU Co.'s "trash 1 of those cards
        // and add the rest to HQ"). Which cards, and where an install goes,
        // is the Corp's to choose when the moment comes.
        Effect::PromptChooseCards { side: Side::Corp, source, filter, max, destination, then, .. } => {
            let offered = eligible_positions(state, registry, Side::Corp, source, filter, None, None).len() as u32;
            let chosen = (*max).min(offered);
            if chosen == 0 {
                return Pays::default();
            }
            let taken = matches!(source, CardZoneRef::OwnRAndD | CardZoneRef::OwnArchives) && *destination == Some(CardZoneRef::OwnHq);
            let cards = Pays { corp_cards: if taken { chosen as i32 } else { 0 }, ..Pays::default() };
            match then.as_deref() {
                Some(then) if installs_a_corp_card(then) => Pays { corp_installs: 1, ..Pays::default() },
                Some(Effect::PlaceAdvancementCounters(Amount::Fixed(n))) => Pays { corp_advancements: *n, ..Pays::default() },
                Some(then) => cards.add(paid(state, registry, side, ctx, then, at)),
                None => cards,
            }
        }
        _ => Pays::default(),
    }
}

/// What paying `cost` takes from `payer`, when it can pay it at `at`: a
/// cost of credits and clicks only. `None` for anything else, or one it
/// cannot afford.
fn price(state: &GameState, payer: Side, cost: &Cost, at: &At) -> Option<Pays> {
    fn needs(cost: &Cost) -> Option<(u32, u32)> {
        match cost {
            Cost::Credits(n) => Some((*n, 0)),
            Cost::Clicks(n) => Some((0, *n)),
            Cost::AllOf(parts) => parts.iter().try_fold((0, 0), |(c, k), part| needs(part).map(|(pc, pk)| (c + pc, k + pk))),
            _ => None,
        }
    }
    let (credits, clicks) = needs(cost)?;
    match payer {
        Side::Runner => (credits <= at.runner_credits && clicks <= state.runner.resources.clicks.0)
            .then_some(Pays { runner_credits: -(credits as i32), runner_clicks: -(clicks as i32), ..Pays::default() }),
        Side::Corp => (clicks == 0 && credits <= state.corp.resources.credits.0).then_some(Pays { corp_credits: -(credits as i32), ..Pays::default() }),
    }
}

/// Whether a selection's `then` installs the card chosen.
fn installs_a_corp_card(then: &Effect) -> bool {
    let mut found = false;
    then.for_each_effect(&mut |effect| {
        if matches!(effect, Effect::PromptInstallCorpCard { .. }) {
            found = true;
        }
    });
    found
}

/// The share of what spending a counter buys that a held counter is worth.
/// A half, because a counter held is a use deferred at least to the next
/// moment that offers it, and because the use itself scores whole where it
/// is made: a counter worth all of its use was a tie between spending and
/// holding, and a counter priced above its use was never spent — Off the
/// Books' at `AGENDA_COUNTER_WEIGHT`, kept rather than spent on the search
/// it buys once the planner judged its offer (§35).
const COUNTER_USE_SHARE: f64 = 0.5;

/// What one counter hosted on the Corp card `def` is worth to the Corp
/// held, at `w`'s rates: `COUNTER_USE_SHARE` of the best use that spends
/// counters — a `Paid` ability or an offer its triggers make the Corp,
/// costing `RemoveCounters(n)` — read as a trigger's pays are, less the
/// clicks and credits the use costs besides, over the `n` it spends. A
/// card in HQ is worth what the evaluator prices it at (`zone_size_value`,
/// the shortfall below the floor), an install `unrezzed_install_weight`,
/// an advancement counter `advancement_weight`, a credit `own_credit_
/// weight`. `None` when no use is one this reading prices — a card whose
/// counters nothing spends (Issuaq Adaptics', NBN: Making News'
/// recurring credits) or spends on what no pays say (Proprionegation's
/// "the Runner moves to the outermost position of Archives"), which the
/// caller prices as it did before.
pub(super) fn counter_worth(state: &GameState, registry: &CardRegistry, def: &CardDefinition, w: &Weights) -> Option<f64> {
    if def.side != Side::Corp {
        return None;
    }
    let ctx = ResolutionContext::for_card(Some(&def.id));
    let at = At { server: ServerId::Hq, accesses: 0, accessing: None, runner_credits: state.runner.resources.credits.0, whose: None, card_type: None };
    let mut uses: Vec<(&Cost, &Effect)> =
        def.abilities.iter().filter(|ability| ability.trigger == Trigger::Paid).filter_map(|ability| Some((ability.cost.as_ref()?, &ability.effect))).collect();
    // An offer is one of a trigger's effects in every card that makes one.
    for effect in def.triggers.iter().flat_map(|trigger| &trigger.effects) {
        if let Effect::OfferPaidChoice { side: Side::Corp, cost, if_paid, .. } = effect {
            uses.push((cost, if_paid));
        }
    }
    let mut best: Option<f64> = None;
    for (cost, effect) in uses {
        let Some((counters, clicks, credits)) = spends_counters(cost) else { continue };
        if !priced(effect) {
            continue;
        }
        let pays = paid(state, registry, Side::Corp, &ctx, effect, &at);
        let bought = f64::from(pays.corp_credits) * w.own_credit_weight
            + f64::from(pays.corp_installs) * w.unrezzed_install_weight
            + f64::from(pays.corp_advancements) * w.advancement_weight
            + super::fundamentals::zone_size_value(state, Side::Corp, w, &CardZoneRef::OwnHq, i64::from(pays.corp_cards), 0)
            - f64::from(clicks) * w.click_weight
            - f64::from(credits) * w.own_credit_weight;
        let each = bought / f64::from(counters);
        best = Some(best.map_or(each, |best: f64| best.max(each)));
    }
    best.map(|each| each.max(0.0) * COUNTER_USE_SHARE)
}

/// `(counters, clicks, credits)` a cost spends, when it removes hosted
/// counters: `RemoveCounters(n)`, alone or beside clicks and credits.
fn spends_counters(cost: &Cost) -> Option<(u32, u32, u32)> {
    fn parts(cost: &Cost) -> Option<(u32, u32, u32)> {
        match cost {
            Cost::RemoveCounters(n) => Some((*n, 0, 0)),
            Cost::Clicks(n) => Some((0, *n, 0)),
            Cost::Credits(n) => Some((0, 0, *n)),
            Cost::AllOf(all) => all.iter().try_fold((0, 0, 0), |(a, b, c), part| parts(part).map(|(x, y, z)| (a + x, b + y, c + z))),
            _ => None,
        }
    }
    parts(cost).filter(|(counters, _, _)| *counters > 0)
}

/// Whether a use's effect says something `paid` prices for the Corp:
/// credits or cards for it, an install, advancement counters, or cards
/// taken into HQ. An effect that says none of them is not read as
/// worthless — it is not read.
fn priced(effect: &Effect) -> bool {
    let mut found = false;
    effect.for_each_effect(&mut |effect| {
        found |= matches!(
            effect,
            Effect::GainCredits(Side::Corp, _)
                | Effect::DrawCards(Side::Corp, _)
                | Effect::PromptInstallCorpCard { .. }
                | Effect::PlaceAdvancementCounters(_)
                | Effect::PromptChooseCards { destination: Some(CardZoneRef::OwnHq), .. }
        );
    });
    found
}

/// The counters the Corp's identity places on itself when `installed`, a
/// `def` agenda, is scored — now (`later` false), or on a later turn it is
/// neither installed nor advanced in (`later` true). Issuaq Adaptics'
/// "whenever you score an agenda that you did not install or advance this
/// turn, place 1 power counter on this identity", read off its `when`: the
/// words about what happened to the agenda this turn are answered off the
/// install (`installed_this_turn`, its own count of advances), and the
/// words about the card off the card. A trigger with an intervening "if"
/// or a "first time each turn" is not read.
pub(super) fn counters_on_score(state: &GameState, registry: &CardRegistry, installed: &InstalledCard, def: &CardDefinition, later: bool) -> u32 {
    let Some(identity) = state.corp.identity.as_ref().and_then(|id| registry.get(id)) else { return 0 };
    identity
        .triggers
        .iter()
        .filter(|trigger| trigger.trigger == Trigger::OnAgendaScored && trigger.subject != Some(Subject::This))
        .filter(|trigger| trigger.requirement.is_none() && !trigger.first_each_turn)
        .filter(|trigger| match &trigger.when {
            None => true,
            Some(EventFilter::Card(filter)) => scored_card_matches(state, filter, def, installed, later),
            Some(_) => false,
        })
        .flat_map(|trigger| &trigger.effects)
        .map(|effect| if let Effect::AddCounters(netrunner_core::dsl::Amount::Fixed(n)) = effect { *n } else { 0 })
        .sum()
}

fn scored_card_matches(state: &GameState, filter: &CardFilter, def: &CardDefinition, installed: &InstalledCard, later: bool) -> bool {
    match filter {
        CardFilter::All(filters) => filters.iter().all(|filter| scored_card_matches(state, filter, def, installed, later)),
        CardFilter::AnyOf(filters) => filters.iter().any(|filter| scored_card_matches(state, filter, def, installed, later)),
        CardFilter::NotInstalledThisTurn => later || !installed.installed_this_turn,
        CardFilter::InstalledThisTurn => !later && installed.installed_this_turn,
        CardFilter::NotAdvancedThisTurn => later || installed.this_turn.count(state.turn, Trigger::OnAdvance) == 0,
        other => card_matches_filter(def, other),
    }
}

/// The agenda points one counter on the Corp's identity spares it — Issuaq
/// Adaptics' "for each hosted power counter, you need 1 less agenda point
/// to win the game", read off the identity's `AgendaPointsToWin` of its
/// hosted counters.
pub(super) fn points_per_identity_counter(state: &GameState, registry: &CardRegistry) -> i32 {
    let Some(identity) = state.corp.identity.as_ref().and_then(|id| registry.get(id)) else { return 0 };
    identity
        .continuous
        .iter()
        .filter_map(|effect| match &effect.kind {
            ContinuousKind::AgendaPointsToWin(number) if number.of == Amount::HostedCounters => Some(-number.per),
            _ => None,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::runner::access_prospect;
    use crate::eval::test_support::*;
    use netrunner_core::rules::{GameEvent, InstallId, InstallSlot};

    fn id(card: &str) -> Option<CardId> {
        Some(CardId(card.to_string()))
    }

    fn run_on(server: ServerId) -> RunState {
        RunState { server, ..Default::default() }
    }

    /// A table with a hand, a deck and a blank identity on each side.
    fn table() -> GameState {
        let mut state = GameState::new(0);
        state.corp.hq = corp_cards("hq", 4);
        state.corp.r_and_d = corp_cards("rd", 10);
        state.runner.grip = corp_cards("grip", 5);
        state
    }

    #[test]
    fn gabriel_santiagos_first_hq_run_of_the_turn_pays_two_and_no_other_run_does() {
        let pool = pool();
        let mut state = table();
        state.runner.identity = id("gabriel_santiago_consummate_professional");
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Hq)).runner_credits, 2);
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::RnD)).runner_credits, 0, "the text names HQ");
        // "The first time each turn": a successful HQ run already this turn
        // spends it, as the engine's listener scan judges it.
        netrunner_core::rules::dispatch_event(&mut state, &pool, &GameEvent::RunSucceeded { server: ServerId::Hq }).expect("a run succeeds");
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Hq)).runner_credits, 0, "the turn's first HQ run has been made");
    }

    #[test]
    fn zahya_sadeghi_is_paid_a_credit_for_each_card_the_breach_accesses_on_hq_or_rnd() {
        let pool = pool();
        let mut state = table();
        state.runner.identity = id("zahya_sadeghi_versatile_smuggler");
        let mut hq = run_on(ServerId::Hq);
        assert_eq!(run_success(&state, &pool, &hq).runner_credits, 1);
        hq.additional_hq_access = 1;
        assert_eq!(run_success(&state, &pool, &hq).runner_credits, 2, "\"for each time you accessed a card during that run\"");
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::RnD)).runner_credits, 1);
        // "When a run on HQ or R&D ends": the conditions about the run the
        // moment ends are answered for the run being priced.
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Archives)).runner_credits, 0);
        state.corp.hq.clear();
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Hq)).runner_credits, 0, "nothing to access, nothing accessed");
    }

    /// A lockdown in the play area is read as an identity is (§58): Argus
    /// Crackdown's damage on a successful run on a server protected by ice
    /// and on no other, and SYNC Rerouting's "unless they pay 4[credit]"
    /// as the Runner's cheaper side — the credits while it has them, the
    /// tag once it does not.
    #[test]
    fn a_lockdown_in_play_is_read_on_the_runs_it_is_about() {
        use netrunner_core::rules::PlayedOperation;
        let pool = pool();
        let mut state = table();
        state.corp.play_area = vec![PlayedOperation { card: CardId("argus_crackdown".to_string()), handle: InstallId(90), counters: 0, text_of: None }];
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Hq)).damage, 0, "HQ has no ice");
        state.corp.installed.push(InstalledCard { card: CardId("ice_wall".to_string()), install_id: InstallId(1), server: ServerId::Hq, slot: InstallSlot::Ice, ..Default::default() });
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::Hq)).damage, 2);
        assert_eq!(run_success(&state, &pool, &run_on(ServerId::RnD)).damage, 0, "R&D has no ice");
        assert_eq!(lockdowns_on_the_next_run(&state, &pool).damage, 0, "the Runner's next run goes where it costs least");

        state.corp.play_area = vec![PlayedOperation { card: CardId("sync_rerouting".to_string()), handle: InstallId(91), counters: 0, text_of: None }];
        state.runner.resources.credits = netrunner_core::rules::Credits(6);
        assert_eq!(lockdowns_on_the_next_run(&state, &pool), Pays { runner_credits: -4, ..Pays::default() });
        state.runner.resources.credits = netrunner_core::rules::Credits(3);
        assert_eq!(lockdowns_on_the_next_run(&state, &pool), Pays { tags: 1, ..Pays::default() });
    }

    #[test]
    fn bangun_punishes_the_access_of_a_faceup_agenda_and_nothing_else() {
        let pool = pool();
        let mut state = table();
        state.corp.identity = id("bangun_when_disaster_strikes");
        let agenda = printed(&pool, "offworld_office");
        let faceup = InstalledCard { card: agenda.id.clone(), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, rezzed: true, ..Default::default() };
        let punished = on_access(&state, &pool, ServerId::Remote(0), &agenda, &faceup);
        assert_eq!((punished.damage, punished.tags), (2, 1), "\"do 2 meat damage and give the Runner 1 tag\"");
        let facedown = InstalledCard { rezzed: false, ..faceup.clone() };
        assert_eq!(on_access(&state, &pool, ServerId::Remote(0), &agenda, &facedown), Pays::default(), "a faceup agenda only");
        let asset = printed(&pool, "pad_campaign");
        let rezzed_asset = InstalledCard { card: asset.id.clone(), ..faceup.clone() };
        assert_eq!(on_access(&state, &pool, ServerId::Remote(0), &asset, &rezzed_asset), Pays::default(), "an agenda only");
    }

    /// The run on a faceup agenda is the steal it cannot miss, less what
    /// the Corp's identity does to the access — and with too few cards in
    /// the grip, the flatline it is.
    #[test]
    fn the_runner_prices_a_faceup_agenda_under_bangun_as_a_steal_and_a_punishment() {
        let pool = pool();
        let w = crate::plans::Style::BALANCED.planned_weights(Side::Runner);
        let mut state = table();
        state.runner.resources.credits = netrunner_core::rules::Credits(5);
        let agenda = printed(&pool, "offworld_office");
        state.corp.installed = vec![InstalledCard { card: agenda.id.clone(), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, rezzed: true, ..Default::default() }];
        let prospect = |state: &GameState| access_prospect(state, &run_on(ServerId::Remote(0)), &pool, &w, 5, 9);
        let blank = prospect(&state);
        assert!(blank >= f64::from(agenda.agenda_points.unwrap()) * w.agenda_point_weight, "a faceup agenda is a steal: {blank}");
        state.corp.identity = id("bangun_when_disaster_strikes");
        let punished = prospect(&state);
        assert!(punished < blank, "2 meat damage and a tag cost the steal something: {punished} against {blank}");
        assert!(punished > 0.0, "and the points are still worth taking: {punished}");
        state.runner.grip.truncate(1);
        assert!(prospect(&state) < 0.0, "two damage into a one-card grip is a flatline: {}", prospect(&state));
    }

    #[test]
    fn rene_arcemonts_first_trash_of_the_turn_pays_a_credit_and_a_card() {
        let pool = pool();
        let mut state = table();
        state.runner.identity = id("rene_loup_arcemont_party_animal");
        let pays = on_trash_while_accessing(&state, &pool, ServerId::Remote(0));
        assert_eq!((pays.runner_credits, pays.runner_cards), (1, 1));
        // And the run that reaches a trashable asset is worth more for it.
        let w = crate::plans::Style::BALANCED.planned_weights(Side::Runner);
        let asset = printed(&pool, "pad_campaign");
        state.corp.installed = vec![InstalledCard { card: asset.id.clone(), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, rezzed: true, ..Default::default() }];
        let prospect = |state: &GameState| access_prospect(state, &run_on(ServerId::Remote(0)), &pool, &w, 10, 9);
        let rene = prospect(&state);
        state.runner.identity = None;
        assert!(rene > prospect(&state), "{rene} against {}", prospect(&state));
    }

    /// A steal under the Corp's identity (§36): Jinteki: Personal
    /// Evolution's net damage, and Thule Subsea's core damage — or the
    /// click and 2[credit] that keep it off, when the Runner has them.
    #[test]
    fn personal_evolution_and_thule_subsea_charge_a_steal() {
        use netrunner_core::rules::Clicks;
        let pool = pool();
        let mut state = table();
        state.corp.identity = id("jinteki_personal_evolution");
        let net = on_steal(&state, &pool, ServerId::Hq, 5);
        assert_eq!((net.damage, net.core_damage), (1, 0), "\"do 1 net damage\"");
        state.corp.identity = id("thule_subsea_safety_below");
        state.runner.resources.clicks = Clicks(1);
        let paid = on_steal(&state, &pool, ServerId::Hq, 5);
        assert_eq!((paid.runner_clicks, paid.runner_credits, paid.damage), (-1, -2, 0), "a Runner who can pay keeps its hand size");
        let short = on_steal(&state, &pool, ServerId::Hq, 1);
        assert_eq!((short.damage, short.core_damage), (1, 1), "one who cannot takes the core damage");
        state.runner.resources.clicks = Clicks(0);
        assert_eq!(on_steal(&state, &pool, ServerId::Hq, 5).core_damage, 1, "nor one with no click to spend");
        state.corp.identity = None;
        assert_eq!(on_steal(&state, &pool, ServerId::Hq, 5), Pays::default());
    }

    /// Poétrï's "you may install 1 non-agenda card from HQ" is an install
    /// when HQ holds a card the selection would offer, and nothing when it
    /// does not.
    #[test]
    fn poetri_installs_on_a_steal_when_hq_holds_a_card_to_install() {
        let pool = pool();
        let mut state = table();
        state.corp.identity = id("poetri_luxury_brands_all_the_rage");
        state.corp.hq = vec![CardId("hedge_fund".to_string())];
        assert_eq!(on_steal(&state, &pool, ServerId::Hq, 5).corp_installs, 0, "an operation is not installed");
        state.corp.hq.push(CardId("pad_campaign".to_string()));
        assert_eq!(on_steal(&state, &pool, ServerId::Hq, 5).corp_installs, 1);
    }

    /// NBN: Reality Plus's "the first time each turn the Runner takes a
    /// tag, gain 2[credit] or draw 2 cards" — on the turn's first tag only.
    #[test]
    fn reality_plus_is_paid_for_the_turns_first_tag() {
        let pool = pool();
        let mut state = table();
        state.corp.identity = id("nbn_reality_plus");
        let first = on_tags(&state, &pool, ServerId::Remote(0), 1);
        assert_eq!(first.corp_credits + first.corp_cards, 2);
        assert_eq!(on_tags(&state, &pool, ServerId::Remote(0), 0), Pays::default(), "no tag, no moment");
        netrunner_core::rules::dispatch_event(&mut state, &pool, &GameEvent::TagsGiven { side: Side::Runner, amount: 1, had: 0 }).expect("a tag is given");
        assert_eq!(on_tags(&state, &pool, ServerId::Remote(0), 1), Pays::default(), "the turn's first tag has been taken");
    }

    /// The breach prices what a steal costs under the Corp's identity: with
    /// a grip Personal Evolution's net damage would empty past, the chance
    /// of an agenda in R&D is the chance of the flatline.
    #[test]
    fn a_run_on_rnd_under_personal_evolution_with_an_empty_grip_risks_the_flatline() {
        let pool = pool();
        let w = crate::plans::Style::BALANCED.planned_weights(Side::Runner);
        let mut state = table();
        state.runner.grip.clear();
        let prospect = |state: &GameState| access_prospect(state, &run_on(ServerId::RnD), &pool, &w, 5, 9);
        let blank = prospect(&state);
        state.corp.identity = id("jinteki_personal_evolution");
        let empty = prospect(&state);
        assert!(empty < blank - w.lethal_trap_weight * 0.1, "an agenda in R&D is the flatline: {empty} against {blank}");
        state.runner.grip = corp_cards("grip", 3);
        let held = prospect(&state);
        assert!(held < blank && held > blank - 1.0, "with cards to lose, the damage at its chance: {held} against {blank}");
    }

    /// A hosted counter is half of what spending it buys, at the
    /// evaluator's rates (§37): Off the Books' search installed free,
    /// Sericulture Expansion's two advancement counters, Epiphany
    /// Analytica's install less the click it costs, AU Co.'s two cards
    /// where HQ is short of them — and nothing read for a counter no use
    /// prices (Embedded Reporting's operation set on R&D) or none spends
    /// (Issuaq Adaptics', which are points).
    #[test]
    fn a_hosted_counter_is_worth_half_of_what_spending_it_buys() {
        let pool = pool();
        let w = every_corp();
        let mut state = table();
        state.corp.r_and_d = ["hedge_fund", "hedge_fund", "pad_campaign", "hedge_fund", "hedge_fund", "hedge_fund", "pad_campaign"].map(|card| CardId(card.to_string())).to_vec();
        let worth = |state: &GameState, card: &str| counter_worth(state, &pool, &printed(&pool, card), &w);
        assert_eq!(worth(&state, "off_the_books"), Some(0.5 * w.unrezzed_install_weight), "\"search R&D for 1 card … install that card\"");
        assert_eq!(worth(&state, "sericulture_expansion"), Some(0.0), "nothing installed to advance");
        state.corp.installed.push(InstalledCard { card: CardId("pad_campaign".to_string()), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, ..Default::default() });
        assert_eq!(worth(&state, "sericulture_expansion"), Some(0.5 * 2.0 * w.advancement_weight));
        assert_eq!(worth(&state, "epiphany_analytica_nations_undivided"), Some(0.5 * (w.unrezzed_install_weight - w.click_weight)), "an asset in the top 3, for a click");
        assert_eq!(worth(&state, "embedded_reporting"), None, "an operation set on R&D is not priced");
        assert_eq!(worth(&state, "issuaq_adaptics_sustaining_diversity"), None, "counters nothing spends");
        assert_eq!(worth(&state, "nbn_making_news"), None, "recurring credits");
        // AU Co.: the two cards it takes are worth what HQ is short of them.
        state.corp.hq = corp_cards("hq", 1);
        let short = worth(&state, "au_co_the_gold_standard_in_clones").expect("a search");
        assert!((short - 0.5 * 2.0 * w.hq_shortfall_weight / 2.0).abs() < 1e-9, "{short}");
        state.corp.hq = corp_cards("hq", 5);
        assert_eq!(worth(&state, "au_co_the_gold_standard_in_clones"), Some(0.0), "a card above the floor is worth nothing here");
    }

    /// Issuaq Adaptics places a counter for an agenda "that you did not
    /// install or advance this turn": none for one advanced now, one for the
    /// same agenda scored on a later turn untouched.
    #[test]
    fn issuaq_counts_a_score_now_and_a_score_later() {
        let pool = pool();
        let mut state = table();
        state.corp.identity = id("issuaq_adaptics_sustaining_diversity");
        let agenda = printed(&pool, "offworld_office");
        let mut installed = InstalledCard { card: agenda.id.clone(), install_id: InstallId(1), server: ServerId::Remote(0), slot: InstallSlot::Root, ..Default::default() };
        assert_eq!((counters_on_score(&state, &pool, &installed, &agenda, false), counters_on_score(&state, &pool, &installed, &agenda, true)), (1, 1));
        installed.installed_this_turn = true;
        assert_eq!((counters_on_score(&state, &pool, &installed, &agenda, false), counters_on_score(&state, &pool, &installed, &agenda, true)), (0, 1), "installed this turn");
        installed.installed_this_turn = false;
        state.corp.installed.push(installed.clone());
        let advance = GameEvent::CardAdvanced { install: installed.install_id, card: Some(agenda.id.clone()), advancement_tokens: 1 };
        netrunner_core::rules::dispatch_event(&mut state, &pool, &advance).expect("the agenda is advanced");
        let advanced = state.corp.installed[0].clone();
        assert_eq!((counters_on_score(&state, &pool, &advanced, &agenda, false), counters_on_score(&state, &pool, &advanced, &agenda, true)), (0, 1), "advanced this turn");
        assert_eq!(points_per_identity_counter(&state, &pool), 1);
        state.corp.identity = None;
        assert_eq!(counters_on_score(&state, &pool, &advanced, &agenda, true), 0);
        assert_eq!(points_per_identity_counter(&state, &pool), 0);
    }

    /// The Corp reads the same run: what Gabriel Santiago's success would
    /// take is the Runner's, so ending that run is worth it to the Corp.
    #[test]
    fn the_corp_reads_what_the_runners_identity_takes_off_a_run() {
        let pool = pool();
        let w = every_corp();
        let mut state = table();
        state.active_run = Some(run_on(ServerId::Hq));
        let blank = evaluate_state_with(&state, Side::Corp, &pool, &w);
        state.runner.identity = id("gabriel_santiago_consummate_professional");
        let gabriel = evaluate_state_with(&state, Side::Corp, &pool, &w);
        assert!((blank - gabriel - 2.0 * w.opponent_credit_weight).abs() < 1e-9, "{blank} against {gabriel}");
    }
}
