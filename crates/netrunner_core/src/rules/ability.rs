use crate::cards::CardRegistry;
use crate::dsl::{
    card_matches_filter, Amount, CostedStep, EffectDuration, CardFilter, CardId, CardSubtype, CardTarget, Cost, Effect,
    EffectRequirement, HostedCardOrigin, StackZone, SubroutineBreakCount, Trigger, TriggeredEffect,
};
use crate::rules::continuous;
use crate::rules::lingering::{self, Lingering, LingeringEffect, On, Until};
use crate::rules::dispatcher;
use crate::rules::error::RulesError;
use crate::rules::listeners;
use crate::rules::event::GameEvent;
use crate::rules::payment::{self, Purpose};
use crate::rules::prevention;
use crate::rules::uninstall;
use crate::rules::run::{self, AccessPhase, RunPhase, ServerId, SubroutineStatus};
use crate::rules::state::{
    ArchivedCard, Clicks, Credits, DeferredTrigger, GameState, InstallId, InstallSlot, InstalledCard, InstalledRunnerCard, OncePerTurnKey, PendingChoiceResume, PendingDecision, PendingPaidChoice,
    PendingPaidChoiceResume, Side, WouldHappen,
    TraceResume, TraceState,
};

/// Everything about the resolution *currently in flight* that an effect or
/// requirement may need and cannot read from `GameState`.
///
/// **Transient by construction:** built at the top of a resolution, dropped
/// when it ends, never serialized, never crossing a `PlayerAction`
/// boundary. That is the whole point — it replaces
/// `GameState::last_discarded_cards` and `last_advancement_was_first`,
/// which outlived their resolutions and could be read stale.
///
/// Anything that must *survive* a parked decision belongs on `GameState`
/// instead. `GameState::last_completed_run` is exactly that case and
/// deliberately stays there: `Trigger::OnRunEnded` can be deferred into
/// `GameState::deferred_triggers` and fire on a later `PlayerAction`, by
/// which time any context built here is long gone.
///
/// This is the home AGENTS.md's State Hygiene Rule asks for. A new card
/// needing resolution context adds a field here rather than a scratchpad
/// field on `GameState`.
#[derive(Debug, Default, Clone)]
pub struct ResolutionContext<'a> {
    /// Which card is resolving this — absorbed from `evaluate_effect`'s
    /// former `acting_card` parameter rather than added alongside it, so
    /// arity is unchanged. See `evaluate_effect`'s doc comment for what it
    /// means per-effect.
    pub acting_card: Option<&'a CardId>,
    /// Which *install* of `acting_card` is resolving this, when it is an
    /// installed card. Every "this card" lookup — counters, advancement,
    /// self-trash, host, strength, once-per-turn — resolves through this
    /// when it is `Some`, and only falls back to the first install matching
    /// `acting_card` when it is `None` (an identity, an event, an
    /// operation, a subroutine). Before it existed every such lookup was
    /// first-match by `CardId`: two Fermenters shared one counter pool and
    /// cashing the second trashed the first, Nico Campaign #2 loaded its
    /// counters onto #1, a decoy Urtica Cipher dealt the other Urtica's
    /// damage (ROADMAP Rules Audit §4). A `Some` install that has since
    /// left play resolves to *nothing*, never to a sibling copy.
    pub acting_install: Option<InstallId>,
    /// The event whose triggers are being dispatched, when this resolution
    /// is a trigger rather than a directly activated ability. `None` for an
    /// ability the player activated, a subroutine, or a cost payment.
    ///
    /// Read by `EffectRequirement::WasFirstAdvancementThisCard`, which
    /// needs `GameEvent::CardAdvanced`'s `advancement_tokens` — the fact
    /// the deleted `last_advancement_was_first` field existed to carry.
    /// Generalizes: the next trigger needing its own event's payload reads
    /// it here.
    pub triggering_event: Option<&'a GameEvent>,
    /// Cards a `DealDamage` discarded earlier in this same `Sequence`,
    /// as returned by `damage::apply_damage`. Backs
    /// `EffectRequirement::LastDamageTrashedOddCostCard` (*Diviner*).
    pub damage_discarded: Vec<CardId>,
    /// Credits actually removed by the most recent `Effect::LoseCredits`
    /// in this same resolution — overwritten per `LoseCredits`, never
    /// accumulated, mirroring `damage_discarded`'s contract. Backs
    /// `Amount::CreditsLostThisResolution` (*Account Siphon*).
    pub credits_lost: u32,
    /// What the most recent `Effect::Prevent` in this same resolution
    /// prevented — overwritten per prevention, as `credits_lost` is. Backs
    /// `Amount::PreventedThisResolution` (Ramujan-reliant 550 BMI's "trash
    /// cards … equal to the amount of damage prevented").
    pub prevented: u32,
    /// Virus counters the most recent `Effect::PurgeVirusCounters` in this
    /// same resolution removed — Reverse Infection's "trash 1 card from the
    /// top of the stack for every 3 virus counters removed", after its own
    /// purge. Backs `Amount::VirusCountersPurged` where no purge is the
    /// triggering event.
    pub virus_counters_purged: u32,
    /// How many cards the `PromptChooseCards` this `then` belongs to
    /// selected — `Amount::RemainingAfterSelection` (a sabotage's R&D
    /// half). 0 outside a selection's `then`.
    pub selected_count: u32,
    /// The card whose printed text this resolution is a *continuation* of,
    /// when that differs from `acting_card`. Read only by the effects that
    /// park a decision (`PromptChooseCards`, `PresentChoice`,
    /// `OfferPaidChoice`, `PromptChooseServer`, a sabotage) to fill the
    /// parked decision's `source_card`; `None` means "the acting card".
    ///
    /// A `then` after a card selection resolves *as the selected card* —
    /// `resolve_confirm_card_selection` sets `acting_card` to it so Plutus
    /// replays the transaction it chose and Seamless Launch advances the
    /// Offworld Office it picked — and that is right for what the effect
    /// *does*. It is wrong for what the effect *is*: AU Co.'s "look at the
    /// top 3, trash 1, then add the top 2 to HQ" parked its second prompt as
    /// whichever card it had just trashed, so a livelock inside that prompt
    /// was reported against *Measured Response*, the card on top of R&D
    /// (ROADMAP Phase 2 §5). Touch-ups shows why the two cannot be one
    /// field: its `then` is a `Sequence` that advances the chosen install
    /// and *then* presents a choice — the first half needs the selection,
    /// the second is Touch-ups still talking. A fresh card resolution
    /// (`play_operation_card`, a fired trigger) builds a context with this
    /// `None`, so a prompt parked by a card Plutus replays is that card's.
    pub prompting_card: Option<&'a CardId>,
    /// The Corp install a standing effect is being asked about, when it is
    /// one — the ice whose rez cost Hernando Cortez raises "by the number
    /// of subroutines on that ice" (`Amount::PricedIceSubroutines`). Set by
    /// `continuous`'s scan, which builds the context from the effect's
    /// source and would otherwise have no word for the card it prices. On
    /// the context because the number is read inside that one scan.
    pub priced: Option<InstallId>,
    /// The install of the card whose decision this is a continuation of,
    /// when that differs from `acting_install` — `prompting_card`'s
    /// install. Read only by a duration that lasts while that card stays
    /// rezzed (`EffectDuration::WhileRezzed`): Trieste Model Bioroids'
    /// chosen ice is what its selection's `then` acts as, and the choice
    /// holds for as long as Trieste, not the ice, is rezzed. `None` means
    /// "the acting install".
    pub prompting_install: Option<InstallId>,
    /// The acting install as it was just before its cost was paid, for an
    /// effect that reads a card its own cost has taken off the table —
    /// Fermenter's "[click], [trash]: Gain 2[credit] for each hosted virus
    /// counter", Clearinghouse's "trash this asset to do 1 meat damage for
    /// each hosted advancement counter". The cost is paid first (Comprehensive
    /// Rules 1.16), so without this the effect counted nothing; with the
    /// trash written as the effect's last step instead, the trash could be
    /// prevented, which a cost cannot be (1.16.1a).
    ///
    /// Taken by the payer (`last_known`) and read only by `counters_of`,
    /// `advancement_tokens_of` and a break's strength contest
    /// (`Effect::BreakSubroutines`), and by them only when `acting_install` is
    /// `Some` and has left play — so it is the same object's memory and
    /// never a sibling copy's. On the context rather than on `GameState`
    /// because it is read within this one resolution: both cards read it
    /// before anything they do can park, and it does not survive a park.
    pub last_known: Option<LastKnown>,
    /// This resolution is inside an `Effect::Unpreventable`: what it makes
    /// about to happen cannot be prevented (CR 9.3.3g), so
    /// `prevention::would` makes it happen at once. On the context because
    /// the restriction is the wrapped effect's alone, and `would` either
    /// parks nothing for it or is not reached.
    pub unpreventable: bool,
    /// The cards that were hosted on the acting install when its own cost
    /// took it off the table, set aside rather than trashed with it because
    /// the effect acts on them (CR 9.5.5: "set aside any hosted cards ...
    /// This resolution is a run's breach being replaced ("If successful,
    /// instead of breaching Archives, …", `run::access::try_replace_access`),
    /// so an `Effect::Breach` in it names the server the run breaches
    /// instead (Eru Ayase-Pessoa, Beatriz Friere Gonzalez) rather than
    /// starting a breach of its own inside the run, which CR 7.3.8 would
    /// delay. On the context because the replacement is resolved in one
    /// call and read nowhere else.
    pub replacing_breach: bool,
    /// Whether the copy a selection out of the Corp's Archives chose was
    /// facedown, for the `then` that acts on it — Hybrid Release's
    /// "install 1 **facedown** card from Archives" chooses a facedown copy,
    /// and the install took the first copy of that card, faceup or not.
    /// Two copies of one card with the same face are the same card to both
    /// players, so the face is all of "which copy". `None` outside such a
    /// `then`. On the context because the install it picks for parks its
    /// choice of server with the copy's position already found.
    pub selected_facedown: Option<bool>,
    /// Whether the card a selection's `then` acts as was chosen in the
    /// Runner's stack and is still there — Blueberry!™ Diesel's "add 1 of
    /// those cards to the bottom of your stack", where the card's name
    /// alone would find a copy in the grip or the heap first
    /// (`Effect::AddToDeck`). On the context, as `selected_facedown` is,
    /// because the effect it is for resolves in the same call.
    pub selected_in_stack: bool,
    /// The cards a nested cost just trashed, for what it pays for (CR
    /// 1.16.11a) — Kimberlite Field's "trash 1 installed Runner card with a
    /// printed install cost equal to or less than the printed rez cost of
    /// **the Corp card you trashed**" (`Amount::PaidCardPrintedCost`),
    /// World Tree's "search your stack for 1 card **of the same type**"
    /// (`CardFilter::SameTypeAsPaidCard`). Filled where an accepted paid
    /// choice resolves `if_paid`, off the payment's own events. On the
    /// context because the effect that reads it reads it before anything
    /// parks: a selection's filter is resolved as the selection is offered.
    pub paid_with: Vec<CardId>,
    /// Which printed paid ability of the acting card is being used or
    /// offered, for its use limit (`OncePerTurnKey::ability`, CR 9.3.6g)
    /// — set by the payer and by every site that asks whether it could be
    /// used (`engine::activate_ability`, `paid_ability`, `prevention`), so
    /// the offer and the use read one key. `None` for a trigger. On the
    /// context because a requirement is read and spent within the one
    /// resolution that uses the ability.
    pub ability: Option<u8>,
}

/// What `ResolutionContext::last_known` remembers of an install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastKnown {
    pub counters: u32,
    pub advancement_tokens: u32,
    /// The server a Corp install was in — Hype Machine's "the root of this
    /// server", after its "[trash]:" has taken it off the table.
    pub server: Option<ServerId>,
    /// A rig card's strength — Revolver's "Interface → [trash]: Break 1
    /// sentry subroutine", whose break is still a contest after its cost
    /// has trashed the program. CR 3.9.5g asks for the strength as the
    /// interface ability is used; once its trigger cost is paid the
    /// ability is independent of its source (CR 9.5.4), which is
    /// remembered as it last was (CR 1.12.6). Without it the break found
    /// no breaker in the rig, and the legal-action probe never offered it.
    pub strength: Option<i32>,
}

/// The acting install's numbers now, for a payer to put on the effect's
/// context before a cost can remove the install. `None` without an install
/// to remember.
pub(crate) fn last_known(state: &GameState, ctx: &ResolutionContext<'_>, registry: &CardRegistry) -> Option<LastKnown> {
    ctx.acting_install?;
    let counters = counters_on_acting(state, registry, ctx)?;
    Some(LastKnown {
        counters,
        advancement_tokens: advancement_tokens_of(state, ctx).unwrap_or(0),
        server: acting_corp_install(state, ctx).map(|installed| installed.server),
        strength: acting_rig_card(state, ctx).map(|breaker| continuous::breaker_strength(state, registry, breaker)),
    })
}

/// The server `ctx`'s Corp install is in, or was in when its own cost took
/// it off the table.
fn acting_server(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<ServerId> {
    acting_corp_install(state, ctx).map(|installed| installed.server).or_else(|| remembered(state, ctx).and_then(|known| known.server))
}

/// `acting_server`, or — for a card heard as it is trashed off the table —
/// the server it was trashed out of, which the trash states: a card text's
/// trash on the event, an access trash on the run that accessed it.
/// Vaporframe Fabricator's "the root of this server", read as it is trashed.
fn this_server_even_if_gone(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<ServerId> {
    acting_server(state, ctx).or_else(|| match ctx.triggering_event {
        Some(GameEvent::CardTrashed { card, install: Some(trashed), .. }) if Some(card) == ctx.acting_card => Some(trashed.server),
        Some(GameEvent::CardTrashedFromAccess { card, install: Some(_), .. }) if Some(card) == ctx.acting_card => state.active_run.as_ref().map(|run| run.server),
        _ => None,
    })
}

/// Whether `ctx`'s install was named and is no longer on the table — the
/// one case `last_known` is read in.
fn acting_install_has_left(state: &GameState, ctx: &ResolutionContext<'_>) -> bool {
    ctx.acting_install.is_some() && acting_corp_position(state, ctx).is_none() && acting_rig_position(state, ctx).is_none()
}

/// The most times an `Effect::Repeat` resolves its effect: no count in the
/// pool comes near it (Fully Operational's remotes), and a runaway amount
/// should not unroll without end.
const MAX_REPEATS: u32 = 32;

/// The key `ctx`'s use limits are kept under: the card, which copy, and
/// which of its paid abilities (`OncePerTurnKey`).
fn use_key(ctx: &ResolutionContext<'_>) -> OncePerTurnKey {
    OncePerTurnKey { card: ctx.acting_card.cloned(), install: ctx.acting_install, ability: ctx.ability }
}

impl<'a> ResolutionContext<'a> {
    /// The common case: a resolution attributed to `acting_card`, with no
    /// triggering event and nothing accumulated yet.
    /// This context, using `definition`'s paid ability `index` — the use
    /// limit's key names the printed ability (`ResolutionContext::ability`).
    pub fn using(mut self, definition: &crate::dsl::CardDefinition, index: usize) -> Self {
        self.ability = Some(definition.printed_ability(index));
        self
    }

    pub fn for_card(acting_card: Option<&'a CardId>) -> Self {
        ResolutionContext { acting_card, ..ResolutionContext::default() }
    }

    /// A trigger's resolution: attributed to `acting_card` and carrying the
    /// event that fired it.
    pub fn for_trigger(acting_card: Option<&'a CardId>, triggering_event: Option<&'a GameEvent>) -> Self {
        ResolutionContext { acting_card, triggering_event, ..ResolutionContext::default() }
    }

    /// A resolution attributed to one specific install of `acting_card` —
    /// an activated ability, or a trigger on an installed card.
    pub fn for_install(acting_install: InstallId, acting_card: &'a CardId) -> Self {
        ResolutionContext { acting_card: Some(acting_card), acting_install: Some(acting_install), ..ResolutionContext::default() }
    }

    /// A trigger's resolution on an installed card: `for_trigger` plus the
    /// install. `acting_install` is `None` for a source with no install.
    pub fn for_install_trigger(
        acting_install: Option<InstallId>,
        acting_card: Option<&'a CardId>,
        triggering_event: Option<&'a GameEvent>,
    ) -> Self {
        ResolutionContext { acting_card, acting_install, triggering_event, ..ResolutionContext::default() }
    }

    /// Rebuilds the context a parked resolution had when it parked —
    /// `PendingPaidChoice::source_install` and friends carry the install
    /// across the `PlayerAction` boundary for exactly this.
    pub fn for_parked(acting_install: Option<InstallId>, acting_card: Option<&'a CardId>) -> Self {
        ResolutionContext { acting_card, acting_install, ..ResolutionContext::default() }
    }

    /// The card a decision parked by this resolution is *attributed* to:
    /// the continuation's owner when there is one, else the acting card.
    /// Fills `prompting_card` on whatever gets parked; never `source_card`,
    /// which stays the acting card because resume reads it as such. See
    /// `prompting_card`.
    pub fn attributed_card(&self) -> Option<CardId> {
        self.prompting_card.or(self.acting_card).cloned()
    }
}

/// The Runner is about to draw `amount` cards: announced and parked
/// (`WouldHappen::Draw`), so that The Class Act's "the first time each turn
/// you would draw" resolves before they are drawn. An empty stack draws
/// nothing (CR 1.7.2c: the Runner never decks out), so there is nothing
/// about to happen and nothing is announced.
pub(crate) fn runner_would_draw(state: &mut GameState, registry: &CardRegistry, amount: u32, ctx: &mut ResolutionContext<'_>) -> Result<Vec<GameEvent>, RulesError> {
    if state.runner.stack.is_empty() || crate::rules::continuous::cannot(state, registry, crate::dsl::Prohibition::Draw) {
        return Ok(Vec::new());
    }
    // Genetics Pavilion's "more than 2 cards during each of their turns":
    // the draw is cut to what the turn's draws have left of the limit.
    let amount = match crate::rules::continuous::runner_draw_limit(state, registry).filter(|_| crate::rules::listeners::active_side(state) == Side::Runner) {
        Some(limit) => {
            let drawn = state.this_turn.times_when(crate::dsl::Trigger::OnCardDrawn, &crate::dsl::EventFilter::Whose(Side::Runner), Side::Runner);
            amount.min(limit.saturating_sub(drawn))
        }
        None => amount,
    };
    if amount == 0 {
        return Ok(Vec::new());
    }
    crate::rules::prevention::would(state, registry, WouldHappen::Draw { side: Side::Runner, amount }, ctx)
}

/// The Corp is about to draw `amount` cards: announced and parked as the
/// Runner's draws are, so that Daily Business Show's "the first time each
/// turn you would draw" resolves before they are drawn. From an empty R&D
/// the attempt is the deck-out it always was (`draw`, CR 1.7.2c), with
/// nothing about to happen to announce.
pub(crate) fn corp_would_draw(state: &mut GameState, registry: &CardRegistry, amount: u32, ctx: &mut ResolutionContext<'_>) -> Result<Vec<GameEvent>, RulesError> {
    if state.corp.r_and_d.is_empty() {
        return Ok(draw(state, Side::Corp, amount).0);
    }
    crate::rules::prevention::would(state, registry, WouldHappen::Draw { side: Side::Corp, amount }, ctx)
}

/// Draws `amount` cards for `side`, one at a time. Mirrors
/// `engine::draw_card_click`'s per-card pattern. An empty stack is a
/// silent stop for the Runner, who never decks out. The Corp loses: "The
/// Runner wins if the Corp is required to draw a card from R&D but cannot
/// because R&D is empty" (CR 1.7.2c). That is a failed attempt, not a
/// standing condition, so it is here rather than in `checkpoint`; it was a
/// silent stop for both, and Sprint or Spin Doctor on an empty R&D drew
/// nothing and played on. Called by `corp_would_draw` for an empty R&D,
/// and by `prevention::happen` once a draw has been announced.
pub(crate) fn draw(state: &mut GameState, side: Side, amount: u32) -> (Vec<GameEvent>, Vec<CardId>) {
    let mut events = Vec::new();
    let mut drawn_cards = Vec::new();
    for _ in 0..amount {
        let drawn = match side {
            Side::Corp => state.corp.r_and_d.pop(),
            Side::Runner => state.runner.stack.pop(),
        };
        match drawn {
            Some(card) => {
                drawn_cards.push(card.clone());
                match side {
                    Side::Corp => state.corp.hq.push(card),
                    Side::Runner => state.runner.grip.push(card),
                }
                events.push(GameEvent::CardDrawn { side });
            }
            None => {
                if side == Side::Corp {
                    events.extend(crate::rules::win::end_game(state, Side::Runner));
                }
                break;
            }
        }
    }
    (events, drawn_cards)
}

/// `draw`, and then which cards were drawn, each heard by whatever hears a
/// draw (`GameEvent::DrewCard`): once all are drawn, so a "whenever you
/// draw" resolves after the draw, not between its cards. Then the draw
/// itself (`GameEvent::DrawFinished`), if it drew anything.
pub(crate) fn draw_and_hear(state: &mut GameState, registry: &CardRegistry, side: Side, amount: u32) -> Result<Vec<GameEvent>, RulesError> {
    let (mut events, drawn) = draw(state, side, amount);
    let count = drawn.len() as u32;
    for card in drawn {
        crate::rules::dispatcher::emit(state, registry, &mut events, GameEvent::DrewCard { side, card })?;
    }
    // And the draw as a whole, once: "whenever you draw 1 or more cards".
    if count > 0 {
        crate::rules::dispatcher::emit(state, registry, &mut events, GameEvent::DrawFinished { side, count })?;
    }
    Ok(events)
}

/// Whose text the resolution is: the side of the card it is attributed to
/// (`ResolutionContext::attributed_card`), so a selection's `then` acting as
/// the Runner's resource is still Klevetnik's — "**your** next turn" is the
/// Corp's. The active player when no card says.
fn controller(ctx: &ResolutionContext<'_>, state: &GameState, registry: &CardRegistry) -> Side {
    ctx.prompting_card
        .or(ctx.acting_card)
        .and_then(|card| registry.get(card))
        .map_or_else(|| crate::rules::listeners::active_side(state), |card| card.side)
}

/// The Corp install `ctx` is acting as: by `acting_install` when it has one
/// (and `None` if that install has left play — never a sibling copy), else
/// the first install of `acting_card`. The four `acting_*` helpers below
/// are the only way effect resolution looks up "this card"; see
/// `ResolutionContext::acting_install` for why.
fn acting_corp_install<'s>(state: &'s GameState, ctx: &ResolutionContext<'_>) -> Option<&'s InstalledCard> {
    acting_corp_position(state, ctx).map(|position| &state.corp.installed[position])
}

fn acting_corp_install_mut<'s>(state: &'s mut GameState, ctx: &ResolutionContext<'_>) -> Option<&'s mut InstalledCard> {
    acting_corp_position(state, ctx).map(|position| &mut state.corp.installed[position])
}

/// The scored agenda `ctx` is acting as — by `acting_install` only, since
/// a score area can hold two copies of one agenda and only the install
/// handle tells them apart (Off the Books spending its own counters). In
/// either score area: a stolen agenda keeps a handle of its own, and
/// Project Vacheron's counters are on the copy the Runner stole. A handle
/// is never reused, so the two areas cannot both hold it.
fn acting_scored<'s>(state: &'s GameState, ctx: &ResolutionContext<'_>) -> Option<&'s crate::rules::state::ScoredAgenda> {
    let install = ctx.acting_install?;
    state.corp.scored_agendas.iter().chain(&state.runner.scored_agendas).find(|scored| scored.install_id == install)
}

fn acting_scored_mut<'s>(state: &'s mut GameState, ctx: &ResolutionContext<'_>) -> Option<&'s mut crate::rules::state::ScoredAgenda> {
    let install = ctx.acting_install?;
    state.corp.scored_agendas.iter_mut().chain(&mut state.runner.scored_agendas).find(|scored| scored.install_id == install)
}

/// Whether `ctx` is resolving as the Corp's identity — which has no
/// install, so every "this card" lookup that walks the table misses it.
/// The counter helpers fall through to `CorpState::identity_counters`
/// on this (AU Co.).
fn acting_is_corp_identity(state: &GameState, ctx: &ResolutionContext<'_>) -> bool {
    ctx.acting_install.is_none() && ctx.acting_card.is_some() && ctx.acting_card == state.corp.identity.as_ref()
}

/// `acting_is_corp_identity`'s twin: the counters a Runner identity hosts
/// (Ele "Smoke" Scovak's recurring credits) are `RunnerState::
/// identity_counters`.
fn acting_is_runner_identity(state: &GameState, ctx: &ResolutionContext<'_>) -> bool {
    ctx.acting_install.is_none() && ctx.acting_card.is_some() && ctx.acting_card == state.runner.identity.as_ref()
}

fn acting_corp_position(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<usize> {
    match ctx.acting_install {
        Some(install) => state.corp.installed.iter().position(|c| c.install_id == install),
        None => ctx.acting_card.and_then(|card| state.corp.installed.iter().position(|c| &c.card == card)),
    }
}

/// The rig card `ctx` is acting as — the Runner-side twin of
/// [`acting_corp_install`].
fn acting_rig_card<'s>(state: &'s GameState, ctx: &ResolutionContext<'_>) -> Option<&'s InstalledRunnerCard> {
    acting_rig_position(state, ctx).map(|position| &state.runner.rig[position])
}

/// The install the acting condition counter is hosted on, and whose it is
/// (`CardTarget::ConditionHost`).
fn condition_host(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<(Side, InstallId)> {
    let condition = ctx.acting_install.and_then(|handle| state.find_condition(handle))?;
    if state.find_corp_install(condition.host).is_some() {
        Some((Side::Corp, condition.host))
    } else {
        state.find_rig_install(condition.host).map(|_| (Side::Runner, condition.host))
    }
}

fn acting_rig_position(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<usize> {
    match ctx.acting_install {
        Some(install) => state.runner.rig.iter().position(|c| c.install_id == install),
        None => ctx.acting_card.and_then(|card| state.runner.rig.iter().position(|c| &c.card == card)),
    }
}

/// Trashes what a host's cost set aside and the ability that paid it left
/// there (CR 9.5.5: "trashed at the next checkpoint"), once nothing is
/// parked that could still put them elsewhere — asked as every action
/// ends (`engine::apply_action_once`). Only a rig card hosts cards this
/// way, and only its owner's, so they go to the heap. Not an event a card
/// hears as a trash by anybody (`by: None`), as before.
pub(crate) fn trash_set_aside_by_host(state: &mut GameState, events: &mut Vec<GameEvent>) {
    let parked = state.pending_decision.is_some() || state.pending_paid_choice.is_some() || state.pending_payment.is_some();
    if parked {
        return;
    }
    let Some(aside) = state.runner.set_aside_by_host.take() else { return };
    for card in aside.cards {
        state.runner.heap.push(card.clone());
        events.push(GameEvent::CardTrashed { side: Side::Runner, card, from: crate::dsl::TrashedFrom::Elsewhere, by: None, install: None, damage: None });
    }
}

/// Applies a single, already-resolved `Effect` to `state` in place.
///
/// A deliberate new hybrid mutation convention: mutate-in-place like
/// `damage::apply_damage`/`run::access_server` (the caller has already
/// cloned/validated phase, so this never needs to reclone), but fallible
/// unlike them — some `Effect` arms genuinely can fail against a
/// well-formed state (`TrashCard` naming a target that isn't where it's
/// claimed to be) while others structurally cannot.
///
/// `acting_card` identifies which card is resolving this effect: for
/// `BoostStrength`/`BreakSubroutines` it's specifically "whichever Runner
/// rig card activated the ability" (`RulesError::UnresolvedCardTarget` if
/// `None`); for `TrashCard(CardTarget::ThisCard)` it's simply "the card this
/// effect is printed on" (Corp or Runner alike), resolved via
/// `trash_this_card` — `RulesError::MissingActingCardContext` if `None`.
/// Callers that aren't resolving a specific card's own ability/trigger
/// (subroutine resolution) pass `None`.
pub fn evaluate_effect(
    state: &mut GameState,
    effect: &Effect,
    ctx: &mut ResolutionContext<'_>,
    registry: &CardRegistry,
) -> Result<Vec<GameEvent>, RulesError> {
    let acting_card = ctx.acting_card;
    match effect {
        Effect::GainCredits(side, amount) => gain_credits_from_ability(state, registry, *side, *amount, ctx),

        // Damage, a tag and the trash of an installed card are each about to
        // happen before they happen: `rules::prevention` is the one door.
        Effect::DealDamage(damage_type, amount) => {
            prevention::would(state, registry, WouldHappen::Damage { kind: *damage_type, amount: *amount as u32 }, ctx)
        }

        Effect::ModifyStrength { delta, ice: which, duration } => {
            let source = |fallback: &CardId| acting_card.cloned().unwrap_or_else(|| fallback.clone());
            // "The rezzed ice gets +3 strength for the remainder of that run"
            // (Brasília Government Grid): the Corp install resolving, which
            // need not be encountered — a rez during a run comes as the ice
            // is approached.
            if *which == crate::dsl::StrengthOf::This {
                let install = ctx.acting_install.filter(|install| state.corp.installed.iter().any(|c| c.install_id == *install && c.slot == crate::rules::state::InstallSlot::Ice));
                let (Some(install), Some(card_id)) = (install, acting_card.cloned()) else { return Err(RulesError::UnresolvedCardTarget) };
                let until = lingering::until(state, *duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
                state.lingering.push(LingeringEffect { what: Lingering::Strength(*delta), on: On::Install(install), until, source: ctx.attributed_card().unwrap_or_else(|| card_id.clone()) });
                return Ok(Vec::new());
            }
            // "All ice protecting this server" (Helheim Servers): the
            // server, asked at every read, as `EachIce` is every server.
            if *which == crate::dsl::StrengthOf::ProtectingThisServer {
                let server = ctx.acting_install.and_then(|install| state.find_corp_install(install)).map(|card| card.server).ok_or(RulesError::UnresolvedCardTarget)?;
                let card_id = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
                let until = lingering::until(state, *duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
                state.lingering.push(LingeringEffect { what: Lingering::Strength(*delta), on: On::Server(server), until, source: card_id });
                return Ok(Vec::new());
            }
            // "All icebreakers … during this run" (Lean and Mean): every
            // icebreaker the Runner has, asked at every read.
            if *which == crate::dsl::StrengthOf::EachIcebreaker {
                let card_id = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
                let until = lingering::until(state, *duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
                state.lingering.push(LingeringEffect { what: Lingering::Strength(*delta), on: On::Icebreakers, until, source: card_id });
                return Ok(Vec::new());
            }
            // "Each piece of ice … for the remainder of this run" (ezaM):
            // every piece of ice, the ones installed later too, which is
            // `On::EachIce` asked at every read — not one entry per ice.
            if *which == crate::dsl::StrengthOf::EachIce {
                let until = lingering::until(state, *duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
                let encountered = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).cloned();
                let fallback = encountered.as_ref().map_or_else(|| CardId(String::new()), |ice| ice.card_id.clone());
                state.lingering.push(LingeringEffect { what: Lingering::Strength(*delta), on: On::EachIce, until, source: source(&fallback) });
                return Ok(encountered
                    .map(|ice| GameEvent::IceStrengthModified { new_strength: continuous::ice_strength(state, registry, &ice), card_id: ice.card_id, delta: *delta })
                    .into_iter()
                    .collect());
            }
            let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
            if run.phase != RunPhase::EncounterIce {
                return Err(RulesError::NotInEncounter);
            }
            let position = run.position;
            // `NotInEncounter` doubles as the defensive fallback here if
            // `position` were ever out of bounds — an invariant violation
            // that shouldn't happen while `phase == EncounterIce`, but
            // `.get` avoids a raw-index panic regardless.
            let ice = run.ice.get(position).ok_or(RulesError::NotInEncounter)?;
            let card_id = ice.card_id.clone();
            // "For the remainder of this encounter" (Leech). This wrote the
            // delta into `RunIce::current_strength`, where nothing took it
            // back out, so it lasted the run.
            let until = lingering::until(state, *duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let (on, source) = (ice.install_id, source(&card_id));
            state.lingering.push(LingeringEffect { what: Lingering::Strength(*delta), on: On::Install(on), until, source });
            let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
            let new_strength = continuous::ice_strength(state, registry, &run.ice[position]);
            Ok(vec![GameEvent::IceStrengthModified { card_id, new_strength, delta: *delta }])
        }

        Effect::DrawCards(side, amount) => {
            // Either side's draw is about to happen first, so that what
            // hears it (The Class Act, Daily Business Show) resolves before
            // the cards move (`WouldHappen::Draw`).
            match side {
                Side::Runner => runner_would_draw(state, registry, *amount, ctx),
                Side::Corp => corp_would_draw(state, registry, *amount, ctx),
            }
        }

        Effect::EndTheRun => {
            // Ending a run that has already ended is a no-op, not an
            // error: a card's own text can reach here twice (Biawak's
            // second subroutine after its first ended the run), and an
            // `Err` there fails the whole action that got here — which,
            // when that action is the confirmation of a parked selection,
            // leaves a decision nothing can resolve. The view-path sweep
            // found exactly that at seed 19 as 10,000 fruitless toggles.
            if state.active_run.is_none() {
                return Ok(Vec::new());
            }
            // Subroutines on this ice cannot end the run (Banner): while
            // they resolve, an "end the run" does nothing and the rest of
            // them go on (CR 1.2.2).
            if crate::rules::run::resolving_subroutines_of(state)
                .is_some_and(|ice| continuous::cannot_install(state, registry, crate::dsl::Prohibition::EndTheRun, ice))
            {
                return Ok(Vec::new());
            }
            // A standing prevention is asked first (Shred).
            if let Some(events) = prevention::run_ending(state, registry, ctx)? {
                return Ok(events);
            }
            // A Corp card's "end the run" can be prevented by an interrupt
            // (Lucky Charm), which is asked when one could be used.
            if carried_out_by(registry, ctx) == Some(Side::Corp)
                && let Some(server) = state.active_run.as_ref().map(|run| run.server)
            {
                let what = WouldHappen::RunEnds { server };
                if prevention::could_prevent(state, registry, &what) {
                    return prevention::would(state, registry, what, ctx);
                }
            }
            end_the_run(state, registry)
        }

        Effect::GiveTags(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            prevention::would(state, registry, WouldHappen::Tags { amount }, ctx)
        }

        Effect::RemoveTags(amount) => {
            // The event reports what actually came off, not what was asked
            // for: a trigger keyed on a tag being removed (Synapse Global)
            // must not fire on a request that removed nothing.
            let removed = state.runner.tags.min(resolve_amount(amount, ctx, state, registry));
            state.runner.tags -= removed;
            let by = acting_side(acting_card, registry);
            let event = GameEvent::TagsRemoved { side: Side::Runner, amount: removed, by };
            // Dispatched here rather than from the caller, for the same
            // reason `DamageTaken` is: the event is produced deep in an
            // effect and returned, and Synapse Global: Faster than Thought
            // reacts to it.
            let mut events = vec![event.clone()];
            events.extend(dispatcher::dispatch_event(state, registry, &event)?);
            Ok(events)
        }

        Effect::GiveBadPublicity(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            // Taking none is not taking bad publicity: Editorial Division
            // must not hear a Luana Campos that hosted nothing.
            if amount == 0 {
                return Ok(Vec::new());
            }
            // About to be taken, so Broadcast Square may prevent it
            // (`prevention::would`, which takes what is left and announces
            // it for Editorial Division).
            crate::rules::prevention::would(state, registry, crate::rules::WouldHappen::BadPublicity { amount }, ctx)
        }

        Effect::RemoveBadPublicity(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            state.corp.bad_publicity = state.corp.bad_publicity.saturating_sub(amount);
            Ok(vec![GameEvent::BadPublicityRemoved { amount }])
        }

        Effect::RemoveFromGame(CardTarget::ThisCard) => remove_this_card_from_game(state, registry, ctx),
        // Ashen Epilogue's "remove the top 5 cards of your stack from the
        // game", one card at a time as `Mill` trashes; an empty
        // deck has nothing to remove.
        Effect::RemoveFromGame(CardTarget::TopOfStack { side, zone }) => {
            let (deck, removed) = match (side, zone) {
                (Side::Runner, StackZone::Stack) => (&mut state.runner.stack, &mut state.runner.removed_from_game),
                (Side::Corp, StackZone::RAndD) => (&mut state.corp.r_and_d, &mut state.corp.removed_from_game),
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            let Some(card) = deck.pop() else { return Ok(Vec::new()) };
            removed.push(card.clone());
            Ok(vec![GameEvent::CardRemovedFromGame { side: *side, card }])
        }
        // Gachapon's "remove the rest from the game": what the controller
        // still has set aside, in the order it was set aside.
        Effect::RemoveFromGame(CardTarget::SetAside) => {
            let side = carried_out_by(registry, ctx).ok_or(RulesError::MissingActingCardContext)?;
            let (set_aside, removed) = match side {
                Side::Runner => (&mut state.runner.set_aside, &mut state.runner.removed_from_game),
                Side::Corp => (&mut state.corp.set_aside, &mut state.corp.removed_from_game),
            };
            let cards = std::mem::take(set_aside);
            removed.extend(cards.iter().cloned());
            Ok(cards.into_iter().map(|card| GameEvent::CardRemovedFromGame { side, card }).collect())
        }
        Effect::RemoveFromGame(_) => Err(RulesError::UnresolvedCardTarget),

        // Corporate Defector's "reveal that card": the card the basic
        // action drew, if it is still in the hand it was drawn to — or,
        // heard as a draw, the one card it is (Find the Truth's "whenever
        // you draw a card, reveal that card").
        Effect::Reveal(target @ (CardTarget::DrawnCard | CardTarget::Drawn { .. })) => {
            let (side, card) = match (target, ctx.triggering_event) {
                // Written in as a "may" parked (Bug's paid choice).
                (CardTarget::Drawn { side, card }, _) => (side, card),
                (_, Some(GameEvent::BasicDrawActionTaken { side, card: Some(card) }) | Some(GameEvent::DrewCard { side, card })) => (side, card),
                _ => return Ok(Vec::new()),
            };
            let in_hand = match side {
                Side::Corp => state.corp.hq.contains(card),
                Side::Runner => state.runner.grip.contains(card),
            };
            if !in_hand {
                return Ok(Vec::new());
            }
            let (side, card) = (*side, card.clone());
            let by = controller(ctx, state, registry);
            reveal(state, side, &card, true);
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side, card, by })?;
            Ok(events)
        }
        // A Corp card the Runner accessed and passed on, wherever it is
        // now: what the Corp learns is which card it was.
        Effect::Reveal(target @ (CardTarget::AccessedCard | CardTarget::Accessed(_))) => {
            let card = match (target, ctx.triggering_event) {
                (CardTarget::Accessed(card), _) => card.clone(),
                // Neutralize All Threats' "reveal it", as it is accessed.
                (_, Some(GameEvent::AccessPassed { card, .. } | GameEvent::CardAccessed { card, .. })) => card.clone(),
                _ => return Ok(Vec::new()),
            };
            let in_hand = state.corp.hq.contains(&card);
            let by = controller(ctx, state, registry);
            reveal(state, Side::Corp, &card, in_hand);
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: Side::Corp, card, by })?;
            Ok(events)
        }
        // Equivocation's "reveal the top card of R&D": the card stays where
        // it is, and both players now know it. Not `in_hand`, so it goes on
        // no list of revealed cards in a hand.
        Effect::Reveal(CardTarget::TopOfStack { side, zone }) => {
            let deck = match (side, zone) {
                (Side::Runner, StackZone::Stack) => &state.runner.stack,
                (Side::Corp, StackZone::RAndD) => &state.corp.r_and_d,
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            let Some(card) = deck.last().cloned() else { return Ok(Vec::new()) };
            let side = *side;
            let by = controller(ctx, state, registry);
            reveal(state, side, &card, false);
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side, card, by })?;
            Ok(events)
        }
        Effect::Reveal(_) => Err(RulesError::UnresolvedCardTarget),

        // Every card in the hand, revealed as `RevealAtRandom` reveals one.
        Effect::RevealHand(side) => {
            let hand = match side {
                Side::Corp => state.corp.hq.clone(),
                Side::Runner => state.runner.grip.clone(),
            };
            let by = controller(ctx, state, registry);
            let mut events = Vec::new();
            for card in hand {
                reveal(state, *side, &card, true);
                dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: *side, card, by })?;
            }
            Ok(events)
        }

        // The card chosen, still installed and facedown, revealed by the
        // Runner and remembered.
        // Through the prevention door (Zaibatsu Loyalty), which announces it
        // and makes it happen (`expose`) if nobody prevents it.
        Effect::Expose => {
            let install = ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?;
            if !state.corp.installed.iter().any(|installed| installed.install_id == install && !installed.rezzed) {
                return Ok(Vec::new());
            }
            prevention::would(state, registry, WouldHappen::Expose { install }, ctx)
        }

        // About the chooser: the selection's prompter inside its `then`,
        // the acting install otherwise.
        // An identity has no install, so its choice is its player's, by the
        // card (`On::Player`, as Tsakhia's server is). A choice replaces
        // what the same copy last chose of its kind: "the type you last
        // named".
        Effect::Remember { what, until } => {
            let chooser = ctx.prompting_install.or(ctx.acting_install);
            let source = ctx.prompting_card.or(acting_card).ok_or(RulesError::MissingActingCardContext)?.clone();
            let controller = registry.get(&source).map(|definition| definition.side).ok_or(RulesError::MissingActingCardContext)?;
            let on = match chooser {
                Some(chooser) => crate::rules::lingering::On::Install(chooser),
                None if registry.get(&source).is_some_and(|definition| definition.card_type == crate::dsl::CardType::Identity) => crate::rules::lingering::On::Player(controller),
                None => return Err(RulesError::MissingActingCardContext),
            };
            let what = match what {
                crate::dsl::Remembered::SelectedCard => Lingering::ChosenCard(ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?),
                crate::dsl::Remembered::CardType(card_type) => Lingering::ChosenCardType(card_type.clone()),
                crate::dsl::Remembered::IceType(ice_type) => Lingering::ChosenIceType(*ice_type),
                crate::dsl::Remembered::EncounteredIce => Lingering::ChosenCard(
                    state
                        .active_run
                        .as_ref()
                        .filter(|run| run.phase == crate::rules::run::RunPhase::EncounterIce)
                        .and_then(|run| run.ice.get(run.position))
                        .map(|ice| ice.install_id)
                        .ok_or(RulesError::NotInEncounter)?,
                ),
                crate::dsl::Remembered::ApproachedIce => Lingering::ChosenCard(
                    state
                        .active_run
                        .as_ref()
                        .filter(|run| run.phase == crate::rules::run::RunPhase::ApproachIce)
                        .and_then(|run| run.ice.get(run.position))
                        .map(|ice| ice.install_id)
                        .ok_or(RulesError::NoActiveRun)?,
                ),
            };
            let until = crate::rules::lingering::until(state, *until, controller, chooser)?;
            state.lingering.retain(|kept| !(kept.on == on && kept.source == source && std::mem::discriminant(&kept.what) == std::mem::discriminant(&what)));
            state.lingering.push(LingeringEffect { what, on, until, source });
            Ok(Vec::new())
        }

        Effect::Used(requirement) => {
            let side = acting_side(acting_card, registry);
            consume_requirement(state, requirement, side, ctx);
            Ok(Vec::new())
        }

        Effect::TrashCard(target) => {
            // Hosted, uninstalled cards (Bling's) have no prevention
            // window of their own and no single owner: each goes to its
            // own side's discard pile.
            if matches!(target, CardTarget::HostedOnThisCard) {
                let mut events = trash_hosted_cards(state, registry, ctx)?;
                events.extend(dispatch_trashes(state, registry, &events)?);
                return Ok(events);
            }
            // Only an installed card's trash can be prevented, and only
            // then is it resolved to a handle first: with nobody to ask,
            // the target is trashed the way it always was.
            match installed_target(state, registry, target, ctx) {
                // A card its trasher cannot trash (CR 1.2.2, Jarogniew
                // Mercs): the text does nothing to it.
                Some(WouldHappen::Trash { install, by: Some(by), .. }) if !continuous::may_trash(state, registry, install, by) => Ok(Vec::new()),
                Some(what) if prevention::could_prevent(state, registry, &what) => prevention::would(state, registry, what, ctx),
                _ => {
                    let mut events = trash_card(state, registry, target, ctx)?;
                    events.extend(dispatch_trashes(state, registry, &events)?);
                    emit_grip_or_stack_batch(state, registry, &mut events)?;
                    Ok(events)
                }
            }
        }

        Effect::Prevent(word) => {
            let before = state.pending_prevention.as_ref().map_or(0, |pending| pending.prevented);
            let events = prevention::prevent(state, registry, word)?;
            ctx.prevented = state.pending_prevention.as_ref().map_or(0, |pending| pending.prevented).saturating_sub(before);
            Ok(events)
        }
        Effect::IncreaseAboutToResolve { by, then } => {
            let by = resolve_amount(by, ctx, state, registry);
            prevention::increase_draw(state, by, then.as_deref(), ctx)
        }

        Effect::AddCounters(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            // A virus card's own counters are virus counters (Surge's "that
            // program": Cookbook's and Hivemind's are placed this way).
            if let Some(position) = acting_rig_position(state, ctx) {
                let turn = state.turn;
                let installed = &mut state.runner.rig[position];
                if registry.get(&installed.card).and_then(|card| card.counter_kind) == Some(crate::dsl::CounterKind::Virus) {
                    note_virus_placed(installed, turn, amount);
                }
            }
            modify_counters(state, ctx, i64::from(amount))
        }

        Effect::RemoveCounters(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            if let Some((position, kind)) = acting_rig_counters(state, registry, ctx) {
                let amount = amount.min(crate::rules::pending_choice::counters_on(state, registry, position, kind));
                return crate::rules::pending_choice::spend_counters_on(state, registry, position, kind, amount);
            }
            modify_counters(state, ctx, -i64::from(amount))
        }

        // A rig card's virus counters are its own counters or the ones
        // beside them (`pending_choice::virus_on`); any other card's are
        // its own, as `AddCounters` places them.
        Effect::AddVirusCounters(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            let Some(position) = acting_rig_position(state, ctx) else { return modify_counters(state, ctx, i64::from(amount)) };
            let turn = state.turn;
            let installed = &mut state.runner.rig[position];
            let own = registry.get(&installed.card).and_then(|card| card.counter_kind) == Some(crate::dsl::CounterKind::Virus);
            let held = if own { &mut installed.counters } else { &mut installed.virus_counters };
            *held = held.saturating_add(amount);
            note_virus_placed(installed, turn, amount);
            Ok(vec![GameEvent::CountersAdded { card: installed.card.clone(), amount }])
        }
        Effect::RemoveVirusCounters(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            let Some(position) = acting_rig_position(state, ctx) else { return modify_counters(state, ctx, -i64::from(amount)) };
            let amount = amount.min(crate::rules::pending_choice::counters_on(state, registry, position, crate::dsl::CounterKind::Virus));
            crate::rules::pending_choice::spend_counters_on(state, registry, position, crate::dsl::CounterKind::Virus, amount)
        }

        Effect::TakeAllCountersAsCredits(side) => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let current = counters_of(state, ctx).ok_or_else(|| RulesError::CardNotEligibleForCounters(card_id.clone()))?;
            let mut events = modify_counters(state, ctx, -i64::from(current))?;
            events.extend(gain_credits_from_ability(state, registry, *side, current, ctx)?);
            Ok(events)
        }


        Effect::TrashCurrentlyAccessedCard => run::trash_currently_accessed_card_without_cost(state, registry),
        Effect::ForgoAccess => {
            if let Some(crate::rules::run::AccessPhase::Imminent { forgone, .. }) = state.active_run.as_mut().and_then(|run| run.access_state.as_mut()).map(|access| &mut access.phase) {
                *forgone = true;
            }
            Ok(Vec::new())
        }
        Effect::RemoveCurrentlyAccessedCardFromGame => run::move_currently_accessed_card(state, registry, run::AccessedTo::RemovedFromGame),

        Effect::DerezCard(target) => {
            let (install, card_id, _server) = resolve_corp_installed_target(state, target, ctx)?;
            let installed = state
                .corp
                .installed
                .iter_mut()
                .find(|c| c.install_id == install)
                .ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            // A faceup agenda is neither rezzed nor unrezzed (CR 8.1.1).
            if installed.rezzed && !installed.is_rezzed(registry) {
                return Ok(Vec::new());
            }
            // Whose card derezzed it: a selection's `then` resolves as the
            // ice it chose, so the card still talking is the prompting one
            // (Emergency Shutdown's "derez 1 installed piece of ice").
            let by = ctx.prompting_card.and_then(|card| registry.get(card)).map(|card| card.side).or_else(|| carried_out_by(registry, ctx));
            let mut events = Vec::new();
            if let Some(derezzed) = derez(state, install, by) {
                dispatcher::emit(state, registry, &mut events, derezzed)?;
            }
            Ok(events)
        }

        // Each install chosen, in the order installed, each rez taking as
        // much of the total discount as it costs; the rest is paid.
        Effect::RezLoweringTotal { among, by } => {
            let crate::dsl::CardFilter::AmongInstalls(chosen) = among else { return Ok(Vec::new()) };
            let mut left = resolve_amount(by, ctx, state, registry);
            let mut rezzes = Vec::new();
            for installed in state.corp.installed.iter().filter(|card| chosen.contains(&card.install_id) && !card.rezzed) {
                let Some(definition) = registry.get(&installed.card) else { continue };
                let cost = (definition.cost as i32 + crate::rules::continuous::rez_cost_delta(state, registry, installed.install_id)).max(0) as u32;
                let discount = cost.min(left);
                left -= discount;
                rezzes.push(Effect::RezInstalled { install: installed.install_id, pay_cost: true, discount: Amount::Fixed(discount), refuse_unaffordable: false });
            }
            evaluate_sequence(state, &rezzes, ctx, registry)
        }

        Effect::ShuffleHqIntoRnDKeepingAtRandom(keep) => {
            let mut keep = (resolve_amount(keep, ctx, state, registry) as usize).min(state.corp.hq.len());
            let mut kept = Vec::new();
            while keep > 0 {
                let index = (state.next_u64() % state.corp.hq.len() as u64) as usize;
                kept.push(state.corp.hq.remove(index));
                keep -= 1;
            }
            let mut cards = std::mem::replace(&mut state.corp.hq, kept);
            state.corp.r_and_d.append(&mut cards);
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(Vec::new())
        }

        // Each rig card a `ForEach` names (Apocalypse), off the rig with
        // its record whole; a handle no longer in the rig is passed over.
        Effect::TurnFacedown(target) => {
            let install = match target {
                CardTarget::Install(install) => Some(*install),
                CardTarget::RunnerRig(card) => state.runner.rig.iter().find(|installed| &installed.card == card).map(|installed| installed.install_id),
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            if let Some(install) = install {
                crate::rules::engine::turn_runner_card_facedown(state, install);
            }
            Ok(Vec::new())
        }

        Effect::GainCreditsPerCounter { side, credits_per_counter } => {
            acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let current = counters_on_acting(state, registry, ctx).unwrap_or(0);
            let amount = current.saturating_mul(*credits_per_counter);
            gain_credits_from_ability(state, registry, *side, amount, ctx)
        }

        Effect::SwapThisWithSelectedFromGrip => {
            let incoming = ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let outgoing = ctx.prompting_install.ok_or(RulesError::MissingActingCardContext)?;
            crate::rules::engine::swap_rig_card_with_grip_card(state, registry, outgoing, &incoming)
        }

        Effect::SwapScoredAgenda { yours: None, that_agenda: Some(that_agenda) } => {
            // Nothing chosen ("you may") is a selection confirmed empty,
            // which runs its `then` with no agenda of the Corp's to name.
            let Some(corp) = ctx.acting_install.and_then(|corps| state.corp.scored_agendas.iter().position(|scored| scored.install_id == corps)) else {
                return Ok(Vec::new());
            };
            // The copy just stolen is the last of its name in the Runner's
            // score area, and it may be gone already (another card's
            // reaction to the same steal): then there is nothing to swap.
            let CardFilter::AmongCards(stolen) = that_agenda else { return Ok(Vec::new()) };
            let Some(runner) = state.runner.scored_agendas.iter().rposition(|scored| stolen.contains(&scored.card) && scored.as_agenda.is_none()) else {
                return Ok(Vec::new());
            };
            // A condition counter on the Corp's agenda moves with it to
            // another zone, and is trashed (CR 10.1.4): Political Graffiti.
            let left = state.corp.scored_agendas[corp].install_id;
            std::mem::swap(&mut state.corp.scored_agendas[corp], &mut state.runner.scored_agendas[runner]);
            Ok(trash_conditions_on(state, left))
        }

        Effect::SwapScoredAgenda { yours: None, that_agenda: None } => {
            let yours = ctx.acting_install.ok_or(RulesError::MissingActingCardContext)?;
            let theirs = Effect::PromptChooseCards {
                side: Side::Corp,
                source: crate::dsl::CardZoneRef::OpponentScoreArea,
                filter: crate::dsl::CardFilter::Any,
                min: 1,
                max: 1,
                reveal: false,
                shuffle_after: false,
                destination: None,
                then: Some(Box::new(Effect::SwapScoredAgenda { yours: Some(yours), that_agenda: None })),
                count: None,
                up_to: None,
            };
            evaluate_effect(state, &theirs, ctx, registry)
        }

        Effect::SwapScoredAgenda { yours: Some(yours), .. } => {
            let theirs = ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let corp = state.corp.scored_agendas.iter().position(|scored| scored.install_id == *yours).ok_or(RulesError::MissingActingCardContext)?;
            let runner = state.runner.scored_agendas.iter().position(|scored| scored.card == theirs).ok_or(RulesError::MissingActingCardContext)?;
            std::mem::swap(&mut state.corp.scored_agendas[corp], &mut state.runner.scored_agendas[runner]);
            Ok(trash_conditions_on(state, *yours))
        }

        Effect::SwapInstalledIce(a, b) => {
            // Legal mid-run: `run::follow_ice_swap` keeps the Runner's
            // position, or the encountered ice, as CR 6.2.7 says, and
            // `run::reconcile_ice` rebuilds the list. This used to be refused
            // outright (`CannotSwapIceDuringActiveRun`) because the list
            // was a snapshot that could not follow a swap.
            for id in [a, b] {
                if state.find_corp_install(*id).is_none() {
                    return Err(RulesError::InstallNotFound(*id));
                }
            }
            let pos_a =
                state.corp.installed.iter().position(|c| c.install_id == *a).expect("checked above");
            let pos_b =
                state.corp.installed.iter().position(|c| c.install_id == *b).expect("checked above");
            let (card_a, card_b) =
                (state.corp.installed[pos_a].card.clone(), state.corp.installed[pos_b].card.clone());
            let (server_a, slot_a) = (state.corp.installed[pos_a].server, state.corp.installed[pos_a].slot);
            let (server_b, slot_b) = (state.corp.installed[pos_b].server, state.corp.installed[pos_b].slot);
            state.corp.installed[pos_a].server = server_b;
            state.corp.installed[pos_a].slot = slot_b;
            state.corp.installed[pos_b].server = server_a;
            state.corp.installed[pos_b].slot = slot_a;
            // And their places in the list, which is the order of a
            // server's ice: two pieces protecting one server traded nothing
            // above, and each now stands where the other stood (Mandatory
            // Seed Replacement's rearrangement within a server).
            state.corp.installed.swap(pos_a, pos_b);
            // Both handles and both identities: `Trigger` dispatch is
            // keyed by `CardId`, and the handles are what let
            // `masking::mask_event_for_player` strike an identity the
            // Runner may not learn while keeping the fact that these two
            // installs traded places — which is on the table for anyone to
            // see, and which no `PlayerAction` names.
            let mut events = vec![GameEvent::IceSwapped { a: *a, b: *b, a_card: Some(card_a), b_card: Some(card_b) }];
            // The run keeps its position or follows the encountered ice,
            // as the step it is in says (CR 6.2.7).
            events.extend(crate::rules::run::follow_ice_swap(state, registry, *a, *b)?);
            Ok(events)
        }

        Effect::InstallFromZoneIgnoringCost { card_id, origin_zone, into, slot, insert_after, rez, then } => {
            // Archives is a `Vec<ArchivedCard>` while HQ is a plain
            // `Vec<CardId>`, so the removal is done per-zone rather than
            // through one shared `&mut Vec<CardId>` handle. Orientation is
            // irrelevant here — the card is leaving Archives entirely.
            let removed = match origin_zone {
                crate::dsl::CardZoneRef::OwnHq => {
                    state.corp.hq.iter().position(|c| c == card_id).map(|pos| {
                        state.corp.hq.remove(pos);
                    })
                }
                crate::dsl::CardZoneRef::OwnArchives => {
                    state.corp.archives.iter().position(|c| &c.card == card_id).map(|pos| {
                        state.corp.archives.remove(pos);
                    })
                }
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            removed.ok_or_else(|| RulesError::CardNotInHand { side: Side::Corp, card: card_id.clone() })?;

            let card_def =
                registry.get(card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
            let resolved_slot = slot.unwrap_or(match card_def.card_type {
                crate::dsl::CardType::Ice(_) => crate::rules::InstallSlot::Ice,
                _ => crate::rules::InstallSlot::Root,
            });
            // An authored `slot: Ice` with a filter that admits a non-ICE
            // would otherwise put an agenda in the ICE column; same guard
            // `engine::install_card` applies to the player's own installs.
            if resolved_slot == crate::rules::InstallSlot::Ice && !matches!(card_def.card_type, crate::dsl::CardType::Ice(_)) {
                return Err(RulesError::CardTypeMismatch { card: card_id.clone(), expected: "ice" });
            }
            let creates = crate::rules::engine::creates_server(state, *into);
            let install_id = state.allocate_install_id();
            let new_card = crate::rules::InstalledCard {
                card: card_id.clone(),
                install_id,
                server: *into,
                slot: resolved_slot,
                // "Install only faceup" (Sacrifice Zone Expansion) holds
                // for an install by a card's text too.
                rezzed: card_def.installs_faceup,
                advancement_tokens: 0,
                counters: 0,
                installed_this_turn: true,
                seen_by_runner: false,
                this_turn: Default::default(),
                host: None,
            };
            match insert_after {
                Some(host) => {
                    let host_pos = state.corp.installed.iter().position(|c| c.install_id == *host);
                    match host_pos {
                        Some(i) => state.corp.installed.insert(i + 1, new_card),
                        None => state.corp.installed.push(new_card),
                    }
                }
                None => state.corp.installed.push(new_card),
            }
            // Emitted, not returned bare: an install by a card's text is an
            // install, and "the first time each turn you install a card"
            // (Haas-Bioroid: Engineering the Future) hears it. It did not —
            // Brân 1.0's install went unheard and the identity then paid for
            // the turn's *second* install as its first — until
            // `dispatcher::audit` refused the undispatched event.
            let mut events = Vec::new();
            if creates {
                dispatcher::emit(state, registry, &mut events, GameEvent::ServerCreated { server: *into })?;
            }
            dispatcher::emit(
                state,
                registry,
                &mut events,
                GameEvent::CardInstalled {
                    side: Side::Corp,
                    install: install_id,
                    card: Some(card_id.clone()),
                    server: *into,
                    from_hq: matches!(origin_zone, crate::dsl::CardZoneRef::OwnHq),
                },
            )?;
            // Howler's "install **and rez**", ignoring all costs.
            if *rez && state.find_corp_install(install_id).is_some_and(|installed| !installed.rezzed) {
                events.extend(evaluate_effect(state, &Effect::RezInstalled { install: install_id, pay_cost: false, discount: Amount::Fixed(0), refuse_unaffordable: false }, ctx, registry)?);
            }
            if let Some(then) = then {
                events.extend(evaluate_effect(state, &(**then).clone().with_each_install(install_id), ctx, registry)?);
            }
            Ok(events)
        }

        Effect::DrawCardsAmount(side, amount) => {
            let resolved = resolve_amount(amount, ctx, state, registry);
            evaluate_effect(state, &Effect::DrawCards(*side, resolved), ctx, registry)
        }

        Effect::InstallRunnerCardFromZone { from, discount, if_installed } => {
            use crate::rules::engine::{can_install_runner_card_from_zone_with_discount, install_runner_card_from_zone_with_discount, RunnerCardSource};
            let source = match from {
                crate::dsl::CardZoneRef::OwnHeap => RunnerCardSource::Heap,
                crate::dsl::CardZoneRef::OwnSetAside => RunnerCardSource::SetAside,
                // Adam's directives, installed as the game begins.
                crate::dsl::CardZoneRef::Brought => RunnerCardSource::Brought,
                // The card a search found — World Tree's "Install the card
                // you found, paying 3[credit] less"; one it cannot afford
                // stays in the stack (CR 1.16.4b).
                crate::dsl::CardZoneRef::OwnStack => RunnerCardSource::Stack,
                // Diana's Hunt's "install 1 program from your grip, ignoring
                // all costs", which needs the discount and the rider that
                // `InstallRunnerCardFromGrip` has neither of.
                crate::dsl::CardZoneRef::OwnGrip => RunnerCardSource::Grip,
                // The cards hosted on the install that parked the choice.
                crate::dsl::CardZoneRef::HostedOnSource => RunnerCardSource::Hosted(ctx.acting_install.ok_or(RulesError::MissingActingCardContext)?),
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let discount = discount_credits(discount, ctx, state, registry);
            // Same leniency as the grip variant: an uninstallable pick stays
            // where it is.
            if !can_install_runner_card_from_zone_with_discount(state, registry, &card_id, source, discount) {
                return Ok(Vec::new());
            }
            let before: Vec<InstallId> = state.runner.rig.iter().map(|card| card.install_id).collect();
            let mut events = install_runner_card_from_zone_with_discount(state, registry, card_id.clone(), source, discount)?;
            if let Some(rider) = if_installed {
                let installed = state.runner.rig.iter().find(|card| card.card == card_id && !before.contains(&card.install_id)).map(|card| card.install_id);
                if let Some(install) = installed {
                    events.extend(evaluate_effect(state, rider, &mut ResolutionContext::for_parked(Some(install), Some(&card_id)), registry)?);
                }
            }
            Ok(events)
        }

        // Read down the stack from its top (the end of the `Vec`) until
        // enough match; each card goes faceup into the set-aside zone.
        Effect::SetAsideFromTopUntil { filter, count, deck, facedown } => {
            let facedown = *facedown && *deck == Side::Runner;
            let mut matched = 0;
            let mut cards = Vec::new();
            while matched < *count {
                let top = match deck {
                    Side::Runner => state.runner.stack.pop(),
                    Side::Corp => state.corp.r_and_d.pop(),
                };
                let Some(card) = top else { break };
                if registry.get(&card).is_some_and(|definition| crate::dsl::card_matches_filter(definition, filter)) {
                    matched += 1;
                }
                match deck {
                    Side::Runner if facedown => state.runner.set_aside_facedown.push(card.clone()),
                    Side::Runner => state.runner.set_aside.push(card.clone()),
                    Side::Corp => state.corp.set_aside.push(card.clone()),
                }
                cards.push(card);
            }
            if cards.is_empty() {
                return Ok(Vec::new());
            }
            if facedown {
                return Ok(vec![GameEvent::CardsLookedAt { side: Side::Runner, deck: Side::Runner, cards }]);
            }
            Ok(vec![GameEvent::CardsSetAside { side: *deck, cards }])
        }

        Effect::InstallRunnerCardFromGripWithDiscount(discount) => {
            use crate::rules::engine::{can_install_runner_card_from_zone_with_discount, install_runner_card_from_zone_with_discount, RunnerCardSource};
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let discount = discount_credits(discount, ctx, state, registry);
            if !can_install_runner_card_from_zone_with_discount(state, registry, &card_id, RunnerCardSource::Grip, discount) {
                return Ok(Vec::new());
            }
            let events = install_runner_card_from_zone_with_discount(state, registry, card_id.clone(), RunnerCardSource::Grip, discount)?;
            // The card resolving is installed now, and the rest of this
            // resolution means that install: Beta Build's "when that run
            // ends, if that program has not been uninstalled" reads the
            // handle through the run it starts (`PendingDecision::
            // ChooseServer::source_install`, `Effect::AddToDeck`).
            ctx.acting_install = state.runner.rig.iter().rev().find(|c| c.card == card_id).map(|c| c.install_id).or(ctx.acting_install);
            Ok(events)
        }

        Effect::RedirectRunOnApproach(target) => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.redirect_on_approach = Some(*target);
            run.redirect_at_success = false;
            Ok(Vec::new())
        }
        // Both places are the selections' (`Effect::with_swap_position`);
        // with either unwritten nothing was chosen, and nothing moves.
        // Allele Repression's and Raman Rai's: the Archives card to HQ and
        // the HQ card into Archives, faceup only if the Runner saw it (CR
        // 8.8.4a) — revealed by the selection that chose it, or revealed
        // in the hand (CR 1.21.6) by the card's text before.
        Effect::SwapDeckCardWithHq { deck: Some(deck), hq: Some(hq), archives: true, hq_revealed } => {
            let (deck, hq) = (*deck as usize, *hq as usize);
            if deck >= state.corp.archives.len() {
                return Err(RulesError::CardNotEligibleForSelection(deck));
            }
            if hq >= state.corp.hq.len() {
                return Err(RulesError::CardNotEligibleForSelection(hq));
            }
            let from_archives = state.corp.archives.remove(deck);
            let from_hq = std::mem::replace(&mut state.corp.hq[hq], from_archives.card);
            let shown = take_revealed(state, Side::Corp, &from_hq) || *hq_revealed;
            let filed = if shown { crate::rules::state::ArchivedCard::faceup(from_hq) } else { crate::rules::state::ArchivedCard::facedown(from_hq) };
            crate::rules::turn_log::file_in_archives(state, filed);
            Ok(Vec::new())
        }
        Effect::SwapDeckCardWithHq { deck: Some(deck), hq: Some(hq), .. } => {
            let (deck, hq) = (*deck as usize, *hq as usize);
            if deck >= state.corp.r_and_d.len() {
                return Err(RulesError::CardNotEligibleForSelection(deck));
            }
            if hq >= state.corp.hq.len() {
                return Err(RulesError::CardNotEligibleForSelection(hq));
            }
            std::mem::swap(&mut state.corp.r_and_d[deck], &mut state.corp.hq[hq]);
            Ok(Vec::new())
        }
        Effect::SwapDeckCardWithHq { .. } => Ok(Vec::new()),
        // The Corp's half: the swap, and the Runner asked whether to access
        // what took the accessed card's place. Nothing was chosen when the
        // place is unwritten, and nothing moves.
        Effect::SwapAccessedWithHq { hq: Some(hq), access: None } => {
            let Some((new, mut events)) = crate::rules::run::swap_accessed_with_hq(state, registry, *hq as usize, ctx.acting_install)? else { return Ok(Vec::new()) };
            let choice = Effect::PresentChoice {
                chooser: Side::Runner,
                options: vec![Effect::SwapAccessedWithHq { hq: None, access: Some(new) }, Effect::Sequence(Vec::new())],
                texts: vec!["The Runner can choose not to access the new card — access it".to_string(), String::new()],
            };
            events.extend(evaluate_effect(state, &choice, ctx, registry)?);
            Ok(events)
        }
        // The Runner's half: the new card is a candidate of the breach.
        Effect::SwapAccessedWithHq { access: Some(new), .. } => {
            crate::rules::run::add_access_candidate(state, *new);
            Ok(Vec::new())
        }
        Effect::SwapAccessedWithHq { .. } => Ok(Vec::new()),
        Effect::TakeAdditionalTurn => {
            if acting_side(acting_card, registry) == Side::Runner {
                state.runner.additional_turns += 1;
            }
            Ok(Vec::new())
        }
        Effect::RedirectRunOnSuccess(target) => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.redirect_on_approach = Some(*target);
            run.redirect_at_success = true;
            Ok(Vec::new())
        }

        Effect::Unpreventable(effect) => {
            let was = ctx.unpreventable;
            ctx.unpreventable = true;
            let resolved = evaluate_effect(state, effect, ctx, registry);
            ctx.unpreventable = was;
            resolved
        }
        Effect::TurnFaceup => {
            // One of the Corp's installed agendas, chosen by the selection
            // this resolves as: turned faceup with no rez, as BANGUN's
            // faceup install is, so it is "neither rezzed nor unrezzed"
            // (CR 8.1.1, `InstalledCard::is_rezzed`) and the view shows it.
            if let Some(agenda) = ctx.acting_install.and_then(|id| state.corp.installed.iter_mut().find(|card| card.install_id == id && Some(&card.card) == acting_card)) {
                agenda.rezzed = true;
                return Ok(Vec::new());
            }
            let card = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            crate::rules::engine::turn_runner_card_faceup(state, registry, &card)
        }
        // The card whose text this is: the selection's prompter, which the
        // `then` it sits in carries beside the card chosen.
        Effect::AsThisCard(effect) => {
            let card = ctx.prompting_card.or(acting_card).ok_or(RulesError::MissingActingCardContext)?.clone();
            evaluate_effect(state, effect, &mut ResolutionContext::for_parked(ctx.prompting_install, Some(&card)), registry)
        }
        // Each card a `ForEach` names, as itself (Security Chip's breakers);
        // the card whose text it is stays the prompting card. A card that
        // has left the table since is passed over.
        Effect::AsInstall { install, effect } => {
            let Some(card) = state.find_rig_install(*install).map(|c| c.card.clone()).or_else(|| state.find_corp_install(*install).map(|c| c.card.clone())) else {
                return Ok(Vec::new());
            };
            let mut inner = ResolutionContext::for_parked(Some(*install), Some(&card));
            inner.prompting_card = ctx.prompting_card.or(acting_card);
            inner.prompting_install = ctx.prompting_install.or(ctx.acting_install);
            evaluate_effect(state, effect, &mut inner, registry)
        }
        // Maya's "that card": the card passed on, as no install, with the
        // card whose text it is still the one asking.
        Effect::AsCard { card, effect } => {
            let card = match (card, ctx.triggering_event) {
                (CardTarget::Accessed(card), _) => card.clone(),
                (CardTarget::AccessedCard, Some(GameEvent::AccessPassed { card, .. } | GameEvent::CardAccessed { card, .. })) => card.clone(),
                _ => return Ok(Vec::new()),
            };
            let mut inner = ResolutionContext::for_parked(None, Some(&card));
            inner.prompting_card = ctx.prompting_card.or(acting_card);
            inner.prompting_install = ctx.prompting_install.or(ctx.acting_install);
            evaluate_effect(state, effect, &mut inner, registry)
        }
        // Neutralize All Threats' "you must trash that card … if able": the
        // access open now, whatever card it is (`run::AccessState::
        // must_trash`, read by `engine::pass_accessed_card`).
        Effect::MustTrashAccessed => {
            if let Some(access) = state.active_run.as_mut().and_then(|run| run.access_state.as_mut()) {
                access.must_trash = true;
            }
            Ok(Vec::new())
        }
        // Personal Workshop's countdown: the hosted copy the resolution is
        // (the last one hosted, as it is placed; the one nearest done, as
        // one is taken off — copies of one card are told apart by nothing
        // else), and the install a copy with none left gets.
        Effect::CountDownHosted { amount, place } => {
            let card = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let host = ctx.acting_install.ok_or(RulesError::MissingActingCardContext)?;
            let amount = resolve_amount(amount, ctx, state, registry);
            let Some(installed) = state.runner.rig.iter_mut().find(|c| c.install_id == host) else { return Ok(Vec::new()) };
            let mut copies = (0..installed.hosted_cards.len()).filter(|&at| installed.hosted_cards[at] == card);
            let at = if *place { copies.next_back() } else { copies.filter(|&at| installed.counters_on_hosted(at) > 0).min_by_key(|&at| installed.counters_on_hosted(at)) };
            let Some(at) = at else { return Ok(Vec::new()) };
            let before = installed.counters_on_hosted(at);
            let after = if *place { before.saturating_add(amount) } else { before.saturating_sub(amount) };
            installed.set_counters_on_hosted(at, after);
            let mut events = vec![if *place {
                GameEvent::CountersAdded { card: card.clone(), amount }
            } else {
                GameEvent::CountersRemoved { card: card.clone(), amount: before - after }
            }];
            if after == 0 {
                let install = Effect::InstallRunnerCardFromZone { from: crate::dsl::CardZoneRef::HostedOnSource, discount: crate::dsl::Discount::AllCosts, if_installed: None };
                events.extend(evaluate_effect(state, &install, ctx, registry)?);
            }
            Ok(events)
        }
        Effect::SetRunEndedEffect(effect) => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.on_end.push(crate::rules::run::RunEndRider { effect: effect.clone(), card: acting_card.cloned(), install: ctx.acting_install });
            Ok(Vec::new())
        }

        Effect::LaterThisTurn { when, filter, every_time, effect, this_run, next_turn, while_in_play, until_the_game_ends } => {
            let card = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let effect = match state.active_run.as_ref() {
                Some(run) => (**effect).clone().with_attacked_server(run.server),
                None => (**effect).clone(),
            };
            state.delayed.push(crate::rules::lingering::DelayedAbility {
                when: *when,
                filter: filter.clone(),
                every_time: *every_time,
                turn: state.turn + u32::from(*next_turn),
                this_run: *this_run && state.active_run.is_some(),
                while_in_play: *while_in_play,
                for_the_game: *until_the_game_ends,
                effect,
                card,
                install: ctx.acting_install,
            });
            Ok(Vec::new())
        }

        Effect::Breach(server) if ctx.replacing_breach => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.breached = Some(*server);
            Ok(Vec::new())
        }
        Effect::Breach(server) => crate::rules::run::start_breach(state, registry, *server),
        Effect::BreachStartingWith { server, first, then } => {
            let first = match first {
                CardTarget::ThisCard => ctx.acting_card.cloned(),
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            let rest = crate::rules::run::EncounterBreachRest {
                first,
                then: then.clone(),
                card: ctx.prompting_card.or(ctx.acting_card).cloned(),
                install: ctx.prompting_install.or(ctx.acting_install),
            };
            crate::rules::run::start_encounter_breach(state, registry, *server, rest)
        }
        // The Corp's secret pile of HQ, kept for the run (Information
        // Sifting, Dedicated Neural Net). Nothing outside one.
        Effect::SetHqPile(cards) => {
            if let Some(run) = state.active_run.as_mut() {
                run.hq_pile = Some(cards.clone());
            }
            Ok(Vec::new())
        }
        Effect::Access { from, filter, count, then } => crate::rules::run::access_cards(
            state,
            registry,
            from,
            filter,
            resolve_amount(count, ctx, state, registry),
            then.clone(),
            acting_card.cloned(),
            ctx.acting_install,
            ctx.replacing_breach,
        ),

        Effect::EndActionPhase => {
            let side = carried_out_by(registry, ctx).ok_or(RulesError::MissingActingCardContext)?;
            crate::rules::turn::force_action_phase_end(state, side, registry)
        }

        // Every playable card the filter admits, by id, which is the
        // order `ActionSpace` gives them; no name to choose is nothing to
        // ask.
        Effect::ChooseCardName { chooser, names, text, .. } => {
            let mut options: Vec<CardId> = registry
                .iter()
                .filter(|card| card.is_playable && card.card_type != crate::dsl::CardType::Identity && crate::dsl::card_matches_filter(card, names))
                .map(|card| card.id.clone())
                .collect();
            options.sort();
            options.truncate(crate::rules::action_mask::MAX_NAME_OPTIONS);
            if options.is_empty() {
                return Ok(Vec::new());
            }
            state.pending_decision = Some(PendingDecision::ChooseCardName {
                chooser: *chooser,
                names: options,
                effect: Box::new(effect.clone()),
                text: text.clone(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(Vec::new())
        }

        Effect::StealAccessedCard => crate::rules::run::steal_accessed_ignoring_costs(state, registry),

        Effect::ScoreFromHq => {
            let Some(card) = acting_card else { return Err(RulesError::MissingActingCardContext) };
            crate::rules::engine::score_from_hq(state, registry, card)
        }

        Effect::Score | Effect::ScoreIgnoringAdvancementRequirement => {
            let Some(install) = ctx.acting_install else { return Err(RulesError::MissingActingCardContext) };
            let requirement = matches!(effect, Effect::Score);
            if !crate::rules::engine::scorable_with(state, registry, install, requirement) {
                return Ok(Vec::new());
            }
            crate::rules::engine::score_install(state, registry, install, requirement)
        }

        Effect::DiscardAtRandom { side, count } => {
            let mut events = Vec::new();
            for _ in 0..*count {
                let held = match side {
                    Side::Corp => state.corp.hq.len(),
                    Side::Runner => state.runner.grip.len(),
                };
                if held == 0 {
                    break;
                }
                let index = (state.next_u64() as usize) % held;
                let card = match side {
                    Side::Corp => state.corp.hq.remove(index),
                    Side::Runner => state.runner.grip.remove(index),
                };
                crate::rules::turn::discard_to_pile(state, *side, card.clone());
                events.push(GameEvent::CardDiscarded { side: *side, card });
            }
            Ok(events)
        }
        // Drawn together and first, so the `each` that moves one cannot be
        // dealt it again; revealed, so each is public (CR 1.21.3) and stays
        // so until it moves (`GameState::revealed`).
        Effect::RevealAtRandom { side, count, each } => {
            let mut hand: Vec<CardId> = match side {
                Side::Corp => state.corp.hq.clone(),
                Side::Runner => state.runner.grip.clone(),
            };
            let mut drawn = Vec::new();
            while drawn.len() < *count as usize && !hand.is_empty() {
                let index = (state.next_u64() % hand.len() as u64) as usize;
                drawn.push(hand.remove(index));
            }
            let by = controller(ctx, state, registry);
            let mut events = Vec::new();
            for card in &drawn {
                reveal(state, *side, card, true);
                dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: *side, card: card.clone(), by })?;
            }
            if let Some(each) = each {
                for card in &drawn {
                    let mut revealed = ResolutionContext::for_card(Some(card));
                    revealed.prompting_card = ctx.prompting_card.or(acting_card);
                    events.extend(evaluate_effect(state, each, &mut revealed, registry)?);
                }
            }
            Ok(events)
        }

        // The top first, as a player turns them over.
        Effect::TopOfDeck { deck, count, reveal: revealed, each } => {
            let pile = match deck {
                Side::Corp => &state.corp.r_and_d,
                Side::Runner => &state.runner.stack,
            };
            let taken: Vec<CardId> = pile.iter().rev().take(*count as usize).cloned().collect();
            let by = controller(ctx, state, registry);
            let mut events = Vec::new();
            if *revealed {
                for card in &taken {
                    reveal(state, *deck, card, false);
                    dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: *deck, card: card.clone(), by })?;
                }
            }
            if let Some(each) = each {
                for card in &taken {
                    let mut on = ResolutionContext::for_card(Some(card));
                    on.prompting_card = ctx.prompting_card.or(acting_card);
                    on.selected_in_stack = *deck == Side::Runner;
                    events.extend(evaluate_effect(state, each, &mut on, registry)?);
                }
            }
            Ok(events)
        }

        Effect::ArmRunEndPrevention(prevention) => {
            state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
            let source = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            state.lingering.push(LingeringEffect {
                what: Lingering::PreventRunEnding(*prevention),
                on: On::Player(Side::Corp),
                until: Until::EndOfRun,
                source,
            });
            Ok(Vec::new())
        }

        Effect::PreventTheFirst { what, until } => {
            let source = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.acting_install)?;
            state.lingering.push(LingeringEffect { what: Lingering::Prevent(what.clone()), on: On::Player(controller(ctx, state, registry)), until, source });
            Ok(Vec::new())
        }

        Effect::Sabotage(count) => {
            let hq = state.corp.hq.len() as u32;
            let rd = state.corp.r_and_d.len() as u32;
            let from_hq_max = (*count).min(hq);
            let from_hq_min = count.saturating_sub(rd).min(from_hq_max);
            if from_hq_max == 0 {
                // Nothing to choose: it all comes off the top of R&D.
                return evaluate_effect(state, &Effect::Mill { deck: Side::Corp, amount: Amount::Fixed(*count), then: None }, ctx, registry);
            }
            state.pending_decision = Some(PendingDecision::ChooseCards {
                side: Side::Corp,
                source: crate::dsl::CardZoneRef::OwnHq,
                filter: CardFilter::Any,
                min: from_hq_min,
                max: from_hq_max,
                reveal: false,
                shuffle_after: false,
                destination: Some(crate::dsl::CardZoneRef::OwnArchives),
                then: Some(Box::new(Effect::Mill { deck: Side::Corp, amount: Amount::RemainingAfterSelection(*count), then: None })),
                selected: Vec::new(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingCardSelectionOffered { side: Side::Corp, min: from_hq_min, max: from_hq_max, source: ctx.attributed_card() }])
        }

        Effect::Mill { deck, amount, then } => {
            let count = resolve_amount(amount, ctx, state, registry);
            let zone = match deck {
                Side::Corp => StackZone::RAndD,
                Side::Runner => StackZone::Stack,
            };
            let mut events = Vec::new();
            let mut trashed = Vec::new();
            for _ in 0..count {
                let top = match deck {
                    Side::Corp => state.corp.r_and_d.last(),
                    Side::Runner => state.runner.stack.last(),
                };
                let Some(top) = top.cloned() else { break };
                let milled = trash_card(state, registry, &CardTarget::TopOfStack { side: *deck, zone }, ctx)?;
                events.extend(dispatch_trashes(state, registry, &milled)?);
                events.extend(milled);
                trashed.push(top);
            }
            // The batch, after its cards, as HQ's is (Nuvem SA's "the first
            // time you trash a card from R&D").
            if *deck == Side::Corp && !trashed.is_empty() {
                let batch = GameEvent::CardsTrashedFromRnD { count: trashed.len() as u32, by: carried_out_by(registry, ctx) };
                dispatcher::emit(state, registry, &mut events, batch)?;
            }
            emit_grip_or_stack_batch(state, registry, &mut events)?;
            if let Some(then) = then {
                // "Those cards", written in, so the rest can wait: after
                // the no-op, `evaluate_sequence` pins `then` behind any
                // ability a trashed card parked, or resolves it now.
                let then = then.as_ref().clone().with_those_trashed(&trashed);
                events.extend(evaluate_sequence(state, &[Effect::Sequence(Vec::new()), then], ctx, registry)?);
            }
            Ok(events)
        }

        Effect::HostCardOnThisCard(origin) => {
            let acting = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let card = match origin {
                HostedCardOrigin::RandomFromHq => {
                    if state.corp.hq.is_empty() {
                        return Ok(Vec::new());
                    }
                    let index = (state.next_u64() % state.corp.hq.len() as u64) as usize;
                    state.corp.hq.remove(index)
                }
                HostedCardOrigin::TopOfStack => match state.runner.stack.pop() {
                    Some(card) => card,
                    None => return Ok(Vec::new()),
                },
                HostedCardOrigin::AccessedCard => {
                    let position = acting_rig_position(state, ctx)
                        .ok_or_else(|| RulesError::CardNotInRig { side: Side::Runner, card: acting.clone() })?;
                    let host = state.runner.rig[position].install_id;
                    return run::host_currently_accessed_card(state, registry, host);
                }
            };
            let position = acting_rig_position(state, ctx)
                .ok_or_else(|| RulesError::CardNotInRig { side: Side::Runner, card: acting.clone() })?;
            state.runner.rig[position].hosted_cards.push(card.clone());
            Ok(vec![GameEvent::CardHosted { card, host: Some(acting) }])
        }

        // A moment Lethe hears, so it goes through the one door.
        Effect::BypassEncounteredIce => {
            // Underway Grid: a bypass of ice that cannot be bypassed does
            // nothing, its cost already paid (CR 1.2.2).
            let encountered = state.active_run.as_ref().and_then(|run| run.ice.get(run.position)).map(|ice| ice.install_id);
            if encountered.is_some_and(|install| !crate::rules::continuous::may_bypass(state, registry, install)) {
                return Ok(Vec::new());
            }
            let mut events = Vec::new();
            for event in run::bypass_encountered_ice(state)? {
                dispatcher::emit(state, registry, &mut events, event)?;
            }
            Ok(events)
        }

        Effect::FlipIdentity => {
            // Whichever identity is resolving. Only an identity carries a
            // flip side, so the acting card names the side directly; the
            // Runner is the fallback because Dewi Subrotoputri was the
            // only flip identity before Nebula Talent Management.
            let side = if acting_card.is_some() && acting_card == state.corp.identity.as_ref() { Side::Corp } else { Side::Runner };
            match side {
                Side::Corp => state.corp.identity_flipped = !state.corp.identity_flipped,
                Side::Runner => state.runner.identity_flipped = !state.runner.identity_flipped,
            }
            // A moment since Méliès U: "when you flip this identity to this
            // side" (`Trigger::OnIdentityFlipped`).
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::IdentityFlipped { side })?;
            Ok(events)
        }

        Effect::SwitchIdentity => {
            let new = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            // Gone from the pile while the choice was parked: no switch.
            let Some(position) = state.runner.other_identities.iter().position(|card| *card == new) else {
                return Ok(Vec::new());
            };
            state.runner.other_identities.remove(position);
            // Back in the pile, which stays sorted, so a position read off
            // it later names the card it named for every other card.
            if let Some(old) = state.runner.identity.replace(new.clone()) {
                let at = state.runner.other_identities.binary_search(&old).unwrap_or_else(|at| at);
                state.runner.other_identities.insert(at, old);
            }
            state.runner.identity_flipped = false;
            state.runner.identity_counters = 0;
            crate::rules::payment::place_recurring(state, registry, Side::Runner, None, &new)
        }

        Effect::IdentifyMark => {
            if crate::rules::lingering::mark(state).is_some() {
                return Ok(Vec::new());
            }
            let centrals = [ServerId::Hq, ServerId::RnD, ServerId::Archives];
            let server = centrals[(state.next_u64() % centrals.len() as u64) as usize];
            state.lingering.push(LingeringEffect {
                what: Lingering::Mark(server),
                on: On::Player(Side::Runner),
                until: lingering::Until::EndOfTurn(state.turn),
                source: acting_card.ok_or(RulesError::MissingActingCardContext)?.clone(),
            });
            Ok(vec![GameEvent::MarkIdentified { server }])
        }

        Effect::SetIdentityCopy(copy) => {
            // `validate` holds this to a Corp identity's secret number; the
            // number is at most the copies the card prints, so it fits.
            let copy = resolve_amount(copy, ctx, state, registry);
            state.corp.identity_copy = u8::try_from(copy).unwrap_or(u8::MAX);
            Ok(Vec::new())
        }

        // The operation was filed in Archives, faceup, before its text
        // resolved (`engine::play_operation_card`); the newest faceup copy
        // is this one.
        Effect::AddToScoreAreaAsAgenda(as_agenda) => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            // A Corp card the Runner's access just trashed, from Archives
            // where the trash put it (Victoria Jenkins's "When this asset
            // is trashed from anywhere while being accessed, add it to the
            // Runner's score area"). It was trashed, so it stays counted
            // as filed this turn; only that copy, the one the moment is
            // about, and only while it is still there. Ahead of the access
            // below, which still names the card it trashed.
            let trashed_on_access = matches!(ctx.triggering_event, Some(GameEvent::CardTrashedFromAccess { card, .. }) if *card == card_id);
            if trashed_on_access && let Some(position) = state.corp.archives.iter().rposition(|archived| archived.card == card_id && !archived.facedown) {
                state.corp.archives.remove(position);
                let to = if as_agenda.to_the_runner { Side::Runner } else { Side::Corp };
                let added = add_to_score_area_as_agenda(state, to, card_id, *as_agenda);
                let mut events = Vec::new();
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            // A Corp card the Runner is accessing, into the Runner's score
            // area, ending its access (Nightmare Archive). An agenda the
            // card keeps for the Corp goes to the Corp's as itself, worth
            // what it prints (Quantum Predictive Model's "add it to your
            // score area"): an agenda is not converted into one, so the
            // points written beside it are not read.
            if run::is_being_accessed(state, &card_id) {
                let own_agenda = !as_agenda.to_the_runner && registry.get(&card_id).is_some_and(|card| card.side == Side::Corp && card.card_type == crate::dsl::CardType::Agenda);
                let to = if own_agenda { run::AccessedTo::CorpScoreArea } else { run::AccessedTo::RunnerScoreArea(*as_agenda) };
                return run::move_currently_accessed_card(state, registry, to);
            }
            // An installed Corp card, off the table into the score area the
            // card names: the Runner's for Meridian's "unless the Runner
            // adds this ice to their score area as an agenda worth -1 agenda
            // point", the Corp's own for Echo Chamber's "Add Echo Chamber to
            // your score area as an agenda". It leaves through the one
            // door, Trojans hosted on it trashed with it as a trash would;
            // the run finds its ice gone at its next step
            // (`run::reconcile_ice`), which ends the encounter and passes its position (CR 8.5.10).
            if let Some(position) = acting_corp_position(state, ctx) {
                let install = state.corp.installed[position].install_id;
                let Some((_, mut events)) = uninstall::corp_install(state, registry, install)? else { return Ok(Vec::new()) };
                events.extend(cascade_trash_hosted_programs(state, install));
                let to = if as_agenda.to_the_runner { Side::Runner } else { Side::Corp };
                let added = add_to_score_area_as_agenda(state, to, card_id, *as_agenda);
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            // A Runner card, out of the rig into the Runner's score area.
            // Leaving the rig is leaving play, so what it hosts is trashed
            // with it, as the cost of the same name does.
            if let Some(position) = acting_rig_position(state, ctx) {
                let removed = state.runner.rig.remove(position);
                let mut events = cascade_trash_hosted_on_rig_card(state, registry, &removed);
                let added = add_to_score_area_as_agenda(state, Side::Runner, removed.card, *as_agenda);
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            // A current waiting in its side's play area (Clones are not
            // People's "When you score an agenda, add Clones are not People
            // to your score area", Freedom Through Equality's on a steal):
            // it leaves from there, so the agenda moment that would have
            // expired it finds it gone. The play area's own handle when the
            // resolution carries it, else the latest copy.
            let waiting = |played: &[crate::rules::state::PlayedOperation]| {
                played
                    .iter()
                    .rposition(|played| played.card == card_id && ctx.acting_install.is_none_or(|install| played.handle == install))
                    .or_else(|| played.iter().rposition(|played| played.card == card_id))
            };
            if let Some(position) = waiting(&state.corp.play_area) {
                state.corp.play_area.remove(position);
                let to = if as_agenda.to_the_runner { Side::Runner } else { Side::Corp };
                let added = add_to_score_area_as_agenda(state, to, card_id, *as_agenda);
                let mut events = Vec::new();
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            if let Some(position) = waiting(&state.runner.in_play) {
                state.runner.in_play.remove(position);
                let added = add_to_score_area_as_agenda(state, Side::Runner, card_id, *as_agenda);
                let mut events = Vec::new();
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            // A Runner event, as it resolves (Notoriety's "Add Notoriety to
            // your score area as an agenda"): it is in no zone until its
            // text has resolved (`engine::play_event` trashes it after), or
            // waiting in the play area behind what its text parked, so it
            // leaves for the score area from there and is never trashed.
            // A run event whose run has outlived it is in the heap (Mad
            // Dash's "When that run ends, if you stole an agenda during it,
            // add Mad Dash to your score area"), and comes from there, the
            // last copy, as Marathon comes back to the grip. Never as it is
            // played: a Notoriety resolving at once is in no zone, and the
            // copy in the heap is another one.
            if registry.get(&card_id).is_some_and(|card| card.side == Side::Runner && card.card_type == crate::dsl::CardType::Event) {
                let as_played = matches!(ctx.triggering_event, Some(GameEvent::EventPlayed { card, .. }) if *card == card_id);
                if let Some(position) = state.runner.play_area.iter().rposition(|card| *card == card_id) {
                    state.runner.play_area.remove(position);
                } else if !as_played && let Some(position) = state.runner.heap.iter().rposition(|card| *card == card_id) {
                    // Blacklist's: it stays where it is, out of the score area.
                    if continuous::heap_is_locked(state, registry) {
                        return Ok(Vec::new());
                    }
                    state.runner.heap.remove(position);
                }
                let added = add_to_score_area_as_agenda(state, Side::Runner, card_id, *as_agenda);
                let mut events = Vec::new();
                dispatcher::emit(state, registry, &mut events, added)?;
                return Ok(events);
            }
            // A Corp operation as it resolves: never trashed, by the rules, it
            // leaves for the score area as it resolves, so it was never added
            // to Archives either. The Corp's own (Myōshu), or the Runner's
            // when the card says so (Hangeki).
            if !take_resolving_operation(state, registry, &card_id) {
                return Ok(Vec::new());
            }
            let to = if as_agenda.to_the_runner { Side::Runner } else { Side::Corp };
            let added = add_to_score_area_as_agenda(state, to, card_id, *as_agenda);
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, added)?;
            Ok(events)
        }

        // Loki: what the chosen ice is, the prompting ice takes on for
        // the run.
        // A Grail lends what it prints from HQ: revealed, its
        // subroutines after the borrower's others, no type.
        Effect::CopiedByPromptingIce { lent: true } => {
            let (Some(card), Some(copier)) = (acting_card.cloned(), ctx.prompting_install) else { return Err(RulesError::MissingActingCardContext) };
            if !state.corp.hq.contains(&card) {
                return Ok(Vec::new());
            }
            let definition = registry.get(&card).ok_or_else(|| RulesError::CardNotFoundInRegistry(card.clone()))?;
            let mut events = Vec::new();
            reveal(state, Side::Corp, &card, true);
            dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: Side::Corp, card: card.clone(), by: Side::Corp })?;
            if !crate::rules::active::may_have_granted(state, registry, copier) {
                return Ok(events);
            }
            let subroutines = definition.subroutines.clone();
            let Some(run) = state.active_run.as_mut() else { return Ok(events) };
            for subroutine in &subroutines {
                run.gained_for_the_run.push(run::GainedForTheRun { ice: copier, subroutine: subroutine.clone(), after: true });
            }
            if run.phase != RunPhase::EncounterIce {
                return Ok(events);
            }
            let position = run.position;
            let Some(ice) = run.ice.get_mut(position).filter(|ice| ice.install_id == copier) else { return Ok(events) };
            for subroutine in &subroutines {
                ice.subroutines.push(run::EncounteredSubroutine { id: 0, definition: subroutine.clone(), status: SubroutineStatus::Pending, gained: true });
                events.push(GameEvent::SubroutineGained { card_id: ice.card_id.clone(), text: subroutine.text.clone() });
            }
            run::renumber_subroutines(ice);
            Ok(events)
        }

        // Another card's printed ability, as that card and for nothing.
        Effect::ResolveItsAbility(which) => {
            let card = acting_card.cloned().ok_or(RulesError::MissingActingCardContext)?;
            let definition = registry.get(&card).ok_or_else(|| RulesError::CardNotFoundInRegistry(card.clone()))?;
            match which {
                crate::dsl::ItsAbility::WhenScored => {
                    // The copy in the score area: the selection's `then`
                    // names the card, and a scored agenda keeps its handle.
                    let install = ctx.acting_install.or_else(|| state.corp.scored_agendas.iter().find(|scored| scored.card == card).map(|scored| scored.install_id));
                    let mut events = Vec::new();
                    for trigger in definition.triggers.iter().filter(|trigger| trigger.trigger == crate::dsl::Trigger::OnAgendaScored && trigger.subject == Some(crate::dsl::Subject::This)) {
                        let mut inner = ResolutionContext::for_install_trigger(install, Some(&definition.id), None);
                        if trigger.requirement.as_ref().is_some_and(|requirement| check_requirement(state, requirement, Side::Corp, &inner, registry).is_err()) {
                            continue;
                        }
                        events.extend(evaluate_sequence(state, &trigger.effects, &mut inner, registry)?);
                    }
                    Ok(events)
                }
                crate::dsl::ItsAbility::Click => {
                    let Some(ability) = definition.abilities.iter().find(|ability| ability.cost == Some(crate::dsl::Cost::Clicks(1))) else { return Ok(Vec::new()) };
                    let mut inner = ResolutionContext::for_parked(ctx.acting_install, Some(&definition.id));
                    if ability.requirement.as_ref().is_some_and(|requirement| check_requirement(state, requirement, definition.side, &inner, registry).is_err()) {
                        return Ok(Vec::new());
                    }
                    evaluate_effect(state, &ability.effect, &mut inner, registry)
                }
            }
        }

        Effect::CopiedByPromptingIce { lent: false } => {
            let (Some(chosen), Some(copier)) = (ctx.acting_install, ctx.prompting_install) else { return Err(RulesError::MissingActingCardContext) };
            let Some(chosen_card) = state.corp.installed.iter().find(|card| card.install_id == chosen && card.slot == InstallSlot::Ice).map(|card| card.card.clone()) else {
                return Ok(Vec::new());
            };
            let definition = registry.get(&chosen_card).ok_or_else(|| RulesError::CardNotFoundInRegistry(chosen_card.clone()))?;
            // Ice that cannot gain abilities gains no subroutine (Hush's
            // host); a subtype is not an ability, and is gained still.
            let may_gain = crate::rules::active::may_have_granted(state, registry, copier);
            let types: Vec<crate::dsl::IceType> = [crate::dsl::IceType::Barrier, crate::dsl::IceType::CodeGate, crate::dsl::IceType::Sentry]
                .into_iter()
                .filter(|subtype| match definition.card_type {
                    crate::dsl::CardType::Ice(printed) => crate::rules::continuous::ice_is(state, registry, chosen, printed, *subtype),
                    _ => false,
                })
                .collect();
            let subroutines = definition.subroutines.clone();
            let source = ctx.prompting_card.or(acting_card).cloned().ok_or(RulesError::MissingActingCardContext)?;
            let until = lingering::until(state, crate::dsl::EffectDuration::Run, Side::Corp, Some(copier))?;
            for subtype in types {
                state.lingering.push(LingeringEffect { what: Lingering::GainSubtype(subtype), on: On::Install(copier), until, source: source.clone() });
            }
            let Some(run) = state.active_run.as_mut() else { return Ok(Vec::new()) };
            if !may_gain {
                return Ok(Vec::new());
            }
            // Each is put ahead of the rest as an encounter begins, the
            // newest first (`run::engine::add_gained_for_the_run`), so the
            // last is pushed first and the list reads in the chosen ice's
            // order.
            for subroutine in subroutines.iter().rev() {
                run.gained_for_the_run.push(run::GainedForTheRun { ice: copier, subroutine: subroutine.clone(), after: false });
            }
            if run.phase != RunPhase::EncounterIce {
                return Ok(Vec::new());
            }
            let position = run.position;
            let Some(ice) = run.ice.get_mut(position).filter(|ice| ice.install_id == copier) else { return Ok(Vec::new()) };
            let mut events = Vec::new();
            for subroutine in subroutines.iter().rev() {
                ice.subroutines.insert(0, run::EncounteredSubroutine { id: 0, definition: subroutine.clone(), status: SubroutineStatus::Pending, gained: true });
            }
            for subroutine in &subroutines {
                events.push(GameEvent::SubroutineGained { card_id: ice.card_id.clone(), text: subroutine.text.clone() });
            }
            run::renumber_subroutines(ice);
            Ok(events)
        }

        // TL;DR: every subroutine of the encountered ice twice, each copy
        // behind its original.
        Effect::CopyEachSubroutine => {
            let Some(install) = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).map(|ice| ice.install_id) else {
                return Ok(Vec::new());
            };
            if !crate::rules::active::may_have_granted(state, registry, install) {
                return Ok(Vec::new());
            }
            let run = state.active_run.as_mut().expect("found above");
            let position = run.position;
            let ice = &mut run.ice[position];
            let mut events = Vec::new();
            let mut list = Vec::with_capacity(ice.subroutines.len() * 2);
            for subroutine in std::mem::take(&mut ice.subroutines) {
                let copy = run::EncounteredSubroutine { id: 0, definition: subroutine.definition.clone(), status: SubroutineStatus::Pending, gained: true };
                events.push(GameEvent::SubroutineGained { card_id: ice.card_id.clone(), text: copy.definition.text.clone() });
                list.push(subroutine);
                list.push(copy);
            }
            ice.subroutines = list;
            run::renumber_subroutines(ice);
            Ok(events)
        }

        // "It" is the encountered ice, as the trigger's subject; a
        // resolution that finds the encounter over (a run ended by a
        // trigger ahead of it) has nothing left to add to.
        Effect::GainSubroutine { subroutine, after, duration, count, encountered } => {
            let install = if *encountered {
                // "The next piece of ice the Runner encounters" (Marker): the
                // ice of the encounter in progress, whoever's text it is.
                let Some(install) = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).map(|ice| ice.install_id) else {
                    return Ok(Vec::new());
                };
                install
            } else {
                let Some(install) = ctx.acting_install else { return Err(RulesError::MissingActingCardContext) };
                install
            };
            // Ice that cannot gain abilities gains no subroutine (Hush's
            // host), now or for the rest of the run.
            if !crate::rules::active::may_have_granted(state, registry, install) {
                return Ok(Vec::new());
            }
            let copies = match count {
                Some(amount) => resolve_amount(amount, ctx, state, registry),
                None => 1,
            };
            let Some(run) = state.active_run.as_mut() else { return Ok(Vec::new()) };
            // For the rest of the run: kept on the run for every encounter
            // with this ice to come (`run::engine::add_gained_for_the_run`).
            if *duration == crate::dsl::EffectDuration::Run {
                for _ in 0..copies {
                    run.gained_for_the_run.push(run::GainedForTheRun { ice: install, subroutine: (**subroutine).clone(), after: *after });
                }
            }
            // And for the encounter in progress, if it is this ice's. "It" is
            // the encountered ice, as the trigger's subject; a resolution that
            // finds the encounter over (a run ended by a trigger ahead of it)
            // has nothing left to add to.
            if run.phase != RunPhase::EncounterIce {
                return Ok(Vec::new());
            }
            let position = run.position;
            let Some(ice) = run.ice.get_mut(position).filter(|ice| ice.install_id == install) else { return Ok(Vec::new()) };
            let mut events = Vec::new();
            for _ in 0..copies {
                let gained = run::EncounteredSubroutine { id: 0, definition: (**subroutine).clone(), status: SubroutineStatus::Pending, gained: true };
                if *after {
                    ice.subroutines.push(gained);
                } else {
                    ice.subroutines.insert(0, gained);
                }
                events.push(GameEvent::SubroutineGained { card_id: ice.card_id.clone(), text: subroutine.text.clone() });
            }
            run::renumber_subroutines(ice);
            Ok(events)
        }

        Effect::TurnHostedFaceup => {
            if let Some(position) = acting_rig_position(state, ctx) {
                state.runner.rig[position].turned_facedown = 0;
            }
            Ok(Vec::new())
        }

        Effect::WinTheGame => {
            let card = acting_card.cloned().ok_or(RulesError::MissingActingCardContext)?;
            let winner = registry.get(&card).map(|definition| definition.side).ok_or_else(|| RulesError::CardNotFoundInRegistry(card.clone()))?;
            let mut events = vec![GameEvent::WonByCardText { winner, card }];
            events.extend(crate::rules::win::end_game(state, winner));
            Ok(events)
        }

        // "The ice you are encountering gains that subtype for the
        // remainder of this encounter" (Pelangi).
        Effect::GainIceSubtype { subtype, ice: crate::dsl::StrengthOf::Encountered, for_the_run, .. } => {
            let run = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).ok_or(RulesError::NotInEncounter)?;
            let install = run.ice.get(run.position).map(|ice| ice.install_id).ok_or(RulesError::NotInEncounter)?;
            let source = acting_card.cloned().ok_or(RulesError::MissingActingCardContext)?;
            let duration = if *for_the_run { crate::dsl::EffectDuration::Run } else { crate::dsl::EffectDuration::Encounter };
            let until = lingering::until(state, duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::GainSubtype(*subtype), on: On::Install(install), until, source });
            Ok(Vec::new())
        }
        Effect::GainIceSubtype { ice: crate::dsl::StrengthOf::EachIce | crate::dsl::StrengthOf::ProtectingThisServer | crate::dsl::StrengthOf::EachIcebreaker, .. } => Err(RulesError::UnresolvedCardTarget),
        // "That ice gains the chosen subtype for the remainder of this run"
        // (Panchatantra): a subtype outside the three, until the run ends.
        Effect::EncounteredIceGains { subtype } => {
            let run = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).ok_or(RulesError::NotInEncounter)?;
            let install = run.ice.get(run.position).map(|ice| ice.install_id).ok_or(RulesError::NotInEncounter)?;
            let source = acting_card.cloned().ok_or(RulesError::MissingActingCardContext)?;
            let until = lingering::until(state, crate::dsl::EffectDuration::Run, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::HasSubtype(*subtype), on: On::Install(install), until, source });
            Ok(Vec::new())
        }
        // "That ice gains … until the end of the turn" (Tinkering): the ice
        // chosen, faceup or not, credited to the card whose text it is.
        Effect::GainIceSubtype { subtype, ice: crate::dsl::StrengthOf::This, for_the_turn, for_the_next_run, .. } if *for_the_turn || *for_the_next_run => {
            let Some(install) = ctx.acting_install else { return Err(RulesError::MissingActingCardContext) };
            if !state.corp.installed.iter().any(|card| card.install_id == install && card.slot == InstallSlot::Ice) {
                return Ok(Vec::new());
            }
            let source = ctx.prompting_card.or(acting_card).cloned().ok_or(RulesError::MissingActingCardContext)?;
            let duration = if *for_the_next_run { crate::dsl::EffectDuration::NextRunThisTurn } else { crate::dsl::EffectDuration::Turn };
            let until = lingering::until(state, duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::GainSubtype(*subtype), on: On::Install(install), until, source });
            Ok(Vec::new())
        }
        Effect::GainIceSubtype { subtype, ice: crate::dsl::StrengthOf::This, .. } => {
            let Some(install) = ctx.acting_install else { return Err(RulesError::MissingActingCardContext) };
            let rezzed_ice = state.corp.installed.iter().any(|card| card.install_id == install && card.rezzed && card.slot == InstallSlot::Ice);
            if !rezzed_ice {
                return Ok(Vec::new());
            }
            let source = acting_card.cloned().ok_or(RulesError::MissingActingCardContext)?;
            state.lingering.push(LingeringEffect { what: Lingering::GainSubtype(*subtype), on: On::Install(install), until: lingering::Until::WhileRezzed(install), source });
            Ok(Vec::new())
        }

        Effect::InstallProgramOnHost { card, from, ignoring_install_cost } => {
            use crate::rules::engine::{can_install_program_onto, install_program_onto, ProgramHost, RunnerCardSource};
            let source = match from {
                crate::dsl::CardZoneRef::OwnGrip => RunnerCardSource::Grip,
                crate::dsl::CardZoneRef::OwnHeap => RunnerCardSource::Heap,
                crate::dsl::CardZoneRef::OwnStack => RunnerCardSource::Stack,
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            // The host is the acting install: the ice once it is chosen, and
            // Muse for a program that goes on Muse. A trojan not yet placed
            // needs none — Arissana Rocha Nahu's install is her identity's.
            let host = || ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget);
            match card {
                // The ice was chosen: this resolves as it.
                Some(program) => {
                    let host = host()?;
                    if !can_install_program_onto(state, registry, program, source, true, *ignoring_install_cost) || state.find_corp_install(host).is_none() {
                        return Ok(Vec::new());
                    }
                    install_program_onto(state, registry, program.clone(), source, ProgramHost::Ice(host), *ignoring_install_cost)
                }
                None => {
                    let program = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
                    let trojan = registry.get(&program).is_some_and(|def| def.installs_on_ice);
                    if !can_install_program_onto(state, registry, &program, source, trojan, *ignoring_install_cost) {
                        return Ok(Vec::new());
                    }
                    if !trojan {
                        return install_program_onto(state, registry, program, source, ProgramHost::RigCard(host()?), *ignoring_install_cost);
                    }
                    let choose_ice = Effect::PromptChooseCards {
                        side: Side::Runner,
                        source: crate::dsl::CardZoneRef::OpponentInstalled,
                        filter: CardFilter::Ice,
                        min: 1,
                        max: 1,
                        reveal: false,
                        shuffle_after: false,
                        destination: None,
                        then: Some(Box::new(Effect::InstallProgramOnHost { card: Some(program), from: from.clone(), ignoring_install_cost: *ignoring_install_cost })),
                        count: None,
                        up_to: None,
                    };
                    evaluate_effect(state, &choose_ice, ctx, registry)
                }
            }
        }

        Effect::PlaceRunCredits { amount, pays_for } => {
            let credits = resolve_amount(amount, ctx, state, registry);
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.bonus_run_credits += credits;
            if pays_for.is_some() {
                run.run_credits_pay_for = pays_for.clone();
            }
            Ok(Vec::new())
        }

        // R&D named alone: the Corp shuffles it — Oracle Thinktank's
        // "Shuffle this agenda into R&D", after `AddToDeck` has put it there.
        Effect::ShuffleIntoDeck(zones) if zones.as_slice() == [crate::dsl::CardZoneRef::OwnRAndD] => {
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(Vec::new())
        }
        // The Corp's set-aside cards, back into R&D — Deep Dive's "Then,
        // the Corp shuffles the set-aside cards into R&D", a Runner card's
        // text about the Corp's deck. They were faceup, so nothing is
        // hidden by recording nothing; R&D's count says how many.
        Effect::ShuffleIntoDeck(zones) if zones.as_slice() == [crate::dsl::CardZoneRef::OpponentSetAside] => {
            let cards = std::mem::take(&mut state.corp.set_aside);
            state.corp.r_and_d.extend(cards);
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(Vec::new())
        }
        // HQ, into R&D — Executive Retreat's "shuffle HQ into R&D" and
        // Corporate Shuffle's "Shuffle all cards in HQ into R&D". Both zones
        // are hidden from the Runner, so nothing is recorded: the counts
        // say how many went, and which is hidden information (CR 10.2.2a).
        Effect::ShuffleIntoDeck(zones) if zones.as_slice() == [crate::dsl::CardZoneRef::OwnHq] => {
            let mut cards = std::mem::take(&mut state.corp.hq);
            state.corp.r_and_d.append(&mut cards);
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(Vec::new())
        }
        // Archives, into R&D — Jinteki Biotech's Tank, "shuffle all cards
        // in Archives into R&D". The faceup cards were public and the
        // facedown ones the Corp's, and the shuffle hides both alike, so
        // nothing is recorded, as for HQ: the counts say how many went.
        Effect::ShuffleIntoDeck(zones) if zones.as_slice() == [crate::dsl::CardZoneRef::OwnArchives] => {
            let archived = std::mem::take(&mut state.corp.archives);
            state.corp.r_and_d.extend(archived.into_iter().map(|archived| archived.card));
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(Vec::new())
        }
        // Every card in the root of the attacked server, into R&D —
        // Because I Can's "force the Corp to shuffle all cards in the root
        // of that server into R&D", in place of a breach. Each leaves the
        // table as any uninstall does; a rezzed one was faceup, so it is
        // named going in, and an unrezzed one is not.
        Effect::ShuffleIntoDeck(zones) if zones.as_slice() == [crate::dsl::CardZoneRef::RootOfAttackedServer] => {
            let roots: Vec<InstallId> = crate::rules::lingering::in_attacked_root(state).collect();
            let mut events = Vec::new();
            for install in roots {
                let Some((removed, uninstalled)) = uninstall::corp_install(state, registry, install)? else { continue };
                events.extend(uninstalled);
                state.corp.r_and_d.push(removed.card.clone());
                events.push(GameEvent::CardAddedToDeck { side: Side::Corp, card: removed.card, top: true, revealed: removed.rezzed });
            }
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(events)
        }
        Effect::ShuffleIntoDeck(zones) => {
            // R&D named alone is "shuffle R&D" (Sadaka's "either arrange
            // them in any order or shuffle R&D"): nothing goes in, and the
            // Corp's deck is the one shuffled.
            if zones.as_slice() == [crate::dsl::CardZoneRef::OwnRAndD] {
                crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
                return Ok(Vec::new());
            }
            let mut cards = Vec::new();
            for zone in zones {
                match zone {
                    crate::dsl::CardZoneRef::HostedOnSource => {
                        if let Some(hosted) = crate::rules::pending_choice::hosted_cards_of_mut(state, ctx.acting_install) {
                            cards.append(hosted);
                        }
                    }
                    crate::dsl::CardZoneRef::OwnGrip => cards.append(&mut state.runner.grip),
                    // Blacklist's: the heap stays where it is.
                    crate::dsl::CardZoneRef::OwnHeap if continuous::heap_is_locked(state, registry) => {}
                    crate::dsl::CardZoneRef::OwnHeap => cards.append(&mut state.runner.heap),
                    crate::dsl::CardZoneRef::OwnSetAside => cards.append(&mut state.runner.set_aside),
                    _ => return Err(RulesError::UnresolvedCardTarget),
                }
            }
            // Nothing to shuffle in is nothing to do — unless the card
            // names no zone at all, which is "shuffle your stack" (Bring
            // Them Home's "the Runner shuffles it into the stack", after
            // `AddToDeck` has put it there).
            if cards.is_empty() && !zones.is_empty() {
                return Ok(Vec::new());
            }
            // Only a rig card hosts cards, and only its owner's: hosted from
            // the grip. Nothing is recorded: which cards is the Runner's to
            // know, and the stack's count says how many — the grip's and
            // the heap's are public already.
            state.runner.stack.extend(cards);
            crate::rules::pending_choice::shuffle_decks(state, Side::Runner, &crate::dsl::CardZoneRef::OwnStack, None);
            Ok(Vec::new())
        }

        Effect::AddAtRandomToBottomOfDeck { side, count } => {
            let count = resolve_amount(count, ctx, state, registry);
            let mut events = Vec::new();
            for _ in 0..count {
                let hand_len = match side { Side::Corp => state.corp.hq.len(), Side::Runner => state.runner.grip.len() };
                if hand_len == 0 {
                    break;
                }
                let index = (state.next_u64() % hand_len as u64) as usize;
                // The top of a deck is its end, so its bottom is the front.
                let card = match side {
                    Side::Corp => {
                        let card = state.corp.hq.remove(index);
                        state.corp.r_and_d.insert(0, card.clone());
                        card
                    }
                    Side::Runner => {
                        let card = state.runner.grip.remove(index);
                        state.runner.stack.insert(0, card.clone());
                        card
                    }
                };
                events.push(GameEvent::CardAddedToDeck { side: *side, card, top: false, revealed: false });
            }
            Ok(events)
        }
        Effect::AddToDeck(end) => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let top = *end == crate::dsl::DeckEnd::Top;
            // Both decks draw from the end of the `Vec`: the end is the top
            // and index 0 the bottom.
            let place = |deck: &mut Vec<CardId>, card: CardId| if top { deck.push(card) } else { deck.insert(0, card) };
            // An agenda out of the Runner's score area, with its points
            // (Oracle Thinktank's "Shuffle this agenda into R&D"). Public:
            // it was faceup there.
            if let Some(position) = ctx
                .acting_install
                .filter(|install| *install != InstallId::PLACEHOLDER)
                .and_then(|install| state.runner.scored_agendas.iter().position(|s| s.install_id == install && s.card == card_id))
            {
                let points = crate::rules::win::scored_value(state, registry, &state.runner.scored_agendas[position], Side::Runner).max(0) as u32;
                state.runner.scored_agendas.remove(position);
                state.runner.resources.agenda_points = state.runner.resources.agenda_points.gain(-(points as i32));
                place(&mut state.corp.r_and_d, card_id.clone());
                return Ok(vec![GameEvent::CardAddedToDeck { side: Side::Corp, card: card_id, top, revealed: true }]);
            }
            if registry.get(&card_id).is_some_and(|card| card.side == Side::Corp) {
                let in_hq = state.corp.hq.iter().position(|c| c == &card_id);
                if take_revealed(state, Side::Corp, &card_id) {
                    return Ok(in_hq.map_or_else(Vec::new, |position| {
                        let card = state.corp.hq.remove(position);
                        place(&mut state.corp.r_and_d, card.clone());
                        vec![GameEvent::CardAddedToDeck { side: Side::Corp, card, top, revealed: true }]
                    }));
                }
                let taken = if let Some(position) = in_hq {
                    Some(state.corp.hq.remove(position))
                } else if let Some(position) = state.corp.archives.iter().position(|a| a.card == card_id) {
                    Some(state.corp.archives.remove(position).card)
                } else if let Some(position) = r_and_d_copy(state, &card_id) {
                    Some(state.corp.r_and_d.remove(position))
                } else {
                    None
                };
                return Ok(taken.map_or_else(Vec::new, |card| {
                    place(&mut state.corp.r_and_d, card.clone());
                    vec![GameEvent::CardAddedToDeck { side: Side::Corp, card, top, revealed: false }]
                }));
            }
            // "That program", named by its install: the one this
            // resolution installed, if it is still in the rig. Gone, or
            // reinstalled under another handle, it is not moved. An install
            // still in the rig that holds another card is the card that
            // parked a selection (Buffer Drive's, choosing one of "those
            // cards" in the heap), and the chosen card is found below.
            let parking_install = ctx.acting_install.is_some_and(|install| state.runner.rig.iter().any(|c| c.install_id == install && c.card != card_id));
            if let Some(install) = ctx.acting_install.filter(|_| !parking_install) {
                if !state.runner.rig.iter().any(|c| c.install_id == install && c.card == card_id) {
                    return Ok(Vec::new());
                }
                let removed = crate::rules::pending_choice::remove_installed_card(state, registry, Side::Runner, &crate::dsl::CardZoneRef::OwnInstalled, install)?
                    .ok_or(RulesError::InstallNotFound(install))?;
                let (card, mut events) = (removed.card, removed.cascade);
                place(&mut state.runner.stack, card.clone());
                events.push(GameEvent::CardAddedToDeck { side: Side::Runner, card, top, revealed: true });
                return Ok(events);
            }
            if take_revealed(state, Side::Runner, &card_id) {
                let Some(position) = state.runner.grip.iter().position(|c| c == &card_id) else { return Ok(Vec::new()) };
                state.runner.grip.remove(position);
                place(&mut state.runner.stack, card_id.clone());
                return Ok(vec![GameEvent::CardAddedToDeck { side: Side::Runner, card: card_id, top, revealed: true }]);
            }
            // A card chosen on top of the stack (Blueberry!™ Diesel's "add 1
            // of those cards to the bottom of your stack"): the copy nearest
            // the top, which is the one looked at.
            if ctx.selected_in_stack
                && let Some(position) = state.runner.stack.iter().rposition(|c| c == &card_id)
            {
                let card = state.runner.stack.remove(position);
                place(&mut state.runner.stack, card.clone());
                return Ok(vec![GameEvent::CardAddedToDeck { side: Side::Runner, card, top, revealed: false }]);
            }
            let heap_locked = continuous::heap_is_locked(state, registry);
            for (zone, revealed) in [(&mut state.runner.heap, true), (&mut state.runner.grip, false)] {
                // Blacklist's: nothing out of the heap.
                if revealed && heap_locked {
                    continue;
                }
                if let Some(position) = zone.iter().position(|c| c == &card_id) {
                    zone.remove(position);
                    place(&mut state.runner.stack, card_id.clone());
                    return Ok(vec![GameEvent::CardAddedToDeck { side: Side::Runner, card: card_id, top, revealed }]);
                }
            }
            Ok(Vec::new())
        }

        Effect::AddToHand => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            // No install at all: the card acts from its owner's discard
            // pile (`TriggeredEffect::from_discard`), and is taken from
            // there — Subliminal Messaging's "reveal this card and add it
            // to HQ", which is faceup in Archives or was not heard — and
            // recorded as the revealed selection a prompt over Archives
            // would have made (`CardsSelected`), which Hyoubu Institute
            // hears as a reveal. A Runner event in the heap is below. Not
            // `PromptChooseCards` over Archives, which never offers the
            // last faceup copy of the operation it is resolving for
            // (`pending_choice::resolving_operation_in`): this card is not
            // resolving, and nothing tells the two apart once a "may" has
            // parked.
            if ctx.acting_install.is_none() && registry.get(&card_id).is_some_and(|definition| definition.side == Side::Corp) {
                let Some(position) = state.corp.archives.iter().rposition(|archived| archived.card == card_id && !archived.facedown) else { return Ok(Vec::new()) };
                state.corp.archives.remove(position);
                state.corp.hq.push(card_id.clone());
                let mut events = Vec::new();
                dispatcher::emit(state, registry, &mut events, GameEvent::CardsSelected { side: Side::Corp, cards: vec![card_id], revealed: true })?;
                return Ok(events);
            }
            // A Corp install goes to HQ as `Cost::AddSelfToHq` takes it
            // (Wall to Wall's "Add this asset to HQ").
            if let Some(installed) = acting_corp_install(state, ctx).filter(|installed| installed.card == card_id) {
                let install = installed.install_id;
                let Some((removed, mut events)) = uninstall::corp_install(state, registry, install)? else { return Ok(Vec::new()) };
                state.corp.hq.push(removed.card.clone());
                events.push(GameEvent::CardAddedToHand { side: Side::Corp, card: Some(removed.card), install, faceup: removed.rezzed });
                return Ok(events);
            }
            // A Runner event still resolving is in the play area
            // (`RunnerState::play_area`): Networking's "add this event to
            // your grip", after the payment it parked. The play area holds
            // it only while something it parked is open, so an event that
            // resolved at once has already been trashed, and stays so.
            if ctx.acting_install.is_none()
                && let Some(position) = state.runner.play_area.iter().rposition(|held| *held == card_id)
            {
                state.runner.play_area.remove(position);
                state.runner.grip.push(card_id.clone());
                return Ok(vec![GameEvent::CardAddedToHand { side: Side::Runner, card: Some(card_id), install: InstallId::PLACEHOLDER, faceup: true }]);
            }
            // A Runner event whose run has outlived it is in the heap:
            // Marathon's "When the run ends, … add Marathon to your grip
            // instead of trashing it if the run was successful", said by
            // the run's end (`SetRunEndedEffect`). The play filed it as the
            // run began, the run being the event's last instruction; it
            // comes back from there, the last copy, as Subliminal
            // Messaging's comes out of Archives.
            if ctx.acting_install.is_none()
                && registry.get(&card_id).is_some_and(|definition| definition.card_type == crate::dsl::CardType::Event)
                && let Some(position) = state.runner.heap.iter().rposition(|held| *held == card_id)
            {
                if continuous::heap_is_locked(state, registry) {
                    return Ok(Vec::new());
                }
                state.runner.heap.remove(position);
                state.runner.grip.push(card_id.clone());
                return Ok(vec![GameEvent::CardAddedToHand { side: Side::Runner, card: Some(card_id), install: InstallId::PLACEHOLDER, faceup: true }]);
            }
            let Some(install) = ctx.acting_install.filter(|install| state.runner.rig.iter().any(|c| c.install_id == *install && c.card == card_id)) else {
                return Ok(Vec::new());
            };
            let removed = crate::rules::pending_choice::remove_installed_card(state, registry, Side::Runner, &crate::dsl::CardZoneRef::OwnInstalled, install)?
                .ok_or(RulesError::InstallNotFound(install))?;
            let mut events = removed.cascade;
            state.runner.grip.push(removed.card.clone());
            events.push(GameEvent::CardAddedToHand { side: Side::Runner, card: Some(removed.card), install, faceup: true });
            Ok(events)
        }

        Effect::LookAtTopOfDeck { deck, count } => {
            let looker = carried_out_by(registry, ctx).ok_or(RulesError::MissingActingCardContext)?;
            let pile = match deck {
                Side::Corp => &state.corp.r_and_d,
                Side::Runner => &state.runner.stack,
            };
            // The top is the end of the `Vec`; named top first.
            let cards: Vec<CardId> = pile.iter().rev().take(*count as usize).cloned().collect();
            if cards.is_empty() {
                return Ok(Vec::new());
            }
            Ok(vec![GameEvent::CardsLookedAt { side: looker, deck: *deck, cards }])
        }

        // Onto a piece of ice: Spree's "host 1 installed trojan program on a
        // piece of ice protecting the attacked server", a trojan moved from
        // the ice it was on.
        Effect::HostRigCardOnInstall { card, host } if state.corp.installed.iter().any(|c| c.install_id == *host && c.slot == crate::rules::state::InstallSlot::Ice) => {
            if crate::rules::continuous::cannot_host(state, registry, *host) {
                return Err(RulesError::HostCannotHost(*host));
            }
            let host_card = state.corp.installed.iter().find(|c| c.install_id == *host).map(|c| c.card.clone()).expect("checked above");
            let hosted = state.runner.rig.iter_mut().find(|c| c.install_id == *card).ok_or(RulesError::InstallNotFound(*card))?;
            hosted.hosted_on_ice = Some(*host);
            hosted.hosted_on_rig_card = None;
            Ok(vec![GameEvent::CardHosted { card: hosted.card.clone(), host: Some(host_card) }])
        }
        Effect::HostRigCardOnInstall { card, host } => {
            if card == host {
                return Err(RulesError::InstallNotFound(*host));
            }
            if !state.runner.rig.iter().any(|c| c.install_id == *host) {
                return Err(RulesError::InstallNotFound(*host));
            }
            let hosted = state
                .runner
                .rig
                .iter_mut()
                .find(|c| c.install_id == *card)
                .ok_or(RulesError::InstallNotFound(*card))?;
            hosted.hosted_on_rig_card = Some(*host);
            let hosted_card = hosted.card.clone();
            let host_card = state.runner.rig.iter().find(|c| c.install_id == *host).map(|c| c.card.clone()).unwrap();
            Ok(vec![GameEvent::CardHosted { card: hosted_card, host: Some(host_card) }])
        }

        // A condition operation leaves the play area it resolved in and is
        // hosted on the install chosen. Nothing happens when the host has
        // left the table while the choice was parked: the operation stays
        // in the play area until the Corp's next turn, as a lockdown would.
        // A Runner's event (On the Lam, Political Graffiti): out of the
        // play area it waits in while its play is parked, or out of the
        // heap the engine filed it in as its play resolved (a run event
        // hosted when its run succeeds), into `RunnerState::conditions`
        // with a handle of its own. On a rig card, a Corp install, or an
        // agenda in the Corp's score area.
        Effect::HostThisAsCondition { host, event: Some(event), .. } => {
            if registry.get(event).is_none_or(|definition| definition.side != Side::Runner) {
                return Ok(Vec::new());
            }
            let Some(host_card) = state
                .find_corp_install(*host)
                .map(|c| c.card.clone())
                .or_else(|| state.find_rig_install(*host).map(|c| c.card.clone()))
                .or_else(|| state.corp.find_scored(*host).map(|scored| scored.card.clone()))
            else {
                return Ok(Vec::new());
            };
            let card = if let Some(position) = state.runner.play_area.iter().rposition(|held| held == event) {
                state.runner.play_area.remove(position)
            } else if let Some(position) = state.runner.heap.iter().rposition(|held| held == event).filter(|_| !continuous::heap_is_locked(state, registry)) {
                state.runner.heap.remove(position)
            } else {
                return Ok(Vec::new());
            };
            if crate::rules::continuous::cannot_host(state, registry, *host) {
                state.runner.heap.push(card);
                return Ok(Vec::new());
            }
            let handle = state.allocate_install_id();
            state.runner.conditions.push(crate::rules::state::HostedCondition { card: card.clone(), handle, host: *host, counters: 0 });
            Ok(vec![GameEvent::CardHosted { card, host: Some(host_card) }])
        }
        Effect::HostThisAsCondition { condition, host, .. } => {
            // On a Corp install (Eavesdrop's ice) or a Runner's (MCA
            // Informant's connection resource).
            let Some(host_card) = state.find_corp_install(*host).map(|c| c.card.clone()).or_else(|| state.find_rig_install(*host).map(|c| c.card.clone())) else {
                return Ok(Vec::new());
            };
            let position = state.corp.play_area.iter().position(|played| played.handle == *condition).ok_or(RulesError::InstallNotFound(*condition))?;
            let played = state.corp.play_area.remove(position);
            // A host that cannot host cards (Tithonium): the condition has
            // nowhere to be, and is trashed as it finishes resolving.
            if crate::rules::continuous::cannot_host(state, registry, *host) {
                crate::rules::turn_log::file_in_archives(state, crate::rules::state::ArchivedCard::faceup(played.card));
                return Ok(Vec::new());
            }
            state.corp.conditions.push(crate::rules::state::HostedCondition { card: played.card.clone(), handle: played.handle, host: *host, counters: 0 });
            Ok(vec![GameEvent::CardHosted { card: played.card, host: Some(host_card) }])
        }

        Effect::HostOtherIdentity { identity, host } => {
            // The host left the rig while the choice was parked: nothing to
            // host it on, so it stays in the pile.
            let Some(host_card) = state.find_rig_install(*host).map(|c| c.card.clone()) else {
                return Ok(Vec::new());
            };
            let Some(position) = state.runner.other_identities.iter().position(|card| card == identity) else {
                return Ok(Vec::new());
            };
            let card = state.runner.other_identities.remove(position);
            state.runner.hosted_identities.push(crate::rules::state::HostedIdentity { card: card.clone(), host: *host });
            Ok(vec![GameEvent::CardHosted { card, host: Some(host_card) }])
        }

        Effect::RevealUntilAndInstallInPlace { filter } => {
            let place = match ctx.triggering_event {
                Some(GameEvent::OperationPlayed { in_place_of: Some(place), .. }) => Some(*place),
                _ => None,
            };
            let mut events = Vec::new();
            // From the top (the end of `r_and_d`) down, each card shown as
            // it is reached (CR 1.21.3), until one is admitted.
            let mut found = None;
            for index in (0..state.corp.r_and_d.len()).rev() {
                let card = state.corp.r_and_d[index].clone();
                dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: Side::Corp, card: card.clone(), by: Side::Corp })?;
                if registry.get(&card).is_some_and(|definition| crate::dsl::card_matches_filter(definition, filter)) {
                    found = Some(index);
                    break;
                }
            }
            if let (Some(index), Some(place)) = (found, place) {
                let card = state.corp.r_and_d.remove(index);
                let creates = crate::rules::engine::creates_server(state, place.server);
                let install_id = state.allocate_install_id();
                let installed = crate::rules::InstalledCard {
                    card: card.clone(),
                    install_id,
                    server: place.server,
                    slot: crate::rules::InstallSlot::Ice,
                    rezzed: false,
                    advancement_tokens: 0,
                    counters: 0,
                    installed_this_turn: true,
                    seen_by_runner: true,
                    this_turn: Default::default(),
                    host: None,
                };
                // Before the ice now in that position, or outermost of none.
                let at = state
                    .corp
                    .installed
                    .iter()
                    .enumerate()
                    .filter(|(_, card)| card.server == place.server && card.slot == crate::rules::InstallSlot::Ice)
                    .nth(place.position as usize)
                    .map(|(at, _)| at);
                match at {
                    Some(at) => state.corp.installed.insert(at, installed),
                    None => state.corp.installed.push(installed),
                }
                if creates {
                    dispatcher::emit(state, registry, &mut events, GameEvent::ServerCreated { server: place.server })?;
                }
                dispatcher::emit(state, registry, &mut events, GameEvent::CardInstalled { side: Side::Corp, install: install_id, card: Some(card), server: place.server, from_hq: false })?;
                events.extend(evaluate_effect(state, &Effect::RezInstalled { install: install_id, pay_cost: false, discount: Amount::Fixed(0), refuse_unaffordable: false }, ctx, registry)?);
            }
            crate::rules::pending_choice::shuffle_decks(state, Side::Corp, &crate::dsl::CardZoneRef::OwnRAndD, None);
            Ok(events)
        }

        Effect::GainTextOf { card, on } => {
            // The copy left play while the choice was parked: nothing gains it.
            let Some(played) = played_mut(state, *on) else { return Ok(Vec::new()) };
            played.text_of = Some(card.clone());
            Ok(Vec::new())
        }

        Effect::InstallRunnerCardFromGrip => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            // Eligibility may have shifted since the selection was offered
            // (`CardFilter::InstallableRunnerCard` checked it then — but
            // Mutual Favor's fetched icebreaker was never filtered on
            // affordability at all). If the pick is not installable, the
            // card simply stays in the grip: the same "nothing to do"
            // leniency `PromptChooseCards`'s fewer-than-`min` case
            // establishes, never an error that would fail the decision
            // resolving it.
            if !crate::rules::engine::can_install_runner_card_from_grip(state, registry, &card_id) {
                return Ok(Vec::new());
            }
            crate::rules::engine::install_runner_card_from_grip_paying_cost(state, registry, card_id)
        }

        Effect::ImposeAdditionalCost { on, cost, until, this_install, approached_ice } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let source = ctx.attributed_card().ok_or(RulesError::UnresolvedCardTarget)?;
            // Bribery's "the first unrezzed piece of ice approached", heard
            // as it is approached.
            let approached = match approached_ice {
                true => Some(
                    state
                        .active_run
                        .as_ref()
                        .filter(|run| run.phase == RunPhase::ApproachIce)
                        .and_then(|run| run.ice.get(run.position))
                        .map(|ice| ice.install_id)
                        .ok_or(RulesError::NoActiveRun)?,
                ),
                false => None,
            };
            for step in on {
                // A rez is the Corp's, about ice: the one chosen, the one
                // approached, or each.
                let about = match (step, this_install, approached) {
                    (CostedStep::Rez, _, Some(ice)) => On::Install(ice),
                    (CostedStep::Rez, true, None) => On::Install(ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?),
                    (CostedStep::Rez, false, None) => On::EachIce,
                    _ => On::Player(Side::Runner),
                };
                state.lingering.push(LingeringEffect { what: Lingering::AdditionalCost { to: *step, cost: cost.clone() }, on: about, until, source: source.clone() });
            }
            Ok(Vec::new())
        }

        Effect::Prohibit { what, until, copies_of_it, this_install, encountered_ice, attacked_server, of_type } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            // The card whose text it is, for whoever shows it; a prohibition
            // with no card behind it has nothing to be shown as. About
            // copies, the acting card is the one revealed, and the text is
            // the card that asked for it.
            let acting = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
            let (on, source) = if let Some(kind) = of_type {
                (On::IceOfType(*kind), acting)
            } else if *encountered_ice {
                let ice = state
                    .active_run
                    .as_ref()
                    .filter(|run| run.phase == RunPhase::EncounterIce)
                    .and_then(|run| run.ice.get(run.position))
                    .map(|ice| ice.install_id)
                    .ok_or(RulesError::NotInEncounter)?;
                (On::Install(ice), acting)
            } else if *attacked_server {
                let server = state.active_run.as_ref().map(|run| run.server).ok_or(RulesError::NoActiveRun)?;
                (On::Server(server), acting)
            } else if *copies_of_it {
                (On::CopiesOf(acting.clone()), ctx.attributed_card().unwrap_or(acting))
            } else if *this_install {
                let install = ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?;
                (On::Install(install), ctx.attributed_card().unwrap_or(acting))
            } else {
                (On::Player(what.binds()), acting)
            };
            state.lingering.push(LingeringEffect { what: Lingering::Cannot(*what), on, until, source });
            Ok(Vec::new())
        }

        Effect::PlaceAdvancementCounters(amount) => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let placed = resolve_amount(amount, ctx, state, registry);
            let installed =
                acting_corp_install_mut(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            installed.advancement_tokens = installed.advancement_tokens.saturating_add(placed);
            let advancement_tokens = installed.advancement_tokens;
            let install = installed.install_id;
            // Not `CardAdvanced`: placing a counter is not advancing (CR
            // 1.18.2), so this must not reach `Trigger::OnAdvance` — but it
            // is a placement, which NeoTokyo Grid hears.
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::AdvancementCountersPlaced { install, card: Some(card_id.clone()), advancement_tokens })?;
            Ok(events)
        }

        Effect::RemoveAdvancementCounters(amount) => {
            let removed = resolve_amount(amount, ctx, state, registry);
            let Some(installed) = acting_corp_install_mut(state, ctx) else { return Ok(Vec::new()) };
            installed.advancement_tokens = installed.advancement_tokens.saturating_sub(removed);
            Ok(vec![GameEvent::AdvancementCountersRemoved {
                install: installed.install_id,
                card: Some(installed.card.clone()),
                advancement_tokens: installed.advancement_tokens,
            }])
        }

        Effect::MoveAllAdvancementCountersHere => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let here = acting_corp_install_mut(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?.install_id;
            let mut events = Vec::new();
            let mut moved = 0;
            for installed in state.corp.installed.iter_mut().filter(|c| c.install_id != here && c.advancement_tokens > 0) {
                moved += installed.advancement_tokens;
                installed.advancement_tokens = 0;
                events.push(GameEvent::AdvancementCountersRemoved { install: installed.install_id, card: Some(installed.card.clone()), advancement_tokens: 0 });
            }
            if moved > 0 {
                let installed = acting_corp_install_mut(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
                installed.advancement_tokens = installed.advancement_tokens.saturating_add(moved);
                let advancement_tokens = installed.advancement_tokens;
                // A move places them here (CR 1.9.2b).
                dispatcher::emit(state, registry, &mut events, GameEvent::AdvancementCountersPlaced { install: here, card: Some(card_id.clone()), advancement_tokens })?;
            }
            Ok(events)
        }

        Effect::BoostStrength { amount, duration } => {
            let acting = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            // A boost for the turn is no break's: Living Mural's "When you
            // install this program, it gets +3 strength for the remainder
            // of the turn" happens at its install. One for the run needs
            // only the run: Injection Attack's "during that run, the
            // chosen icebreaker gets +2 strength" is made as the run
            // begins, before any ice.
            match duration {
                EffectDuration::Turn => {}
                EffectDuration::Run => {
                    state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
                }
                _ => require_encounter(state)?,
            }
            let position = acting_rig_position(state, ctx)
                .ok_or_else(|| RulesError::CardNotInRig { side: Side::Runner, card: acting.clone() })?;
            // A hosted card can lengthen the boost (GAMEDRAGON™ Pro:
            // "abilities that increase its strength last for the remainder
            // of the run"; Gebrselassie: "of the turn"). Only ever a
            // lengthening: a `Turn` boost is already longer and stays
            // `Turn`.
            let host_install = state.runner.rig[position].install_id;
            let duration = match (duration, continuous::boosts_last(state, registry, host_install)) {
                (EffectDuration::Encounter, Some(longer)) => longer,
                (EffectDuration::Run, Some(EffectDuration::Turn)) => EffectDuration::Turn,
                (other, _) => *other,
            };
            let until = lingering::until(state, duration, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::Strength(*amount as i32), on: On::Install(host_install), until, source: acting.clone() });
            let new_strength = lingering::rig_strength(state, &state.runner.rig[position]);
            let mut events = Vec::new();
            let boosted = GameEvent::StrengthBoosted { card_id: acting.clone(), install: host_install, new_strength, delta: *amount as i32, duration };
            dispatcher::emit(state, registry, &mut events, boosted)?;
            Ok(events)
        }

        Effect::BoostsLastTheRun => {
            // "For the remainder of the run": nothing outside one.
            if state.active_run.is_none() {
                return Ok(Vec::new());
            }
            let install = ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?;
            let source = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            // Heard as the boost was made (`Trigger::OnStrengthBoosted`), so
            // the boost that set it off is one of the abilities it speaks
            // of: what that boost left for the encounter lasts the run.
            for effect in state.lingering.iter_mut() {
                if matches!(effect.what, Lingering::Strength(_)) && effect.on == On::Install(install) && matches!(effect.until, lingering::Until::EndOfEncounter(_)) {
                    effect.until = lingering::Until::EndOfRun;
                }
            }
            state.lingering.push(LingeringEffect { what: Lingering::BoostsLastTheRun, on: On::Install(install), until: lingering::Until::EndOfRun, source });
            Ok(Vec::new())
        }

        Effect::BreakSubroutines { count, restrict_to } => {
            let acting = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
            if run.phase != RunPhase::EncounterIce {
                return Err(RulesError::NotInEncounter);
            }

            // A breaker its own cost trashed (Revolver) contests with the
            // strength it had as the ability was used (`LastKnown::strength`).
            let breaker_strength = match acting_rig_card(state, ctx) {
                Some(breaker) => continuous::breaker_strength(state, registry, breaker),
                None => remembered(state, ctx)
                    .and_then(|known| known.strength)
                    .ok_or_else(|| RulesError::CardNotInRig { side: Side::Runner, card: acting.clone() })?,
            };

            let run = state.active_run.as_ref().unwrap();
            let ice = &run.ice[run.position];
            let (ice_card_id, ice_strength, ice_type, ice_install) =
                (ice.card_id.clone(), continuous::ice_strength(state, registry, ice), ice.ice_type, ice.install_id);
            if let Some(expected) = restrict_to
                && !continuous::ice_is(state, registry, ice_install, ice_type, *expected)
            {
                return Err(RulesError::InvalidBreakerSubtype {
                    breaker: acting.clone(),
                    ice: ice_card_id,
                    expected: *expected,
                });
            }
            if breaker_strength < ice_strength {
                return Err(RulesError::BreakerStrengthTooLow {
                    breaker: acting.clone(),
                    breaker_strength,
                    ice: ice_card_id,
                    ice_strength,
                });
            }

            // Collected/owned before any &mut state borrow below, so the
            // immutable `run`/`ice` reads above never overlap with
            // transition_subroutine's &mut state. A subroutine only a
            // printed subtype may break (Semak-samun) stays pending for a
            // breaker without it.
            let breaker_def = registry.get(acting);
            let pending = breakable_now(state, registry, ice, breaker_def, ctx.acting_install);
            if pending.is_empty() {
                return Err(RulesError::NoBreakableSubroutine { ice: ice_card_id });
            }
            break_pending(state, registry, pending, count, ctx.acting_install)
        }

        Effect::BreakSubroutinesUnconditionally { count } => {
            let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
            if run.phase != RunPhase::EncounterIce {
                return Err(RulesError::NotInEncounter);
            }
            let ice = &run.ice[run.position];
            let breaker_def = acting_card.and_then(|card| registry.get(card));
            let pending = breakable_now(state, registry, ice, breaker_def, ctx.acting_install);
            if pending.is_empty() {
                return Err(RulesError::NoBreakableSubroutine { ice: ice.card_id.clone() });
            }
            break_pending(state, registry, pending, count, ctx.acting_install)
        }

        Effect::Trace { base, on_success, on_failure } => {
            if state.active_trace.is_some() {
                return Err(RulesError::TraceAlreadyActive);
            }
            // "Trace[X]" is X as the trace is initiated, and stays that
            // number while anybody is asked to lower it.
            let base = resolve_amount(base, ctx, state, registry);
            let base = (base as i32 + crate::rules::continuous::trace_base_delta(state, registry, ctx.acting_install)).max(0) as u32;
            // Its base strength can be lowered first (Flip Switch).
            if let Some(events) = prevention::trace(state, registry, base, effect, ctx)? {
                return Ok(events);
            }
            start_trace(state, registry, base, on_success, on_failure.as_deref(), acting_card.cloned(), ctx.acting_install)
        }

        Effect::AccessFewer { count } => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.fewer_accesses = run.fewer_accesses.saturating_add(*count);
            Ok(Vec::new())
        }

        Effect::AddAdditionalAccess { server, count } => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            match server {
                ServerId::Hq => run.additional_hq_access = run.additional_hq_access.saturating_add(*count),
                ServerId::RnD => run.additional_rd_access = run.additional_rd_access.saturating_add(*count),
                // A rules no-op, not a modelling gap: a breach of Archives
                // accesses every card there and a breach of a remote every
                // card in its root, so "one additional card" changes
                // nothing. No event either — this used to emit
                // `AdditionalAccessGranted` here, recording a grant that
                // had no effect.
                ServerId::Archives | ServerId::Remote(_) => return Ok(Vec::new()),
            }
            Ok(vec![GameEvent::AdditionalAccessGranted { server: *server, count: *count }])
        }

        Effect::AccessFromBottomOfRnD => {
            state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?.rd_from_bottom = true;
            Ok(Vec::new())
        }

        Effect::BreachAfter(servers) => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            run.breaches_after.extend(servers.iter().copied());
            Ok(Vec::new())
        }

        Effect::SetAccessReplacement { server, effect, optional } => {
            let run = state.active_run.as_mut().ok_or(RulesError::NoActiveRun)?;
            let server = server.unwrap_or(run.server);
            run.access_replacement = Some((server, (**effect).clone(), *optional));
            run.access_replacement_card = acting_card.cloned();
            run.access_replacement_install = ctx.acting_install;
            Ok(vec![GameEvent::AccessReplacementSet { server }])
        }

        Effect::Sequence(effects) => evaluate_sequence(state, effects, ctx, registry),

        Effect::GainCreditsAmount(side, amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            gain_credits_from_ability(state, registry, *side, amount, ctx)
        }

        Effect::LoseCredits(side, amount) => {
            let before = state.resources(*side).credits.0;
            // What was actually removed, not the printed amount — recorded
            // for `Amount::CreditsLostThisResolution` (Account Siphon's
            // "2[c] for each credit lost"), and emitted, since "loses 3"
            // against a 2-credit pool loses 2.
            // Aircheck's "you cannot lose … credits from your credit pool":
            // nothing is lost, and the event says so.
            let locked = *side == Side::Runner && continuous::cannot(state, registry, crate::dsl::Prohibition::SpendOrLoseCreditPool);
            let lost = if locked { 0 } else { (*amount).min(before) };
            state.resources_mut(*side).credits = Credits(before - lost);
            ctx.credits_lost = lost;
            // Dispatched where it happens: Ixodidae's "whenever the Corp
            // loses at least 1[credit]".
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CreditsLost { side: *side, amount: lost })?;
            // The card whose text it is, as for a gain (Gold Farmer's "they
            // lose 1[credit]", which GameNET hears).
            if let Some(took) = took_credits(&events, *side, ctx.prompting_card.or(acting_card)) {
                dispatcher::emit(state, registry, &mut events, took)?;
            }
            Ok(events)
        }

        Effect::LoseCreditsAmount(side, amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            evaluate_effect(state, &Effect::LoseCredits(*side, amount), ctx, registry)
        }

        // Dispatched where it happens, as the basic action's is:
        // "when the Corp purges virus counters" hears Flyswatter too.
        Effect::PurgeVirusCounters => {
            let purged = crate::rules::engine::purge_all_virus_counters(state, registry);
            if let GameEvent::VirusCountersPurged { removed, .. } = &purged {
                ctx.virus_counters_purged = *removed;
            }
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, purged)?;
            Ok(events)
        }

        Effect::TurnFaceupInArchives => {
            let card = acting_card.ok_or(RulesError::MissingActingCardContext)?;
            let mut events = Vec::new();
            if let Some(archived) = state.corp.archives.iter_mut().find(|archived| archived.facedown && &archived.card == card) {
                archived.facedown = false;
                dispatcher::emit(state, registry, &mut events, GameEvent::ArchivesTurnedFaceup { count: 1 })?;
            }
            Ok(events)
        }

        Effect::TurnArchivesFacedown => {
            for archived in &mut state.corp.archives {
                archived.facedown = true;
            }
            Ok(Vec::new())
        }

        // Rewritten into the `PresentChoice` it is shorthand for: each option
        // followed by the same offer over the rest, one fewer to resolve.
        Effect::ResolveSomeOf { chooser, count, options, texts } => {
            if *count == 0 || options.is_empty() {
                return Ok(Vec::new());
            }
            let text_of = |index: usize| texts.get(index).cloned();
            let expanded: Vec<Effect> = options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    let remaining: Vec<Effect> =
                        options.iter().enumerate().filter(|(other, _)| *other != index).map(|(_, e)| e.clone()).collect();
                    let remaining_texts: Vec<String> =
                        (0..options.len()).filter(|other| *other != index).filter_map(text_of).collect();
                    Effect::Sequence(vec![
                        option.clone(),
                        Effect::ResolveSomeOf { chooser: *chooser, count: count - 1, options: remaining, texts: remaining_texts },
                    ])
                })
                .collect();
            // The printed clauses ride along one level: the option chosen
            // now is labelled by its own clause, the rest re-offered with
            // theirs.
            let expanded_texts: Vec<String> = (0..options.len()).map(|i| text_of(i).unwrap_or_default()).collect();
            let expanded_texts = if texts.is_empty() { Vec::new() } else { expanded_texts };
            evaluate_effect(state, &Effect::PresentChoice { chooser: *chooser, options: expanded, texts: expanded_texts }, ctx, registry)
        }

        // Rewritten into the `Sequence` it is shorthand for, its count read
        // once, now: each copy resolves in full, a choice in one parking
        // the rest behind it as any `Sequence` does.
        Effect::Repeat { times, effect } => {
            let times = resolve_amount(times, ctx, state, registry).min(MAX_REPEATS) as usize;
            if times == 0 {
                return Ok(Vec::new());
            }
            evaluate_effect(state, &Effect::Sequence(vec![(**effect).clone(); times]), ctx, registry)
        }

        Effect::Process(body) => evaluate_effect(state, &(**body).clone().with_process(effect), ctx, registry),

        // Written over by its process before anything resolves it.
        Effect::RepeatThisProcess => Ok(Vec::new()),

        Effect::ForEach { source, filter, effect } => {
            let side = controller(ctx, state, registry);
            // "This server", the one the card is in — or was in, when its
            // own cost has trashed it: Self-destruct's "[trash]: Trash all
            // cards installed in the root of or protecting this server".
            let filter = &filter.clone().with_this_server(acting_server(state, ctx));
            let positions = crate::rules::pending_choice::eligible_positions(state, registry, side, source, filter, ctx.acting_install, ctx.acting_card);
            let installs = crate::rules::pending_choice::zone_install_ids(state, side, source).ok_or(RulesError::UnresolvedCardTarget)?;
            let each: Vec<Effect> = positions.iter().filter_map(|position| installs.get(*position)).map(|install| (**effect).clone().with_each_install(*install)).collect();
            if each.is_empty() {
                return Ok(Vec::new());
            }
            evaluate_effect(state, &Effect::Sequence(each), ctx, registry)
        }

        Effect::LoseClicks(amount) => {
            // What was lost, not what was asked: a Runner with no click
            // left loses nothing, and Adjusted Chronotype hears nothing.
            let lost = state.runner.resources.clicks.0.min(*amount);
            state.runner.resources.clicks = Clicks(state.runner.resources.clicks.0 - lost);
            let mut events = Vec::new();
            if lost > 0 {
                crate::rules::dispatcher::emit(state, registry, &mut events, GameEvent::ClicksLost { side: Side::Runner, amount: lost, by_cost: false })?;
            }
            Ok(events)
        }

        Effect::GainClicks(side, amount) => {
            let resources = match side {
                Side::Corp => &mut state.corp.resources,
                Side::Runner => &mut state.runner.resources,
            };
            resources.clicks = Clicks(resources.clicks.0.saturating_add(*amount));
            if *side == Side::Runner && state.run_in_progress().is_some() {
                crate::rules::turn_log::record_click_gain_in_a_run(state);
            }
            Ok(vec![GameEvent::ClicksGained { side: *side, amount: *amount }])
        }

        Effect::InitiateRun(server) => {
            let paid = run::start_run(state, registry, *server)?;
            if let Some(run) = state.active_run.as_mut() {
                run.initiated_by = acting_card.cloned();
            }
            let run_initiated_event = GameEvent::RunInitiated { server: *server };
            let mut events = paid.clone();
            events.push(run_initiated_event.clone());
            events.extend(crate::rules::dispatcher::dispatch_event(state, registry, &run_initiated_event)?);
            events.extend(dispatch_cost_events(state, registry, &paid)?);
            Ok(events)
        }

        Effect::EffectIf { condition, effect, otherwise } => {
            let side = acting_side(acting_card, registry);
            if check_requirement(state, condition, side, ctx, registry).is_ok() {
                evaluate_effect(state, effect, ctx, registry)
            } else if let Some(otherwise) = otherwise {
                evaluate_effect(state, otherwise, ctx, registry)
            } else {
                Ok(Vec::new())
            }
        }

        Effect::OfferPaidChoice { side, cost, if_paid, if_declined, text, if_able } => {
            // A price read off the moment a trigger heard is read now, as a
            // parked choice's options are: Councilman's "pay credits equal
            // to its rez cost" is paid when the Runner accepts, and the rez
            // is not on the parked choice.
            let cost = match ctx.triggering_event {
                Some(_) => cost.clone().filled(&|amount| match amount {
                    Amount::TriggeringCardPrintedCost | Amount::TriggeringCardTrashCost | Amount::TriggeringAgendaAdvancementRequirement | Amount::PassedIceStrength => {
                        Some(resolve_amount(amount, ctx, state, registry))
                    }
                    _ => None,
                }),
                None => cost.clone(),
            };
            // "That card" a draw is about, read now for the same reason
            // (Bug's "you may pay 2[credit] to reveal that card"); the view
            // takes it out again for whoever did not draw it.
            let (if_paid, if_declined) = match ctx.triggering_event {
                Some(GameEvent::DrewCard { side: drawer, card }) => ((**if_paid).clone().with_drawn_card(*drawer, card), (**if_declined).clone().with_drawn_card(*drawer, card)),
                // Prey's "If you do, trash **that ice**": the ice the pass
                // was of, by its install, as a choice's options are
                // (`Effect::with_passed_ice`).
                Some(GameEvent::IcePassed { server, position, .. }) => {
                    let ice = state.active_run.as_ref().filter(|run| run.server == *server).and_then(|run| run.ice.get(*position as usize)).map(|ice| ice.install_id);
                    ((**if_paid).clone().with_passed_ice(*server, *position, ice), (**if_declined).clone().with_passed_ice(*server, *position, ice))
                }
                _ => ((**if_paid).clone(), (**if_declined).clone()),
            };
            state.pending_paid_choice = Some(PendingPaidChoice {
                side: *side,
                cost,
                if_paid,
                if_declined,
                text: text.clone(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingPaidChoiceResume::None,
            });
            if *if_able {
                // "Must pay, if able" (Tollbooth): accepted for the player
                // when it can be paid, declined when it cannot. A payment
                // that must ask how to split itself asks, by replay, as
                // any accept's would — and an answer that question refuses
                // is the replay's to refuse, not a payment that could not
                // be made: declined, it would leave the answer unread.
                let mut paying = state.clone();
                return match crate::rules::pending_choice::resolve_accept(&mut paying, registry, None) {
                    Ok(events) => {
                        *state = paying;
                        Ok(events)
                    }
                    Err(asked @ (RulesError::PaymentChoiceNeeded { .. } | RulesError::ChosenNumberOutOfRange { .. })) => Err(asked),
                    Err(_) => crate::rules::pending_choice::resolve_decline(state, registry),
                };
            }
            Ok(vec![GameEvent::PendingPaidChoiceOffered { side: *side }])
        }

        Effect::PresentChoice { chooser, options, texts } => {
            // A choice whose every option begins with a run is refused
            // where a run may not begin, as `PromptChooseServer` is: parked,
            // it is a decision no option can resolve. Omar Keung's "[click]:
            // Make a run on Archives" offers its two redirects as a choice,
            // and after Excalibur's "cannot make another run this turn" the
            // choice was parked and the game stalled (256-seed view sweep,
            // seed 160).
            if !options.is_empty() && options.iter().all(starts_a_run) {
                run::check_run_may_begin(state, registry)?;
            }
            // The moment a trigger heard is not on the parked decision, so
            // what an option reads off it is read now (`Effect::filled`).
            let options = match ctx.triggering_event {
                Some(_) => {
                    let fill = |amount: &Amount| match amount {
                        Amount::TriggeringCardPrintedCost
                        | Amount::TriggeringCardTrashCost
                        | Amount::PassedIceSubroutinesResolved
                        | Amount::PassedIceStrength
                        | Amount::UnbrokenSubroutinesThatEncounter
                        | Amount::RevealedBid(_)
                        | Amount::TriggeringAgendaAdvancementRequirement
                        | Amount::TimesThisActionThisTurn
                        | Amount::AboutToResolve
                        // Oduduwa's "place X advancement tokens on another
                        // piece of ice", X its own: inside the chosen
                        // card's `then` the acting card is the one chosen.
                        | Amount::HostedAdvancementTokens => Some(resolve_amount(amount, ctx, state, registry)),
                        // The purge a trigger heard (Acacia's); one the
                        // option makes itself (Reverse Infection's) is
                        // counted when it is made.
                        Amount::VirusCountersPurged if matches!(ctx.triggering_event, Some(GameEvent::VirusCountersPurged { .. })) => {
                            Some(resolve_amount(amount, ctx, state, registry))
                        }
                        // What an event's additional cost was paid with
                        // (Scavenge's "install 1 program from your grip or
                        // heap, paying X[credit] less"), which the play's own
                        // resolution carries and the parked choice does not —
                        // and only then: an option whose own cost will pay
                        // with a card reads that card when it does.
                        Amount::PaidCardPrintedCost if !ctx.paid_with.is_empty() => Some(resolve_amount(amount, ctx, state, registry)),
                        _ => None,
                    };
                    // The ice the pass was of, by its install while the run
                    // still has it at that position (False Echo's "that ice").
                    let passed = match ctx.triggering_event {
                        Some(GameEvent::IcePassed { server, position, .. }) => {
                            let ice = state.active_run.as_ref().filter(|run| run.server == *server).and_then(|run| run.ice.get(*position as usize)).map(|ice| ice.install_id);
                            Some((*server, *position, ice))
                        }
                        _ => None,
                    };
                    let accessed = match ctx.triggering_event {
                        Some(GameEvent::AccessPassed { card, .. }) => Some(card),
                        _ => None,
                    };
                    options
                        .iter()
                        .map(|option| {
                            let option = option.clone().filled(&fill);
                            let option = match passed {
                                Some((server, position, ice)) => option.with_passed_ice(server, position, ice),
                                None => option,
                            };
                            match accessed {
                                Some(card) => option.with_accessed_card(card),
                                None => option,
                            }
                        })
                        .collect()
                }
                None => options.clone(),
            };
            let option_count = options.len();
            state.pending_decision = Some(PendingDecision::ChooseEffect {
                chooser: *chooser,
                options,
                option_texts: texts.clone(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingChoicePresented { chooser: *chooser, option_count }])
        }

        Effect::PsiGame { on_match, on_differ, guess } => {
            // What each could spend on a bid (CR 10.14.3), fixed as the
            // game begins; a player who could bid only 0 is not asked.
            let most = |side, cap| {
                crate::rules::payment::available(state, registry, side, crate::rules::payment::Purpose::Other)
                    .min(cap)
                    .min(crate::rules::continuous::bid_limit(state, registry, side).unwrap_or(u32::MAX))
            };
            // A guess is bounded by what it guesses at, not by the Corp's
            // credits: how much of 0 to 2, or even (0) and odd (1). Push
            // Your Luck's "any number of credits" is the most the Runner
            // could spend.
            let (corp_max, runner_max) = match guess {
                None => (most(Side::Corp, crate::rules::pending_choice::PSI_MAX_BID), most(Side::Runner, crate::rules::pending_choice::PSI_MAX_BID)),
                Some(crate::dsl::PsiGuess::Amount) => (crate::rules::pending_choice::PSI_MAX_BID, most(Side::Runner, crate::rules::pending_choice::PSI_MAX_BID)),
                Some(crate::dsl::PsiGuess::Parity) => (1, most(Side::Runner, crate::rules::action_mask::MAX_CHOSEN_NUMBER)),
            };
            state.pending_decision = Some(PendingDecision::PsiGame {
                corp_bid: if corp_max == 0 { crate::rules::state::PsiBid::Bid(0) } else { crate::rules::state::PsiBid::Awaiting },
                corp_max,
                runner_max,
                on_match: on_match.clone(),
                on_differ: on_differ.clone(),
                guess: *guess,
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            match (corp_max, runner_max) {
                (0, 0) => crate::rules::pending_choice::finish_psi_game(state, registry, 0, Vec::new()),
                (0, _) => Ok(vec![GameEvent::NumberChoiceOffered { chooser: Side::Runner, min: 0, max: runner_max }]),
                _ => Ok(vec![GameEvent::NumberChoiceOffered { chooser: Side::Corp, min: 0, max: corp_max }]),
            }
        }

        Effect::ChooseNumber { chooser, min, max, of, then, text, secret } => {
            let mut most = resolve_amount(max, ctx, state, registry).min(crate::rules::action_mask::MAX_CHOSEN_NUMBER);
            if let Some(of) = of {
                most = most.min(resolve_amount(of, ctx, state, registry));
            }
            let min = resolve_amount(min, ctx, state, registry);
            if most <= min {
                // One number, or none the card allows: nobody is asked.
                // A range the state has emptied ("up to 2" of no tags)
                // resolves with what there is, as `RemoveTags` always
                // removed what it could.
                return evaluate_effect(state, &then.as_ref().clone().with_chosen_number(most), ctx, registry);
            }
            state.pending_decision = Some(PendingDecision::ChooseNumber {
                chooser: *chooser,
                min,
                max: most,
                then: then.clone(),
                text: text.clone(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
                secret: *secret,
                install: None,
            });
            Ok(vec![GameEvent::NumberChoiceOffered { chooser: *chooser, min, max: most }])
        }

        Effect::PromptChooseCards { side, source, filter, min, max, reveal, shuffle_after, destination, then, count, up_to } => {
            // "That many" and "up to that many", read now: nothing to ask
            // at 0.
            let (min, max) = match (count, up_to) {
                (Some(amount), _) | (None, Some(amount)) => {
                    let n = resolve_amount(amount, ctx, state, registry);
                    if n == 0 {
                        return Ok(Vec::new());
                    }
                    (if count.is_some() { n } else { 0 }, n)
                }
                (None, None) => (*min, *max),
            };
            // Reboot's facedown install is an install (Jua's "cannot
            // install cards"): nothing to ask when none may be made.
            if matches!(destination, Some(crate::dsl::CardZoneRef::OwnInstalledFacedown))
                && crate::rules::continuous::cannot(state, registry, crate::dsl::Prohibition::Install)
            {
                return Ok(Vec::new());
            }
            let paid = ctx.paid_with.first().and_then(|card| registry.get(card)).map(|definition| definition.card_type.clone());
            let this_type = acting_card.and_then(|card| registry.get(card)).map(|definition| definition.card_type.clone());
            let filter = &filter
                .clone()
                .with_this_server(acting_server(state, ctx))
                // "That server", the one the card chose (Climactic
                // Showdown's "1 piece of ice protecting that server").
                .with_chosen_server(acting_card.and_then(|card| crate::rules::lingering::chosen_server(state, card, ctx.acting_install)))
                .with_chosen_card_type(ctx.acting_install.and_then(|this| crate::rules::lingering::chosen_card_type(state, this)))
                .with_resolution(&|amount| resolve_amount(amount, ctx, state, registry), paid.as_ref(), this_type.as_ref());
            // A selection that trashes installed cards offers none its
            // chooser cannot trash (Jarogniew Mercs), whatever the card
            // file's filter says.
            let trashes = matches!(source, crate::dsl::CardZoneRef::OpponentInstalled | crate::dsl::CardZoneRef::OwnInstalled)
                && matches!(destination, Some(crate::dsl::CardZoneRef::OpponentDiscard | crate::dsl::CardZoneRef::OwnHeap | crate::dsl::CardZoneRef::OwnArchives));
            let narrowed;
            let filter = if trashes {
                narrowed = CardFilter::All(vec![filter.clone(), CardFilter::TrashableBy(*side)]);
                &narrowed
            } else {
                filter
            };
            let available = crate::rules::pending_choice::eligible_positions(state, registry, *side, source, filter, ctx.acting_install, ctx.acting_card);
            // "That many" when fewer qualify is as many as there are
            // (CR 1.2.4): Aggressive Secretary's "trash 1 program for each
            // advancement token" trashes every program when the Runner
            // has fewer than its tokens.
            let min = if count.is_some() { min.min(available.len() as u32) } else { min };
            // An installed Runner card trashed by the text of ice whose
            // `TrashLimit` this encounter has spent (Sorocaban Blade): there
            // is nothing it may choose.
            let trash_spent = *side == Side::Corp
                && matches!(source, crate::dsl::CardZoneRef::OpponentInstalled)
                && matches!(destination, Some(crate::dsl::CardZoneRef::OpponentDiscard))
                && !continuous::may_trash_with(state, registry, ctx.acting_install);
            if trash_spent || available.is_empty() || available.len() < min as usize {
                // Nothing to do — same "silently no-op" leniency
                // `DrawCards`/`TrashCard`'s "already gone" case establish.
                // e.g. Hansei Review's "if there are any cards in HQ".
                // Nothing eligible at all is the same case even for a
                // `min: 0` offer (Bumi 1.0 with no trojan in the rig):
                // parking a choice whose only resolution is an empty
                // confirmation costs the player a decision for nothing.
                // A search that finds nothing still shuffles (CR 8.7.3),
                // and was still a search.
                if *shuffle_after {
                    crate::rules::pending_choice::shuffle_decks(state, *side, source, destination.as_ref());
                }
                let mut events = Vec::new();
                if crate::rules::pending_choice::searches_own_deck(source, filter, *shuffle_after) {
                    dispatcher::emit(state, registry, &mut events, GameEvent::DeckSearched { side: *side })?;
                }
                return Ok(events);
            }
            // "This server" in the continuation is written in now: the
            // continuation keeps no triggering event to read it from.
            let then = match (then, this_server_even_if_gone(state, ctx)) {
                (Some(then), Some(server)) => Some(Box::new((**then).clone().with_this_server(server))),
                (then, _) => then.clone(),
            };
            // So is what a cost was paid with (Rejig's X).
            let then = match then {
                Some(then) if !ctx.paid_with.is_empty() => {
                    let cost = resolve_amount(&Amount::PaidCardPrintedCost, ctx, state, registry);
                    // Rosetta 2.0's install from the stack carries it as an
                    // `Amount`, which the walk every amount takes writes in.
                    Some(Box::new(then.with_paid_card_cost(cost).filled(&|amount| matches!(amount, Amount::PaidCardPrintedCost).then_some(cost))))
                }
                then => then,
            };
            state.pending_decision = Some(PendingDecision::ChooseCards {
                side: *side,
                source: source.clone(),
                filter: filter.clone(),
                min,
                max,
                reveal: *reveal,
                shuffle_after: *shuffle_after,
                destination: destination.clone(),
                then,
                selected: Vec::new(),
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingCardSelectionOffered { side: *side, min, max, source: ctx.attributed_card() }])
        }

        Effect::PromptChooseServer {
            chooser,
            rez_cost_delta,
            bonus_run_credits,
            allowed_servers,
            on_success,
            on_start,
            exclude_servers_run_this_turn,
            only_protected_by_ice,
            only_protected_by_unrezzed_ice,
            only_in,
            last_run_server,
            chosen_server,
            ignore_additional_costs,
            server_of,
        } => {
            // A parked `ChooseServer` is only ever resolved by
            // `run::start_run`, which rejects a second concurrent run — so
            // parking one while a run is active creates a decision *nothing*
            // can resolve, and (since a parked decision blocks every other
            // action) deadlocks the game outright.
            //
            // Checking the precondition here rather than deferring it to
            // resolution is what makes it visible to `legal_actions`'
            // dry-run probe, which then filters out the whole activating
            // ability instead of offering a click-sink. Same reason
            // `Effect::InitiateRun` is safe already: it calls `start_run`
            // inline, so its error surfaces to the probe.
            //
            // Found by `no_panics_or_deadlocks_across_many_seeds_system_gateway`:
            // Red Team's `[click]: Run a central server…` was being offered
            // mid-run.
            //
            // Shares `run::check_run_may_begin` with `start_run` itself
            // rather than restating the condition — the two MUST agree, or
            // this parks a decision `start_run` will refuse. See that
            // function's doc comment; a narrower copy here is exactly what
            // caused the original deadlock.
            // A Corp card's offer is made in the Corp's turn (An Offer You
            // Can't Refuse, `run::start_run_for_the_corp`).
            let for_the_corp = acting_card.and_then(|card| registry.get(card)).is_some_and(|card| card.side == Side::Corp);
            // Rigged Results' run is made only if it can be (`server_of`).
            if server_of.is_some() && run::check_run_may_begin_by(state, registry, for_the_corp).is_err() {
                return Ok(Vec::new());
            }
            run::check_run_may_begin_by(state, registry, for_the_corp)?;
            // Narrow the offer here, for the same reason as the check
            // above: an offer with nothing in it is a decision nothing can
            // resolve, and refusing to park makes the probe drop the
            // ability. The narrowed list is what the decision carries, so
            // resolution's re-check and the candidate filter need no
            // knowledge of why a server is missing.
            // "The first run each turn cannot be made against a remote
            // server" (Front Company): not offered, as `start_run` would
            // refuse it.
            let no_remote = crate::rules::continuous::cannot(state, registry, crate::dsl::Prohibition::RunOnRemote);
            // "You may not make another run on that server" (Marathon) and
            // "The Runner cannot initiate a run on this server" (Off the
            // Grid): not offered, as `start_run` would refuse it. Only a
            // server something is installed in has a card to forbid it.
            let barred = |server: &ServerId| crate::rules::continuous::run_prohibited_on(state, registry, *server);
            let any_barred = state.lingering.iter().any(|effect| matches!(effect.on, crate::rules::lingering::On::Server(_)))
                || state.corp.installed.iter().any(|installed| barred(&installed.server));
            // "Run the attacked server again": the last run's, if there was
            // one and it is still a server to run.
            // The one server a card names may since have gone, or be one
            // the Runner may not run.
            let runnable = |server: ServerId| {
                let exists = match server {
                    ServerId::Remote(id) => crate::rules::legal_actions::existing_remote_ids(state).contains(&id),
                    _ => true,
                };
                if !exists || (no_remote && matches!(server, ServerId::Remote(_))) || barred(&server) {
                    return Err(RulesError::NoServerLeftToRun);
                }
                Ok(Some(vec![server]))
            };
            // "Run that server" (Rigged Results): the server the chosen ice
            // protects, or no run at all when it cannot be run — the
            // choice that named it is answered after a secret spend was
            // revealed, and refusing it would leave nothing to do.
            if let Some(ice) = server_of {
                let Some(server) = state.find_corp_install(*ice).filter(|installed| installed.slot == crate::rules::InstallSlot::Ice).map(|installed| installed.server) else {
                    return Ok(Vec::new());
                };
                if runnable(server).is_err() || (!*ignore_additional_costs && !run::may_pay_run_cost(state, registry, server)) {
                    return Ok(Vec::new());
                }
            }
            let allowed_servers = if let Some(ice) = server_of {
                state.find_corp_install(*ice).map(|installed| vec![installed.server])
            } else if *last_run_server {
                runnable(state.last_completed_run.as_ref().map(|run| run.server).ok_or(RulesError::NoServerLeftToRun)?)?
            } else if *chosen_server {
                // "Run the chosen server" (Tracker): the server the card chose.
                runnable(
                    acting_card
                        .and_then(|card| crate::rules::lingering::chosen_server(state, card, ctx.acting_install))
                        .ok_or(RulesError::NoServerLeftToRun)?,
                )?
            } else {
                allowed_servers.clone()
            };
            let allowed_servers = &allowed_servers;
            let allowed_servers = if *exclude_servers_run_this_turn || *only_protected_by_ice || *only_protected_by_unrezzed_ice || only_in.is_some() || no_remote || any_barred {
                let already_run = &state.runner.servers_run_this_turn;
                // `None` means every server — enumerated the way
                // `legal_actions` offers them, fresh remote included.
                let every_server = || {
                    let existing = crate::rules::legal_actions::existing_remote_ids(state);
                    let mut servers = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
                    servers.extend(existing.iter().copied().map(ServerId::Remote));
                    servers.push(ServerId::Remote(crate::rules::legal_actions::fresh_remote_id(&existing)));
                    servers
                };
                let protected = |server: &ServerId| {
                    state.corp.installed.iter().any(|c| c.server == *server && c.slot == crate::rules::InstallSlot::Ice)
                };
                let offered: Vec<ServerId> = allowed_servers
                    .clone()
                    .unwrap_or_else(every_server)
                    .into_iter()
                    .filter(|server| !*exclude_servers_run_this_turn || !already_run.contains(server))
                    .filter(|server| !*only_protected_by_ice || protected(server))
                    .filter(|server| {
                        !*only_protected_by_unrezzed_ice
                            || state.corp.installed.iter().any(|c| c.server == *server && c.slot == crate::rules::InstallSlot::Ice && !c.rezzed)
                    })
                    .filter(|server| !no_remote || !matches!(server, ServerId::Remote(_)))
                    .filter(|server| !barred(server))
                    .filter(|server| {
                        only_in.is_none_or(|kind| {
                            let exists = match server {
                                ServerId::Remote(id) => crate::rules::legal_actions::existing_remote_ids(state).contains(id),
                                _ => true,
                            };
                            kind.admits(*server) && exists
                        })
                    })
                    .collect();
                if offered.is_empty() {
                    return Err(RulesError::NoServerLeftToRun);
                }
                Some(offered)
            } else {
                allowed_servers.clone()
            };
            // A server whose additional cost to run cannot be paid is not
            // offered, as `start_run` would refuse it (Earth Station's HQ
            // with no credit to pay); none left, and nothing is parked.
            let every_server = || {
                let existing = crate::rules::legal_actions::existing_remote_ids(state);
                let mut servers = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
                servers.extend(existing.iter().copied().map(ServerId::Remote));
                servers.push(ServerId::Remote(crate::rules::legal_actions::fresh_remote_id(&existing)));
                servers
            };
            let candidates = allowed_servers.clone().unwrap_or_else(every_server);
            let allowed_servers = if *ignore_additional_costs || candidates.iter().all(|server| run::may_pay_run_cost(state, registry, *server)) {
                allowed_servers
            } else {
                let payable: Vec<ServerId> = candidates.into_iter().filter(|server| run::may_pay_run_cost(state, registry, *server)).collect();
                if payable.is_empty() {
                    return Err(RulesError::NoServerLeftToRun);
                }
                Some(payable)
            };
            state.pending_decision = Some(PendingDecision::ChooseServer {
                chooser: *chooser,
                rez_cost_delta: *rez_cost_delta,
                bonus_run_credits: *bonus_run_credits,
                allowed_servers,
                on_success: on_success.clone(),
                on_start: on_start.clone(),
                install: None,
                move_to_root: false,
                remember: false,
                then: None,
                ignore_run_costs: *ignore_additional_costs,
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingServerChoiceOffered { chooser: *chooser }])
        }

        Effect::PromptMoveThisCardToAnotherRoot => {
            let Some(installed) = acting_corp_install(state, ctx) else { return Ok(Vec::new()) };
            // A piece of ice moves to protect another server (Sand Storm),
            // which any server may be protected by.
            let ice = installed.slot == crate::rules::state::InstallSlot::Ice;
            let own = installed.server;
            // "Central server only" holds at all times: such an upgrade is
            // not moved into a server it may not occupy (CR 8.5.12).
            let card = registry.get(&installed.card);
            let mut servers = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
            servers.extend(crate::rules::legal_actions::existing_remote_ids(state).into_iter().map(ServerId::Remote));
            servers.retain(|server| *server != own && (ice || card.is_none_or(|card| card.may_be_installed_in(*server))));
            if servers.is_empty() {
                return Ok(Vec::new());
            }
            state.pending_decision = Some(PendingDecision::ChooseServer {
                chooser: Side::Corp,
                rez_cost_delta: 0,
                bonus_run_credits: 0,
                allowed_servers: Some(servers),
                on_success: None,
                on_start: None,
                install: None,
                move_to_root: true,
                remember: false,
                then: None,
                ignore_run_costs: false,
                source_card: acting_card.cloned(),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingServerChoiceOffered { chooser: Side::Corp }])
        }

        Effect::PromptInstallCorpCard { origin_zone, ignore_costs, discount, then, remote_only, central_only, another_server, this_server, new_remote, rez, if_rezzed, if_installed, ignore_credit_costs, not_in_root_of, any_position, innermost, only_server, onto_this, unprotected } => {
            // "Ignoring credit costs": a discount of every credit, which a
            // price never goes below 0 for.
            let discount = &if *ignore_credit_costs { u32::MAX } else { *discount };
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            // First match by position: two copies of one card in HQ are
            // indistinguishable and interchangeable, so "the copy the Corp
            // just selected" and "the first copy" are the same card.
            let position = match origin_zone {
                crate::dsl::CardZoneRef::OwnHq => state.corp.hq.iter().position(|c| c == &card_id),
                // The copy the selection chose, by its face; any copy
                // when nothing chose one.
                crate::dsl::CardZoneRef::OwnArchives => state
                    .corp
                    .archives
                    .iter()
                    .position(|a| a.card == card_id && ctx.selected_facedown.is_none_or(|facedown| a.facedown == facedown)),
                // Poétrï Luxury Brands installs one of the top 3 cards of
                // R&D — the selection narrowed the offer to the top three
                // (`CardFilter::TopOfZone`), but the card is taken from
                // R&D as a whole, so this is a first-match lookup like
                // HQ's.
                crate::dsl::CardZoneRef::OwnRAndD => state.corp.r_and_d.iter().position(|c| c == &card_id),
                _ => return Err(RulesError::UnresolvedCardTarget),
            };
            // Card gone from the zone, an uninstallable type, or (for ICE)
            // no affordable destination: nothing to offer — the same
            // "nothing to do" leniency `PromptChooseCards` establishes. A
            // fresh remote is always free, so this only bites for a type
            // that cannot be installed at all.
            let Some(position) = position else { return Ok(Vec::new()) };
            let Some(card_def) = registry.get(&card_id) else { return Ok(Vec::new()) };
            let mut allowed = crate::rules::engine::corp_install_destinations(state, registry, card_def, *ignore_costs, *discount);
            if *remote_only {
                allowed.retain(|server| matches!(server, crate::rules::run::ServerId::Remote(_)));
            }
            if *central_only {
                allowed.retain(|server| !matches!(server, crate::rules::run::ServerId::Remote(_)));
            }
            if let Some(only) = only_server {
                allowed.retain(|server| server == only);
            }
            if *unprotected {
                allowed.retain(|server| crate::rules::engine::ice_protecting(state, *server) == 0);
            }
            if *another_server {
                let own = acting_corp_position(state, ctx).map(|position| state.corp.installed[position].server);
                allowed.retain(|server| Some(*server) != own);
            }
            if *this_server {
                let own = acting_corp_position(state, ctx).map(|position| state.corp.installed[position].server);
                allowed.retain(|server| Some(*server) == own);
            }
            // Onto the acting install: its server, whatever else is in the
            // root, since the card will not be in it.
            let host = if *onto_this {
                let Some(host) = acting_corp_position(state, ctx).map(|position| &state.corp.installed[position]) else { return Ok(Vec::new()) };
                let (own, install) = (host.server, host.install_id);
                if !card_def.may_be_installed_in(own) || !matches!(card_def.card_type, crate::dsl::CardType::Asset | crate::dsl::CardType::Agenda | crate::dsl::CardType::Upgrade) {
                    return Ok(Vec::new());
                }
                allowed = vec![own];
                Some(install)
            } else {
                None
            };
            // Not in that root, while it is a server: a remote nothing is
            // left in has ceased to exist (CR 4.6.8e) and its number may be
            // the new remote's. Ice is never in a root.
            let barred = match not_in_root_of {
                Some(crate::dsl::ThisServer::Server(server)) => Some(*server),
                Some(crate::dsl::ThisServer::This) => this_server_even_if_gone(state, ctx),
                None => None,
            };
            if let Some(barred) = barred
                && !matches!(card_def.card_type, crate::dsl::CardType::Ice(_))
                && (!matches!(barred, ServerId::Remote(_)) || state.corp.installed.iter().any(|installed| installed.server == barred))
            {
                allowed.retain(|server| *server != barred);
            }
            // The destinations hold the fresh remote only while the Corp
            // may create one (`corp_install_destinations`).
            if *new_remote {
                let fresh = crate::rules::run::ServerId::Remote(crate::rules::legal_actions::fresh_remote_id(&crate::rules::legal_actions::existing_remote_ids(state)));
                allowed.retain(|server| *server == fresh);
            }
            if allowed.is_empty() {
                return Ok(Vec::new());
            }
            state.pending_decision = Some(PendingDecision::ChooseServer {
                chooser: Side::Corp,
                rez_cost_delta: 0,
                bonus_run_credits: 0,
                allowed_servers: Some(allowed),
                on_success: None,
                on_start: None,
                move_to_root: false,
                remember: false,
                then: None,
                ignore_run_costs: false,
                install: Some(crate::rules::state::PendingInstallFromZone {
                    origin: origin_zone.clone(),
                    position,
                    pay_cost: !ignore_costs,
                    discount: *discount,
                    remote_only: *remote_only,
                    then: then.clone(),
                    rez: *rez,
                    if_rezzed: if_rezzed.clone(),
                    if_installed: if_installed.clone(),
                    any_position: *any_position,
                    innermost: *innermost,
                    host,
                }),
                // Deliberately NOT the chosen card: `source_card` passes
                // through the masked view, and the pick out of HQ is
                // hidden information until it lands. The install payload
                // above names it by position instead.
                source_card: None,
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingServerChoiceOffered { chooser: Side::Corp }])
        }

        Effect::MoveThisCardToRoot(server) => {
            let Some(position) = acting_corp_position(state, ctx) else { return Ok(Vec::new()) };
            let installed = &state.corp.installed[position];
            let may_occupy = registry.get(&installed.card).is_none_or(|card| card.may_be_installed_in(*server));
            if installed.slot != crate::rules::state::InstallSlot::Root || installed.server == *server || !may_occupy {
                return Ok(Vec::new());
            }
            let (card, from, install) = (installed.card.clone(), installed.server, installed.install_id);
            state.corp.installed[position].server = *server;
            // Heard by the card that moved (Isaac Liberdade).
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CardMoved { install, card: Some(card), from, to: *server })?;
            Ok(events)
        }

        Effect::ForceEncounter => match (ctx.acting_install, acting_card) {
            (Some(install), _) => crate::rules::run::force_encounter(state, registry, install),
            // An accessed card in HQ or R&D has no install: Chrysalis's
            // "they encounter it" (`run::encounter_accessed_ice`).
            (None, Some(card)) => crate::rules::run::encounter_accessed_ice(state, registry, &card.clone()),
            (None, None) => Ok(Vec::new()),
        },

        Effect::MoveThisIceInnermostAndEncounter => {
            let Some(install) = ctx.acting_install else { return Ok(Vec::new()) };
            crate::rules::run::move_innermost_and_encounter(state, registry, install)
        }

        Effect::MoveThisIceToOutermost => {
            let Some(server) = state.active_run.as_ref().map(|run| run.server) else { return Ok(Vec::new()) };
            let Some(position) = acting_corp_position(state, ctx) else { return Ok(Vec::new()) };
            if state.corp.installed[position].slot != crate::rules::state::InstallSlot::Ice {
                return Ok(Vec::new());
            }
            let outermost = state.corp.installed.iter().position(|c| c.server == server && c.slot == crate::rules::state::InstallSlot::Ice);
            if outermost == Some(position) {
                return Ok(Vec::new());
            }
            // Out of the list and back in front of the attacked server's
            // ice: `corp.installed` is outermost-first per server
            // (`engine::place_corp_card`).
            let mut ice = state.corp.installed.remove(position);
            let from = ice.server;
            ice.server = server;
            let (card, install) = (ice.card.clone(), ice.install_id);
            match state.corp.installed.iter().position(|c| c.server == server && c.slot == crate::rules::state::InstallSlot::Ice) {
                Some(index) => state.corp.installed.insert(index, ice),
                None => state.corp.installed.push(ice),
            }
            let mut events = Vec::new();
            if from != server {
                dispatcher::emit(state, registry, &mut events, GameEvent::CardMoved { install, card: Some(card), from, to: server })?;
            }
            Ok(events)
        }

        Effect::MoveThisIceToOutermostOf(server) => {
            let Some(position) = acting_corp_position(state, ctx) else { return Ok(Vec::new()) };
            if state.corp.installed[position].slot != crate::rules::state::InstallSlot::Ice || state.corp.installed[position].server == *server {
                return Ok(Vec::new());
            }
            // Out of the list and back in front of the server's ice:
            // `corp.installed` is outermost-first per server.
            let mut ice = state.corp.installed.remove(position);
            let from = ice.server;
            ice.server = *server;
            let (card, install) = (ice.card.clone(), ice.install_id);
            match state.corp.installed.iter().position(|c| c.server == *server && c.slot == crate::rules::state::InstallSlot::Ice) {
                Some(index) => state.corp.installed.insert(index, ice),
                None => state.corp.installed.push(ice),
            }
            let mut events = Vec::new();
            dispatcher::emit(state, registry, &mut events, GameEvent::CardMoved { install, card: Some(card), from, to: *server })?;
            events.extend(crate::rules::run::move_run_with_ice(state, registry, install)?);
            Ok(events)
        }

        Effect::PlayOperation { from: from @ (crate::dsl::CardZoneRef::OwnHeap | crate::dsl::CardZoneRef::OwnGrip | crate::dsl::CardZoneRef::OwnStack), ignoring_costs, ignoring_additional_costs, .. } => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let from = crate::rules::engine::EventOrigin::of(from).ok_or(RulesError::UnresolvedCardTarget)?;
            let waived = crate::rules::engine::Waived::of(*ignoring_costs, *ignoring_additional_costs);
            if !crate::rules::engine::can_play_event_from(state, registry, &card_id, from, waived) {
                return Ok(Vec::new());
            }
            crate::rules::engine::play_event_card(state, registry, card_id, from, waived)
        }
        Effect::PlayOperation { from, ignoring_costs, ignoring_additional_costs, remove_from_game } => {
            let waived = crate::rules::engine::Waived::of(*ignoring_costs, *ignoring_additional_costs);
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let from = crate::rules::engine::OperationOrigin::of(from).ok_or(RulesError::UnresolvedCardTarget)?;
            // Lenient, like every other "you may" here: an operation whose
            // cost or `play_requirement` has stopped holding since the
            // offer resolves to nothing rather than failing the action
            // that got here.
            if !crate::rules::engine::can_play_operation(state, registry, &card_id, from, waived) {
                return Ok(Vec::new());
            }
            crate::rules::engine::play_operation_card(state, registry, card_id, from, waived, *remove_from_game)
        }

        Effect::RezInstalled { install, pay_cost, discount, refuse_unaffordable } => {
            // Shares `engine::rez_install` with `PlayerAction::RezIce`, so a
            // discounted rez is paid the same way (`rules::payment`: a region's
            // hosted rez credits before the credit pool) and fires `OnRez`
            // identically. Unaffordable is a no-op, not an error: Mycoweb's
            // "you may rez ... paying 2[c] less" and both branches of
            // Biawak's forfeit choice must resolve to *something*, and a
            // failing effect would leave the decision that parked them
            // unresolvable. So is a card whose own ways to pay for its rez
            // are all unavailable (Bloop with no rezzed harmonic ice to
            // derez): CR 1.16.4c, an additional cost the Corp cannot pay
            // leaves the card unrezzed. `AlreadyRezzed`/`InstallNotFound`
            // still error — those mean the card was named wrongly, not
            // priced wrongly.
            // The placeholder is "the card this resolves as": a selection's
            // `then` substitutes it when the rez is the whole `then` (Send a
            // Message), and inside a `Sequence` it is read here instead —
            // Unleash rezzes the chosen ice and then resolves one of its
            // subroutines, as the same card.
            let install = if *install == InstallId::PLACEHOLDER {
                ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?
            } else {
                *install
            };
            let discount = resolve_amount(discount, ctx, state, registry);
            match crate::rules::engine::rez_install(state, registry, install, *pay_cost, discount) {
                Err(RulesError::NotEnoughCredits { .. } | RulesError::RezRestricted { .. } | RulesError::NoAvailableRezAlternative { .. }) if !*refuse_unaffordable => {
                    Ok(Vec::new())
                }
                other => other,
            }
        }

        // Both identities (Direct Access), by their handles, which
        // `rules::active` asks before counting an identity active.
        Effect::LoseAbilities { until, identities: true, .. } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let source = ctx.attributed_card().ok_or(RulesError::UnresolvedCardTarget)?;
            for identity in [InstallId::CORP_IDENTITY, InstallId::RUNNER_IDENTITY] {
                state.lingering.push(LingeringEffect { what: Lingering::LosesAbilities, on: On::Install(identity), until, source: source.clone() });
            }
            Ok(Vec::new())
        }
        Effect::LoseAbilities { until, attacked_root: true, .. } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let source = ctx.attributed_card().ok_or(RulesError::UnresolvedCardTarget)?;
            state.lingering.push(LingeringEffect { what: Lingering::LosesAbilities, on: On::RootOfAttackedServer, until, source });
            Ok(Vec::new())
        }
        Effect::LoseAbilities { until, attacked_root: false, .. } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let Some(install) = ctx.acting_install else { return Err(RulesError::UnresolvedCardTarget) };
            // A card gone from the table between the choice and now has
            // nothing left to lose.
            if state.find_rig_install(install).is_none() && state.find_corp_install(install).is_none() {
                return Ok(Vec::new());
            }
            let source = ctx.attributed_card().ok_or(RulesError::UnresolvedCardTarget)?;
            state.lingering.push(LingeringEffect { what: Lingering::LosesAbilities, on: On::Install(install), until, source });
            Ok(Vec::new())
        }

        Effect::LimitBreaks { at_most, until } => {
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            let install = ctx
                .acting_install
                .filter(|install| state.corp.installed.iter().any(|c| c.install_id == *install && c.slot == crate::rules::state::InstallSlot::Ice))
                .ok_or(RulesError::UnresolvedCardTarget)?;
            let source = ctx.attributed_card().ok_or(RulesError::UnresolvedCardTarget)?;
            state.lingering.push(LingeringEffect { what: Lingering::BreakLimit(*at_most), on: On::Install(install), until, source });
            Ok(Vec::new())
        }

        Effect::ChooseServer { only_protected_by_ice, other_than_attacked, only_in, then } => {
            let card = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            let chooser = registry.get(card).map_or(Side::Runner, |definition| definition.side);
            let mut servers = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
            servers.extend(crate::rules::legal_actions::existing_remote_ids(state).into_iter().map(ServerId::Remote));
            if *only_protected_by_ice {
                servers.retain(|server| state.corp.installed.iter().any(|c| c.server == *server && c.slot == crate::rules::state::InstallSlot::Ice));
            }
            if *other_than_attacked {
                let attacked = state.active_run.as_ref().map(|run| run.server);
                servers.retain(|server| Some(*server) != attacked);
            }
            if let Some(kind) = only_in {
                servers.retain(|server| kind.admits(*server));
            }
            if servers.is_empty() {
                return Ok(Vec::new());
            }
            state.pending_decision = Some(PendingDecision::ChooseServer {
                chooser,
                rez_cost_delta: 0,
                bonus_run_credits: 0,
                allowed_servers: Some(servers),
                on_success: None,
                on_start: None,
                install: None,
                move_to_root: false,
                remember: then.is_none(),
                then: then.clone(),
                ignore_run_costs: false,
                source_card: Some(card.clone()),
                prompting_card: ctx.attributed_card(),
                source_install: ctx.acting_install,
                resume: PendingChoiceResume::None,
            });
            Ok(vec![GameEvent::PendingServerChoiceOffered { chooser }])
        }

        Effect::ReplaceSpentRecurringCredit => {
            let side = if ctx.acting_install.is_some_and(|install| state.find_rig_install(install).is_some()) { Side::Runner } else { Side::Corp };
            crate::rules::payment::replace_recurring(state, registry, side, ctx)
        }

        Effect::SpendChosenServer => {
            let card = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            lingering::spend_chosen_server(state, &card, ctx.acting_install);
            Ok(Vec::new())
        }

        Effect::ReplaceSubroutines => {
            let card = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let ice = state
                .active_run
                .as_ref()
                .filter(|run| run.phase == RunPhase::EncounterIce)
                .and_then(|run| run.ice.get(run.position))
                .map(|ice| ice.install_id)
                .ok_or(RulesError::NotInEncounter)?;
            lingering::spend_chosen_server(state, &card, ctx.acting_install);
            state.lingering.push(LingeringEffect { what: Lingering::SubroutinesReplaced, on: On::Install(ice), until: lingering::Until::EndOfEncounter(ice), source: card });
            Ok(Vec::new())
        }

        Effect::ResolveSubroutineOfSelectedIce => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?;
            // The chain `CardFilter::NotRelaying` reads: a card already in
            // it continues from where it stands, any other begins it anew.
            if let (Some(run), Some(chosen)) = (state.active_run.as_mut(), ctx.acting_install) {
                let chain = &mut run.this_encounter.relayed;
                match ctx.prompting_install.and_then(|by| chain.iter().position(|install| *install == by)) {
                    Some(at) => chain.truncate(at + 1),
                    None => *chain = ctx.prompting_install.into_iter().collect(),
                }
                chain.push(chosen);
            }
            let Some(card_def) = registry.get(card_id) else { return Ok(Vec::new()) };
            let options: Vec<Effect> = card_def.subroutines.iter().map(|sub| sub.effect.clone()).collect();
            // Each option is the ice's own printed subroutine (the Linked
            // Clause Rule), not a rendering of its DSL.
            let texts: Vec<String> = card_def.subroutines.iter().map(|sub| sub.text.clone()).collect();
            // A rezzed piece of ice with no subroutines resolves nothing
            // rather than parking an empty choice — the same leniency an
            // empty `PromptChooseCards` offer takes.
            if options.is_empty() {
                return Ok(Vec::new());
            }
            // One subroutine is not a choice; resolve it directly rather
            // than asking the Corp to confirm the only option.
            if let [only] = options.as_slice() {
                let only = only.clone();
                return evaluate_effect(state, &only, ctx, registry);
            }
            evaluate_effect(state, &Effect::PresentChoice { chooser: Side::Corp, options, texts }, ctx, registry)
        }

        Effect::DeclareSubroutineNext(index) => {
            let run = state.active_run.as_mut().filter(|run| run.phase == RunPhase::EncounterIce).ok_or(RulesError::NotInEncounter)?;
            let pending = run.ice.get(run.position).and_then(|ice| ice.subroutines.get(*index)).is_some_and(|subroutine| subroutine.status == SubroutineStatus::Pending);
            if !pending {
                return Err(RulesError::InvalidSubroutineIndex(*index));
            }
            if !run.this_encounter.order.contains(index) {
                run.this_encounter.order.push(*index);
            }
            Ok(Vec::new())
        }

        Effect::ModifyHandSize { side, by, until } => {
            let source = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::HandSize(*by), on: On::Player(*side), until, source });
            Ok(Vec::new())
        }

        Effect::ModifyMemoryLimit { by, until } => {
            let source = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
            let until = lingering::until(state, *until, controller(ctx, state, registry), ctx.prompting_install.or(ctx.acting_install))?;
            state.lingering.push(LingeringEffect { what: Lingering::Memory(*by), on: On::Player(Side::Runner), until, source });
            Ok(Vec::new())
        }

        Effect::LowerEncounteredIceStrengthTo { to, duration } => {
            let ice = state
                .active_run
                .as_ref()
                .filter(|run| run.phase == RunPhase::EncounterIce)
                .and_then(|run| run.ice.get(run.position))
                .cloned()
                .ok_or(RulesError::NotInEncounter)?;
            let delta = (*to - continuous::ice_strength(state, registry, &ice)).min(0);
            evaluate_effect(state, &Effect::ModifyStrength { delta, ice: crate::dsl::StrengthOf::Encountered, duration: *duration }, ctx, registry)
        }

        Effect::AllottedClicksNextTurn(side, delta) => {
            let source = acting_card.cloned().ok_or(RulesError::UnresolvedCardTarget)?;
            state.lingering.push(LingeringEffect {
                what: Lingering::AllottedClicks(*delta),
                on: On::Player(*side),
                until: Until::NextTurnOf(*side),
                source,
            });
            Ok(Vec::new())
        }

        Effect::InstallAgendaFromRunnerScoreArea => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            let Some(position) = state.runner.scored_agendas.iter().position(|scored| scored.card == card_id && scored.as_agenda.is_none()) else {
                return Ok(Vec::new());
            };
            let points = crate::rules::win::scored_value(state, registry, &state.runner.scored_agendas[position], Side::Runner).max(0) as u32;
            // The tags are the price, and the offer was filtered so they
            // are there — but check anyway: a parked selection resolves
            // later than it was built, and paying half a cost is worse
            // than doing nothing.
            if state.runner.tags < points {
                return Ok(Vec::new());
            }
            // Into a new remote, which a limit on remotes may forbid.
            if !crate::rules::legal_actions::may_add_remote(state, registry) {
                return Ok(Vec::new());
            }
            state.runner.scored_agendas.remove(position);
            state.runner.resources.agenda_points = state.runner.resources.agenda_points.gain(-(points as i32));
            let mut events = evaluate_effect(state, &Effect::RemoveTags(Amount::Fixed(points)), ctx, registry)?;
            // A fresh remote: see the variant's doc comment for why the
            // Corp is not asked where.
            let existing = crate::rules::legal_actions::existing_remote_ids(state);
            let server = crate::rules::run::ServerId::Remote(crate::rules::legal_actions::fresh_remote_id(&existing));
            events.extend(crate::rules::engine::place_corp_card(
                state,
                registry,
                card_id,
                server,
                crate::rules::state::InstallSlot::Root,
                false,
                0,
                false,
                false,
                0,
                None,
            )?);
            Ok(events)
        }

        Effect::MoveRunToOutermost(server) => {
            let Some(server) = server.or_else(|| state.active_run.as_ref().map(|run| run.server)) else { return Ok(Vec::new()) };
            crate::rules::run::move_run_to_outermost(state, registry, server)
        }

        Effect::MoveRunToOutermostAndEncounter(server) => {
            let Some(server) = server.or_else(|| state.active_run.as_ref().map(|run| run.server)) else { return Ok(Vec::new()) };
            crate::rules::run::move_run_to_outermost_then(state, registry, server, true)
        }

        Effect::MoveRunToIce(crate::dsl::MovedTo::PassedIce) => match ctx.triggering_event {
            Some(GameEvent::IcePassed { server, position, .. }) => Ok(crate::rules::run::move_run_in_front_of(state, *server, *position as usize)),
            _ => Ok(Vec::new()),
        },
        Effect::MoveRunToIce(crate::dsl::MovedTo::Ice { server, position }) => Ok(crate::rules::run::move_run_in_front_of(state, *server, *position as usize)),
        Effect::MoveRunToIce(crate::dsl::MovedTo::Install(ice)) => crate::rules::run::move_run_in_front_of_install(state, registry, *ice, false),
        // Copycat's choice is the only way in; any other place is a no-op
        // until a card prints one.
        Effect::MoveRunPast(crate::dsl::MovedTo::Install(ice)) => crate::rules::run::move_run_in_front_of_install(state, registry, *ice, true),
        Effect::MoveRunPast(_) => Ok(Vec::new()),
        Effect::MoveRunToIce(crate::dsl::MovedTo::ChosenThisWay) => Ok(Vec::new()),
        Effect::MoveRunToIce(crate::dsl::MovedTo::ThisCard) => match ctx.acting_install {
            Some(ice) => crate::rules::run::move_run_back_to_ice(state, registry, ice),
            None => Ok(Vec::new()),
        },

        Effect::SwapApproachedIceWithCard { origin, this_ice } => {
            let card_id = acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();
            // "Swap it": nothing to swap once the ice has left the table
            // while the choice waited.
            let this = if *this_ice {
                match ctx.acting_install.filter(|install| state.find_corp_install(*install).is_some()) {
                    Some(install) => Some(install),
                    None => return Ok(Vec::new()),
                }
            } else {
                None
            };
            crate::rules::run::swap_approached_ice_with_card(state, registry, &card_id, origin, this)
        }

        Effect::DealDamageAmount(damage_type, amount) => {
            let resolved = resolve_amount(amount, ctx, state, registry);
            evaluate_effect(state, &Effect::DealDamage(*damage_type, resolved as usize), ctx, registry)
        }

        Effect::AddAdditionalAccessAmount { server, amount } => {
            let resolved = resolve_amount(amount, ctx, state, registry);
            evaluate_effect(state, &Effect::AddAdditionalAccess { server: *server, count: resolved }, ctx, registry)
        }

        Effect::BoostStrengthAmount { amount, duration } => {
            let resolved = resolve_amount(amount, ctx, state, registry);
            evaluate_effect(state, &Effect::BoostStrength { amount: resolved, duration: *duration }, ctx, registry)
        }
    }
}

/// The engine-level "you are encountering ICE right now" guard, shared by
/// the effects that only make sense mid-encounter.
///
/// The backstop half of a deliberate two-level split: `EffectRequirement::
/// DuringEncounter` on an icebreaker's `AbilityDef` gates whether the
/// ability is *offered* (soft, silent, and readable without evaluating
/// anything — which is what `paid_ability::has_usable_paid_ability` needs),
/// while this gates whether the effect can actually *resolve*, however it
/// was reached. `Effect::BreakSubroutines` and `ModifyStrength` already
/// enforced this inline; `BoostStrength` did not, which is why Cleaver's
/// "+1 strength" was a legal action on the Corp's turn.
fn require_encounter(state: &GameState) -> Result<(), RulesError> {
    let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
    if run.phase != RunPhase::EncounterIce {
        return Err(RulesError::NotInEncounter);
    }
    Ok(())
}

/// Which side's context an `EffectRequirement` check runs under, when the
/// caller only has `acting_card` (not an explicit `Side`) to go on —
/// `Effect::EffectIf`'s only source of "whose turn/state is this." Falls
/// back to `Side::Corp` for an unregistered/absent card, matching
/// `owning_side_of_target`'s own precedent for `CardTarget::ThisCard`.
fn acting_side(acting_card: Option<&CardId>, registry: &CardRegistry) -> Side {
    acting_card.and_then(|id| registry.get(id)).map(|c| c.side).unwrap_or(Side::Corp)
}

/// Fires every still-`Pending` subroutine on the ICE currently being
/// encountered, lowest index first — or in the order the Runner declared
/// (Street Magic, `declare_subroutine_order`) — stopping once none are left (or the
/// run/game ends out from under the loop — e.g. an `Effect::EndTheRun`
/// subroutine partway through). "Nothing left to resolve" is this
/// function's normal terminal condition, not a failure: it only returns
/// `Err` if `evaluate_effect` itself errors on one of the fired
/// subroutines' effects, in which case that error propagates immediately
/// and any already-fired subroutines stay fired (no rollback).
pub fn resolve_unbroken_subroutines(
    state: &mut GameState,
    registry: &CardRegistry,
) -> Result<Vec<GameEvent>, RulesError> {
    let mut events = Vec::new();

    loop {
        // Stop on a finished game, or when a subroutine we just fired parked
        // a Trace or a PendingPrevention — either spans future
        // PlayerActions, so the next pending subroutine must not fire
        // underneath it. `rules::trace::submit_runner_bid`/`paid_ability::
        // close_window`'s `Prevention` arm call this function again once
        // resolved, resuming the loop.
        if state.resolution_halted() {
            break;
        }

        // Immutable read only — ends before any mutation below, so it
        // never overlaps with the `&mut state` passed to transition_subroutine/evaluate_effect.
        let Some((index, install)) = state.active_run.as_ref().and_then(|run| {
            // A subroutine fired above may have removed this ICE from play
            // (or `run::reconcile_ice` moved the run for another reason):
            // the run then stands on the *next* ICE, in `ApproachIce`, with
            // all of its subroutines `Pending`. Firing those here would be
            // wrong twice over — and `transition_subroutine` would refuse
            // with `NotInEncounter`, failing the `PassPriority` that got
            // here and leaving the priority holder no legal action.
            if run.phase != RunPhase::EncounterIce {
                return None;
            }
            let ice = run.ice.get(run.position)?;
            // What the Runner declared first (Street Magic, CR 9.8.7d),
            // then anything left out of it in its printed place.
            let pending = |index: &usize| ice.subroutines.get(*index).is_some_and(|s| s.status == SubroutineStatus::Pending);
            let index = run.this_encounter.order.iter().copied().find(pending).or_else(|| ice.subroutines.iter().position(|s| s.status == SubroutineStatus::Pending))?;
            Some((index, ice.install_id))
        }) else {
            break;
        };
        // The Runner declares the order before the first subroutine of the
        // encounter resolves, one pick at a time while two or more are
        // undeclared (the last takes the last place); each pick is a
        // choice parked for them, which comes back here.
        if declare_subroutine_order(state, registry)? {
            crate::rules::pending_choice::mark_parked_resume_subroutines(state);
            break;
        }

        let (card_id, effect) = run::transition_subroutine(state, registry, index, SubroutineStatus::Resolved)?;
        // Pass the ICE itself as `acting_card` — needed for a subroutine
        // effect that self-references its own installed position (e.g.
        // Ansel 1.0/Brân 1.0's "install ... directly inward from this
        // ice," resolved via `Effect::InstallFromZoneIgnoringCost`'s
        // `PendingDecision::ChooseCards::source_card` lookup). No existing
        // subroutine effect relied on `acting_card` being absent here.
        // The other site a subroutine resolves at (`run::engine::step_subroutine`
        // is the first) — `EffectRequirement::SubroutineResolvedThisRun`.
        if let Some(run) = state.active_run.as_mut() {
            run.subroutine_resolved = true;
        }
        // The *install* too, not just the card: Mycoweb's "another rezzed
        // code gate" (`CardFilter::NotSourceCard`) has to know which copy
        // is asking, and "this card" lookups inside a subroutine resolve
        // against the encountered ice rather than the first install
        // sharing its name — the same per-install exactness the Rules
        // Audit gave activated abilities.
        // Announced before its effect (`Trigger::OnSubroutineResolved`), so
        // a subroutine that ends the run is heard while the run stands.
        dispatcher::emit(state, registry, &mut events, GameEvent::SubroutineFired { card_id: card_id.clone(), index, effect: effect.clone() })?;
        events.extend(evaluate_effect(state, &effect, &mut ResolutionContext::for_install(install, &card_id), registry)?);

        // Whatever that subroutine's effect parked — a trace, a
        // prevention, a paid choice, a decision (Ansel 1.0's first
        // subroutine parks a `ChooseCards`) — must resume this loop once
        // it resolves, so the later subroutines still fire.
        crate::rules::pending_choice::mark_parked_resume_subroutines(state);
    }

    Ok(events)
}

/// Parks the Runner's next pick of the order the encountered ice's
/// unbroken subroutines resolve in, and says whether it did — Street
/// Magic's "Unbroken subroutines resolve in the order of your choice" (CR
/// 9.8.7d: "If this ability is active when step 6.9.3c is reached for the
/// first time in an encounter, the Runner declares an order for the
/// unbroken subroutines … The new order is determined before any
/// subroutines are resolved"). Asked only while no subroutine has resolved
/// this encounter and two or more pending ones are undeclared; the pick is
/// a `PresentChoice` of `Effect::DeclareSubroutineNext`, one per
/// undeclared subroutine beside its printed text, made as the card that
/// says so. A `PresentChoice` rather than a decision of its own, because
/// every client, mask and bot already reads one, and a choice among
/// printed texts is what this is: a new `PlayerAction` and `ActionSpace`
/// segment for one card was the alternative.
fn declare_subroutine_order(state: &mut GameState, registry: &CardRegistry) -> Result<bool, RulesError> {
    let Some(run) = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce) else { return Ok(false) };
    let Some(ice) = run.ice.get(run.position) else { return Ok(false) };
    if ice.subroutines.iter().any(|s| s.status == SubroutineStatus::Resolved) {
        return Ok(false);
    }
    let undeclared: Vec<(usize, String)> = ice
        .subroutines
        .iter()
        .enumerate()
        .filter(|(index, s)| s.status == SubroutineStatus::Pending && !run.this_encounter.order.contains(index))
        .map(|(index, s)| (index, s.definition.text.clone()))
        .collect();
    if undeclared.len() < 2 {
        return Ok(false);
    }
    let Some((card, install)) = continuous::subroutine_orderer(state, registry) else { return Ok(false) };
    let (options, texts) = undeclared.into_iter().map(|(index, text)| (Effect::DeclareSubroutineNext(index), text)).unzip();
    let mut ctx = match install {
        Some(install) => ResolutionContext::for_install(install, &card),
        None => ResolutionContext::for_card(Some(&card)),
    };
    evaluate_effect(state, &Effect::PresentChoice { chooser: Side::Runner, options, texts }, &mut ctx, registry)?;
    Ok(state.pending_decision.is_some())
}

/// Fires every `TriggeredEffect` on `card_id`'s `CardRegistry` definition
/// matching `trigger`, in declaration order, evaluating each contained
/// `Effect` via `evaluate_effect` and collecting events. An unregistered
/// `card_id` (or one with no matching `TriggeredEffect`) is not an error —
/// yields `Ok(Vec::new())`, mirroring `run::access::compute_pending_choice`'s
/// existing "unrecognized card" default. Errors propagate immediately with
/// no rollback (already-fired effects/triggers stay applied), matching
/// `resolve_unbroken_subroutines`'s convention.
pub fn process_card_triggers(
    state: &mut GameState,
    registry: &CardRegistry,
    card_id: &CardId,
    trigger: Trigger,
    triggering_event: Option<&GameEvent>,
) -> Result<Vec<GameEvent>, RulesError> {
    let due = DeferredTrigger { announce: None,
        card: card_id.clone(),
        trigger,
        target: None,
        install: None,
        target_install: None,
        event: triggering_event.cloned(),
        continuation: None,
        heard: Default::default(),
        not_the_first_this_turn: false,
        fired: 0,
    };
    fire_card_triggers(state, registry, &due, false)
}

/// Which copy of `card` in R&D a card's text moves: during a breach of R&D,
/// the one the access reached — the topmost, working down (CR 7.4.7), or
/// the bottommost from the bottom (Showing Off) — which is Maya's "that
/// card"; otherwise the bottommost, as it always was. Copies the access
/// reached apart from it are not told apart: with two of one card accessed
/// in one breach, the copy nearer where the access began is the one moved.
fn r_and_d_copy(state: &GameState, card: &CardId) -> Option<usize> {
    let accessing = state.active_run.as_ref().filter(|run| run.access_state.as_ref().is_some_and(|access| access.server == ServerId::RnD));
    match accessing {
        Some(run) if !run.rd_from_bottom => state.corp.r_and_d.iter().rposition(|c| c == card),
        _ => state.corp.r_and_d.iter().position(|c| c == card),
    }
}

/// The one loop behind `process_card_triggers` and every firing in
/// `dispatcher`. `target` is the card the moment was about, carried for a
/// `TriggeredEffect` that says its effects act on it
/// (`acts_on_subject`) — the one case where "who reacts" and "what the
/// effect acts on" differ: Cookbook's "whenever you install a virus
/// program, you may place 1 virus counter on it" reacts as Cookbook but
/// acts on the just-installed program. The requirement is checked and
/// consumed as `card_id`; only the effects' context changes. With `announce`, a
/// `GameEvent::TriggerFired { card, trigger }` precedes each
/// `TriggeredEffect` that actually fires — after its requirement passed,
/// before its effects — which is the exact record the coverage harness
/// counts (`netrunner_session::Coverage::triggers_fired`). It used to
/// *infer* firings from the event that would have offered the trigger,
/// which could not see a failed requirement or a `still_applies` bail-out.
/// The two plain entry points do not announce: they are what a unit test
/// drives directly, and dozens of them assert exact event vectors that
/// gain nothing from the marker.
pub(crate) fn fire_card_triggers(
    state: &mut GameState,
    registry: &CardRegistry,
    due: &DeferredTrigger,
    announce: bool,
) -> Result<Vec<GameEvent>, RulesError> {
    let card_id = &due.card;
    let trigger = due.trigger;
    let triggering_event = due.event.as_ref();
    let Some(card) = registry.get(card_id) else {
        return Ok(Vec::new());
    };
    let mut events = Vec::new();
    let card_side = card.side;
    // Read before the loop: what the event was about does not change, and
    // the loop needs `state` mutably.
    let meant: Vec<bool> = card
        .triggers
        .iter()
        .map(|t| {
            t.trigger == trigger
                && due.heard.admits(t.subject)
                // A heap ability resolves only as heard from the heap, and
                // a card in play never resolves one (`Heard::FromDiscard`).
                && t.from_discard == (due.heard == crate::rules::state::Heard::FromDiscard)
                && t.from_runner_score_area == (due.heard == crate::rules::state::Heard::FromRunnerScoreArea)
                && t.from_hand == (due.heard == crate::rules::state::Heard::FromHand)
                && t.while_unrezzed == (due.heard == crate::rules::state::Heard::WhileUnrezzed)
                && !((t.first_each_turn || t.first_each_encounter) && due.not_the_first_this_turn)
                && listeners::when_admits(state, registry, t, card_side, card_id, due.install, triggering_event)
        })
        .collect();
    let fired_before = usize::from(due.fired);
    let meant: Vec<&crate::dsl::TriggeredEffect> =
        card.triggers.iter().zip(meant).filter(|(_, meant)| *meant).map(|(triggered, _)| triggered).collect();
    for (index, triggered) in meant.iter().enumerate().skip(fired_before) {
        // The one before parked a decision: the rest wait behind it on the
        // queue, as the rest of a `Sequence` does, rather than park a
        // second over it (`DeferredTrigger::fired`).
        if index > fired_before && state.is_resolution_blocked() {
            state.deferred_triggers.push(DeferredTrigger { fired: index as u8, ..due.clone() });
            break;
        }
        // The requirement is checked as the *reacting* card, the effects
        // resolve as the target (the card itself, unless `target` says
        // otherwise) — separate contexts, and one pair per
        // `TriggeredEffect`, so nothing a trigger's own effects accumulate
        // leaks into the next trigger on the same card.
        let owner_ctx = ResolutionContext::for_install_trigger(due.install, Some(card_id), triggering_event);
        if let Some(requirement) = &triggered.requirement
            && check_requirement(state, requirement, card_side, &owner_ctx, registry).is_err()
        {
            // Soft gate (see `TriggeredEffect::requirement`'s doc comment):
            // unmet just means no bonus this time, not an error propagated
            // to the caller — and no per-turn flag is consumed, since it was
            // never available to begin with.
            continue;
        }
        if announce {
            events.push(GameEvent::TriggerFired { card: card_id.clone(), trigger });
        }
        let mut effect_ctx = match &due.target {
            Some(target) if triggered.acts_on_subject => ResolutionContext::for_install_trigger(due.target_install, Some(target), triggering_event),
            _ => ResolutionContext::for_install_trigger(due.install, Some(card_id), triggering_event),
        };
        // What an event's additional cost was paid with, for the event's
        // own resolution (Rejig's "the card you added to your grip").
        if let Some(GameEvent::EventPlayed { card, paid_with, .. }) = triggering_event
            && trigger == Trigger::OnPlay
            && card == card_id
        {
            effect_ctx.paid_with = paid_with.clone();
        }
        // A trigger's effect list is a `Sequence` in all but name. "Those
        // cards" a batch trashed are written in, as a mill's `then` has
        // them (Buffer Drive's "add 1 of those cards").
        // "That card", the one the moment is about, is written in too, so
        // it outlives a choice parked ahead of it (Divested Trust's "add
        // the stolen agenda to HQ", behind its forfeit).
        // X, for the play of a card that costs X (Psychographics,
        // Brute-Force-Hack), written
        // into its own resolution as any chosen number is.
        let played_for_x = match triggering_event {
            Some(GameEvent::OperationPlayed { card, x: Some(x), .. } | GameEvent::EventPlayed { card, x: Some(x), .. }) if trigger == Trigger::OnPlay && card == card_id => Some(*x),
            Some(GameEvent::ResourceInstalled { card, x: Some(x), .. }) if trigger == Trigger::OnInstall && card == card_id => Some(*x),
            _ => None,
        };
        let with_x: Vec<Effect>;
        let triggered_effects: &[Effect] = match played_for_x {
            Some(x) => {
                with_x = triggered.effects.iter().cloned().map(|effect| effect.with_chosen_number(x)).collect();
                &with_x
            }
            None => &triggered.effects,
        };
        // The agenda a forfeit took: the one the play's own cost forfeited
        // (Sacrifice), or the one the moment is (Jemison Astronautics).
        let forfeited = match triggering_event {
            Some(GameEvent::OperationPlayed { card, forfeited: Some(agenda), .. }) if trigger == Trigger::OnPlay && card == card_id => Some(agenda),
            Some(GameEvent::AgendaForfeited { card: agenda, .. }) => Some(agenda),
            _ => None,
        };
        let with_forfeited: Vec<Effect>;
        let triggered_effects: &[Effect] = match forfeited {
            Some(agenda) => {
                with_forfeited = triggered_effects.iter().cloned().map(|effect| with_forfeited_agenda(effect, agenda, registry)).collect();
                &with_forfeited
            }
            None => triggered_effects,
        };
        // Asa Group's "install 1 non-agenda card from HQ in the root of or
        // protecting **the same server**": an install heard as it happened
        // writes its server over the install's `only_server` placeholder,
        // as Fast Break's first install writes its own into the next.
        let same_server: Vec<Effect>;
        let triggered_effects: &[Effect] = match triggering_event {
            // Mti Mwekundu's "protecting **that server**", the one approached.
            Some(GameEvent::CardInstalled { side: Side::Corp, server, .. } | GameEvent::ServerApproached { server }) if triggered_effects.iter().any(Effect::names_only_server) => {
                same_server = triggered_effects.iter().cloned().map(|effect| crate::rules::pending_choice::substitute_install_server(effect, *server)).collect();
                &same_server
            }
            // Jinja City Grid's "install it protecting **this server**": a
            // moment about no server narrows the install to the listener's.
            Some(GameEvent::DrewCard { .. }) if triggered_effects.iter().any(Effect::names_only_server) => {
                match due.install.and_then(|install| state.corp.installed.iter().find(|card| card.install_id == install)).map(|card| card.server) {
                    Some(server) => {
                        same_server = triggered_effects.iter().cloned().map(|effect| crate::rules::pending_choice::substitute_install_server(effect, server)).collect();
                        &same_server
                    }
                    None => triggered_effects,
                }
            }
            _ => triggered_effects,
        };
        let that_card = triggering_event
            .filter(|_| triggered_effects.iter().any(Effect::names_that_card))
            .and_then(|event| listeners::card_about(state, event, trigger));
        match (triggering_event, that_card) {
            (Some(GameEvent::CardsTrashedFromGripOrStack { cards, .. }), _) => {
                let effects: Vec<Effect> = triggered_effects.iter().cloned().map(|effect| effect.with_those_trashed(cards)).collect();
                events.extend(evaluate_sequence(state, &effects, &mut effect_ctx, registry)?);
            }
            (_, Some(card)) => {
                let effects: Vec<Effect> = triggered_effects.iter().cloned().map(|effect| effect.with_that_card(&card)).collect();
                events.extend(evaluate_sequence(state, &effects, &mut effect_ctx, registry)?);
            }
            _ => events.extend(evaluate_sequence(state, triggered_effects, &mut effect_ctx, registry)?),
        }
        if let Some(requirement) = &triggered.requirement {
            consume_requirement(state, requirement, card_side, &owner_ctx);
        }
    }
    Ok(events)
}

/// Resolves `effects` in order, as one printed sentence: stops at a
/// finished game, and when one of them parks something that spans future
/// `PlayerAction`s, queues the rest as a continuation pinned to the acting
/// card (see `Effect::Sequence`).
///
/// A slice, so that the two lists that are a `Sequence` in all but name —
/// a trigger's `effects` and an access interaction's — resolve through it
/// too. They each had a loop of their own: the trigger's stopped at a
/// parked decision and *dropped* the rest, and the access interaction's
/// did not stop at all, so Snare!'s "give the Runner 1 tag and do 3 net
/// damage" would have dealt the damage underneath the window its tag
/// opened — unannounced, since one thing is parked at a time, so a Net
/// Shield was never asked.
pub(crate) fn evaluate_sequence(
    state: &mut GameState,
    effects: &[Effect],
    ctx: &mut ResolutionContext<'_>,
    registry: &CardRegistry,
) -> Result<Vec<GameEvent>, RulesError> {
    let mut events = Vec::new();
    for (index, inner) in effects.iter().enumerate() {
        events.extend(evaluate_effect(state, inner, ctx, registry)?);
        // Stops at `GameOver`: Clearinghouse's `[DealDamage,
        // TrashCard(ThisCard)]` used to run its trash against a
        // finished game.
        if state.is_over() {
            break;
        }
        // That effect parked something spanning future
        // `PlayerAction`s: the rest of the sequence is queued as a
        // continuation on the deferred-trigger queue, pinned to the
        // acting card, and drains once the decision resolves — see
        // `Effect::Sequence`'s doc comment. Only a resolution with an
        // acting card can be pinned; a bare effect evaluation stops
        // here as it always did.
        if state.is_resolution_blocked() {
            let rest = &effects[index + 1..];
            if let (Some(card), false) = (ctx.acting_card, rest.is_empty()) {
                state.deferred_triggers.push(crate::rules::state::DeferredTrigger { announce: None,
                    card: card.clone(),
                    trigger: Trigger::OnPlay,
                    target: None,
                    install: ctx.acting_install,
                    target_install: None,
                    event: ctx.triggering_event.cloned(),
                    // What this resolution prevented, read now: an
                    // interrupt waits behind the window it is used in, and
                    // the rest resolves with a context of its own
                    // (Ramujan-reliant 550 BMI's "trash cards … equal to
                    // the amount of damage prevented").
                    continuation: Some(Effect::Sequence(rest.to_vec()).filled(&|amount| matches!(amount, Amount::PreventedThisResolution).then_some(ctx.prevented))),
                    heard: Default::default(),
                    not_the_first_this_turn: false,
                    fired: 0,
                });
            }
            break;
        }
    }
    Ok(events)
}

/// Whether firing `due` right now would resolve anything: some
/// `TriggeredEffect` it names has no requirement, or one that passes.
///
/// A read, never a dry run — it consumes no per-turn flag and resolves no
/// effect. `dispatcher::offer_trigger_order` uses it so that a trigger whose
/// condition is already false ("from the root of **this server**", scored
/// elsewhere) is not something a player is asked to order.
pub(crate) fn would_fire(state: &GameState, registry: &CardRegistry, due: &DeferredTrigger) -> bool {
    if due.continuation.is_some() {
        return true;
    }
    let Some(card) = registry.get(&due.card) else { return false };
    let ctx = ResolutionContext::for_install_trigger(due.install, Some(&due.card), due.event.as_ref());
    let meant = |t: &&TriggeredEffect| {
        t.trigger == due.trigger
            && due.heard.admits(t.subject)
            && t.from_discard == (due.heard == crate::rules::state::Heard::FromDiscard)
            && t.from_runner_score_area == (due.heard == crate::rules::state::Heard::FromRunnerScoreArea)
            && t.from_hand == (due.heard == crate::rules::state::Heard::FromHand)
            && !(t.first_each_turn && due.not_the_first_this_turn)
            && listeners::when_admits(state, registry, t, card.side, &due.card, due.install, due.event.as_ref())
    };
    // What already fired from this entry is not still to come.
    card.triggers.iter().filter(meant).skip(usize::from(due.fired)).any(|triggered| {
        triggered.requirement.as_ref().is_none_or(|requirement| check_requirement(state, requirement, card.side, &ctx, registry).is_ok())
    })
}

/// The installed card an `Effect::TrashCard` target names, as the thing
/// `rules::prevention` would park — `None` for a target that is not an
/// install (the top of a deck, the cards hosted on a host, a card trashing
/// itself out of a hand), whose trash no card in the pool can prevent.
fn installed_target(state: &GameState, registry: &CardRegistry, target: &CardTarget, ctx: &ResolutionContext<'_>) -> Option<WouldHappen> {
    let by = carried_out_by(registry, ctx);
    let corp = |position: usize| {
        let install = &state.corp.installed[position];
        WouldHappen::Trash { owner: Side::Corp, install: install.install_id, by }
    };
    let rig = |position: usize| {
        let install = &state.runner.rig[position];
        WouldHappen::Trash { owner: Side::Runner, install: install.install_id, by }
    };
    match target {
        CardTarget::ThisCard => acting_corp_position(state, ctx).map(corp).or_else(|| acting_rig_position(state, ctx).map(rig)),
        CardTarget::CorpInstalled { card, server } => {
            state.corp.installed.iter().position(|installed| installed.card == *card && installed.server == *server).map(corp)
        }
        CardTarget::HostIce | CardTarget::EncounteredIce => {
            let (host, _, _) = resolve_corp_installed_target(state, target, ctx).ok()?;
            state.corp.installed.iter().position(|installed| installed.install_id == host).map(corp)
        }
        CardTarget::ConditionHost => condition_host(state, ctx).map(|(owner, install)| WouldHappen::Trash { owner, install, by }),
        CardTarget::RunnerRig(card) => state.runner.rig.iter().position(|installed| &installed.card == card).map(rig),
        CardTarget::Install(install) => state
            .corp
            .installed
            .iter()
            .position(|installed| installed.install_id == *install)
            .map(corp)
            .or_else(|| state.runner.rig.iter().position(|installed| installed.install_id == *install).map(rig)),
        // Many cards, trashed one after another by `trash_card`: no Corp
        // card in the pool prevents a trash, so nobody would be asked.
        CardTarget::TopOfStack { .. } | CardTarget::HostedOnThisCard | CardTarget::RandomFromHand(_) | CardTarget::AttackedServerRoot | CardTarget::SetAside | CardTarget::DrawnCard | CardTarget::Drawn { .. } | CardTarget::AccessedCard | CardTarget::Accessed(_) => None,
    }
}

/// Trashes one installed card by its handle — what a parked trash resolves
/// to once nobody prevented it, and what a selection-trash the players were
/// asked about does. Exact with two copies installed, where
/// `trash_card`'s `CardTarget`s name a card and take the first. Nothing
/// happens if the install left play while the trash was parked.
pub(crate) fn trash_install(
    state: &mut GameState,
    registry: &CardRegistry,
    owner: Side,
    install: InstallId,
    by: Option<Side>,
) -> Result<Vec<GameEvent>, RulesError> {
    match owner {
        Side::Corp => {
            let Some((removed, mut events)) = uninstall::corp_install(state, registry, install)? else { return Ok(Vec::new()) };
            // A rezzed install was faceup on the table, and a card the
            // Runner is accessing has been seen whatever its rez state.
            let seen = removed.rezzed || runner_is_accessing(state, &removed.card);
            crate::rules::turn_log::file_in_archives(state, orient(removed.card.clone(), seen));
            let trashed = Some(crate::rules::event::TrashedInstall::of(&removed, false));
            events.push(GameEvent::CardTrashed { side: Side::Corp, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by, install: trashed, damage: None });
            events.extend(cascade_trash_hosted_programs(state, install));
            Ok(events)
        }
        Side::Runner => {
            let Some(position) = state.runner.rig.iter().position(|c| c.install_id == install) else { return Ok(Vec::new()) };
            let removed = state.runner.rig.remove(position);
            file_trashed_rig_card(state, registry, removed.card.clone());
            let mut events = vec![GameEvent::CardTrashed { side: Side::Runner, card: removed.card.clone(), from: crate::dsl::TrashedFrom::Installed, by, install: None, damage: None }];
            events.extend(cascade_trash_hosted_on_rig_card(state, registry, &removed));
            Ok(events)
        }
    }
}

/// Resolves a `CardTarget` to a concrete Corp installed `(CardId,
/// ServerId)` — for `Effect::DerezCard`, which (unlike `TrashCard`) only
/// ever makes sense against a Corp install. `CorpInstalled`/`HostIce`
/// resolve directly (mirroring `trash_card`'s own `HostIce` resolution);
/// every other `CardTarget` variant errors `UnresolvedCardTarget`, since
/// none of them can ever name a Corp installed card.
fn resolve_corp_installed_target(
    state: &GameState,
    target: &CardTarget,
    ctx: &ResolutionContext<'_>,
) -> Result<(InstallId, CardId, ServerId), RulesError> {
    match target {
        CardTarget::CorpInstalled { card, server } => {
            let installed = state
                .corp
                .installed
                .iter()
                .find(|c| &c.card == card && c.server == *server)
                .ok_or_else(|| RulesError::CardNotInstalled { card: card.clone() })?;
            Ok((installed.install_id, card.clone(), *server))
        }
        CardTarget::HostIce => {
            // The acting trojan's host, by install — exact even with two
            // copies of the host ICE on the table.
            let host = acting_rig_card(state, ctx).and_then(|c| c.hosted_on_ice).ok_or(RulesError::UnresolvedCardTarget)?;
            let installed = state.find_corp_install(host).ok_or(RulesError::InstallNotFound(host))?;
            Ok((host, installed.card.clone(), installed.server))
        }
        // By install, off the run: two copies of one ice on a server are
        // two targets.
        CardTarget::EncounteredIce => {
            let run = state.active_run.as_ref().filter(|run| run.phase == crate::rules::run::RunPhase::EncounterIce).ok_or(RulesError::NotInEncounter)?;
            let ice = run.ice.get(run.position).ok_or(RulesError::NotInEncounter)?;
            let installed = state.find_corp_install(ice.install_id).ok_or(RulesError::InstallNotFound(ice.install_id))?;
            Ok((ice.install_id, installed.card.clone(), installed.server))
        }
        // A `PromptChooseCards::then` over the Corp's installs runs with the
        // chosen install as the acting one — Maglectric Rapid's "derez 1
        // installed Corp card" names it as `ThisCard`, the convention
        // `TrashCard(ThisCard)` already follows.
        CardTarget::ThisCard => {
            let install = ctx.acting_install.ok_or(RulesError::UnresolvedCardTarget)?;
            let installed = state.find_corp_install(install).ok_or(RulesError::UnresolvedCardTarget)?;
            Ok((install, installed.card.clone(), installed.server))
        }
        CardTarget::Install(install) => {
            let installed = state.find_corp_install(*install).ok_or(RulesError::UnresolvedCardTarget)?;
            Ok((*install, installed.card.clone(), installed.server))
        }
        CardTarget::RunnerRig(_)
        | CardTarget::TopOfStack { .. }
        | CardTarget::HostedOnThisCard
        | CardTarget::RandomFromHand(_)
        | CardTarget::AttackedServerRoot
        | CardTarget::SetAside
        | CardTarget::DrawnCard | CardTarget::Drawn { .. } | CardTarget::AccessedCard | CardTarget::Accessed(_) => {
            Err(RulesError::UnresolvedCardTarget)
        }
        // A condition's host, when it is a piece of Corp ice (Eavesdrop's).
        CardTarget::ConditionHost => {
            let (_, host) = condition_host(state, ctx).filter(|(owner, _)| *owner == Side::Corp).ok_or(RulesError::UnresolvedCardTarget)?;
            let installed = state.find_corp_install(host).ok_or(RulesError::InstallNotFound(host))?;
            Ok((host, installed.card.clone(), installed.server))
        }
    }
}

/// Fires `Trigger::OnDamageDealt` for each `DamageTaken` among `events` —
/// the hook AU Co.: The Gold Standard in Clones counts damage with.
///
/// Called where the damage actually lands rather than from
/// `dispatch_event`'s own table, because `DamageTaken` is produced deep
/// inside `damage::apply_damage` and returned, never dispatched: only
/// `DamageAboutToResolve` (the prevention window) goes through the
/// dispatcher. Nothing fires once the damage has ended the game.
///
/// Dispatching a recorded event after the fact, rather than emitting it
/// where it is made, is fine for as long as nobody forgets to:
/// `dispatcher::audit` fails any action whose record holds a `DamageTaken`
/// that did not come through here. `damage::apply_damage` keeps returning
/// plain data because it is public API with no registry to dispatch with,
/// and moving the dispatch inside it would reorder the record.
pub(crate) fn dispatch_damage_taken(
    state: &mut GameState,
    registry: &CardRegistry,
    events: &[GameEvent],
) -> Result<Vec<GameEvent>, RulesError> {
    let mut fired = Vec::new();
    for event in events {
        // The cards the damage trashed out of the grip are the damage's
        // too (CR 10.4.2a), heard after it.
        if matches!(event, GameEvent::DamageTaken { .. } | GameEvent::CardTrashed { by: Some(_), .. }) && !state.is_over() {
            fired.extend(dispatcher::dispatch_event(state, registry, event)?);
        }
    }
    // And their batch (Buffer Drive), after them.
    if let Some(batch) = grip_or_stack_batch(events)
        && !state.is_over()
    {
        dispatcher::emit(state, registry, &mut fired, batch)?;
    }
    Ok(fired)
}

/// `GameEvent::AbilityTookCredits` for what `paid` took from `side`, when
/// it took at least 1[credit] and a card asked for it: the one test of
/// whether a card's ability made a player spend or lose credits, for every
/// site that announces one — a cost of a card's ability (`engine::
/// activate_ability`), a paid choice a card offered (`pending_choice::
/// resolve_accept`), a bid in a card's trace (`trace::submit_runner_bid`)
/// and a loss a card's text resolved (`Effect::LoseCredits`). A payment
/// site pushes it among the cost events it dispatches after the effect,
/// so it is heard where the Payment Rule hears every cost.
///
/// "At least 1": a payment reports its credit pool's share even at 0, and
/// a loss from an empty pool is a loss of 0 (CR 9.12.2b), so any share
/// above 0 from any pool is the test, never the event's presence.
pub(crate) fn took_credits(paid: &[GameEvent], side: Side, card: Option<&CardId>) -> Option<GameEvent> {
    let card = card?;
    let took = paid.iter().any(|event| match event {
        GameEvent::CreditsSpent { side: spender, amount } | GameEvent::CreditsLost { side: spender, amount } => *spender == side && *amount > 0,
        GameEvent::CreditsSpentFromOutsidePool { side: spender, amount, .. } => *spender == side && *amount > 0,
        GameEvent::BadPublicityCreditsSpent { amount } | GameEvent::BonusRunCreditsSpent { amount } => side == Side::Runner && *amount > 0,
        _ => false,
    });
    took.then(|| GameEvent::AbilityTookCredits { side, card: card.clone() })
}

/// Credits gained by a resolving card, as opposed to by a click or a
/// trace payout: pays them, emits `CreditsGained`, and — when there is an
/// acting card to name — `GameEvent::AbilityGainedCredits` with its
/// dispatch, which is what The Zwicky Group: Invisible Hands draws off.
///
/// Every credit-gaining `Effect` goes through here, so a card that gains
/// through a counter (Regolith Mining License) or a formula (Ritual)
/// counts the same as a flat `GainCredits`. The dispatch is re-entrant in
/// principle — a reaction that itself gained credits would come back
/// round — and safe in practice because the one reader is gated
/// `OncePerTurn`; a second reader that gains credits must carry the same
/// gate.
///
/// A gain of 0 does not take place: "If a value aggregated in this way is
/// less than or equal to 0, instead the part of the effect associated with
/// that value does not take place at all" (CR 9.12.2b). It used to emit a
/// gain of 0, which The Zwicky Group heard as the card gaining credits and
/// drew for: Bigger Picture against a Runner with no credits to lose.
fn gain_credits_from_ability(
    state: &mut GameState,
    registry: &CardRegistry,
    side: Side,
    amount: u32,
    ctx: &ResolutionContext<'_>,
) -> Result<Vec<GameEvent>, RulesError> {
    if amount == 0 {
        return Ok(Vec::new());
    }
    state.resources_mut(side).credits = state.resources(side).credits.gain(amount);
    let mut events = vec![GameEvent::CreditsGained { side, amount }];
    // The card whose text it is: a selection's `then` resolves *as* the
    // card chosen, and realloc()'s credits are an operation's, not the
    // ice's it derezzes (The Zwicky Group hears "an agenda or operation").
    if let Some(card) = ctx.prompting_card.or(ctx.acting_card) {
        let gained = GameEvent::AbilityGainedCredits { side, card: card.clone() };
        dispatcher::emit(state, registry, &mut events, gained)?;
    }
    Ok(events)
}

/// `Effect::AddCounters`/`RemoveCounters`'s shared implementation:
/// saturating-applies `delta` (negative to remove) to `acting_card`'s
/// `counters` field, wherever it's currently installed/rigged. Mirrors
/// `trash_this_card`'s "try Corp installed, then Runner rig" search order,
/// but doesn't need `trash_this_card`'s hand/deck arms — counters only ever
/// live on an installed/rigged card, never in a hand or deck zone.
/// Dates a placement of `amount` virus counters on a rig card
/// (`InstalledRunnerCard::virus_placed_on_turn`): the one door, called by
/// every effect that places one, so Surge's "you placed at least 1 virus
/// counter on a program this turn" is read off the copy. Nothing placed,
/// nothing dated.
pub(crate) fn note_virus_placed(installed: &mut crate::rules::InstalledRunnerCard, turn: u32, amount: u32) {
    if amount > 0 {
        installed.virus_placed_on_turn = Some(turn);
    }
}

pub(crate) fn modify_counters(
    state: &mut GameState,
    ctx: &ResolutionContext<'_>,
    delta: i64,
) -> Result<Vec<GameEvent>, RulesError> {
    let card_id = ctx.acting_card.ok_or(RulesError::UnresolvedCardTarget)?.clone();

    let counters = if let Some(position) = acting_corp_position(state, ctx) {
        &mut state.corp.installed[position].counters
    } else if let Some(position) = acting_rig_position(state, ctx) {
        &mut state.runner.rig[position].counters
    } else if acting_scored(state, ctx).is_some() {
        &mut acting_scored_mut(state, ctx).expect("found above").agenda_counters
    } else if acting_is_corp_identity(state, ctx) {
        &mut state.corp.identity_counters
    } else if acting_is_runner_identity(state, ctx) {
        &mut state.runner.identity_counters
    } else if let Some(run) = state.active_run.as_mut().filter(|run| acting_is_run_event(run, ctx)) {
        &mut run.event_counters
    } else if let Some(condition) = ctx.acting_install.and_then(|install| state.find_condition_mut(install)) {
        // A condition counter's own (Rover Algorithm's power counters).
        &mut condition.counters
    } else if let Some(played) = ctx.acting_install.and_then(|install| played_mut(state, install)) {
        // A current's own (Net Celebrity's recurring credit).
        &mut played.counters
    } else {
        return Err(RulesError::CardNotEligibleForCounters(card_id));
    };
    *counters = (i64::from(*counters) + delta).max(0) as u32;

    let event = if delta >= 0 {
        GameEvent::CountersAdded { card: card_id.clone(), amount: delta as u32 }
    } else {
        GameEvent::CountersRemoved { card: card_id.clone(), amount: (-delta) as u32 }
    };
    Ok(vec![event])
}

pub(crate) fn trash_card(
    state: &mut GameState,
    registry: &CardRegistry,
    target: &CardTarget,
    ctx: &ResolutionContext<'_>,
) -> Result<Vec<GameEvent>, RulesError> {
    let by = carried_out_by(registry, ctx);
    match target {
        CardTarget::ThisCard => {
            ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?;
            trash_this_card(state, registry, ctx, by)
        }

        CardTarget::CorpInstalled { card, server } => {
            let position = state
                .corp
                .installed
                .iter()
                .position(|installed| installed.card == *card && installed.server == *server)
                .ok_or_else(|| RulesError::CardNotInstalled { card: card.clone() })?;
            let install = state.corp.installed[position].install_id;
            let Some((removed, mut events)) = uninstall::corp_install(state, registry, install)? else { return Ok(Vec::new()) };
            // A rezzed install was face-up on the table, so the Runner has
            // already seen it; an unrezzed one they never did.
            let seen = removed.rezzed || runner_is_accessing(state, card);
            crate::rules::turn_log::file_in_archives(state, orient(card.clone(), seen));
            let trashed = Some(crate::rules::event::TrashedInstall::of(&removed, false));
            events.push(GameEvent::CardTrashed { side: Side::Corp, card: card.clone(), from: crate::dsl::TrashedFrom::Installed, by, install: trashed, damage: None });
            events.extend(cascade_trash_hosted_programs(state, install));
            Ok(events)
        }

        // "The ICE I'm hosted on" — resolve `acting_card`'s host, then
        // trash it exactly like `CorpInstalled` (cascade included, since
        // it recurses into that same arm).
        CardTarget::HostIce => {
            let (_, host, server) = resolve_corp_installed_target(state, target, ctx)?;
            trash_card(state, registry, &CardTarget::CorpInstalled { card: host, server }, ctx)
        }

        // By its handle, which the run holds.
        CardTarget::EncounteredIce => {
            let (install, _, _) = resolve_corp_installed_target(state, target, ctx)?;
            trash_install(state, registry, Side::Corp, install, by)
        }

        // Gone with its host already, or its host gone: nothing to trash.
        CardTarget::ConditionHost => match condition_host(state, ctx) {
            Some((owner, install)) => trash_install(state, registry, owner, install, by),
            None => Ok(Vec::new()),
        },

        // Handled by `evaluate_effect`'s `TrashCard` arm before it gets
        // here (it needs the registry to route each card home).
        CardTarget::HostedOnThisCard | CardTarget::SetAside | CardTarget::DrawnCard | CardTarget::Drawn { .. } | CardTarget::AccessedCard | CardTarget::Accessed(_) => Err(RulesError::UnresolvedCardTarget),

        // Each by its handle, the root read once before the first goes, so
        // what a trash's own consequences install there is not taken too.
        CardTarget::AttackedServerRoot => {
            let root: Vec<InstallId> = crate::rules::lingering::in_attacked_root(state).collect();
            let mut events = Vec::new();
            for install in root {
                events.extend(trash_install(state, registry, Side::Corp, install, by)?);
            }
            Ok(events)
        }

        // By its handle, whoever's; gone already, nothing happens.
        CardTarget::Install(install) => {
            let owner = if state.find_corp_install(*install).is_some() {
                Side::Corp
            } else if state.runner.rig.iter().any(|c| c.install_id == *install) {
                Side::Runner
            } else {
                return Ok(Vec::new());
            };
            trash_install(state, registry, owner, *install, by)
        }

        CardTarget::RunnerRig(card) => {
            let position = state
                .runner
                .rig
                .iter()
                .position(|c| &c.card == card)
                .ok_or_else(|| RulesError::CardNotInRig { side: Side::Runner, card: card.clone() })?;
            let removed = state.runner.rig.remove(position);
            file_trashed_rig_card(state, registry, removed.card.clone());
            let mut events = vec![GameEvent::CardTrashed { side: Side::Runner, card: card.clone(), from: crate::dsl::TrashedFrom::Installed, by, install: None, damage: None }];
            events.extend(cascade_trash_hosted_on_rig_card(state, registry, &removed));
            Ok(events)
        }

        CardTarget::TopOfStack { side, zone } => {
            // Split by side rather than sharing one `(deck, pile)` pair:
            // Archives carries a facedown flag (`ArchivedCard`) while the
            // Heap is a plain `Vec<CardId>`, so the two piles no longer have
            // the same type. A card milled off R&D was never seen by the
            // Runner, hence facedown.
            let popped = match (side, zone) {
                (Side::Corp, StackZone::RAndD) => state.corp.r_and_d.pop().inspect(|card| {
                    crate::rules::turn_log::file_in_archives(state, ArchivedCard::facedown(card.clone()));
                }),
                (Side::Runner, StackZone::Stack) => state.runner.stack.pop().inspect(|card| {
                    state.runner.heap.push(card.clone());
                }),
                // Corp has no Stack, Runner has no R&D — no card ever
                // occupies this mismatched combination's "top".
                _ => return Err(RulesError::EmptyZone { side: *side, zone: *zone }),
            };
            // An empty pile is nothing to trash, not a failure — what
            // `Mill` always said. As an error it refused the whole
            // resolution: Noise installing a virus against an empty R&D
            // parked a trigger order neither choice of which could be
            // applied, and the Runner had no legal action (seed 181 of
            // Hostile Bid against Pay As You Go, the first deck on Noise).
            Ok(popped.map(|card| GameEvent::CardTrashed { side: *side, card, from: crate::dsl::TrashedFrom::Deck, by, install: None, damage: None }).into_iter().collect())
        }

        // Drawn with the state's own PRNG, as `Cost::TrashRandomFromHq` is,
        // and facedown: nobody chose it and the Runner has not seen it.
        CardTarget::RandomFromHand(Side::Corp) => {
            if state.corp.hq.is_empty() {
                return Ok(Vec::new());
            }
            let index = (state.next_u64() % state.corp.hq.len() as u64) as usize;
            let card = state.corp.hq.remove(index);
            crate::rules::turn_log::file_in_archives(state, ArchivedCard::facedown(card.clone()));
            Ok(vec![GameEvent::CardTrashed { side: Side::Corp, card, from: crate::dsl::TrashedFrom::Hand, by, install: None, damage: None }])
        }
        CardTarget::RandomFromHand(Side::Runner) => {
            if state.runner.grip.is_empty() {
                return Ok(Vec::new());
            }
            let index = (state.next_u64() % state.runner.grip.len() as u64) as usize;
            let card = state.runner.grip.remove(index);
            state.runner.heap.push(card.clone());
            Ok(vec![GameEvent::CardTrashed { side: Side::Runner, card, from: crate::dsl::TrashedFrom::Hand, by, install: None, damage: None }])
        }
    }
}

/// Whenever a Corp installed card (`host_card_id`) leaves play, any
/// Trojan Program hosted on it (`InstalledRunnerCard::hosted_on_ice ==
/// Some(host_card_id)`) is trashed too — e.g. trashing the ICE Botulus is
/// hosted on takes Botulus with it. Called from every site that removes a
/// piece of ICE from `CorpState::installed` — `trash_card`, `trash_this_card`
/// and `pending_choice::remove_installed_card` (a selection-trash used to
/// skip it, stranding the trojan with a dangling `hosted_on_ice` that
/// Tranquilizer's `DerezCard(HostIce)` then failed on). A no-op (returns no
/// events) if nothing is hosted on `host_card_id`, so this is zero-overhead
/// for the overwhelming majority of Corp cards that never host anything.
///
/// Keyed by the host's `InstallId`, so with two copies of one ICE installed
/// only the trojans on the copy that left go — `hosted_on_ice` used to be a
/// `CardId` and both copies' trojans went together.
/// `Effect::TrashCard(CardTarget::HostedOnThisCard)` — Bling's "trash all
/// hosted cards". Each card goes to its owner's discard pile
/// (`trash_hosted_card`).
fn trash_hosted_cards(state: &mut GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> Result<Vec<GameEvent>, RulesError> {
    let position = acting_rig_position(state, ctx).ok_or(RulesError::UnresolvedCardTarget)?;
    let hosted = std::mem::take(&mut state.runner.rig[position].hosted_cards);
    state.runner.rig[position].hosted_counters.clear();
    let by = carried_out_by(registry, ctx);
    let mut events: Vec<GameEvent> = hosted.into_iter().map(|card| trash_hosted_card(state, registry, card, by)).collect();
    // And what is installed on it — Flame-out's "trash hosted program".
    let host = state.runner.rig[position].install_id;
    let installed: Vec<InstallId> = state.runner.rig.iter().filter(|card| card.hosted_on_rig_card == Some(host)).map(|card| card.install_id).collect();
    for install in installed {
        events.extend(trash_install(state, registry, Side::Runner, install, by)?);
    }
    Ok(events)
}

/// Trashes one card hosted uninstalled on a rig card to its *owner's*
/// discard pile: "Trashing is the act of moving an object to its owner's
/// discard pile" (CR 1.19.1). A Runner card goes to the heap; a Corp card
/// — Detente hosts one from HQ — goes faceup to Archives, since it sat
/// faceup on the table. One function for Bling's "trash all hosted cards"
/// and for the host leaving the rig, which sent a Corp card to the heap.
fn trash_hosted_card(state: &mut GameState, registry: &CardRegistry, card: CardId, by: Option<Side>) -> GameEvent {
    let side = registry.get(&card).map_or(Side::Runner, |def| def.side);
    match side {
        Side::Runner => state.runner.heap.push(card.clone()),
        Side::Corp => crate::rules::turn_log::file_in_archives(state, ArchivedCard::faceup(card.clone())),
    }
    GameEvent::CardTrashed { side, card, from: crate::dsl::TrashedFrom::Elsewhere, by, install: None, damage: None }
}

/// The rig-side twin of `cascade_trash_hosted_programs`: when the rig card
/// `host` leaves the rig, every card hosted on it
/// (`InstalledRunnerCard::hosted_on_rig_card == Some(host)`) is trashed too
/// — GAMEDRAGON™ Pro goes with the icebreaker it sits on. Called from
/// every site that removes a rig card. A no-op for the overwhelming
/// majority of rig cards, which host nothing.
pub(crate) fn cascade_trash_hosted_on_rig_card(state: &mut GameState, registry: &CardRegistry, removed: &InstalledRunnerCard) -> Vec<GameEvent> {
    let host = removed.install_id;
    let mut events = Vec::new();
    // A condition counter goes with its host (CR 1.13.6d), as it does from
    // a Corp install (`cascade_trash_hosted_programs`): MCA Informant's
    // connection resource, On the Lam's.
    events.extend(trash_conditions_on(state, host));
    // Cards hosted *uninstalled* on the host (Madani's programs, Detente's
    // Corp cards) are trashed with it too — they were in no other zone,
    // and they left the rig inside `removed`, which is why this takes the
    // card and not its id.
    for hosted in &removed.hosted_cards {
        // The rules trash what its host took with it, not a player.
        events.push(trash_hosted_card(state, registry, hosted.clone(), None));
    }
    // And what each of those hosted in turn: a Cupellation on a Muse keeps
    // the Corp card it took, which went nowhere when the Muse was trashed.
    while let Some(position) = state.runner.rig.iter().position(|c| c.hosted_on_rig_card == Some(host)) {
        let removed = state.runner.rig.remove(position);
        file_trashed_rig_card(state, registry, removed.card.clone());
        events.push(GameEvent::CardTrashed { side: Side::Runner, card: removed.card.clone(), from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None });
        events.extend(cascade_trash_hosted_on_rig_card(state, registry, &removed));
    }
    events
}

/// Every condition counter on `host` trashed with it (CR 1.13.6d), faceup
/// into Archives, where every played operation would have gone. Called by
/// `cascade_trash_hosted_programs`, and by the two doors an agenda leaves
/// the table by for a score area — a score and a steal — which take no
/// Trojan with them but did leave Transparency Initiative in play on an
/// agenda no longer installed (seed 134 of the 256-seed view sweep, Hostile
/// Bid against Street Gallery).
///
/// Either side's: a Runner's condition (On the Lam, Political Graffiti)
/// goes to the heap, its owner's discard pile (CR 10.1.4). A scored
/// agenda leaving the Corp's score area — forfeited, or swapped into the
/// Runner's — takes Political Graffiti with it the same way.
pub(crate) fn trash_conditions_on(state: &mut GameState, host: InstallId) -> Vec<GameEvent> {
    let mut events = Vec::new();
    while let Some(position) = state.corp.conditions.iter().position(|condition| condition.host == host) {
        let removed = state.corp.conditions.remove(position);
        crate::rules::turn_log::file_in_archives(state, ArchivedCard::faceup(removed.card.clone()));
        events.push(GameEvent::CardTrashed { side: Side::Corp, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None });
    }
    while let Some(position) = state.runner.conditions.iter().position(|condition| condition.host == host) {
        let removed = state.runner.conditions.remove(position);
        state.runner.heap.push(removed.card.clone());
        events.push(GameEvent::CardTrashed { side: Side::Runner, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None });
    }
    // Glenn Station's facedown card goes with it too, facedown: nobody
    // turned it over (CR 1.19.4). Named in the event, which the log masks
    // as a trash out of a hidden zone.
    if let Some(position) = state.corp.hosted_facedown.iter().position(|hosted| hosted.host == host) {
        let removed = state.corp.hosted_facedown.remove(position);
        for card in removed.cards {
            crate::rules::turn_log::file_in_archives(state, ArchivedCard::facedown(card.clone()));
            events.push(GameEvent::CardTrashed { side: Side::Corp, card, from: crate::dsl::TrashedFrom::Elsewhere, by: None, install: None, damage: None });
        }
    }
    events
}

/// Where a Runner card trashed out of the rig is filed: the heap, or —
/// for a card that says so of itself (`ContinuousKind::TrashedFacedown`,
/// Harbinger) — facedown among the Runner's installed cards
/// (`RunnerState::installed_facedown`, CR 8.1.4), "still considered
/// trashed": the caller announces the trash as it would have. The one
/// door every trash of an installed Runner card is filed through, so none
/// of them can forget it. A Trojan whose ice left play is not asked
/// (`cascade_trash_hosted_programs`): no Trojan prints it.
pub(crate) fn file_trashed_rig_card(state: &mut GameState, registry: &CardRegistry, card: CardId) {
    if crate::rules::continuous::trashed_facedown(state, registry, &card) {
        state.runner.installed_facedown.push(card);
    } else {
        state.runner.heap.push(card);
    }
}

pub(crate) fn cascade_trash_hosted_programs(state: &mut GameState, host: InstallId) -> Vec<GameEvent> {
    let mut events = trash_conditions_on(state, host);
    while let Some(position) = state.runner.rig.iter().position(|c| c.hosted_on_ice == Some(host)) {
        let removed = state.runner.rig.remove(position);
        state.runner.heap.push(removed.card.clone());
        events.push(GameEvent::CardTrashed { side: Side::Runner, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None });
    }
    events
}

/// Locates `card_id` wherever it currently sits — Corp installed, HQ, R&D,
/// or Runner Rig/Grip — and moves it to that side's discard pile, for
/// `CardTarget::ThisCard`/`Cost::TrashSelf` self-reference resolution
/// (unlike `CardTarget::CorpInstalled`/`RunnerRig`, the zone isn't known
/// ahead of time). Not found in any of those zones (e.g. already trashed by
/// an earlier effect in the same resolution, or accessed straight from
/// Archives) is a no-op, mirroring `run::access::move_to_archives`'s
/// existing "already there" leniency, rather than erroring.
/// `ArchivedCard::faceup`/`facedown` selected by whether the Runner has
/// seen the card — the one place that decision is spelled out, so every
/// trash path reads the same way.
fn orient(card: CardId, seen_by_runner: bool) -> ArchivedCard {
    if seen_by_runner { ArchivedCard::faceup(card) } else { ArchivedCard::facedown(card) }
}

/// Marks the access of `card_id` as ended by its leaving, when it is the
/// card at its access decision (`AccessState::left`).
fn mark_left_while_accessed(state: &mut GameState, card_id: &CardId) {
    if let Some(access) = state.active_run.as_mut().and_then(|run| run.access_state.as_mut())
        && access.pending_install.is_none()
        && matches!(&access.phase, AccessPhase::PendingChoice { card_id: pending, .. } if pending == card_id)
    {
        access.left = true;
    }
}

/// Whether the Runner is currently accessing `card_id` (it's the pending
/// choice, or already resolved earlier in this same access). Such a card has
/// been seen even if it was never rezzed — e.g. an unrezzed ambush that
/// trashes itself on access — so it lands faceup in Archives rather than
/// following the plain rezzed-or-not rule.
fn runner_is_accessing(state: &GameState, card_id: &CardId) -> bool {
    state
        .active_run
        .as_ref()
        .and_then(|run| run.access_state.as_ref())
        .is_some_and(|access| {
            access.currently_accessing.as_ref() == Some(card_id)
                || access.resolved_cards.contains(card_id)
                || matches!(&access.phase, AccessPhase::PendingChoice { card_id: pending, .. } if pending == card_id)
        })
}

/// Puts `card` into the Corp's score area "as an agenda" (CR 10.1.3) — the
/// one place both ways in go through: Myōshu's own text and Word on the
/// Street's additional cost. The caller has taken the card out of wherever
/// it was. A fresh handle, since the card is a new object where it lands;
/// the stored tally moves as a score does, by the points the addition gave
/// it, which may be negative.
pub(crate) fn add_to_score_area_as_agenda(state: &mut GameState, side: Side, card: CardId, as_agenda: crate::dsl::AsAgenda) -> GameEvent {
    let install_id = state.allocate_install_id();
    let entry = crate::rules::state::ScoredAgenda {
        card: card.clone(),
        install_id,
        agenda_counters: 0,
        scored_on_turn: state.turn,
        installed_on_scoring_turn: false, advanced_on_scoring_turn: false,
        as_agenda: Some(as_agenda),
    };
    let (scored, resources) = match side {
        Side::Corp => (&mut state.corp.scored_agendas, &mut state.corp.resources),
        Side::Runner => (&mut state.runner.scored_agendas, &mut state.runner.resources),
    };
    scored.push(entry);
    resources.agenda_points = resources.agenda_points.gain(as_agenda.points);
    GameEvent::AddedToScoreAreaAsAgenda { side, card, points: as_agenda.points, subtype: as_agenda.subtype }
}

/// Adds `card`, an agenda out of whatever zone it just left, to `side`'s
/// score area as itself (CR 1.17.3e): worth what it prints, never scored
/// or stolen (`ScoredAgenda::scored_on_turn` 0), so nothing that hears a
/// score or a steal hears it. The checkpoint after the action is what a
/// win by it waits for. The Corp's out of HQ (Kingmaking) or an access
/// (Quantum Predictive Model); the Runner's off the card hosting it (Film
/// Critic's "Add an agenda hosted on Film Critic to your score area"),
/// which is not a steal (CR 1.17.4 is the steal's door, and Film Critic
/// says "add").
pub(crate) fn add_agenda_to_score_area(state: &mut GameState, registry: &CardRegistry, side: Side, card: CardId) -> GameEvent {
    let agenda_points = registry.get(&card).map_or(0, |def| crate::rules::continuous::agenda_points_in(state, registry, def, side, None));
    let install_id = state.allocate_install_id();
    let entry = crate::rules::state::ScoredAgenda {
        card: card.clone(),
        install_id,
        agenda_counters: 0,
        scored_on_turn: 0,
        installed_on_scoring_turn: false, advanced_on_scoring_turn: false,
        as_agenda: None,
    };
    let (scored, resources) = match side {
        Side::Corp => (&mut state.corp.scored_agendas, &mut state.corp.resources),
        Side::Runner => (&mut state.runner.scored_agendas, &mut state.runner.resources),
    };
    scored.push(entry);
    resources.agenda_points = resources.agenda_points.gain(agenda_points as i32);
    GameEvent::AgendaAddedToScoreArea { card, agenda_points, side }
}

/// The positions in `side`'s score area that may be forfeited: every one
/// but a card added "as an agenda" with "You cannot forfeit this agenda."
/// (Word on the Street). The one list `Cost::Forfeit`'s affordability and
/// its payment read. The Runner forfeits from their own score area too
/// (Data Dealer's "forfeit 1 agenda": "from a player's score area", CR 8.2.5).
fn forfeitable(state: &GameState, side: Side) -> Vec<usize> {
    let area = score_area(state, side);
    (0..area.len()).filter(|&position| area[position].as_agenda.is_none_or(|as_agenda| !as_agenda.cannot_forfeit)).collect()
}

fn score_area(state: &GameState, side: Side) -> &[crate::rules::state::ScoredAgenda] {
    match side {
        Side::Corp => &state.corp.scored_agendas,
        Side::Runner => &state.runner.scored_agendas,
    }
}

/// Where the agenda whose ability is being paid for sits in the Corp's
/// score area, if it may be forfeited — `Cost::ForfeitSelf`'s
/// affordability and its payment.
fn forfeitable_self(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<usize> {
    let install = ctx.acting_install?;
    forfeitable(state, Side::Corp).into_iter().find(|&position| state.corp.scored_agendas[position].install_id == install)
}

/// Forfeits the agenda at `position` in `side`'s score area: out of the
/// game with its points and counters. The events are returned, not
/// dispatched: the payer dispatches (`dispatch_cost_events`), which is how
/// Greenmail hears its own forfeit.
fn forfeit_at(state: &mut GameState, registry: &CardRegistry, side: Side, position: usize) -> Vec<GameEvent> {
    let forfeited = match side {
        Side::Corp => state.corp.scored_agendas.remove(position),
        Side::Runner => state.runner.scored_agendas.remove(position),
    };
    // "The sum of all agenda points on agendas in a player's score area is
    // that player's score" (CR 1.17.1), so a forfeited agenda takes its
    // points with it. The win check recounts the score area and was right;
    // this is the number the view, the HUD and the bots read, which kept
    // the forfeited points.
    let points = crate::rules::win::scored_value(state, registry, &forfeited, side);
    let resources = match side {
        Side::Corp => &mut state.corp.resources,
        Side::Runner => &mut state.runner.resources,
    };
    resources.agenda_points = resources.agenda_points.gain(-points);
    // Out of the game rather than to Archives (it was never on the table).
    // A stolen agenda is still the Corp's card, so it joins the Corp's
    // removed cards whoever forfeited it.
    state.corp.removed_from_game.push(forfeited.card.clone());
    let mut events = vec![GameEvent::AgendaForfeited { side, card: forfeited.card.clone() }, GameEvent::CardRemovedFromGame { side: Side::Corp, card: forfeited.card }];
    // What it hosted goes with it (CR 10.1.4): Political Graffiti.
    events.extend(trash_conditions_on(state, forfeited.install_id));
    events
}

/// Takes a Corp operation that is resolving out of Archives, where
/// `engine::play_operation_card` filed it faceup before its text resolved
/// — the newest faceup copy, which is the one being played — and gives the
/// turn's count of cards added to Archives back (`turn_log::
/// unfile_resolving_operation`). False for anything else, which is moved
/// from wherever else it is.
fn take_resolving_operation(state: &mut GameState, registry: &CardRegistry, card_id: &CardId) -> bool {
    if !registry.get(card_id).is_some_and(|card| card.side == Side::Corp && card.card_type == crate::dsl::CardType::Operation) {
        return false;
    }
    let Some(position) = state.corp.archives.iter().rposition(|archived| archived.card == *card_id && !archived.facedown) else { return false };
    crate::rules::turn_log::unfile_resolving_operation(state, position);
    true
}

/// Removes the acting install from the game — `Cost::RemoveSelfFromGame`
/// (Spin Doctor, Malandragem) and `Effect::RemoveFromGame(ThisCard)`
/// (Malandragem's "when it is empty", and Nanuq's from the heap its trash
/// put it in). Deliberately not a discard pile: a
/// removed card is gone for good. What a rig card hosted is trashed with it,
/// as when a host is trashed.
fn remove_this_card_from_game(state: &mut GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> Result<Vec<GameEvent>, RulesError> {
    let card_id = ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
    // The card the Runner is accessing, from wherever it was accessed —
    // HQ, R&D, Archives or a root — ending its access (CR 7.1.7):
    // Nightmare Archive's "remove this asset from the game".
    if run::is_being_accessed(state, &card_id) {
        return run::move_currently_accessed_card(state, registry, run::AccessedTo::RemovedFromGame);
    }
    // An operation as it resolves, from Archives, where playing it filed it
    // (Hangeki's "remove this operation from the game").
    if take_resolving_operation(state, registry, &card_id) {
        state.corp.removed_from_game.push(card_id.clone());
        return Ok(vec![GameEvent::CardRemovedFromGame { side: Side::Corp, card: card_id }]);
    }
    if let Some(position) = acting_corp_position(state, ctx) {
        let install = state.corp.installed[position].install_id;
        let (_, mut events) = uninstall::corp_install(state, registry, install)?.ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
        state.corp.removed_from_game.push(card_id.clone());
        events.push(GameEvent::CardRemovedFromGame { side: Side::Corp, card: card_id });
        return Ok(events);
    }
    // A Runner card that has already left the table and is removed from
    // where it went: Nanuq's "when this program is uninstalled, remove it
    // from the game", heard as the subject of its own trash from the rig,
    // with no handle left. Read off the trash it is reacting to, not off
    // the rig, where a second copy by the same name may still be installed;
    // it takes the copy that trash put on top of the heap.
    let own_trash = matches!(ctx.triggering_event, Some(GameEvent::CardTrashed { side: Side::Runner, card, from: crate::dsl::TrashedFrom::Installed, .. }) if card == &card_id);
    // Blacklist's: the card its trash put in the heap stays there.
    if own_trash && state.runner.heap.contains(&card_id) && continuous::heap_is_locked(state, registry) {
        return Ok(Vec::new());
    }
    if own_trash
        && let Some(position) = state.runner.heap.iter().rposition(|card| card == &card_id)
    {
        state.runner.heap.remove(position);
        state.runner.removed_from_game.push(card_id.clone());
        return Ok(vec![GameEvent::CardRemovedFromGame { side: Side::Runner, card: card_id }]);
    }
    // A card heard from the heap, where its text is active (CR 9.1.8b):
    // Out of the Ashes' "if Out of the Ashes is in your heap, you may
    // remove it from the game". An event is never on the table, so the
    // heap is the only place it can be.
    if registry.get(&card_id).is_some_and(|card| card.card_type == crate::dsl::CardType::Event)
        && let Some(position) = state.runner.heap.iter().rposition(|card| card == &card_id)
    {
        state.runner.heap.remove(position);
        state.runner.removed_from_game.push(card_id.clone());
        return Ok(vec![GameEvent::CardRemovedFromGame { side: Side::Runner, card: card_id }]);
    }
    let position = acting_rig_position(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
    let removed = state.runner.rig.remove(position);
    state.runner.removed_from_game.push(card_id.clone());
    let mut events = vec![GameEvent::CardRemovedFromGame { side: Side::Runner, card: card_id }];
    events.extend(cascade_trash_hosted_on_rig_card(state, registry, &removed));
    Ok(events)
}

pub(crate) fn trash_this_card(state: &mut GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>, by: Option<Side>) -> Result<Vec<GameEvent>, RulesError> {
    let card_id = &ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
    if let Some(position) = acting_corp_position(state, ctx) {
        // Same rezzed-or-not rule as `CardTarget::CorpInstalled` above,
        // widened for the access case: a card the Runner is accessing right
        // now has been seen regardless of rez state.
        let install = state.corp.installed[position].install_id;
        let Some((removed, mut events)) = uninstall::corp_install(state, registry, install)? else { return Ok(Vec::new()) };
        let seen = removed.rezzed || runner_is_accessing(state, card_id);
        crate::rules::turn_log::file_in_archives(state, orient(card_id.clone(), seen));
        let trashed = Some(crate::rules::event::TrashedInstall::of(&removed, false));
        events.push(GameEvent::CardTrashed { side: Side::Corp, card: card_id.clone(), from: crate::dsl::TrashedFrom::Installed, by, install: trashed, damage: None });
        events.extend(cascade_trash_hosted_programs(state, install));
        return Ok(events);
    }
    // A condition counter trashing itself — Bioroid Efficiency Research's
    // "Trash Bioroid Efficiency Research and derez host ice": faceup into
    // Archives, as it goes with its host (`trash_conditions_on`).
    if let Some(position) = ctx.acting_install.and_then(|handle| state.corp.conditions.iter().position(|condition| condition.handle == handle)) {
        let removed = state.corp.conditions.remove(position);
        crate::rules::turn_log::file_in_archives(state, ArchivedCard::faceup(removed.card.clone()));
        return Ok(vec![GameEvent::CardTrashed { side: Side::Corp, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by, install: None, damage: None }]);
    }
    // …or a Runner's (On the Lam's "[trash]:", Political Graffiti's "trash
    // this counter"), into the heap.
    if let Some(position) = ctx.acting_install.and_then(|handle| state.runner.conditions.iter().position(|condition| condition.handle == handle)) {
        let removed = state.runner.conditions.remove(position);
        state.runner.heap.push(removed.card.clone());
        return Ok(vec![GameEvent::CardTrashed { side: Side::Runner, card: removed.card, from: crate::dsl::TrashedFrom::Installed, by, install: None, damage: None }]);
    }
    if ctx.acting_install.is_some() && acting_rig_position(state, ctx).is_none() {
        // See the matching guard below the rig arm.
        return Ok(Vec::new());
    }
    // The card at its access decision trashing itself from HQ or R&D ends
    // that access (`AccessState::left`): an install says so by leaving the
    // table, and a card in a zone by this.
    mark_left_while_accessed(state, card_id);
    if let Some(position) = state.corp.hq.iter().position(|c| c == card_id) {
        // Trashed straight out of the Corp's hand — facedown, unless the
        // Runner is accessing it right now (an HQ ambush that trashes
        // itself on access, say), in which case they have seen it.
        let seen = runner_is_accessing(state, card_id);
        state.corp.hq.remove(position);
        crate::rules::turn_log::file_in_archives(state, orient(card_id.clone(), seen));
        return Ok(vec![GameEvent::CardTrashed { side: Side::Corp, card: card_id.clone(), from: crate::dsl::TrashedFrom::Hand, by, install: None, damage: None }]);
    }
    if let Some(position) = state.corp.r_and_d.iter().position(|c| c == card_id) {
        // Milled off R&D — facedown on the same reasoning as HQ above.
        let seen = runner_is_accessing(state, card_id);
        state.corp.r_and_d.remove(position);
        crate::rules::turn_log::file_in_archives(state, orient(card_id.clone(), seen));
        return Ok(vec![GameEvent::CardTrashed { side: Side::Corp, card: card_id.clone(), from: crate::dsl::TrashedFrom::Deck, by, install: None, damage: None }]);
    }
    if let Some(position) = acting_rig_position(state, ctx) {
        let removed = state.runner.rig.remove(position);
        file_trashed_rig_card(state, registry, removed.card.clone());
        let mut events = vec![GameEvent::CardTrashed { side: Side::Runner, card: card_id.clone(), from: crate::dsl::TrashedFrom::Installed, by, install: None, damage: None }];
        events.extend(cascade_trash_hosted_on_rig_card(state, registry, &removed));
        return Ok(events);
    }
    // An install that has already left play is gone: its hand/deck
    // namesakes are other cards, and trashing one of them would be exactly
    // the sibling-copy aliasing this context exists to end.
    if ctx.acting_install.is_some() {
        return Ok(Vec::new());
    }
    if let Some(position) = state.runner.grip.iter().position(|c| c == card_id) {
        state.runner.grip.remove(position);
        state.runner.heap.push(card_id.clone());
        return Ok(vec![GameEvent::CardTrashed { side: Side::Runner, card: card_id.clone(), from: crate::dsl::TrashedFrom::Hand, by, install: None, damage: None }]);
    }
    Ok(Vec::new())
}

/// Pays `cost` on `side`'s behalf, mutating `state` in place. Kept as a
/// function separate from `evaluate_effect` — mirroring `AbilityDef`
/// itself already modeling cost and effect as two separate fields — so a
/// future dispatch path calls `pay_cost` then, only on success,
/// `evaluate_effect`, matching real Netrunner's "costs are paid first,
/// then the ability resolves" structure.
///
/// `acting_card` identifies the card whose cost this is — only read by
/// `Cost::TrashSelf`, resolved via `trash_this_card`
/// (`RulesError::MissingActingCardContext` if `None`); every other `Cost`
/// variant ignores it.
/// Whether `side` could pay `cost` right now, without paying it.
///
/// A non-mutating mirror of [`pay_cost`]'s preconditions. **The two must
/// agree** — same pairing discipline as `run::check_run_may_begin` and
/// `Effect::PromptChooseServer`'s park-time check. Disagreement here is
/// only wasteful rather than fatal (a `WindowCheckpoint::PostAction`
/// opening with nothing to do still closes on two passes), but it is the
/// kind of drift that gets expensive later, so add new `Cost` variants to
/// both or neither.
///
/// Costs with no resource precondition (`TrashSelf`, `RemoveSelfFromGame`,
/// `TakeTags`, `ClearTags`) are always payable and answer `true`.
pub(crate) fn cost_is_affordable(
    state: &GameState,
    registry: &CardRegistry,
    side: Side,
    cost: &Cost,
    purpose: Purpose<'_>,
    ctx: &ResolutionContext<'_>,
) -> bool {
    match cost {
        // The scan the payment spends from — it used to be a sum of its
        // own, which counted bad publicity and forgot the run's credits.
        Cost::Credits(amount) => payment::available(state, registry, side, purpose) >= *amount,
        Cost::CreditsFrom { amount, from } => {
            payment::available_from(state, registry, side, purpose, Some(from)) >= resolve_amount(amount, ctx, state, registry)
        }
        Cost::CreditsAmount(amount) => payment::available(state, registry, side, purpose) >= resolve_amount(amount, ctx, state, registry),
        // X may be 0, unless a credit of it must come from a card.
        Cost::CreditsX { at_least_one_from: None, .. } => true,
        Cost::CreditsX { at_least_one_from: Some(from), .. } => payment::available_from(state, registry, side, purpose, Some(from)) >= 1,
        Cost::Clicks(amount) | Cost::LoseClicks(amount) => state.resources(side).clicks.0 >= *amount,
        Cost::ClicksAmount(amount) => state.resources(side).clicks.0 >= resolve_amount(amount, ctx, state, registry),
        Cost::LoseAllClicks => state.resources(side).clicks.0 >= 1,
        // A run the Runner is in, and one they may leave (Whirlpool).
        // A jack-out a card offers is a jack-out: Mind Game's and Armored
        // Servers' "as an additional cost to jack out" is owed on it too.
        Cost::JackOut => {
            side == Side::Runner
                && state.active_run.is_some()
                && !continuous::cannot(state, registry, crate::dsl::Prohibition::JackOut)
                && additional_costs_affordable(state, registry, crate::dsl::CostedStep::JackOut)
        }
        Cost::RemoveCounters(amount) => counters_on_acting(state, registry, ctx).is_some_and(|counters| counters >= *amount),
        // The same scan the payment picks from.
        Cost::VirusCounters(amount) => {
            side == Side::Runner
                && crate::rules::pending_choice::virus_counters(state, registry).iter().map(|(_, held)| held).sum::<u32>()
                    >= resolve_amount(amount, ctx, state, registry)
        }
        Cost::AgendaCounters(amount) => side == Side::Corp && crate::rules::pending_choice::agenda_counters(state).iter().map(|(_, held)| held).sum::<u32>() >= *amount,
        Cost::RemoveAdvancementCounters(amount) => acting_corp_install(state, ctx).is_some_and(|installed| installed.advancement_tokens >= *amount),
        // Word on the Street's card is its own price: payable while it is
        // in the rig.
        Cost::AddToScoreAreaAsAgenda(_) => acting_rig_position(state, ctx).is_some(),
        // Any one alternative being payable is enough — the payer picks.
        Cost::AnyOf(options) => options.iter().any(|option| cost_is_affordable(state, registry, side, option, purpose, ctx)),
        // Every part must be payable — read against the same state, which
        // is exact for the shapes in the pool (clicks plus a self-trash
        // draw on different resources).
        Cost::AllOf(parts) => parts.iter().all(|part| cost_is_affordable(state, registry, side, part, purpose, ctx)),
        Cost::RemoveTags(amount) => state.runner.tags >= *amount,
        Cost::SufferDamage(_, amount) => state.runner.grip.len() >= *amount as usize,
        Cost::Forfeit(count) => forfeitable(state, side).len() >= *count as usize,
        Cost::ForfeitSelf => side == Side::Corp && forfeitable_self(state, ctx).is_some(),
        // The same scan the payment picks from.
        Cost::Trash { from, filter, count, .. } => {
            let count = resolve_amount(count, ctx, state, registry);
            count == Cost::ALL || crate::rules::pending_choice::eligible_positions(state, registry, side, from, filter, ctx.acting_install, ctx.acting_card).len() >= count as usize
        }
        Cost::AddInstalledToHand { filter, count } | Cost::ShuffleInstalledIntoDeck { filter, count } | Cost::AddInstalledToBottomOfDeck { filter, count } | Cost::RemoveInstalledFromGame { filter, count } => {
            let zone = crate::dsl::CardZoneRef::OwnInstalled;
            crate::rules::pending_choice::eligible_positions(state, registry, side, &zone, filter, ctx.acting_install, ctx.acting_card).len() >= *count as usize
        }
        Cost::Derez { filter, count } => derez_eligible(state, registry, side, filter, ctx).len() >= *count as usize,
        Cost::TrashSelf | Cost::RemoveSelfFromGame | Cost::TakeTags(_) | Cost::ClearTags => true,
        Cost::TakeBadPublicity(_) => side == Side::Corp,
        Cost::TrashRandomFromHq { count, .. } => state.corp.hq.len() as u32 >= *count,
        Cost::AddRandomFromGripToBottom(count) => side == Side::Runner && state.runner.grip.len() as u32 >= *count,
        Cost::TurnHostedFacedown => side == Side::Runner && acting_rig_card(state, ctx).is_some_and(|card| card.faceup_hosted() > 0),
        Cost::RevealSelf | Cost::AddSelfToHq => side == Side::Corp && acting_corp_install(state, ctx).is_some(),
        Cost::DerezSelf => side == Side::Corp && acting_corp_install(state, ctx).is_some_and(|installed| installed.is_rezzed(registry)),
        Cost::AddSelfToGrip => side == Side::Runner && acting_rig_card(state, ctx).is_some(),
        // Payable while the card is in its owner's hand.
        Cost::RevealAndTrashSelf => ctx.acting_card.is_some_and(|card| match side {
            Side::Corp => state.corp.hq.contains(card),
            Side::Runner => state.runner.grip.contains(card),
        }),
    }
}

/// The positions in the Corp's installs a `Cost::Derez` may take: those
/// `filter` admits that are rezzed. The Corp's own, so a Runner payer has
/// none.
fn derez_eligible(state: &GameState, registry: &CardRegistry, side: Side, filter: &crate::dsl::CardFilter, ctx: &ResolutionContext<'_>) -> Vec<usize> {
    if side != Side::Corp {
        return Vec::new();
    }
    crate::rules::pending_choice::eligible_positions(state, registry, side, &crate::dsl::CardZoneRef::OwnInstalled, filter, ctx.acting_install, ctx.acting_card)
        .into_iter()
        .filter(|&position| state.corp.installed[position].is_rezzed(registry))
        .collect()
}

/// `pay_cost_ctx` for a payer with no install to name — an operation or
/// event being played, an install being paid for. Anything paying *as an
/// installed card* (an activated ability, a parked choice's cost) must use
/// `pay_cost_ctx` with the install, or `Cost::RemoveCounters`/`TrashSelf`
/// act on the first copy of the card.
///
/// `purpose` is what the cost is being paid *for*, which only the caller
/// knows and which decides where credits may come from — see
/// `rules::payment`. It reaches nothing but `Cost::Credits`.
pub(crate) fn pay_cost(
    state: &mut GameState,
    registry: &CardRegistry,
    side: Side,
    cost: &Cost,
    purpose: Purpose<'_>,
    acting_card: Option<&CardId>,
) -> Result<Vec<GameEvent>, RulesError> {
    pay_cost_ctx(state, registry, side, cost, purpose, &ResolutionContext::for_card(acting_card))
}

pub(crate) fn pay_cost_ctx(
    state: &mut GameState,
    registry: &CardRegistry,
    side: Side,
    cost: &Cost,
    purpose: Purpose<'_>,
    ctx: &ResolutionContext<'_>,
) -> Result<Vec<GameEvent>, RulesError> {
    let acting_card = ctx.acting_card;
    match cost {
        // Where the credits come from is `rules::payment`'s: the run's
        // pools, an identity's and a card's hosted credits are sources
        // beside the credit pool, and which of them this payment may use
        // is read off `purpose`.
        // A price may be interrupted first (Patchwork): what is left is
        // paid, and the interrupt's own cost's events go with the payment's.
        Cost::Credits(amount) => {
            let (amount, mut events) = payment::interrupt(state, registry, side, *amount, purpose)?;
            events.extend(payment::pay(state, registry, side, amount, purpose)?);
            Ok(events)
        }
        Cost::CreditsFrom { amount, from } => {
            let amount = resolve_amount(amount, ctx, state, registry);
            payment::pay_from(state, registry, side, amount, purpose, Some(from))
        }
        Cost::CreditsAmount(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            payment::pay(state, registry, side, amount, purpose)
        }

        // X is named before it is paid (CR 1.16.2c): asked by replay,
        // no more than the printed bound or what could be spent.
        Cost::CreditsX { max, at_least_one_from } => {
            let most = max
                .as_ref()
                .map_or(u32::MAX, |max| resolve_amount(max, ctx, state, registry))
                .min(payment::available(state, registry, side, purpose))
                .min(crate::rules::action_mask::MAX_CHOSEN_NUMBER);
            if state.payment_answers.is_empty() {
                return Err(RulesError::PaymentChoiceNeeded { side, amount: most, question: payment::Ask::X { max: most } });
            }
            let x = state.payment_answers.remove(0);
            let least = u32::from(at_least_one_from.is_some());
            if x > most || x < least {
                return Err(RulesError::ChosenNumberOutOfRange { amount: x, min: least, max: most });
            }
            // The one credit only a matching card may pay, before the
            // narrowest pool spends it on the rest.
            let mut events = match at_least_one_from {
                Some(from) => payment::pay_from(state, registry, side, 1, purpose, Some(from))?,
                None => Vec::new(),
            };
            events.extend(payment::pay(state, registry, side, x - least, purpose)?);
            Ok(events)
        }

        Cost::ClicksAmount(amount) => {
            let clicks = resolve_amount(amount, ctx, state, registry);
            pay_cost_ctx(state, registry, side, &Cost::Clicks(clicks), purpose, ctx)
        }
        Cost::Clicks(amount) => {
            let clicks = state.resources(side).clicks;
            let spent = clicks.spend(*amount).ok_or(RulesError::NotEnoughClicks {
                side,
                available: clicks.0,
                requested: *amount,
            })?;
            state.resources_mut(side).clicks = spent;
            Ok(std::iter::repeat_n(GameEvent::ClickSpent { side }, *amount as usize).collect())
        }

        // Every click, and at least one (the card's "if any").
        Cost::LoseAllClicks => {
            let amount = state.resources(side).clicks.0;
            if amount == 0 {
                return Err(RulesError::NotEnoughClicks { side, available: 0, requested: 1 });
            }
            state.resources_mut(side).clicks = crate::rules::state::Clicks(0);
            Ok(vec![GameEvent::ClicksLost { side, amount, by_cost: true }])
        }
        // Lost, not spent: nothing about the ability is an action.
        Cost::LoseClicks(amount) => {
            let clicks = state.resources(side).clicks;
            let left = clicks.spend(*amount).ok_or(RulesError::NotEnoughClicks { side, available: clicks.0, requested: *amount })?;
            state.resources_mut(side).clicks = left;
            Ok(vec![GameEvent::ClicksLost { side, amount: *amount, by_cost: true }])
        }

        // The run ends as a jack-out, which the payer dispatches with the
        // rest of its cost's events (`dispatch_cost_events`): "when a run
        // ends" hears it.
        // The additional costs first, as the basic jack-out pays them
        // (`engine::jack_out`): Cell Portal's and Mind Game's "may jack
        // out" was a way round Armored Servers' price before it was.
        Cost::JackOut => {
            let mut events = pay_additional_costs(state, registry, crate::dsl::CostedStep::JackOut)?;
            let encounter = state.active_run.as_ref().and_then(run::encounter_ends);
            let run = run::end_run(state).ok_or(RulesError::NoActiveRun)?;
            events.extend(encounter.into_iter().chain([GameEvent::RunJackedOut { server: run.server }]));
            Ok(events)
        }

        // The payer trashes it, and dispatches that with the rest of its
        // cost's events (`dispatch_cost_events`).
        Cost::TrashSelf => {
            acting_card.ok_or(RulesError::MissingActingCardContext)?;
            trash_this_card(state, registry, ctx, Some(side))
        }

        // Out of the hand, faceup: it was shown as it went (CR 4.4.6b). The
        // payer dispatches the trash with the rest of its cost's events.
        Cost::RevealAndTrashSelf => {
            let card = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let hand = match side {
                Side::Corp => &mut state.corp.hq,
                Side::Runner => &mut state.runner.grip,
            };
            let position = hand.iter().position(|c| *c == card).ok_or_else(|| RulesError::CardNotInHand { side, card: card.clone() })?;
            hand.remove(position);
            match side {
                Side::Corp => crate::rules::turn_log::file_in_archives(state, ArchivedCard::faceup(card.clone())),
                Side::Runner => state.runner.heap.push(card.clone()),
            }
            Ok(vec![GameEvent::CardRevealed { side, card: card.clone(), by: side }, GameEvent::CardTrashed { side, card, from: crate::dsl::TrashedFrom::Hand, by: Some(side), install: None, damage: None }])
        }

        Cost::TrashRandomFromHq { count, reveal } => {
            if (state.corp.hq.len() as u32) < *count {
                return Err(RulesError::NotEnoughCardsInHq { required: *count, available: state.corp.hq.len() as u32 });
            }
            let mut events = Vec::new();
            for _ in 0..*count {
                let index = (state.next_u64() % state.corp.hq.len() as u64) as usize;
                let card = state.corp.hq.remove(index);
                // A card revealed as it is trashed lands faceup; one
                // that is not lands as any card out of HQ does.
                let archived = if *reveal { ArchivedCard::faceup(card.clone()) } else { ArchivedCard::facedown(card.clone()) };
                crate::rules::turn_log::file_in_archives(state, archived);
                events.push(GameEvent::CardTrashed { side: Side::Corp, card, from: crate::dsl::TrashedFrom::Hand, by: Some(side), install: None, damage: None });
            }
            Ok(events)
        }

        Cost::AddRandomFromGripToBottom(count) => {
            if (state.runner.grip.len() as u32) < *count {
                return Err(RulesError::NotEnoughCardsInGrip { required: *count, available: state.runner.grip.len() as u32 });
            }
            let mut events = Vec::new();
            for _ in 0..*count {
                let index = (state.next_u64() % state.runner.grip.len() as u64) as usize;
                let card = state.runner.grip.remove(index);
                // The top of the stack is its end, so its bottom is the front.
                state.runner.stack.insert(0, card.clone());
                events.push(GameEvent::CardAddedToDeck { side: Side::Runner, card, top: false, revealed: false });
            }
            Ok(events)
        }

        Cost::RemoveSelfFromGame => remove_this_card_from_game(state, registry, ctx),

        // Turned over where it is: still hosted, not active, and nothing
        // hears it (Matryoshka's copies are not installed).
        Cost::TurnHostedFacedown => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let position = acting_rig_position(state, ctx).filter(|&position| state.runner.rig[position].faceup_hosted() > 0).ok_or(RulesError::CardNotInstalled { card: card_id })?;
            state.runner.rig[position].turned_facedown += 1;
            Ok(Vec::new())
        }

        // Shown and left as it was (CR 1.21.3a): still facedown, and
        // remembered by the Runner as an accessed card is.
        Cost::RevealSelf => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let position = acting_corp_position(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            state.corp.installed[position].seen_by_runner = true;
            Ok(vec![GameEvent::CardRevealed { side: Side::Corp, card: card_id, by: Side::Corp }])
        }

        Cost::DerezSelf => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let install = acting_corp_install_mut(state, ctx).filter(|installed| installed.rezzed).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?.install_id;
            Ok(derez(state, install, Some(Side::Corp)).into_iter().collect())
        }

        Cost::AddSelfToHq => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let install = acting_corp_install(state, ctx).map(|installed| installed.install_id).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            let (removed, mut events) = uninstall::corp_install(state, registry, install)?.ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            state.corp.hq.push(removed.card.clone());
            events.push(GameEvent::CardAddedToHand { side: Side::Corp, card: Some(removed.card), install, faceup: removed.rezzed });
            Ok(events)
        }

        Cost::AddSelfToGrip => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?.clone();
            let install = acting_rig_card(state, ctx).map(|installed| installed.install_id).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            let removed = crate::rules::pending_choice::remove_installed_card(state, registry, Side::Runner, &crate::dsl::CardZoneRef::OwnInstalled, install)?
                .ok_or(RulesError::InstallNotFound(install))?;
            let mut events = removed.cascade;
            state.runner.grip.push(removed.card.clone());
            events.push(GameEvent::CardAddedToHand { side: Side::Runner, card: Some(removed.card), install, faceup: true });
            Ok(events)
        }

        Cost::ClearTags => {
            state.runner.tags = 0;
            Ok(vec![GameEvent::TagsCleared { side: Side::Runner, by: side }])
        }

        Cost::RemoveTags(amount) => {
            if state.runner.tags < *amount {
                return Err(RulesError::RunnerNotTagged);
            }
            state.runner.tags -= *amount;
            // Returned, not dispatched: the payer dispatches its cost's
            // events after the effect (`dispatch_cost_events`).
            Ok(vec![GameEvent::TagsRemoved { side: Side::Runner, amount: *amount, by: side }])
        }

        Cost::SufferDamage(damage_type, amount) => {
            if state.runner.grip.len() < *amount as usize {
                return Err(RulesError::NotEnoughCardsInGrip { required: *amount, available: state.runner.grip.len() as u32 });
            }
            // Straight to the damage, never through `prevention::would`: a
            // cost is not prevented (1.16.1a). Its `DamageTaken` is
            // dispatched by the payer (`dispatch_cost_events`).
            // The Runner chose to suffer it, so it is theirs (CR 10.4.1).
            Ok(crate::rules::damage::apply_damage(state, registry, *damage_type, *amount as usize, Some(Side::Runner))?.0)
        }

        Cost::Forfeit(count) => {
            let eligible = forfeitable(state, side);
            if eligible.len() < *count as usize {
                return Err(RulesError::NotEnoughAgendasToForfeit { required: *count, available: eligible.len() as u32 });
            }
            let zone = crate::dsl::CardZoneRef::OwnScoreArea;
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, &zone, &eligible, *count, None)?;
            // Resolved to handles before any agenda leaves, which would
            // shift the positions still to be read.
            let installs: Vec<InstallId> = picked.iter().map(|&p| score_area(state, side)[p].install_id).collect();
            let mut events = Vec::new();
            for install in installs {
                let Some(position) = score_area(state, side).iter().position(|s| s.install_id == install) else { continue };
                events.extend(forfeit_at(state, registry, side, position));
            }
            Ok(events)
        }

        Cost::ForfeitSelf => {
            let card = ctx.acting_card.ok_or(RulesError::MissingActingCardContext)?;
            let position = forfeitable_self(state, ctx).filter(|_| side == Side::Corp).ok_or(RulesError::NotEnoughAgendasToForfeit { required: 1, available: 0 })?;
            debug_assert_eq!(&state.corp.scored_agendas[position].card, card);
            Ok(forfeit_at(state, registry, Side::Corp, position))
        }

        Cost::Trash { from, filter, count, reveal } => {
            let eligible = crate::rules::pending_choice::eligible_positions(state, registry, side, from, filter, ctx.acting_install, ctx.acting_card);
            // "All": every card that matches, none asked about.
            let count = resolve_amount(count, ctx, state, registry);
            let count = if count == Cost::ALL { eligible.len() as u32 } else { count };
            if eligible.len() < count as usize {
                return Err(RulesError::NotEnoughCardsToTrash { required: count, available: eligible.len() as u32 });
            }
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, from, &eligible, count, ctx.acting_install)?;
            crate::rules::pending_choice::trash_as_cost(state, registry, side, from, &picked, *reveal, ctx.acting_install)
        }

        // Back to the hand, one card at a time as `Trash` picks them; never
        // through prevention, since a cost is not prevented (CR 1.16.1a).
        Cost::AddInstalledToHand { filter, count } => {
            let zone = crate::dsl::CardZoneRef::OwnInstalled;
            let eligible = crate::rules::pending_choice::eligible_positions(state, registry, side, &zone, filter, ctx.acting_install, ctx.acting_card);
            if eligible.len() < *count as usize {
                return Err(RulesError::CardNotEligibleForSelection(eligible.len()));
            }
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, &zone, &eligible, *count, ctx.acting_install)?;
            let installs = crate::rules::pending_choice::zone_install_ids(state, side, &zone).unwrap_or_default();
            let handles: Vec<InstallId> = picked.iter().filter_map(|position| installs.get(*position).copied()).collect();
            let mut events = Vec::new();
            for install in handles {
                let Some(removed) = crate::rules::pending_choice::remove_installed_card(state, registry, side, &zone, install)? else { continue };
                events.extend(removed.announced);
                match side {
                    Side::Corp => state.corp.hq.push(removed.card.clone()),
                    Side::Runner => state.runner.grip.push(removed.card.clone()),
                }
                events.push(GameEvent::CardAddedToHand { side, card: Some(removed.card), install, faceup: removed.was_public });
                events.extend(removed.cascade);
            }
            Ok(events)
        }

        // Into the deck, picked as `AddInstalledToHand` picks, and the deck
        // shuffled once the last is in — or, for Mind Game's price, each to
        // the bottom (the front of the list) and no shuffle.
        Cost::ShuffleInstalledIntoDeck { filter, count } | Cost::AddInstalledToBottomOfDeck { filter, count } => {
            let bottom = matches!(cost, Cost::AddInstalledToBottomOfDeck { .. });
            let zone = crate::dsl::CardZoneRef::OwnInstalled;
            let eligible = crate::rules::pending_choice::eligible_positions(state, registry, side, &zone, filter, ctx.acting_install, ctx.acting_card);
            if eligible.len() < *count as usize {
                return Err(RulesError::CardNotEligibleForSelection(eligible.len()));
            }
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, &zone, &eligible, *count, ctx.acting_install)?;
            let installs = crate::rules::pending_choice::zone_install_ids(state, side, &zone).unwrap_or_default();
            let handles: Vec<InstallId> = picked.iter().filter_map(|position| installs.get(*position).copied()).collect();
            let mut events = Vec::new();
            for install in handles {
                let Some(removed) = crate::rules::pending_choice::remove_installed_card(state, registry, side, &zone, install)? else { continue };
                events.extend(removed.announced);
                let deck = match side {
                    Side::Corp => &mut state.corp.r_and_d,
                    Side::Runner => &mut state.runner.stack,
                };
                if bottom { deck.insert(0, removed.card.clone()) } else { deck.push(removed.card.clone()) }
                events.push(GameEvent::CardAddedToDeck { side, card: removed.card, top: !bottom, revealed: removed.was_public });
                events.extend(removed.cascade);
            }
            if !bottom {
                let deck = match side {
                    Side::Corp => crate::dsl::CardZoneRef::OwnRAndD,
                    Side::Runner => crate::dsl::CardZoneRef::OwnStack,
                };
                crate::rules::pending_choice::shuffle_decks(state, side, &deck, None);
            }
            Ok(events)
        }

        // Out of the game, picked as `AddInstalledToHand` picks.
        Cost::RemoveInstalledFromGame { filter, count } => {
            let zone = crate::dsl::CardZoneRef::OwnInstalled;
            let eligible = crate::rules::pending_choice::eligible_positions(state, registry, side, &zone, filter, ctx.acting_install, ctx.acting_card);
            if eligible.len() < *count as usize {
                return Err(RulesError::CardNotEligibleForSelection(eligible.len()));
            }
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, &zone, &eligible, *count, ctx.acting_install)?;
            let installs = crate::rules::pending_choice::zone_install_ids(state, side, &zone).unwrap_or_default();
            let handles: Vec<InstallId> = picked.iter().filter_map(|position| installs.get(*position).copied()).collect();
            let mut events = Vec::new();
            for install in handles {
                let Some(removed) = crate::rules::pending_choice::remove_installed_card(state, registry, side, &zone, install)? else { continue };
                events.extend(removed.announced);
                match side {
                    Side::Corp => state.corp.removed_from_game.push(removed.card.clone()),
                    Side::Runner => state.runner.removed_from_game.push(removed.card.clone()),
                }
                events.push(GameEvent::CardRemovedFromGame { side, card: removed.card });
                events.extend(removed.cascade);
            }
            Ok(events)
        }

        Cost::Derez { filter, count } => {
            let eligible = derez_eligible(state, registry, side, filter, ctx);
            if eligible.len() < *count as usize {
                return Err(RulesError::NotEnoughCardsToDerez { required: *count, available: eligible.len() as u32 });
            }
            let zone = crate::dsl::CardZoneRef::OwnInstalled;
            let picked = crate::rules::pending_choice::pick_for_cost(state, side, &zone, &eligible, *count, ctx.acting_install)?;
            // Resolved to handles first, as `Forfeit` does: nothing leaves
            // the list here, but a position is only good against the list
            // it was read from.
            let installs: Vec<InstallId> = picked.iter().map(|&p| state.corp.installed[p].install_id).collect();
            let mut events = Vec::new();
            for install in installs {
                events.extend(derez(state, install, Some(Side::Corp)));
            }
            Ok(events)
        }

        Cost::TakeBadPublicity(amount) => {
            state.corp.bad_publicity = state.corp.bad_publicity.saturating_add(*amount);
            Ok(vec![GameEvent::BadPublicityGiven { amount: *amount }])
        }

        Cost::TakeTags(amount) => {
            let had = state.runner.tags;
            state.runner.tags = state.runner.tags.saturating_add(*amount);
            Ok(vec![GameEvent::TagsGiven { side: Side::Runner, amount: *amount, had }])
        }

        // `AnyOf`'s choice is resolved by the caller before `pay_cost` is
        // ever invoked (see `pending_choice::resolve_accept_pending_paid_choice`,
        // the only production caller that can encounter one) — reaching
        // here means something handed `pay_cost` a raw, unresolved `AnyOf`.
        Cost::AnyOf(_) => Err(RulesError::CostRequiresChoice),

        // Paid part by part, in authored order. `cost_is_affordable` has
        // already vouched for every part where a probe precedes payment;
        // a direct submission that can pay the first part but not a later
        // one errors there, and `apply_action`'s clone-on-write discards
        // the partial payment.
        Cost::AllOf(parts) => {
            let mut events = Vec::new();
            for part in parts {
                events.extend(pay_cost_ctx(state, registry, side, part, purpose, ctx)?);
            }
            Ok(events)
        }

        Cost::RemoveCounters(amount) => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?;
            let available = counters_on_acting(state, registry, ctx).unwrap_or(0);
            if available < *amount {
                return Err(RulesError::InsufficientCounters { card: card_id.clone(), required: *amount, available });
            }
            // A rig card's counters are spent through the one door, which
            // finds a lent one too (Hivemind's) and asks whose to spend.
            if let Some((position, kind)) = acting_rig_counters(state, registry, ctx) {
                return crate::rules::pending_choice::spend_counters_on(state, registry, position, kind, *amount);
            }
            // A scored agenda's own counters are agenda counters, spent
            // (CR 4.7.3) — Mark Yale's "whenever you spend an agenda
            // counter", once for each.
            let agenda = side == Side::Corp && ctx.acting_install.is_some_and(|install| state.corp.scored_agendas.iter().any(|scored| scored.install_id == install));
            let mut events = modify_counters(state, ctx, -i64::from(*amount))?;
            if agenda {
                events.extend((0..*amount).map(|_| GameEvent::AgendaCounterSpent { card: card_id.clone() }));
            }
            Ok(events)
        }
        Cost::AgendaCounters(amount) => {
            let held: u32 = crate::rules::pending_choice::agenda_counters(state).iter().map(|(_, held)| held).sum();
            if side != Side::Corp || held < *amount {
                let card = acting_card.cloned().unwrap_or_else(|| CardId(String::new()));
                return Err(RulesError::InsufficientCounters { card, required: *amount, available: held });
            }
            let taken = crate::rules::pending_choice::pick_agenda_counters(state, *amount)?;
            let mut events = Vec::new();
            for (position, amount) in taken {
                let scored = &mut state.corp.scored_agendas[position];
                scored.agenda_counters = scored.agenda_counters.saturating_sub(amount);
                events.push(GameEvent::CountersRemoved { card: scored.card.clone(), amount });
                events.extend((0..amount).map(|_| GameEvent::AgendaCounterSpent { card: scored.card.clone() }));
            }
            Ok(events)
        }
        Cost::VirusCounters(amount) => {
            let amount = resolve_amount(amount, ctx, state, registry);
            let held: u32 = crate::rules::pending_choice::virus_counters(state, registry).iter().map(|(_, held)| held).sum();
            if side != Side::Runner || held < amount {
                let card = acting_card.cloned().unwrap_or_else(|| CardId(String::new()));
                return Err(RulesError::InsufficientCounters { card, required: amount, available: held });
            }
            let taken = crate::rules::pending_choice::pick_virus_counters(state, registry, amount)?;
            let mut events = Vec::new();
            for (position, amount) in taken {
                let installed = &mut state.runner.rig[position];
                crate::rules::pending_choice::remove_virus_on(installed, registry, amount);
                events.push(GameEvent::CountersRemoved { card: installed.card.clone(), amount });
            }
            Ok(events)
        }
        Cost::RemoveAdvancementCounters(amount) => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?;
            let position = acting_corp_position(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            let installed = &mut state.corp.installed[position];
            if installed.advancement_tokens < *amount {
                return Err(RulesError::InsufficientCounters { card: card_id.clone(), required: *amount, available: installed.advancement_tokens });
            }
            installed.advancement_tokens -= amount;
            Ok(vec![GameEvent::AdvancementCountersRemoved {
                install: installed.install_id,
                card: Some(installed.card.clone()),
                advancement_tokens: installed.advancement_tokens,
            }])
        }
        // Out of the rig and into the Corp's score area. Leaving the rig is
        // leaving play, so what it hosts is trashed with it, as a trash
        // would (`cascade_trash_hosted_on_rig_card`).
        Cost::AddToScoreAreaAsAgenda(as_agenda) => {
            let card_id = acting_card.ok_or(RulesError::MissingActingCardContext)?;
            let position = acting_rig_position(state, ctx).ok_or_else(|| RulesError::CardNotInstalled { card: card_id.clone() })?;
            let removed = state.runner.rig.remove(position);
            let mut events = cascade_trash_hosted_on_rig_card(state, registry, &removed);
            events.push(add_to_score_area_as_agenda(state, Side::Corp, removed.card, *as_agenda));
            Ok(events)
        }
    }
}

/// Exposes the install `install` (CR 1.21.4), once nobody prevented it: an
/// installed, unrezzed Corp card is revealed by the Runner, stays facedown,
/// and is remembered (`InstalledCard::seen_by_runner`). Nothing if it was
/// rezzed or left the table while the players were asked.
pub(crate) fn expose(state: &mut GameState, registry: &CardRegistry, install: InstallId) -> Result<Vec<GameEvent>, RulesError> {
    if !crate::rules::continuous::may_expose(state, registry, install) {
        return Ok(Vec::new());
    }
    let Some(exposed) = state.corp.installed.iter_mut().find(|installed| installed.install_id == install && !installed.rezzed) else {
        return Ok(Vec::new());
    };
    exposed.seen_by_runner = true;
    let card = exposed.card.clone();
    reveal(state, Side::Corp, &card, false);
    let mut events = Vec::new();
    dispatcher::emit(state, registry, &mut events, GameEvent::CardRevealed { side: Side::Corp, card: card.clone(), by: Side::Runner })?;
    dispatcher::emit(state, registry, &mut events, GameEvent::CardExposed { install, card })?;
    Ok(events)
}

/// Reveals `card` (CR 1.21): during an encounter, it is one of the
/// encounter's revealed cards (`EncounterTally::revealed`), which last
/// until the encounter ends — Slot Machine's subroutines read what its
/// encounter trigger revealed. A card revealed in its owner's hand is
/// also on `GameState::revealed` until it moves or the ability has
/// finished, which `in_hand` says; one on top of a deck is not, since
/// that list is what a later step chooses among in the hand.
fn reveal(state: &mut GameState, side: Side, card: &CardId, in_hand: bool) {
    if in_hand {
        state.revealed.push(crate::rules::state::RevealedCard { side, card: card.clone() });
    }
    if let Some(run) = state.active_run.as_mut().filter(|run| run.phase == crate::rules::run::RunPhase::EncounterIce) {
        run.this_encounter.revealed.push(card.clone());
    }
}

/// Who carries out a trash a card's text makes: its controller (CR
/// 1.14.5), read off the card resolving. A card that names another
/// player to do it — Noise's "the Corp trashes the top card of R&D" —
/// is still read as its controller's; nothing in the pool hears the
/// difference yet.
/// Whether `card` is one revealed in `side`'s hand (`GameState::revealed`),
/// taking it off the list if so: a revealed card that moves is revealed no
/// longer (CR 1.21.6). `AddToDeck` asks, so it takes the card from the hand
/// it was revealed in — not the heap, which it otherwise searches first —
/// and moves it in the open.
fn take_revealed(state: &mut GameState, side: Side, card: &CardId) -> bool {
    let Some(at) = state.revealed.iter().position(|revealed| revealed.side == side && &revealed.card == card) else { return false };
    state.revealed.remove(at);
    true
}

fn carried_out_by(registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> Option<Side> {
    ctx.acting_card.and_then(|card| registry.get(card)).map(|definition| definition.side)
}

/// Initiates a trace at base strength `base` for `card`: parked until the
/// bids are made. What `Effect::Trace` does once nobody has lowered its
/// base strength, and what the asking does when it is over
/// (`prevention::finish`), which must not ask again.
/// The trace is initiated (CR 10.8.6a), and dispatched as it is: "when a
/// trace is initiated" abilities (Power Tap) meet their condition before
/// either player bids.
pub(crate) fn start_trace(state: &mut GameState, registry: &CardRegistry, base: u32, on_success: &Effect, on_failure: Option<&Effect>, card: Option<CardId>, install: Option<InstallId>) -> Result<Vec<GameEvent>, RulesError> {
    // Heard before the trace parks, which would hold every trigger until
    // the bids are in (`GameState::resolution_halted`).
    let mut events = Vec::new();
    dispatcher::emit(state, registry, &mut events, GameEvent::TraceInitiated { base, initiating_card: card.clone() })?;
    state.active_trace = Some(TraceState {
        initiating_card: card.clone(),
        initiating_install: install,
        base_strength: base,
        corp_bid: None,
        effect_on_success: on_success.clone(),
        effect_on_failure: on_failure.cloned(),
        resume: TraceResume::None,
        // Asked once, as the trace is initiated (Surveillance Sweep's
        // "for each trace attempt during a run").
        runner_first: crate::rules::continuous::runner_spends_first(state, registry),
        runner_bid: None,
    });
    Ok(events)
}

/// Ends the run in progress as a card's text does, if one is: the
/// encounter ends with it (CR 6.1.4) and is heard first — Knowledge
/// Seeker's "whenever an encounter with this ice ends" after its own "End
/// the run". What `Effect::EndTheRun` does once nobody prevented it.
pub(crate) fn end_the_run(state: &mut GameState, registry: &CardRegistry) -> Result<Vec<GameEvent>, RulesError> {
    if state.active_run.is_none() {
        return Ok(Vec::new());
    }
    let encounter = state.active_run.as_ref().and_then(run::encounter_ends);
    let Some(run) = run::end_run(state) else { return Ok(Vec::new()) };
    let server = run.server;
    let mut events = Vec::new();
    for event in encounter.into_iter().chain([GameEvent::RunEndedByEffect { server }]) {
        dispatcher::emit(state, registry, &mut events, event)?;
    }
    Ok(events)
}

/// Dispatches the trashes among `events` a player carried out
/// (`GameEvent::CardTrashed::by`), for a site that trashes by a card's
/// text and is not paying a cost — a cost's are its payer's to dispatch
/// (`dispatch_cost_events`). Hiram "0mission" Svensson hears them.
/// The batch an instruction's trashes out of the Runner's grip or stack
/// make (`GameEvent::CardsTrashedFromGripOrStack`, Buffer Drive's "1 or
/// more cards are trashed from your grip or stack"): every such
/// `CardTrashed` in `events`, which is one instruction's, and who carried
/// out the first. `None` when there is none.
pub(crate) fn grip_or_stack_batch(events: &[GameEvent]) -> Option<GameEvent> {
    use crate::dsl::TrashedFrom;
    let mut cards = Vec::new();
    let mut by = None;
    for event in events {
        if let GameEvent::CardTrashed { side: Side::Runner, card, from: TrashedFrom::Hand | TrashedFrom::Deck, by: who, .. } = event {
            if cards.is_empty() {
                by = *who;
            }
            cards.push(card.clone());
        }
    }
    (!cards.is_empty()).then_some(GameEvent::CardsTrashedFromGripOrStack { cards, by })
}

/// Records and dispatches `events`' batch out of the grip or stack, after
/// the cards' own trashes, as the Corp's batches follow theirs. Called by
/// each instruction that trashes from either: damage, a mill, a card's
/// trash, a selection to the heap.
pub(crate) fn emit_grip_or_stack_batch(state: &mut GameState, registry: &CardRegistry, events: &mut Vec<GameEvent>) -> Result<(), RulesError> {
    if let Some(batch) = grip_or_stack_batch(events)
        && !state.is_over()
    {
        dispatcher::emit(state, registry, events, batch)?;
    }
    Ok(())
}

pub(crate) fn dispatch_trashes(state: &mut GameState, registry: &CardRegistry, events: &[GameEvent]) -> Result<Vec<GameEvent>, RulesError> {
    let mut fired = Vec::new();
    for event in events.iter().filter(|event| matches!(event, GameEvent::CardTrashed { by: Some(_), .. })) {
        if !state.is_over() {
            fired.extend(dispatcher::dispatch_event(state, registry, event)?);
        }
    }
    Ok(fired)
}

/// Dispatches the events a cost produced that a card can hear — a tag
/// taken (`Cost::TakeTags`: NBN: Reality Plus hears Funhouse's), a tag
/// removed (`Cost::RemoveTags`: Synapse Global hears its own ability's) —
/// for a payer to call once the effect the cost paid for has resolved.
///
/// After the effect and not between the cost and it, which is the order
/// `resolve_accept` always had for a tag paid as a cost: if the effect
/// parks something, a reaction dispatched here is queued behind it rather
/// than fired underneath. Comprehensive Rules 1.16.3 puts a checkpoint
/// after the payment, which would resolve such a reaction *before* the
/// effect; no card in the pool can tell the two orders apart (Synapse's
/// credits land before its install prompt rather than after), and a
/// dispatch ahead of the effect would have to hold the effect behind
/// whatever the reaction parks, which only a `Sequence` knows how to do.
///
/// `pay_cost_ctx` dispatches nothing itself, so every site that pays a
/// data-driven cost calls this; `dispatcher::audit` names one that does
/// not, in every test and both sweeps.
///
/// **But one door a cost goes through does dispatch:** `uninstall::
/// corp_install` announces a card's own "when this would be uninstalled"
/// (Luana Campos) while the card is still on the table, since an interrupt
/// resolves before what it interrupts (CR 9.9.4b), and cannot wait for the
/// payer. Its `AboutToBeUninstalled`, and everything the interrupt did
/// (Luana's `BadPublicityGiven`), is already heard and counted, so none of
/// it is dispatched again here: each announcement is skipped from its
/// `AboutToBeUninstalled` to the event saying that card left, which every
/// cost that goes through the door pushes right after it
/// (`announcement_ends`). The debug audit refused the second dispatch the
/// first time a cost trash (Anvil's, Parhelion Stage 8) met Luana Campos in
/// a deck.
/// The agenda a cost forfeited, among the events paying it made — Sacrifice's
/// and Success's additional cost, Quarantine System's ability.
pub(crate) fn forfeited_by(cost_events: &[GameEvent]) -> Option<CardId> {
    cost_events.iter().find_map(|event| match event {
        GameEvent::AgendaForfeited { card, .. } => Some(card.clone()),
        _ => None,
    })
}

/// `effect` with `Amount::ForfeitedAgendaPoints` and
/// `ForfeitedAgendaAdvancementRequirement` written in as `Fixed`, from the
/// printed card `agenda`, as a chosen number is (`Effect::filled`): the
/// forfeit is gone from every context once a choice parked ahead of what
/// reads it is answered.
pub(crate) fn with_forfeited_agenda(effect: Effect, agenda: &CardId, registry: &CardRegistry) -> Effect {
    let printed = registry.get(agenda);
    let points = printed.and_then(|def| def.agenda_points).unwrap_or(0);
    let requirement = printed.and_then(|def| def.advancement_requirement).unwrap_or(0);
    effect.filled(&|amount| match amount {
        Amount::ForfeitedAgendaPoints => Some(points),
        Amount::ForfeitedAgendaAdvancementRequirement => Some(requirement),
        _ => None,
    })
}

pub(crate) fn dispatch_cost_events(
    state: &mut GameState,
    registry: &CardRegistry,
    cost_events: &[GameEvent],
) -> Result<Vec<GameEvent>, RulesError> {
    let mut fired = Vec::new();
    let mut announced: Option<&CardId> = None;
    for event in cost_events {
        if let GameEvent::AboutToBeUninstalled { card, .. } = event {
            announced = Some(card);
            continue;
        }
        if let Some(card) = announced {
            if !announcement_ends(event, card) {
                continue;
            }
            announced = None;
        }
        if !state.is_over() && !crate::rules::listeners::moments(state, event).is_empty() {
            fired.extend(dispatcher::dispatch_event(state, registry, event)?);
        }
    }
    Ok(fired)
}

/// Whether `event` says the card whose uninstalling was announced has
/// left the table — the event each cost that goes through `uninstall::
/// corp_install` pushes after what the door returned: trashed (`Cost::
/// Trash`, `TrashSelf`), added to HQ (`AddSelfToHq`) or removed from the
/// game (`RemoveSelfFromGame`).
fn announcement_ends(event: &GameEvent, announced: &CardId) -> bool {
    match event {
        GameEvent::CardTrashed { card, .. } | GameEvent::CardRemovedFromGame { card, .. } => card == announced,
        GameEvent::CardAddedToHand { card: Some(card), .. } => card == announced,
        _ => false,
    }
}

/// Turns the Corp install `install` facedown and says so — every derez, by
/// a card's text (`Effect::DerezCard`) or a cost (`Cost::Derez`,
/// `DerezSelf`), so that one place marks a piece of ice derezzed during a
/// run (`RunState::ice_derezzed`, Stegodon MK IV). The event is a moment
/// (`Trigger::OnDerez`, Saci): an effect dispatches it, and a cost's payer
/// does (`dispatch_cost_events`). `None` if nothing by that handle is
/// installed.
pub(crate) fn derez(state: &mut GameState, install: InstallId, by: Option<Side>) -> Option<GameEvent> {
    let installed = state.corp.installed.iter_mut().find(|c| c.install_id == install)?;
    installed.rezzed = false;
    let card = installed.card.clone();
    if installed.slot == InstallSlot::Ice
        && let Some(run) = state.active_run.as_mut()
    {
        run.ice_derezzed = true;
    }
    Some(GameEvent::CardDerezzed { install, card: Some(card), by })
}

/// Checks an `AbilityDef::requirement` gate before its cost/effect resolve —
/// same "checked before resolution" role as `pay_cost`, but for a
/// precondition rather than a payment. Called from `engine::activate_ability`.
///
/// `side` is whose turn/ability this check is running for — only
/// `OncePerTurn` reads it (to pick which side's `once_per_turn_used` set to
/// consult); every other variant ignores it. Callers pass the side that owns
/// the card/ability/play in question (`AbilityDef`'s activating side,
/// `CardDefinition::play_requirement`'s playing side, or — from
/// `process_card_triggers` — the triggered card's own registry `side`).
pub fn check_requirement(
    state: &GameState,
    requirement: &EffectRequirement,
    side: Side,
    ctx: &ResolutionContext<'_>,
    registry: &CardRegistry,
) -> Result<(), RulesError> {
    match requirement {
        EffectRequirement::IsTagged => {
            if crate::rules::continuous::tags(state, registry) == 0 {
                return Err(RulesError::RunnerNotTagged);
            }
            Ok(())
        }
        EffectRequirement::CurrentlyAccessingNonAgenda => {
            let accessing = state.active_run.as_ref().and_then(|run| run.access_state.as_ref()).and_then(|access| {
                match &access.phase {
                    run::AccessPhase::PendingChoice { card_id, .. } => Some(card_id.clone()),
                    _ => None,
                }
            });
            let Some(accessing) = accessing else { return Err(RulesError::RequirementNotMet) };
            let is_agenda = registry.get(&accessing).is_some_and(|def| def.card_type == crate::dsl::CardType::Agenda);
            if is_agenda { Err(RulesError::RequirementNotMet) } else { Ok(()) }
        }
        EffectRequirement::CurrentlyAccessingMatches(filter) => {
            // `currently_accessing`, not the phase's card: "when you access"
            // is heard as the card is presented, before the decision about
            // it is parked (`AccessPhase::PendingChoice`).
            let accessing = state.active_run.as_ref().and_then(|run| run.access_state.as_ref()).and_then(|access| access.currently_accessing.clone());
            let matches = accessing.and_then(|card| registry.get(&card)).is_some_and(|card| card_matches_filter(card, filter));
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::SubroutineResolvedThisRun => {
            if state.active_run.as_ref().is_some_and(|run| run.subroutine_resolved) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::IceDerezzedThisRun => {
            if state.run_in_progress().is_some_and(|run| run.ice_derezzed) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::SubroutineBrokenThisRun => {
            if state.run_in_progress().is_some_and(|run| run.subroutine_broken) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ClickLostToBreakThisRun => {
            if state.run_in_progress().is_some_and(|run| run.click_lost_to_break) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        // Between the play and the next action: no action is under way (a
        // run is one), and the last one finished was the play.
        EffectRequirement::AfterAPlay => {
            if state.this_turn.last_action_was_a_play() && state.active_run.is_none() { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::InTheWindowAfterDamage => {
            if state.this_turn.window_after_damage() { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::InTheWindowAfterARun => {
            if state.this_turn.window_after_run() { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::SubroutineBrokenThisEncounter => {
            let broken = state
                .active_run
                .as_ref()
                .is_some_and(|run| run.phase == RunPhase::EncounterIce && run.this_encounter.broken_by != crate::rules::run::BrokenBy::Nothing);
            if broken { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::LastRunUnsuccessful => {
            if state.last_completed_run.as_ref().is_some_and(|run| run.unsuccessful) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::LastRunSuccessful => {
            if state.last_completed_run.as_ref().is_some_and(|run| run.successful) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::BreachedLastRunsServer => {
            let breached = state.last_completed_run.as_ref().is_some_and(|run| run.breached == Some(run.server));
            if breached { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::IdentityFlipped => {
            // The asking side's own flip state — `side` is the resolving
            // card's controller, so a Corp identity reads the Corp's.
            let flipped = match side {
                Side::Corp => state.corp.identity_flipped,
                Side::Runner => state.runner.identity_flipped,
            };
            if flipped { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::IdentityMatches(filter) => {
            let identity = match side {
                Side::Corp => state.corp.identity.as_ref(),
                Side::Runner => state.runner.identity.as_ref(),
            };
            let matches = identity.and_then(|card| registry.get(card)).is_some_and(|card| card_matches_filter(card, filter));
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::TriggeringCardOfRunnersFaction => {
            let faction = state.runner.identity.as_ref().and_then(|card| registry.get(card)).and_then(|identity| identity.faction);
            let card = ctx.triggering_event.and_then(|event| {
                crate::rules::listeners::moments(state, event).into_iter().find_map(|moment| match moment.about {
                    crate::rules::listeners::About::Card { card, .. } => Some(card),
                    _ => None,
                })
            });
            let matches = faction.is_some() && card.and_then(|card| registry.get(&card)).and_then(|card| card.faction) == faction;
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::DuringYourActionPhase => {
            if state.phase == crate::rules::GamePhase::Action(side) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::RunnerSucceededOnThisServerLastTurn => {
            let server = acting_server(state, ctx).ok_or(RulesError::RequirementNotMet)?;
            if state.runner.servers_run_successfully.contains(&server) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::IdentityCopy(copy) => {
            // Only the Corp's identity comes in copies (CR 1.5.2).
            if side == Side::Corp && state.corp.identity_copy == *copy { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::InRunnersScoreArea => {
            let there = ctx.acting_install.is_some_and(|install| state.runner.find_stolen(install).is_some());
            if there { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::RunInProgress => {
            if state.run_in_progress().is_some() { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::Breaching(server) => {
            let breaching = state.run_in_progress().is_some_and(|run| run.breached == Some(*server));
            if breaching { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::DuringRunOn(server) => {
            let on = state.run_in_progress().is_some_and(|run| run.server == *server && !matches!(run.phase, RunPhase::Ended));
            if on { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::MemoryFull => {
            if crate::rules::memory::available_memory(state, registry) == 0 { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::OncePerTurn => {
            let used = match side {
                Side::Corp => &state.corp.once_per_turn_used,
                Side::Runner => &state.runner.once_per_turn_used,
            };
            if used.contains(&use_key(ctx)) {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::OncePerRun => {
            let key = use_key(ctx);
            match state.run_in_progress() {
                Some(run) if !run.once_per_run_used.contains(&key) => Ok(()),
                _ => Err(RulesError::RequirementNotMet),
            }
        }
        EffectRequirement::OncePerEncounter => {
            let key = use_key(ctx);
            match state.run_in_progress() {
                Some(run) if run.phase == RunPhase::EncounterIce && !run.this_encounter.once_per_encounter_used.contains(&key) => Ok(()),
                _ => Err(RulesError::RequirementNotMet),
            }
        }
        EffectRequirement::DuringYourTurn => {
            if crate::rules::listeners::active_side(state) == side { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::RunnerCreditsAtMost(amount) => {
            if state.runner.resources.credits.0 > *amount {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::RunnerClicksAtLeast(amount) => {
            if state.runner.resources.clicks.0 < *amount {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::ZoneHasAtLeast { zone, count, filter } => {
            let found = match filter {
                Some(filter) => {
                    // "That server", the one the card chose, as a selection
                    // reads it (Cyber Threat's "1 piece of ice protecting
                    // that server", asked before the Corp is).
                    let filter = &filter.clone().with_chosen_server(ctx.acting_card.and_then(|card| crate::rules::lingering::chosen_server(state, card, ctx.acting_install)));
                    crate::rules::pending_choice::eligible_positions(state, registry, side, zone, filter, ctx.acting_install, ctx.acting_card).len()
                }
                None => crate::rules::pending_choice::zone_card_ids(state, side, zone, ctx.acting_install).len(),
            };
            if found < *count as usize {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::Not(inner) => match check_requirement(state, inner, side, ctx, registry) {
            Ok(()) => Err(RulesError::RequirementNotMet),
            Err(_) => Ok(()),
        },
        EffectRequirement::And(a, b) => {
            check_requirement(state, a, side, ctx, registry)?;
            check_requirement(state, b, side, ctx, registry)
        }
        EffectRequirement::RezzedDuringRunAgainstThisServer => {
            let own_server = acting_corp_install(state, ctx).map(|c| c.server).ok_or(RulesError::RequirementNotMet)?;
            let matches = state.active_run.as_ref().is_some_and(|run| {
                run.server == own_server && matches!(run.phase, RunPhase::ApproachIce | RunPhase::EncounterIce)
            });
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::RunAgainstThisServer => {
            // A Trojan's server is its host's (Living Mural's "a sentry
            // protecting this server"), as it is for the listeners
            // (`active::runner`): every piece of ice a run encounters
            // protects the attacked server.
            let own_server = acting_corp_install(state, ctx).map(|c| c.server).or_else(|| {
                let host = acting_rig_card(state, ctx).and_then(|card| card.hosted_on_ice)?;
                state.find_corp_install(host).map(|ice| ice.server)
            });
            let matches = own_server.is_some_and(|own| state.run_in_progress().is_some_and(|run| run.server == own));
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::LastDamageTrashedOddCostCard => {
            // Read from the resolution in flight, not from `GameState`:
            // *Diviner* asks about the `DealDamage` immediately preceding
            // it in its own `Sequence`. A `ctx` with nothing recorded means
            // no damage was dealt in this resolution, which is correctly
            // "requirement not met" rather than a stale answer from some
            // earlier action's damage.
            let trashed_odd_cost = ctx
                .damage_discarded
                .iter()
                .any(|card_id| registry.get(card_id).is_some_and(|card| card.cost % 2 == 1));
            if trashed_odd_cost { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::LastDamageTrashed(filter) => {
            let filter = filter.clone().with_chosen_card_type(ctx.acting_install.and_then(|this| crate::rules::lingering::chosen_card_type(state, this)));
            let trashed = ctx.damage_discarded.iter().any(|card_id| registry.get(card_id).is_some_and(|card| crate::dsl::card_matches_filter(card, &filter)));
            if trashed { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::LastRunWasOn(servers) => {
            if state.last_completed_run.as_ref().is_some_and(|run| servers.contains(&run.server)) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ArchivesHasFacedownCard => {
            if state.corp.has_facedown_in_archives() { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::CurrentActive => {
            let current = |card: &CardId| registry.get(card).is_some_and(crate::rules::current::is_current);
            let active = state.corp.play_area.iter().chain(state.runner.in_play.iter()).any(|played| current(&played.card));
            if active { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::AccessingIn(server) => {
            let accessing_there = state
                .active_run
                .as_ref()
                .and_then(|run| run.access_state.as_ref())
                .is_some_and(|access| access.server == *server);
            if accessing_there { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::StoleAgendaDuringLastRun => {
            let stole = state.last_completed_run.as_ref().is_some_and(|run| run.agendas_stolen > 0);
            if stole { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ThisCardCountersAtMost(amount) => {
            let current = counters_on_acting(state, registry, ctx).unwrap_or(0);
            if current > *amount {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::OddAdvancementTokens => {
            let odd = acting_corp_install(state, ctx).is_some_and(|install| (install.advancement_tokens + considered_advancement_of(state, registry, ctx)) % 2 == 1);
            if odd { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ThisCardCountersAtLeast(amount) => {
            let current = counters_on_acting(state, registry, ctx).unwrap_or(0);
            if current < *amount {
                return Err(RulesError::RequirementNotMet);
            }
            Ok(())
        }
        EffectRequirement::EncounteringHostIce => {
            let Some(host) = acting_rig_card(state, ctx).and_then(|c| c.hosted_on_ice) else {
                return Err(RulesError::RequirementNotMet);
            };
            let matches = state.active_run.as_ref().is_some_and(|run| {
                run.phase == RunPhase::EncounterIce && run.ice.get(run.position).is_some_and(|ice| ice.install_id == host)
            });
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::FullyBrokeTheEncounteredIce => {
            let broke = state.active_run.as_ref().is_some_and(|run| {
                run.phase == RunPhase::EncounterIce && run.fully_broken && ctx.acting_install.is_some_and(|install| run.this_encounter.broken_by.object() == Some(install))
            });
            if broke { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringInnermostIce => {
            let matches = state.active_run.as_ref().is_some_and(|run| run.phase == RunPhase::EncounterIce && run.position + 1 == run.ice.len());
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringOutermostIce => {
            let matches = state.active_run.as_ref().is_some_and(|run| {
                run.phase == RunPhase::EncounterIce
                    && run.ice.get(run.position).is_some_and(|encountered| {
                        state.corp.installed.iter().find(|card| card.server == run.server && card.slot == crate::rules::state::InstallSlot::Ice).is_some_and(|outermost| outermost.install_id == encountered.install_id)
                    })
            });
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringChosenIce => {
            let chosen = ctx.acting_install.and_then(|this| crate::rules::lingering::chosen_card(state, this));
            let matches = chosen.is_some_and(|chosen| {
                state.active_run.as_ref().is_some_and(|run| {
                    run.phase == RunPhase::EncounterIce && run.ice.get(run.position).is_some_and(|ice| ice.install_id == chosen)
                })
            });
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringChosenIceIfAny => {
            let chosen = ctx.acting_install.and_then(|this| crate::rules::lingering::chosen_card(state, this));
            let encountered = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).map(|ice| ice.install_id);
            match (chosen, encountered) {
                (_, None) => Err(RulesError::RequirementNotMet),
                (None, Some(_)) => Ok(()),
                (Some(chosen), Some(encountered)) if chosen == encountered => Ok(()),
                _ => Err(RulesError::RequirementNotMet),
            }
        }
        EffectRequirement::DuringRunOnChosenServer => {
            let chosen = ctx.acting_card.and_then(|card| crate::rules::lingering::chosen_server(state, card, ctx.acting_install));
            let on = chosen.is_some_and(|chosen| state.run_in_progress().is_some_and(|run| run.server == chosen && !matches!(run.phase, RunPhase::Ended)));
            if on { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringChosenIceType => {
            let chosen = ctx.acting_install.and_then(|this| crate::rules::lingering::chosen_ice_type(state, this));
            let encountering = chosen.is_some_and(|chosen| {
                state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).is_some_and(|ice| {
                    continuous::ice_is(state, registry, ice.install_id, ice.ice_type, chosen)
                })
            });
            if encountering { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringThisIce => {
            let matches = ctx.acting_install.is_some_and(|this| {
                state.active_run.as_ref().is_some_and(|run| {
                    run.phase == RunPhase::EncounterIce && run.ice.get(run.position).is_some_and(|ice| ice.install_id == this)
                })
            });
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ResolvingThisIcesSubroutines => {
            let resolving = ctx.acting_install.is_some_and(|this| crate::rules::run::resolving_subroutines_of(state) == Some(this));
            if resolving { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::DuringRun => {
            // Not merely `active_run.is_some()`: once the Runner is
            // accessing, or the run has ended but not been cleared, there
            // is nothing left to move.
            let running = state
                .active_run
                .as_ref()
                .is_some_and(|run| !matches!(run.phase, RunPhase::AccessingCard | RunPhase::Ended));
            if running { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::DuringEncounter => {
            let encountering =
                state.active_run.as_ref().is_some_and(|run| run.phase == RunPhase::EncounterIce);
            if encountering { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::Encountering(ice_type) => {
            let encountering = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).is_some_and(|ice| {
                continuous::ice_is(state, registry, ice.install_id, ice.ice_type, *ice_type)
            });
            if encountering { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::CanInterfaceWith(ice_type) => {
            let ice = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position));
            let breaker = acting_rig_card(state, ctx);
            let can = ice.zip(breaker).is_some_and(|(ice, breaker)| {
                continuous::ice_is(state, registry, ice.install_id, ice.ice_type, *ice_type)
                    && continuous::breaker_strength(state, registry, breaker) >= continuous::ice_strength(state, registry, ice)
            });
            if can { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteringIceProtectingMark => {
            let protecting = crate::rules::lingering::mark(state).is_some_and(|mark| {
                state
                    .active_run
                    .as_ref()
                    .filter(|run| run.phase == RunPhase::EncounterIce)
                    .and_then(|run| run.ice.get(run.position))
                    .and_then(|ice| state.find_corp_install(ice.install_id))
                    .is_some_and(|installed| installed.server == mark)
            });
            if protecting { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::MarkIs(server) => {
            if crate::rules::lingering::mark(state) == Some(*server) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ThisCardStartedTheRun => {
            let started = ctx.acting_card.is_some_and(|this| state.active_run.as_ref().and_then(|run| run.initiated_by.as_ref()) == Some(this));
            if started { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::AboutToApproach(server) => {
            let next = state.active_run.as_ref().is_some_and(|run| {
                run.phase == RunPhase::Movement && run.position >= run.ice.len() && run.server == *server && (run.redirect_on_approach.is_none() || run.redirect_at_success)
            });
            if next { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::AccessedAnyCardDuringLastRun => {
            let accessed = state.last_completed_run.as_ref().is_some_and(|run| run.cards_accessed > 0);
            if accessed { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ThisCardIsInstalled => {
            // Deliberately off the *install* the dispatch named, never a
            // first-match CardId fallback — see the variant's doc comment.
            let installed = ctx.acting_install.is_some_and(|install| {
                state.find_corp_install(install).is_some() || state.find_rig_install(install).is_some()
            });
            if installed { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::HostsInstalled(filter) => {
            // A Corp host's too (Awakening Center's hosted ice).
            let hosts = ctx.acting_install.is_some_and(|host| {
                state.runner.rig.iter().filter(|card| card.hosted_on_rig_card == Some(host)).any(|card| {
                    registry.get(&card.card).is_some_and(|definition| card_matches_filter(definition, filter))
                }) || state.corp.installed.iter().filter(|card| card.host == Some(host)).any(|card| {
                    registry.get(&card.card).is_some_and(|definition| card_matches_filter(definition, filter))
                })
            });
            if hosts { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteredIceHosts(filter) => {
            let encountered = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position)).map(|ice| ice.install_id);
            let hosts = encountered.is_some_and(|ice| {
                state.runner.rig.iter().filter(|card| card.hosted_on_ice == Some(ice)).any(|card| {
                    registry.get(&card.card).is_some_and(|definition| card_matches_filter(definition, filter))
                })
            });
            if hosts { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::EncounteredIce(filter) => {
            let encountered = state.active_run.as_ref().filter(|run| run.phase == RunPhase::EncounterIce).and_then(|run| run.ice.get(run.position));
            // The subtypes it has by the table, too: Panchatantra's named one.
            let admitted = encountered.is_some_and(|ice| {
                registry.get(&ice.card_id).is_some_and(|definition| card_matches_filter(definition, &crate::rules::continuous::with_table_subtypes(state, registry, filter, definition, Some(ice.install_id))))
            });
            if admitted { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::WasFirstAdvancementThisCard => {
            // Answered from the triggering event itself: `CardAdvanced`
            // already carries the running total, and `== 1` *is* "this was
            // the first advancement". The `GameState` field this replaced
            // held nothing the event didn't.
            let was_first = matches!(
                ctx.triggering_event,
                Some(GameEvent::CardAdvanced { advancement_tokens: 1, .. })
            );
            if was_first { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::HadNoTags => {
            // Off the triggering event, as `WasFirstAdvancementThisCard`
            // is: the state has the tags just taken.
            let had_none = matches!(ctx.triggering_event, Some(GameEvent::TagsGiven { side: Side::Runner, had: 0, .. }));
            if had_none { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::IceFullyBrokenThatEncounter => {
            let broke = matches!(ctx.triggering_event, Some(GameEvent::EncounterEnded { fully_broken: true, .. }));
            if broke { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::SubroutineBrokenThatEncounter => {
            let broke = matches!(ctx.triggering_event, Some(GameEvent::EncounterEnded { broken, .. }) if *broken > 0);
            if broke { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::BrokeASubroutineThatEncounter => {
            // Off the end, as `BrokePrintedSubroutineWith` is off the pass:
            // the encounter's tally is gone by the time the end is heard.
            let broke = matches!(ctx.triggering_event, Some(GameEvent::EncounterEnded { broken_with, .. }) if ctx.acting_install.is_some_and(|install| broken_with.contains(&install)));
            if broke { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::BrokePrintedSubroutineWith(subtype) => {
            // Off the pass, as `HadNoTags` is off its event: the encounter's
            // own tally went as the movement phase began.
            let broke = matches!(ctx.triggering_event, Some(GameEvent::IcePassed { printed_broken_with, .. }) if printed_broken_with.includes(*subtype));
            if broke { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::TookNothingInTheBreach => {
            let none = matches!(ctx.triggering_event, Some(GameEvent::BreachEnded { took: false, .. }));
            if none { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::PassedIceWas(ice_type) => {
            let was = matches!(ctx.triggering_event, Some(GameEvent::IcePassed { rezzed_as, .. }) if rezzed_as.contains(ice_type));
            if was { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::CorpCreditsAtLeast(amount) => {
            if state.corp.resources.credits.0 >= *amount { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::RunEventActive => {
            let active = crate::rules::run::run_event(state, registry)
                .and_then(|card| registry.get(card))
                .is_some_and(|def| def.subtypes.contains(&CardSubtype::Run));
            if active { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::InstalledWithoutSpendingCredits => {
            let free = matches!(
                ctx.triggering_event,
                Some(
                    GameEvent::ProgramInstalled { credits_paid: 0, .. }
                        | GameEvent::HardwareInstalled { credits_paid: 0, .. }
                        | GameEvent::ResourceInstalled { credits_paid: 0, .. }
                )
            );
            if free { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::AmountAtLeast(amount, min) => {
            if resolve_amount(amount, ctx, state, registry) >= *min { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::MoreThan(more, than) => {
            if resolve_amount(more, ctx, state, registry) > resolve_amount(than, ctx, state, registry) { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::NoActionTakenThisTurn => {
            if state.this_turn.actions_finished() == 0 { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ActingCardMatches(filter) => {
            let matches = ctx.acting_card.and_then(|card| registry.get(card)).is_some_and(|card| card_matches_filter(card, filter))
                && crate::rules::pending_choice::copy_matches(state, filter, ctx.acting_install);
            if matches { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::Scorable => {
            let scorable = ctx.acting_install.is_some_and(|install| crate::rules::engine::scorable(state, registry, install));
            if scorable { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ThisAgendaScoredThisTurn => {
            let scored_now = ctx.acting_install.is_some_and(|install| {
                state.corp.scored_agendas.iter().any(|scored| scored.install_id == install && scored.scored_on_turn == state.turn)
            });
            if scored_now { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::ProtectingRemote => {
            let protecting = acting_corp_install(state, ctx)
                .is_some_and(|installed| installed.slot == InstallSlot::Ice && matches!(installed.server, ServerId::Remote(_)));
            if protecting { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::Protecting(server) => {
            let protecting = acting_corp_install(state, ctx).is_some_and(|installed| installed.slot == InstallSlot::Ice && installed.server == *server);
            if protecting { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::AgendaCameFromThisCardsServer => {
            // `AgendaScored` names the server; a steal names none, so it
            // comes off the run the steal necessarily happened during.
            let from = match ctx.triggering_event {
                Some(GameEvent::AgendaScored { server, .. }) => Some(*server),
                Some(GameEvent::AgendaStolen { .. }) => state.active_run.as_ref().map(|run| run.server),
                _ => None,
            };
            // A persistent upgrade the Runner trashed this run (Tucana) is
            // in no server now, and its "this server" is the attacked one
            // (CR 9.12.5, the AMAZE Amusements example).
            let persisting = || {
                state.active_run.as_ref().filter(|run| ctx.acting_card.is_some_and(|card| run.persistent_trashed_upgrades.contains(card))).map(|run| run.server)
            };
            let here = acting_corp_install(state, ctx).map(|installed| installed.server).or_else(persisting);
            if from.is_some() && from == here { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::CurrentlyAccessingInstalledCard { rezzed_only } => {
            // `AccessState::pending_install` is set when the card being
            // accessed is a root install, and is still set while its
            // `OnAccessed` and `OnTrashedFromAccess` triggers dispatch —
            // which is what lets Aggressive Trendsetting tell "trashed an
            // installed card" from "trashed a card found in HQ".
            let access = state.active_run.as_ref().and_then(|run| run.access_state.as_ref());
            let install = access.and_then(|access| access.pending_install);
            // Rezzed-ness comes off the access, not the table: the card may
            // already be in Archives by the time the question is asked
            // (Public Access Plaza, from `OnTrashedFromAccess`).
            let ok = match install {
                None => false,
                Some(_) if *rezzed_only => access.is_some_and(|access| access.pending_install_rezzed),
                Some(_) => true,
            };
            if ok { Ok(()) } else { Err(RulesError::RequirementNotMet) }
        }
        EffectRequirement::PlayedFromArchives => {
            if matches!(ctx.triggering_event, Some(GameEvent::OperationPlayed { from_archives: true, .. })) {
                Ok(())
            } else {
                Err(RulesError::RequirementNotMet)
            }
        }
    }
}

/// The acting rig card's position and the kind its counters are, if it is
/// a rig card whose counters have a kind — the cards whose counters are
/// read and spent through `pending_choice::counters_on`.
fn acting_rig_counters(state: &GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> Option<(usize, crate::dsl::CounterKind)> {
    let position = acting_rig_position(state, ctx)?;
    let kind = registry.get(&state.runner.rig[position].card).and_then(|card| card.counter_kind)?;
    Some((position, kind))
}

/// `counters_of`, as a card effect reads them: a rig card's are the ones
/// `pending_choice::counters_on` finds — its own and any lent to it
/// (Hivemind's). What a card holds, for a recurring credit or a payment,
/// stays `counters_of`.
pub(crate) fn counters_on_acting(state: &GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> Option<u32> {
    match acting_rig_counters(state, registry, ctx) {
        Some((position, kind)) => Some(crate::rules::pending_choice::counters_on(state, registry, position, kind)),
        None => counters_of(state, ctx),
    }
}

/// `acting_card`'s current generic counter total, wherever it's currently
/// installed/rigged — `None` if it's neither (already trashed, or never
/// resolvable), mirroring `modify_counters`'s "try Corp installed, then
/// Runner rig" search order but read-only.
pub(crate) fn counters_of(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<u32> {
    acting_corp_install(state, ctx)
        .map(|c| c.counters)
        .or_else(|| acting_rig_card(state, ctx).map(|c| c.counters))
        .or_else(|| acting_scored(state, ctx).map(|scored| scored.agenda_counters))
        .or_else(|| acting_is_corp_identity(state, ctx).then_some(state.corp.identity_counters))
        .or_else(|| acting_is_runner_identity(state, ctx).then_some(state.runner.identity_counters))
        .or_else(|| state.active_run.as_ref().filter(|run| acting_is_run_event(run, ctx)).map(|run| run.event_counters))
        .or_else(|| ended_run_event_counters(state, ctx))
        .or_else(|| ctx.acting_install.and_then(|install| state.find_condition(install)).map(|condition| condition.counters))
        .or_else(|| ctx.acting_install.and_then(|install| played(state, install)).map(|played| played.counters))
        .or_else(|| remembered(state, ctx).map(|known| known.counters))
}

/// The copy in a play area with the handle `install` — a current or a
/// lockdown, in either player's (`PlayedOperation`).
pub(crate) fn played(state: &GameState, install: InstallId) -> Option<&crate::rules::state::PlayedOperation> {
    state.corp.play_area.iter().chain(state.runner.in_play.iter()).find(|played| played.handle == install)
}

fn played_mut(state: &mut GameState, install: InstallId) -> Option<&mut crate::rules::state::PlayedOperation> {
    state.corp.play_area.iter_mut().chain(state.runner.in_play.iter_mut()).find(|played| played.handle == install)
}

/// The counters the event that began the run just ended held, for its own
/// "when that run ends" (`RunState::on_end`, resolved as the card
/// with no install once the run is gone): Raindrops Cut Stone's "for each
/// hosted power counter". Only while no run is under way, so a later run's
/// event never reads an earlier one's.
fn ended_run_event_counters(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<u32> {
    if state.active_run.is_some() || ctx.acting_install.is_some() || ctx.acting_card.is_none() {
        return None;
    }
    state.last_completed_run.as_ref().filter(|run| run.initiated_by.as_ref() == ctx.acting_card).map(|run| run.event_counters)
}

/// Whether the resolution is the run's event's own — its paid ability
/// (`InstallId::RUN_EVENT`), or a rider the event left on the run as it
/// began it (`PromptChooseServer::on_start`, resolved as the card with no
/// install) — so its counters are `RunState::event_counters`.
fn acting_is_run_event(run: &crate::rules::RunState, ctx: &ResolutionContext<'_>) -> bool {
    match ctx.acting_install {
        Some(install) => install == InstallId::RUN_EVENT,
        None => ctx.acting_card.is_some() && run.initiated_by.as_ref() == ctx.acting_card,
    }
}

/// `acting_card`'s current advancement token total, if it's a Corp
/// installed card — `None` otherwise (a Runner rig card, or already
/// trashed). Read-only counterpart to `advance_card`'s mutation.
fn advancement_tokens_of(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<u32> {
    acting_corp_install(state, ctx)
        .map(|c| c.advancement_tokens)
        .or_else(|| remembered(state, ctx).map(|known| known.advancement_tokens))
        .or_else(|| scored_with(ctx))
}

/// The advancement counters the acting install is considered to have
/// beyond its own (`continuous::considered_advancement`), while it is on
/// the table.
fn considered_advancement_of(state: &GameState, registry: &CardRegistry, ctx: &ResolutionContext<'_>) -> u32 {
    acting_corp_install(state, ctx).map_or(0, |installed| continuous::considered_advancement(state, registry, installed.install_id))
}

/// The advancement counters an agenda was scored with, for a trigger of
/// that score (CR 1.17.8: its last known number, the counters having gone
/// back to the bank as it moved) — Project Atlas's "for each hosted
/// advancement counter past 3". Read off the event, which is the only
/// place they outlive the score.
fn scored_with(ctx: &ResolutionContext<'_>) -> Option<u32> {
    match ctx.triggering_event? {
        GameEvent::AgendaScored { card, advancement_tokens, .. } if Some(card) == ctx.acting_card => Some(*advancement_tokens),
        _ => None,
    }
}

/// `ctx.last_known`, when its install has left play and only then.
fn remembered(state: &GameState, ctx: &ResolutionContext<'_>) -> Option<LastKnown> {
    ctx.last_known.filter(|_| acting_install_has_left(state, ctx))
}

/// Number of Runner rig cards matching `dsl::zone::CardFilter::Icebreaker`'s
/// heuristic — used by `Amount::InstalledIcebreakerCount`.
fn installed_icebreaker_count(state: &GameState, registry: &CardRegistry) -> u32 {
    state
        .runner
        .rig
        .iter()
        .filter(|c| registry.get(&c.card).is_some_and(|def| card_matches_filter(def, &CardFilter::Icebreaker)))
        .count() as u32
}

/// Resolves a `dsl::effect::Amount` to a concrete `u32` against the current
/// `state`/`acting_card` context — the shared computation every
/// `Amount`-typed `Effect` field (`DealDamageAmount`, `AddAdditionalAccessAmount`,
/// `BoostStrengthAmount`) delegates to before falling through to its
/// fixed-amount sibling's existing mutation logic. Every non-`Fixed`
/// variant that can't be resolved (no `acting_card`, card not currently
/// installed/rigged) resolves to `0` rather than erroring — the same
/// "nothing to do" leniency `Effect::DrawCards`/`TakeAllCountersAsCredits`
/// already establish for an empty/absent source.
/// Whether `breaker` (its definition, if it has one — a click has none)
/// may break `subroutine` under `SubroutineDef::only_breakable_by`.
fn subroutine_breakable_by(subroutine: &crate::rules::run::EncounteredSubroutine, breaker: Option<&crate::dsl::CardDefinition>) -> bool {
    match subroutine.definition.only_breakable_by {
        None => true,
        Some(subtype) => breaker.is_some_and(|def| def.subtypes.contains(&subtype)),
    }
}

/// The subroutines on the encountered `ice` that `breaker` may break now,
/// in the order a break takes them, each with whether its break counts
/// against the ice's `BreakLimit`: pending, breakable by this breaker
/// (`only_breakable_by`), and no more of the printed ones than the limit
/// leaves (`continuous::breaks_left`). A gained subroutine is not printed,
/// so it is never limited.
///
/// Nothing at all for a breaker whose abilities cannot break subroutines
/// (Hafrún's `Prohibition::BreakSubroutines`, bound to its install `by`),
/// nor for a Runner card on ice whose subroutines Runner card abilities
/// cannot break (Trieste Model Bioroids', `continuous::
/// runner_cards_may_break`) — which leaves a bioroid's own break, an
/// ability of the Corp's card, alone.
fn breakable_now(
    state: &GameState,
    registry: &CardRegistry,
    ice: &crate::rules::run::RunIce,
    breaker: Option<&crate::dsl::CardDefinition>,
    by: Option<InstallId>,
) -> Vec<(usize, bool)> {
    if by.is_some_and(|install| lingering::prohibits_install(state, crate::dsl::Prohibition::BreakSubroutines, install)) {
        return Vec::new();
    }
    if breaker.is_some_and(|definition| definition.side == Side::Runner) && !continuous::runner_cards_may_break(state, registry, ice.install_id) {
        return Vec::new();
    }
    // "Cannot be broken" by anything: Inazuma's next encounter, Unorthodox
    // Predictions' chosen type.
    if !continuous::subroutines_may_be_broken(state, registry, ice.install_id) {
        return Vec::new();
    }
    // NEXT Activation Command: a card that is not an icebreaker — either
    // side's, since the Runner uses a bioroid's break too — breaks nothing.
    if breaker.is_some_and(|definition| !card_matches_filter(definition, &CardFilter::Icebreaker))
        && continuous::cannot(state, registry, crate::dsl::Prohibition::BreakWithNonIcebreakers)
    {
        return Vec::new();
    }
    if breaker.is_some_and(|definition| !continuous::may_break_using(state, registry, ice.install_id, definition)) {
        return Vec::new();
    }
    let mut left = continuous::breaks_left(state, registry, ice, breaker);
    let mut breakable = Vec::new();
    for subroutine in ice.subroutines.iter().filter(|s| s.status == SubroutineStatus::Pending && subroutine_breakable_by(s, breaker)) {
        let limited = left.is_some() && !subroutine.gained;
        if limited {
            match left.as_mut() {
                Some(0) => continue,
                Some(room) => *room -= 1,
                None => {}
            }
        }
        breakable.push((subroutine.id, limited));
    }
    breakable
}

/// Breaks the first `count` of `pending` (`breakable_now`), counting each
/// limited break for the rest of the encounter.
fn break_pending(
    state: &mut GameState,
    registry: &CardRegistry,
    pending: Vec<(usize, bool)>,
    count: &SubroutineBreakCount,
    by: Option<InstallId>,
) -> Result<Vec<GameEvent>, RulesError> {
    let mut pending = pending;
    let take = match count {
        SubroutineBreakCount::All => pending.len(),
        SubroutineBreakCount::Fixed(n) => (*n as usize).min(pending.len()),
        SubroutineBreakCount::ChosenNumber => 0,
        SubroutineBreakCount::AllButOne => pending.len().saturating_sub(1),
        SubroutineBreakCount::EndTheRun(n) => {
            let ice = state.active_run.as_ref().and_then(|run| run.ice.get(run.position));
            let ends_the_run = |idx: usize| ice.and_then(|ice| ice.subroutines.get(idx)).is_some_and(|subroutine| subroutine.definition.effect == Effect::EndTheRun);
            pending.retain(|(idx, _)| ends_the_run(*idx));
            (*n as usize).min(pending.len())
        }
        SubroutineBreakCount::Last => {
            let last = state.active_run.as_ref().and_then(|run| run.ice.get(run.position)).and_then(|ice| ice.subroutines.last()).map(|subroutine| subroutine.id);
            pending.retain(|(idx, _)| Some(*idx) == last);
            pending.len()
        }
    };
    let mut events = Vec::new();
    // Interrupt 0's: once for the use, before anything is broken.
    let icebreaker = by
        .and_then(|install| state.find_rig_install(install))
        .and_then(|card| registry.get(&card.card))
        .is_some_and(|definition| definition.side == Side::Runner && card_matches_filter(definition, &CardFilter::Icebreaker));
    if icebreaker && take > 0 {
        let cost_events = pay_additional_costs(state, registry, CostedStep::IcebreakerBreak)?;
        events.extend(cost_events.clone());
        events.extend(dispatch_cost_events(state, registry, &cost_events)?);
    }
    // Armored Servers' "as an additional cost to … break a subroutine",
    // paid for each before any is broken (CR 1.16: a cost is paid before
    // what it pays for becomes imminent): an ability that breaks several
    // stops at the first the Runner can no longer pay for, and one that
    // cannot pay for any is refused by the payment.
    let mut breaking = Vec::new();
    let mut costs = Vec::new();
    for (broken, (idx, limited)) in pending.into_iter().take(take).enumerate() {
        if broken > 0 && !additional_costs_affordable(state, registry, CostedStep::BreakSubroutine) {
            break;
        }
        let cost_events = pay_additional_costs(state, registry, CostedStep::BreakSubroutine)?;
        events.extend(cost_events.clone());
        costs.extend(cost_events);
        breaking.push((idx, limited));
    }
    // The break is imminent: Tyr's Hand may prevent some of it, and then
    // what is left is broken when the asking is over.
    match crate::rules::prevention::subroutines_broken(state, registry, &breaking, by)? {
        Some(asked) => events.extend(asked),
        None => events.extend(break_these(state, registry, &breaking, by)?),
    }
    events.extend(dispatch_cost_events(state, registry, &costs)?);
    Ok(events)
}

/// Breaks each of `subroutines` on the encountered ice, by `by`'s ability
/// or a click (`None`), counting a limited break as it is made, and
/// dispatches what is heard of each — the break once it is no longer
/// imminent (`prevention::subroutines_broken`), from an icebreaker's
/// ability and a click alike. A subroutine no longer pending (the ice
/// changed while the asking waited) is passed over.
pub(crate) fn break_these(
    state: &mut GameState,
    registry: &CardRegistry,
    subroutines: &[(usize, bool)],
    by: Option<InstallId>,
) -> Result<Vec<GameEvent>, RulesError> {
    let mut events = Vec::new();
    for &(idx, limited) in subroutines {
        let pending = state
            .active_run
            .as_ref()
            .filter(|run| run.phase == RunPhase::EncounterIce)
            .and_then(|run| run.ice.get(run.position))
            .and_then(|ice| ice.subroutines.get(idx))
            .is_some_and(|subroutine| subroutine.status == crate::rules::run::SubroutineStatus::Pending);
        if !pending {
            continue;
        }
        if limited && let Some(run) = state.active_run.as_mut() {
            run.this_encounter.limited_breaks += 1;
        }
        for event in run::break_subroutine(state, registry, idx, by)? {
            dispatcher::emit(state, registry, &mut events, event)?;
        }
    }
    Ok(events)
}

/// Whether the Runner can pay every additional cost in force on `step`
/// (`lingering::additional_costs`) — true with none.
pub(crate) fn additional_costs_affordable(state: &GameState, registry: &CardRegistry, step: CostedStep) -> bool {
    lingering::additional_costs(state, step)
        .iter()
        .all(|cost| cost_is_affordable(state, registry, Side::Runner, cost, Purpose::Other, &ResolutionContext::default()))
}

/// Pays every additional cost in force on `step`, as the step is taken,
/// and returns the cost's events for the payer to dispatch after the step
/// (`dispatch_cost_events`), as every payer does. A cost that takes cards
/// asks by replay, like any other (`payment::could_ask` admits it).
pub(crate) fn pay_additional_costs(state: &mut GameState, registry: &CardRegistry, step: CostedStep) -> Result<Vec<GameEvent>, RulesError> {
    let mut events = Vec::new();
    for cost in lingering::additional_costs(state, step) {
        events.extend(pay_cost(state, registry, Side::Runner, &cost, Purpose::Other, None)?);
    }
    Ok(events)
}

/// An `Amount` read off the table alone, with no card resolving it — what
/// a bot's evaluator asks of a card text it has not played yet (Flood the
/// Market's count of protected remotes). An amount that reads the
/// resolving card (its counters, its printed cost) or the resolution (a
/// chosen number, the credits just lost) is 0 here.
pub fn amount_on_table(amount: &Amount, state: &GameState, registry: &CardRegistry) -> u32 {
    resolve_amount(amount, &ResolutionContext::default(), state, registry)
}

/// The credits a `Discount` takes off an install cost — all of any cost
/// for `AllCosts`, and a negative number for a surcharge (Masterwork's
/// "paying 1[credit] more"). One reading for the offer
/// (`CardFilter::InstallableRunnerCardWithDiscount`) and the install, so
/// the two agree.
pub(crate) fn discount_credits(discount: &crate::dsl::Discount, ctx: &ResolutionContext<'_>, state: &GameState, registry: &CardRegistry) -> i32 {
    match discount {
        crate::dsl::Discount::Credits(credits) => i32::try_from(*credits).unwrap_or(i32::MAX),
        crate::dsl::Discount::AllCosts => i32::MAX,
        crate::dsl::Discount::Amount(amount) => i32::try_from(resolve_amount(amount, ctx, state, registry)).unwrap_or(i32::MAX),
        crate::dsl::Discount::Surcharge(credits) => -i32::try_from(*credits).unwrap_or(i32::MAX),
    }
}

pub(crate) fn resolve_amount(amount: &Amount, ctx: &ResolutionContext<'_>, state: &GameState, registry: &CardRegistry) -> u32 {
    match amount {
        Amount::ClicksRemaining => match state.phase {
            crate::rules::GamePhase::Action(side) => state.resources(side).clicks.0,
            _ => 0,
        },
        Amount::PrintedCost => ctx.acting_card.and_then(|card| registry.get(card)).map_or(0, |def| def.cost),
        Amount::PrintedAgendaPoints => ctx.acting_card.and_then(|card| registry.get(card)).and_then(|def| def.agenda_points).unwrap_or(0),
        Amount::PaidCardPrintedCost => ctx.paid_with.first().and_then(|card| registry.get(card)).map_or(0, |def| def.cost),
        Amount::TriggeringCardPrintedCost => match ctx.triggering_event {
            Some(GameEvent::CardTrashed { card, .. }) => registry.get(card).map_or(0, |def| def.cost),
            // Nasir Meidan's "the rez cost of that ice", on the encounter.
            Some(GameEvent::IceEncountered { card_id, .. }) => registry.get(card_id).map_or(0, |def| def.cost),
            // Social Engineering's and Councilman's "its rez cost", on the
            // rez (every rez is an `IceRezzed`, whatever the card is).
            Some(GameEvent::IceRezzed { card, .. }) => registry.get(card).map_or(0, |def| def.cost),
            _ => 0,
        },
        Amount::PassedIceSubroutinesResolved => match ctx.triggering_event {
            Some(GameEvent::IcePassed { subroutines_resolved, .. }) => *subroutines_resolved,
            _ => 0,
        },
        Amount::PassedIceStrength => match ctx.triggering_event {
            Some(GameEvent::IcePassed { server, position, .. }) => state
                .active_run
                .as_ref()
                .filter(|run| run.server == *server)
                .and_then(|run| run.ice.get(*position as usize))
                .map_or(0, |ice| crate::rules::continuous::ice_strength(state, registry, ice).max(0) as u32),
            _ => 0,
        },
        Amount::UnbrokenSubroutinesThatEncounter => match ctx.triggering_event {
            Some(GameEvent::EncounterEnded { unbroken, .. }) => *unbroken,
            _ => 0,
        },
        Amount::RevealedBid(side) => match ctx.triggering_event {
            Some(GameEvent::PsiBidsRevealed { corp, runner, .. }) => match side {
                Side::Corp => *corp,
                Side::Runner => *runner,
            },
            _ => 0,
        },
        Amount::TriggeringCardTrashCost => match ctx.triggering_event {
            Some(GameEvent::CardTrashedFromAccess { cost_paid, .. }) if *cost_paid > 0 => *cost_paid,
            Some(GameEvent::CardTrashedFromAccess { card, .. }) => registry.get(card).map_or(0, |def| {
                let printed = def.trash_cost.unwrap_or(0) as i32;
                (printed + crate::rules::continuous::trash_cost_delta(state, registry, def, None)).max(0) as u32
            }),
            _ => 0,
        },
        Amount::Times { amount, times } => resolve_amount(amount, ctx, state, registry).saturating_mul(*times),
        Amount::Every { amount, every } => resolve_amount(amount, ctx, state, registry).checked_div(*every).unwrap_or(0),
        Amount::AccessedCardAdvancementCounters => state
            .active_run
            .as_ref()
            .and_then(|run| run.access_state.as_ref())
            .and_then(|access| access.pending_install)
            .and_then(|install| state.find_corp_install(install))
            .map_or(0, |card| card.advancement_tokens),
        Amount::AccessedCardTrashCost => state
            .active_run
            .as_ref()
            .and_then(|run| run.access_state.as_ref())
            .and_then(|access| match &access.phase {
                crate::rules::run::AccessPhase::PendingChoice { trash_cost, .. } => *trash_cost,
                _ => None,
            })
            .unwrap_or(0),
        Amount::AccessedCardPrintedCost => state
            .active_run
            .as_ref()
            .and_then(|run| run.access_state.as_ref())
            .and_then(|access| access.phase.card())
            .and_then(|card| registry.get(card))
            .map_or(0, |def| def.cost),
        Amount::RemainingAfterSelection(total) => total.saturating_sub(ctx.selected_count),
        Amount::CardsSelected => ctx.selected_count,
        // Written in as the selection resolves (`pending_choice`).
        Amount::CardsSelectedPrintedCost | Amount::CardsSelectedTrashCost => 0,
        Amount::RunCreditsLeftLastRun => state.last_completed_run.as_ref().map_or(0, |run| run.run_credits_left),
        Amount::EncountersThisRun => state.run_in_progress().map_or(0, |run| run.encounters),
        Amount::IcePassedThisRun => state.run_in_progress().map_or(0, |run| run.ice_passed),
        Amount::IcePassedLastRun => state.last_completed_run.as_ref().map_or(0, |run| run.ice_passed),
        Amount::AccessLimit(server) => state.active_run.as_ref().map_or(0, |run| match server {
            ServerId::Hq => 1 + run.additional_hq_access,
            ServerId::RnD => 1 + run.additional_rd_access,
            ServerId::Archives | ServerId::Remote(_) => 0,
        }),
        Amount::Fixed(n) => *n,
        // A placeholder `Effect::with_chosen_number` writes over before a
        // `then` resolves; read anywhere else it is nothing.
        Amount::ChosenNumber | Amount::TraceMargin | Amount::TraceStrength => 0,
        Amount::ForfeitedAgendaPoints => match ctx.triggering_event {
            Some(GameEvent::AgendaForfeited { card, .. }) | Some(GameEvent::OperationPlayed { forfeited: Some(card), .. }) => {
                registry.get(card).and_then(|def| def.agenda_points).unwrap_or(0)
            }
            _ => 0,
        },
        Amount::ForfeitedAgendaAdvancementRequirement => match ctx.triggering_event {
            Some(GameEvent::AgendaForfeited { card, .. }) | Some(GameEvent::OperationPlayed { forfeited: Some(card), .. }) => {
                registry.get(card).and_then(|def| def.advancement_requirement).unwrap_or(0)
            }
            _ => 0,
        },
        Amount::TriggeringAgendaAdvancementRequirement => match ctx.triggering_event {
            Some(GameEvent::AgendaScored { card, .. } | GameEvent::AgendaStolen { card, .. }) => registry.get(card).and_then(|def| def.advancement_requirement).unwrap_or(0),
            _ => 0,
        },
        Amount::AgendaPointsScoredThisTurn => state.this_turn.agenda_points_scored(),
        Amount::AgendaPointsStolenLastTurn => state.last_turn.agenda_points_stolen(),
        Amount::CardsInstalledFromHqThisTurn => state.this_turn.installed_from_hq(),
        Amount::CardsInstalledInRemotesThisTurn => state.this_turn.installed_in_remotes(),
        Amount::PassesOfAllOfHqsIceThisTurn => state.this_turn.passed_all_of_hqs_ice(),
        Amount::ClickGainsInRunsThisTurn => state.this_turn.click_gains_in_runs(),
        Amount::DamageSufferedThisTurn => state.this_turn.damage_suffered(),
        Amount::CorpCardsAddedToArchivesThisTurn => state.this_turn.added_to_archives(),
        Amount::TimesThisActionThisTurn => match ctx.triggering_event {
            Some(GameEvent::ActionFinished { action, .. }) => state.this_turn.times_taken(*action),
            _ => 0,
        },
        Amount::TimesThisTurn(trigger) => state.this_turn.times(*trigger),
        Amount::InZone { zone, filter } => {
            let side = ctx.acting_card.and_then(|card| registry.get(card)).map_or(Side::Corp, |card| card.side);
            // "This server" as `Effect::ForEach` reads it, so a count of
            // the cards an effect is about to act on counts those.
            let filter = &filter.clone().with_this_server(acting_server(state, ctx));
            crate::rules::pending_choice::eligible_positions(state, registry, side, zone, filter, ctx.acting_install, ctx.acting_card).len() as u32
        }
        Amount::AgendasInScoreArea(side) => match side {
            Side::Corp => state.corp.scored_agendas.len() as u32,
            Side::Runner => state.runner.scored_agendas.len() as u32,
        },
        Amount::CopiesInScoreArea(side) => {
            let Some(card) = ctx.acting_card else { return 0 };
            let area = match side {
                Side::Corp => &state.corp.scored_agendas,
                Side::Runner => &state.runner.scored_agendas,
            };
            area.iter().filter(|scored| &scored.card == card).count() as u32
        }
        Amount::CountersOnOwnInstalls(kind) => {
            let side = ctx.acting_card.and_then(|card| registry.get(card)).map_or(Side::Runner, |card| card.side);
            let holds = |card: &CardId| registry.get(card).and_then(|definition| definition.counter_kind) == Some(*kind);
            match side {
                // Virus counters may sit beside a rig card's own kind.
                Side::Runner if *kind == crate::dsl::CounterKind::Virus => state.runner.rig.iter().map(|c| crate::rules::pending_choice::virus_on(c, registry)).sum(),
                Side::Runner => state.runner.rig.iter().filter(|c| holds(&c.card)).map(|c| c.counters).sum(),
                Side::Corp => state.corp.installed.iter().filter(|c| holds(&c.card)).map(|c| c.counters).sum(),
            }
        }
        Amount::TimesThisTurnWhen { trigger, when } => {
            let controller = ctx.acting_card.and_then(|card| registry.get(card)).map_or(Side::Runner, |card| card.side);
            state.this_turn.times_when(*trigger, when, controller)
        }
        Amount::TimesLastTurn(trigger) => state.last_turn.times(*trigger),
        Amount::TimesLastTurnWhen { trigger, when } => {
            let controller = ctx.acting_card.and_then(|card| registry.get(card)).map_or(Side::Runner, |card| card.side);
            state.last_turn.times_when(*trigger, when, controller)
        }
        Amount::HostedCounters => counters_on_acting(state, registry, ctx).unwrap_or(0),
        Amount::HostedVirusCounters => match acting_rig_position(state, ctx) {
            Some(position) => crate::rules::pending_choice::counters_on(state, registry, position, crate::dsl::CounterKind::Virus),
            None => counters_of(state, ctx).unwrap_or(0),
        },
        // Satellite Grid's "considered to have 1 additional advancement
        // token", on a piece of ice still on the table.
        Amount::HostedAdvancementTokens => advancement_tokens_of(state, ctx).unwrap_or(0) + considered_advancement_of(state, registry, ctx),
        // A host its own cost took off the table still counts what it set
        // aside (`RunnerState::set_aside_by_host`): Bookmark's "[trash]: Add
        // all hosted cards to your grip".
        Amount::HostedCards => match acting_rig_card(state, ctx) {
            Some(host) => {
                let installed = state.runner.rig.iter().filter(|card| card.hosted_on_rig_card == Some(host.install_id)).count();
                (host.hosted_cards.len() + installed) as u32
            }
            // A Corp card's hosted cards are installs on it (Worlds Plaza's
            // "up to 3 assets", `InstalledCard::host`) beside whatever
            // cards it hosts uninstalled.
            None => {
                let installed = state.corp.installed.iter().filter(|card| card.host.is_some() && card.host == ctx.acting_install).count() as u32;
                installed + crate::rules::pending_choice::hosted_cards_of(state, ctx.acting_install).map_or(0, |cards| cards.len() as u32)
            }
        },
        Amount::InstalledIcebreakerCount => installed_icebreaker_count(state, registry),
        Amount::FacedownCardsInArchives => state.corp.archives.iter().filter(|a| a.facedown).count() as u32,
        Amount::RevealedThisEncounterSharingAType => {
            let types: Vec<std::mem::Discriminant<crate::dsl::CardType>> = state
                .active_run
                .iter()
                .flat_map(|run| &run.this_encounter.revealed)
                .filter_map(|card| registry.get(card))
                .map(|def| std::mem::discriminant(&def.card_type))
                .collect();
            types.iter().map(|kind| types.iter().filter(|other| *other == kind).count()).max().unwrap_or(0) as u32
        }
        // By discriminant: ice is one card type (CR 2.15.2) whatever its
        // `IceType`, which is a subtype.
        Amount::CardTypesAmongFaceupInArchives => {
            // Not the operation counting them: it is in the play area until
            // it has resolved (CR 8.6.7a), though the engine files it early
            // — Armed Asset Protection would have counted its own type.
            let resolving = ctx.acting_card.and_then(|card| {
                crate::rules::pending_choice::resolving_operation_in(state, registry, Side::Corp, &crate::dsl::CardZoneRef::OwnArchives, card)
            });
            let mut types: Vec<std::mem::Discriminant<crate::dsl::CardType>> = Vec::new();
            let faceup = state.corp.archives.iter().enumerate().filter(|(position, archived)| !archived.facedown && Some(*position) != resolving);
            for def in faceup.filter_map(|(_, archived)| registry.get(&archived.card)) {
                let kind = std::mem::discriminant(&def.card_type);
                if !types.contains(&kind) {
                    types.push(kind);
                }
            }
            types.len() as u32
        }
        Amount::CreditsLostThisResolution => ctx.credits_lost,
        Amount::PreventedThisResolution => ctx.prevented,
        Amount::VirusCountersPurged => match ctx.triggering_event {
            Some(GameEvent::VirusCountersPurged { removed, .. }) => *removed,
            _ => ctx.virus_counters_purged,
        },
        // The greater of the two scores, in agenda points — Null Signal
        // Games' *Elevation* threat-level rule. Read off the score areas
        // through the registry, the same way `win::check_for_winner` does,
        // rather than a running counter that a forfeit would have to
        // decrement.
        Amount::RunnerTags => crate::rules::continuous::tags(state, registry),
        Amount::BadPublicity => crate::rules::continuous::bad_publicity(state, registry),
        Amount::CoreDamageTaken => state.runner.brain_damage as u32,
        Amount::RunsOnThisServerThisTurn => acting_corp_install(state, ctx).map_or(0, |installed| state.runner.servers_run_this_turn.iter().filter(|server| **server == installed.server).count() as u32),
        Amount::IceProtectingThisServer => acting_corp_install(state, ctx).map_or(0, |installed| {
            state.corp.installed.iter().filter(|other| other.server == installed.server && other.slot == InstallSlot::Ice).count() as u32
        }),
        Amount::RemotesWithRootCards { protected } => {
            let mut remotes: Vec<ServerId> = state
                .corp
                .installed
                .iter()
                .filter(|c| matches!(c.server, ServerId::Remote(_)) && c.slot == InstallSlot::Root)
                .map(|c| c.server)
                .collect();
            remotes.sort_by_key(|server| match server {
                ServerId::Remote(n) => *n,
                _ => 0,
            });
            remotes.dedup();
            remotes
                .into_iter()
                .filter(|server| !protected || state.corp.installed.iter().any(|c| c.server == *server && c.slot == InstallSlot::Ice))
                .count() as u32
        }
        Amount::IceProtecting(server) => {
            state.corp.installed.iter().filter(|c| c.server == *server && c.slot == InstallSlot::Ice).count() as u32
        }
        // "This server" is the counting card's, as a selection's is
        // (Cayambe Grid's "for each advanced piece of ice protecting this
        // server").
        Amount::CorpInstalls(filter) => {
            let filter = &filter.clone().with_this_server(acting_server(state, ctx));
            crate::rules::pending_choice::eligible_positions(state, registry, Side::Corp, &crate::dsl::CardZoneRef::OwnInstalled, filter, None, None).len() as u32
        }
        Amount::RunnerInstalls(filter) => {
            crate::rules::pending_choice::eligible_positions(state, registry, Side::Runner, &crate::dsl::CardZoneRef::OwnInstalled, filter, None, None).len() as u32
        }
        Amount::Link => crate::rules::continuous::link(state, registry),
        Amount::LinkBoostSpent => match ctx.triggering_event {
            Some(GameEvent::TraceRunnerBidSubmitted { runner_bid, .. }) => *runner_bid,
            _ => 0,
        },
        Amount::UnusedMemory => crate::rules::memory::available_memory(state, registry),
        Amount::Reduced { amount, by } => resolve_amount(amount, ctx, state, registry).saturating_sub(resolve_amount(by, ctx, state, registry)),
        Amount::Increased { amount, by } => resolve_amount(amount, ctx, state, registry).saturating_add(resolve_amount(by, ctx, state, registry)),
        Amount::OtherUnrezzedIce => state
            .corp
            .installed
            .iter()
            .filter(|c| c.slot == InstallSlot::Ice && !c.rezzed && Some(c.install_id) != ctx.acting_install)
            .count() as u32,
        Amount::InScoreAreaWithSubtype(subtype) => {
            let side = ctx.acting_card.and_then(|card| registry.get(card)).map_or(Side::Runner, |definition| definition.side);
            let scored = match side {
                Side::Corp => &state.corp.scored_agendas,
                Side::Runner => &state.runner.scored_agendas,
            };
            scored
                .iter()
                .filter(|entry| match entry.as_agenda {
                    Some(as_agenda) => as_agenda.subtype == Some(*subtype),
                    None => registry.get(&entry.card).is_some_and(|definition| definition.subtypes.contains(subtype)),
                })
                .count() as u32
        }
        Amount::InHeapWithSubtype(subtype) => {
            state.runner.heap.iter().filter(|card| registry.get(card).is_some_and(|def| def.subtypes.contains(subtype))).count() as u32
        }
        // "The greatest score of any player" (CR 1.17.1a), never below 0.
        Amount::PricedCopiesInCorpScoreArea => ctx
            .priced
            .and_then(|install| state.corp.installed.iter().find(|card| card.install_id == install))
            .map_or(0, |priced| state.corp.scored_agendas.iter().filter(|scored| scored.card == priced.card).count() as u32),
        Amount::PricedIceSubroutines => ctx.priced.map_or(0, |install| crate::rules::continuous::subroutine_count(state, registry, install)),
        Amount::EncounteredIceSubroutines => state
            .active_run
            .as_ref()
            .filter(|run| run.phase == crate::rules::run::RunPhase::EncounterIce)
            .and_then(|run| run.ice.get(run.position))
            .map_or(0, |ice| ice.subroutines.len() as u32),
        Amount::CardsAccessedLastRun => state.last_completed_run.as_ref().map_or(0, |run| run.cards_accessed),
        Amount::RnDCardsAccessedLastRun => state.last_completed_run.as_ref().map_or(0, |run| run.rnd_cards_accessed),
        Amount::ApproachedIceStrength => state
            .active_run
            .as_ref()
            .filter(|run| run.phase == crate::rules::run::RunPhase::ApproachIce)
            .and_then(|run| run.ice.get(run.position))
            .map_or(0, |ice| crate::rules::continuous::ice_strength(state, registry, ice).max(0) as u32),
        Amount::EncounteredIceStrength => state
            .active_run
            .as_ref()
            .filter(|run| run.phase == crate::rules::run::RunPhase::EncounterIce)
            .and_then(|run| run.ice.get(run.position))
            .map_or(0, |ice| crate::rules::continuous::ice_strength(state, registry, ice).max(0) as u32),
        Amount::ThreatLevel => {
            let score = |side| crate::rules::win::score(state, registry, side);
            score(Side::Corp).max(score(Side::Runner)).max(0) as u32
        }
        Amount::CardsInHand(Side::Corp) => state.corp.hq.len() as u32,
        Amount::CardsInHand(Side::Runner) => state.runner.grip.len() as u32,
        Amount::MaxHandSize(side) => crate::rules::turn::max_hand_size(state, *side, registry).max(0) as u32,
        Amount::Credits(Side::Corp) => state.corp.resources.credits.0,
        Amount::Credits(Side::Runner) => state.runner.resources.credits.0,
        Amount::HostIceStrength => acting_rig_card(state, ctx)
            .and_then(|card| card.hosted_on_ice)
            .and_then(|host| state.find_corp_install(host))
            .map_or(0, |host| crate::rules::continuous::installed_ice_strength(state, registry, &host.card, host.install_id).max(0) as u32),
        Amount::ThisCardStrength => ctx
            .acting_install
            .and_then(|install| state.find_rig_install(install))
            .map_or(0, |card| crate::rules::continuous::breaker_strength(state, registry, card).max(0) as u32),
        Amount::TimesThisTurnOnThisCopy(trigger) => match ctx.acting_install {
            Some(install) => match state.corp.installed.iter().find(|installed| installed.install_id == install) {
                Some(installed) => installed.this_turn.count(state.turn, *trigger),
                None => state.find_rig_install(install).map_or(0, |installed| installed.this_turn.count(state.turn, *trigger)),
            },
            None => 0,
        },
        Amount::AgendaPoints(side) => match side {
            Side::Corp => state.corp.resources.agenda_points.0.max(0) as u32,
            Side::Runner => state.runner.resources.agenda_points.0.max(0) as u32,
        },
        Amount::ActionsThisTurn => state.this_turn.actions_finished(),
        Amount::DifferentActionsThisTurn => state.this_turn.different_actions(),
        // An installed agenda is faceup when it is "rezzed" (CR 8.1.1: it
        // is neither, and the engine marks a faceup one so).
        Amount::InstalledFaceupAgendaPoints => state
            .corp
            .installed
            .iter()
            .filter(|card| card.rezzed)
            .filter_map(|card| registry.get(&card.card))
            .filter(|definition| definition.card_type == crate::dsl::CardType::Agenda)
            .map(|definition| definition.agenda_points.unwrap_or(0))
            .sum(),
        Amount::AboutToResolve => match ctx.triggering_event {
            Some(GameEvent::AboutToResolve { what }) => what.amount(),
            _ => 0,
        },
    }
}

/// Spends what `requirement` gates — a `OncePerTurn`, anywhere under an
/// `And` — once the thing it gated has actually been used: a trigger whose
/// effects resolved, a paid ability that resolved (`engine::
/// activate_ability`). Kept apart from `check_requirement`,
/// which only reads, because the same requirement is also asked where
/// nothing is used: a legal-action probe, a price shown, `would_fire`.
pub(crate) fn consume_requirement(
    state: &mut GameState,
    requirement: &EffectRequirement,
    side: Side,
    ctx: &ResolutionContext<'_>,
) {
    match requirement {
        EffectRequirement::IsTagged => {}
        EffectRequirement::OncePerTurn => {
            let used = match side {
                Side::Corp => &mut state.corp.once_per_turn_used,
                Side::Runner => &mut state.runner.once_per_turn_used,
            };
            used.insert(use_key(ctx));
        }
        EffectRequirement::OncePerRun => {
            if let Some(run) = state.active_run.as_mut() {
                run.once_per_run_used.insert(use_key(ctx));
            }
        }
        EffectRequirement::OncePerEncounter => {
            if let Some(run) = state.active_run.as_mut() {
                run.this_encounter.once_per_encounter_used.insert(use_key(ctx));
            }
        }
        EffectRequirement::And(a, b) => {
            consume_requirement(state, a, side, ctx);
            consume_requirement(state, b, side, ctx);
        }
        EffectRequirement::RunnerCreditsAtMost(_)
        | EffectRequirement::DuringYourTurn
        | EffectRequirement::IdentityFlipped
        | EffectRequirement::IdentityMatches(_)
        | EffectRequirement::TriggeringCardOfRunnersFaction
        | EffectRequirement::DuringYourActionPhase
        | EffectRequirement::RunnerSucceededOnThisServerLastTurn
        | EffectRequirement::IdentityCopy(_)
        | EffectRequirement::DuringRunOn(_)
        | EffectRequirement::Breaching(_)
        | EffectRequirement::RunInProgress
        | EffectRequirement::InRunnersScoreArea
        | EffectRequirement::CurrentlyAccessingNonAgenda
        | EffectRequirement::CurrentlyAccessingMatches(_)
        | EffectRequirement::CurrentlyAccessingInstalledCard { .. }
        | EffectRequirement::AgendaCameFromThisCardsServer
        | EffectRequirement::ProtectingRemote
        | EffectRequirement::Protecting(_)
        | EffectRequirement::ActingCardMatches(_)
        | EffectRequirement::ThisAgendaScoredThisTurn
        | EffectRequirement::Scorable
        | EffectRequirement::SubroutineResolvedThisRun
        | EffectRequirement::IceDerezzedThisRun
        | EffectRequirement::SubroutineBrokenThisRun
        | EffectRequirement::ClickLostToBreakThisRun
        | EffectRequirement::AfterAPlay
        | EffectRequirement::InTheWindowAfterDamage
        | EffectRequirement::InTheWindowAfterARun
        | EffectRequirement::SubroutineBrokenThisEncounter
        | EffectRequirement::LastRunUnsuccessful
        | EffectRequirement::LastRunSuccessful
        | EffectRequirement::BreachedLastRunsServer
        | EffectRequirement::MemoryFull
        | EffectRequirement::RunnerClicksAtLeast(_)
        | EffectRequirement::ZoneHasAtLeast { .. }
        | EffectRequirement::Not(_)
        | EffectRequirement::RezzedDuringRunAgainstThisServer
        | EffectRequirement::RunAgainstThisServer
        | EffectRequirement::LastDamageTrashedOddCostCard
        | EffectRequirement::LastDamageTrashed(_)
        | EffectRequirement::LastRunWasOn(_)
        | EffectRequirement::StoleAgendaDuringLastRun
        | EffectRequirement::ArchivesHasFacedownCard
        | EffectRequirement::CurrentActive
        | EffectRequirement::AccessingIn(_)
        | EffectRequirement::AccessedAnyCardDuringLastRun
        | EffectRequirement::ThisCardIsInstalled
        | EffectRequirement::HostsInstalled(_)
        | EffectRequirement::EncounteredIceHosts(_)
        | EffectRequirement::EncounteredIce(_)
        | EffectRequirement::ThisCardCountersAtMost(_)
        | EffectRequirement::OddAdvancementTokens
        | EffectRequirement::ThisCardCountersAtLeast(_)
        | EffectRequirement::EncounteringHostIce
        | EffectRequirement::EncounteringThisIce
        | EffectRequirement::EncounteringOutermostIce
        | EffectRequirement::EncounteringInnermostIce
        | EffectRequirement::FullyBrokeTheEncounteredIce
        | EffectRequirement::EncounteringChosenIce
        | EffectRequirement::EncounteringChosenIceIfAny
        | EffectRequirement::DuringRunOnChosenServer
        | EffectRequirement::EncounteringChosenIceType
        | EffectRequirement::ResolvingThisIcesSubroutines
        | EffectRequirement::DuringEncounter
        | EffectRequirement::Encountering(_)
        | EffectRequirement::CanInterfaceWith(_)
        | EffectRequirement::EncounteringIceProtectingMark
        | EffectRequirement::MarkIs(_)
        | EffectRequirement::ThisCardStartedTheRun
        | EffectRequirement::AboutToApproach(_)
        | EffectRequirement::DuringRun
        | EffectRequirement::WasFirstAdvancementThisCard
        | EffectRequirement::HadNoTags
        | EffectRequirement::BrokePrintedSubroutineWith(_)
        | EffectRequirement::PassedIceWas(_)
        | EffectRequirement::TookNothingInTheBreach
        | EffectRequirement::BrokeASubroutineThatEncounter
        | EffectRequirement::SubroutineBrokenThatEncounter
        | EffectRequirement::IceFullyBrokenThatEncounter
        | EffectRequirement::CorpCreditsAtLeast(_)
        | EffectRequirement::RunEventActive
        | EffectRequirement::InstalledWithoutSpendingCredits
        | EffectRequirement::AmountAtLeast(..)
        | EffectRequirement::MoreThan(..)
        | EffectRequirement::NoActionTakenThisTurn
        | EffectRequirement::PlayedFromArchives => {}
    }
}

/// Whether `effect` begins by starting a run: a run, or a sequence whose
/// first step does.
fn starts_a_run(effect: &Effect) -> bool {
    match effect {
        Effect::InitiateRun(_) => true,
        Effect::Sequence(steps) => steps.first().is_some_and(starts_a_run),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::state::CompletedRun;
    use crate::rules::state::InstallId;
    use crate::rules::test_support::fixture_install_id;
    use crate::dsl::{CardDefinition, CardId, CardType, DamageType, IceType, SubroutineDef, TriggeredEffect};
    use crate::rules::run::{EncounteredSubroutine, RunIce, RunPhase as RP, RunState, ServerId, SubroutineStatus};
    use crate::rules::state::{
        AgendaPoints, Clicks, CorpState, GamePhase, InstalledCard, InstalledRunnerCard,
        MemoryUnits, PlayerResources, RunnerState, ScoredAgenda,
    };

    #[test]
    fn a_virus_counter_from_any_card_pays_and_the_runner_is_asked_which() {
        let mut registry = CardRegistry::new();
        crate::cards::register_playable_cards(&mut registry);
        let mut state = GameState::default();
        let rig = |card: &str, install: u32, counters: u32| InstalledRunnerCard { card: CardId(card.to_string()), install_id: InstallId(install), counters, ..Default::default() };
        state.runner.rig = vec![rig("musaazi", 2001, 1), rig("medium", 2002, 2)];
        let cost = crate::dsl::Cost::VirusCounters(Amount::Fixed(1));
        let ctx = ResolutionContext::for_parked(Some(InstallId(2001)), None);
        assert!(cost_is_affordable(&state, &registry, Side::Runner, &cost, crate::rules::payment::Purpose::Other, &ctx));
        let asked = pay_cost(&mut state.clone(), &registry, Side::Runner, &cost, crate::rules::payment::Purpose::Other, None);
        assert!(matches!(asked, Err(RulesError::PaymentChoiceNeeded { .. })), "two cards hold them: {asked:?}");
        state.payment_answers = vec![1];
        pay_cost(&mut state, &registry, Side::Runner, &cost, crate::rules::payment::Purpose::Other, None).expect("from Medium");
        assert_eq!((state.runner.rig[0].counters, state.runner.rig[1].counters), (1, 1));
        let all = crate::dsl::Cost::VirusCounters(Amount::Fixed(2));
        pay_cost(&mut state, &registry, Side::Runner, &all, crate::rules::payment::Purpose::Other, None).expect("every counter left, unasked");
        assert_eq!((state.runner.rig[0].counters, state.runner.rig[1].counters), (0, 0));
    }

    fn installed_runner_card(id: &str, base_strength: i32) -> InstalledRunnerCard {
        InstalledRunnerCard {
            install_id: fixture_install_id(id),
            card: CardId(id.to_string()),
            base_strength,
            ..Default::default()
        }
    }

    /// A card added as an agenda with "You cannot forfeit this agenda."
    /// is no forfeit's to take; one without the sentence is.
    #[test]
    fn a_card_that_cannot_be_forfeited_is_not_counted_toward_a_forfeit() {
        let registry = CardRegistry::default();
        let as_agenda = |points, cannot_forfeit| {
            Some(crate::dsl::AsAgenda { points, cannot_forfeit, subtype: None, to_the_runner: false })
        };
        let mut state = game_state();
        state.corp.scored_agendas =
            vec![ScoredAgenda { install_id: InstallId(1), as_agenda: as_agenda(-1, true), ..ScoredAgenda::plain(CardId("word_on_the_street".to_string())) }];
        let ctx = ResolutionContext::for_card(None);
        let forfeit = Cost::Forfeit(1);
        assert!(!cost_is_affordable(&state, &registry, Side::Corp, &forfeit, Purpose::Other, &ctx));
        assert!(pay_cost_ctx(&mut state.clone(), &registry, Side::Corp, &forfeit, Purpose::Other, &ctx).is_err());
        state.corp.scored_agendas.push(ScoredAgenda { install_id: InstallId(2), as_agenda: as_agenda(2, false), ..ScoredAgenda::plain(CardId("myoshu".to_string())) });
        assert!(cost_is_affordable(&state, &registry, Side::Corp, &forfeit, Purpose::Other, &ctx));
        pay_cost_ctx(&mut state, &registry, Side::Corp, &forfeit, Purpose::Other, &ctx).expect("forfeit Myōshu");
        assert_eq!(state.corp.scored_agendas.len(), 1, "Word on the Street stays");
        assert_eq!(state.corp.removed_from_game, vec![CardId("myoshu".to_string())]);
    }

    fn game_state() -> GameState {
        GameState {
            corp: CorpState {
                resources: PlayerResources {
                    credits: Credits(5),
                    clicks: Clicks(3),
                    agenda_points: AgendaPoints(0),
                },
                ..Default::default()
            },
            runner: RunnerState {
                resources: PlayerResources {
                    credits: Credits(5),
                    clicks: Clicks(4),
                    agenda_points: AgendaPoints(0),
                },
                memory_units: MemoryUnits(0),
                ..Default::default()
            },
            phase: GamePhase::Action(Side::Runner),
            ..Default::default()
        }
    }

    #[test]
    fn gain_credits_targets_the_named_side() {
        let mut state = game_state();
        let events = evaluate_effect(&mut state, &Effect::GainCredits(Side::Corp, 3), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.resources.credits, Credits(8));
        assert_eq!(state.runner.resources.credits, Credits(5));
        assert_eq!(events, vec![GameEvent::CreditsGained { side: Side::Corp, amount: 3 }]);
    }

    #[test]
    fn deal_damage_delegates_to_apply_damage() {
        let mut state = game_state();
        state.runner.grip = vec![CardId("card_0".to_string()), CardId("card_1".to_string())];

        let events = evaluate_effect(&mut state, &Effect::DealDamage(DamageType::Net, 1), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.grip.len(), 1);
        assert_eq!(state.runner.heap.len(), 1);
        // Announced, then taken: damage about to be suffered is a moment a
        // card can hear, so it is always in the record.
        assert_eq!(events[0], GameEvent::AboutToResolve { what: WouldHappen::Damage { kind: DamageType::Net, amount: 1 } });
        assert!(matches!(events[1], GameEvent::DamageTaken { damage_type: DamageType::Net, amount: 1, responsible: None }), "no card dealt it, so nobody did");
    }

    #[test]
    fn draw_cards_stops_silently_on_an_empty_deck() {
        let mut state = game_state();
        state.runner.stack = vec![CardId("only_card".to_string())];

        let events = evaluate_effect(&mut state, &Effect::DrawCards(Side::Runner, 3), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.grip, vec![CardId("only_card".to_string())]);
        assert!(state.runner.stack.is_empty());
        // Announced as the three it would be (The Class Act's "the
        // number of cards you would draw"), drawn as the one there is.
        // Then which card, the drawer's record (`DrewCard`).
        assert_eq!(
            events,
            vec![
                GameEvent::AboutToResolve { what: WouldHappen::Draw { side: Side::Runner, amount: 3 } },
                GameEvent::CardDrawn { side: Side::Runner },
                GameEvent::DrewCard { side: Side::Runner, card: CardId("only_card".to_string()) },
                GameEvent::DrawFinished { side: Side::Runner, count: 1 },
            ]
        );
    }

    /// CR 1.19.1: "Trashing is the act of moving an object to its owner's
    /// discard pile." A Corp card Detente hosts goes to Archives when
    /// Detente is trashed; it went to the Runner's heap, where the Corp's
    /// Archives-reading cards could never find it.
    #[test]
    fn a_corp_card_hosted_on_detente_goes_to_archives_when_detente_is_trashed() {
        let card = |id: &str, side: Side, card_type: CardType| CardDefinition { id: CardId(id.to_string()), side, card_type, ..CardDefinition::default() };
        let registry = CardRegistry::from_cards(vec![
            card("detente", Side::Runner, CardType::Hardware),
            card("hedge_fund", Side::Corp, CardType::Operation),
        ]);
        let mut state = game_state();
        state.runner.rig = vec![crate::rules::state::InstalledRunnerCard {
            install_id: fixture_install_id("detente"),
            card: CardId("detente".to_string()),
            hosted_cards: vec![CardId("hedge_fund".to_string())],
            ..Default::default()
        }];
        let install = state.runner.rig[0].install_id;

        let events = trash_install(&mut state, &registry, Side::Runner, install, Some(Side::Corp)).unwrap();

        assert_eq!(state.runner.heap, vec![CardId("detente".to_string())], "only Detente is the Runner's");
        assert_eq!(state.corp.archives, vec![ArchivedCard::faceup(CardId("hedge_fund".to_string()))]);
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardTrashed { side: Side::Corp, card, .. } if *card == CardId("hedge_fund".to_string()))));
    }

    /// CR 1.7.2c: "The Runner wins if the Corp is required to draw a card
    /// from R&D but cannot because R&D is empty." Drawing what there is
    /// comes first, so a draw of two from one card takes the card and
    /// then loses.
    #[test]
    fn a_corp_required_to_draw_from_an_empty_r_and_d_loses() {
        let mut state = game_state();
        state.corp.r_and_d = vec![CardId("only_card".to_string())];

        let events = evaluate_effect(&mut state, &Effect::DrawCards(Side::Corp, 2), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.hq.last(), Some(&CardId("only_card".to_string())));
        assert_eq!(state.phase, GamePhase::GameOver(Side::Runner));
        // Announced first, as every draw is (Daily Business Show).
        let about_to = GameEvent::AboutToResolve { what: crate::rules::state::WouldHappen::Draw { side: Side::Corp, amount: 2 } };
        let drew = GameEvent::DrewCard { side: Side::Corp, card: CardId("only_card".to_string()) };
        assert_eq!(events, vec![about_to, GameEvent::CardDrawn { side: Side::Corp }, GameEvent::GameOver { winner: Side::Runner }, drew, GameEvent::DrawFinished { side: Side::Corp, count: 1 }]);
    }

    #[test]
    fn end_the_run_clears_active_run_and_emits_event() {
        let mut state = game_state();
        state.active_run = Some(RunState {
            phase: RP::ApproachIce,
            jack_out_permitted: true,
            ..Default::default()
        });

        let events = evaluate_effect(&mut state, &Effect::EndTheRun, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert!(state.active_run.is_none());
        assert_eq!(events, vec![GameEvent::RunEndedByEffect { server: ServerId::Hq }]);
    }

    /// Ending a run that is already over does nothing rather than
    /// erroring: this used to be `Err(NoActiveRun)`, which made *Biawak*'s
    /// second subroutine fail the whole action after its first had ended
    /// the run — and, when that action was a parked selection's
    /// confirmation, left a decision nothing could resolve (the view-path
    /// sweep's seed-19 stall).
    #[test]
    fn end_the_run_with_no_active_run_does_nothing() {
        let mut state = game_state();
        assert_eq!(evaluate_effect(&mut state, &Effect::EndTheRun, &mut ResolutionContext::for_card(None), &CardRegistry::new()), Ok(Vec::new()));
    }

    fn active_run_state() -> RunState {
        RunState {
            phase: RP::ApproachIce,
            jack_out_permitted: true,
            ..Default::default()
        }
    }

    #[test]
    fn add_additional_access_increments_the_matching_field() {
        let mut state = game_state();
        state.active_run = Some(active_run_state());

        let events =
            evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::Hq, count: 1 }, &mut ResolutionContext::for_card(None), &CardRegistry::new())
                .unwrap();
        assert_eq!(state.active_run.as_ref().unwrap().additional_hq_access, 1);
        assert_eq!(events, vec![GameEvent::AdditionalAccessGranted { server: ServerId::Hq, count: 1 }]);

        let events =
            evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::RnD, count: 2 }, &mut ResolutionContext::for_card(None), &CardRegistry::new())
                .unwrap();
        assert_eq!(state.active_run.as_ref().unwrap().additional_rd_access, 2);
        assert_eq!(events, vec![GameEvent::AdditionalAccessGranted { server: ServerId::RnD, count: 2 }]);
    }

    #[test]
    fn add_additional_access_stacks_additively() {
        let mut state = game_state();
        state.active_run = Some(active_run_state());

        evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::Hq, count: 1 }, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();
        evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::Hq, count: 1 }, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.active_run.as_ref().unwrap().additional_hq_access, 2);
    }

    #[test]
    fn add_additional_access_no_ops_for_archives_and_remote() {
        let mut state = game_state();
        state.active_run = Some(active_run_state());

        let archives = evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::Archives, count: 3 }, &mut ResolutionContext::for_card(None), &CardRegistry::new())
            .unwrap();
        let remote = evaluate_effect(
            &mut state,
            &Effect::AddAdditionalAccess { server: ServerId::Remote(0), count: 3 }, &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        let run = state.active_run.as_ref().unwrap();
        assert_eq!(run.additional_hq_access, 0);
        assert_eq!(run.additional_rd_access, 0);
        // A breach of either server accesses everything there already, so
        // the grant changes nothing — and records nothing. It used to emit
        // `AdditionalAccessGranted` for a no-op.
        assert!(archives.is_empty() && remote.is_empty(), "{archives:?} {remote:?}");
    }

    #[test]
    fn add_additional_access_without_an_active_run_errors() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(&mut state, &Effect::AddAdditionalAccess { server: ServerId::Hq, count: 1 }, &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::NoActiveRun)
        );
    }

    #[test]
    fn set_access_replacement_stores_the_pending_effect() {
        let mut state = game_state();
        state.active_run = Some(active_run_state());
        let replacement = Effect::GainCredits(Side::Runner, 8);

        let events = evaluate_effect(
            &mut state,
            &Effect::SetAccessReplacement { server: Some(ServerId::Hq), effect: Box::new(replacement.clone()), optional: false }, &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(
            state.active_run.as_ref().unwrap().access_replacement,
            Some((ServerId::Hq, replacement, false))
        );
        assert_eq!(events, vec![GameEvent::AccessReplacementSet { server: ServerId::Hq }]);
    }

    #[test]
    fn set_access_replacement_without_an_active_run_errors() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::SetAccessReplacement { optional: false,
                    server: Some(ServerId::Hq),
                    effect: Box::new(Effect::GainCredits(Side::Runner, 8)),
                }, &mut ResolutionContext::for_card(None),
                &CardRegistry::new()),
            Err(RulesError::NoActiveRun)
        );
    }

    #[test]
    fn give_tags_always_targets_the_runner() {
        let mut state = game_state();
        let events = evaluate_effect(&mut state, &Effect::GiveTags(Amount::Fixed(2)), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.tags, 2);
        assert_eq!(events, vec![GameEvent::TagsGiven { side: Side::Runner, amount: 2, had: 0 }]);
    }

    #[test]
    fn remove_tags_saturates_at_zero() {
        let mut state = game_state();
        state.runner.tags = 1;
        let events = evaluate_effect(&mut state, &Effect::RemoveTags(Amount::Fixed(5)), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.tags, 0);
        // The event reports the tag that actually came off, not the five
        // asked for — Synapse Global: Faster than Thought reacts to a
        // removal, and must not react to a request that removed nothing.
        assert_eq!(events, vec![GameEvent::TagsRemoved { side: Side::Runner, amount: 1, by: Side::Corp }]);
    }

    #[test]
    fn give_bad_publicity_increases_the_counter() {
        let mut state = game_state();
        let events = evaluate_effect(&mut state, &Effect::GiveBadPublicity(Amount::Fixed(2)), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.bad_publicity, 2);
        // Announced as about to be taken first (Broadcast Square hears that),
        // then taken.
        assert_eq!(events, vec![GameEvent::AboutToResolve { what: crate::rules::WouldHappen::BadPublicity { amount: 2 } }, GameEvent::BadPublicityGiven { amount: 2 }]);
    }

    #[test]
    fn remove_bad_publicity_saturates_at_zero() {
        let mut state = game_state();
        state.corp.bad_publicity = 1;
        let events = evaluate_effect(&mut state, &Effect::RemoveBadPublicity(Amount::Fixed(5)), &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.bad_publicity, 0);
        assert_eq!(events, vec![GameEvent::BadPublicityRemoved { amount: 5 }]);
    }

    #[test]
    fn is_tagged_requirement_fails_with_zero_tags_and_succeeds_with_a_tag() {
        let mut state = game_state();
        assert_eq!(
            check_requirement(&state, &EffectRequirement::IsTagged, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RunnerNotTagged)
        );

        state.runner.tags = 1;
        assert_eq!(check_requirement(&state, &EffectRequirement::IsTagged, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));
    }

    #[test]
    fn once_per_turn_requirement_fires_once_then_is_silently_skipped_on_a_second_attempt() {
        let mut state = game_state();
        let requirement = EffectRequirement::OncePerTurn;

        assert_eq!(check_requirement(&state, &requirement, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));
        consume_requirement(&mut state, &requirement, Side::Runner, &ResolutionContext::default());

        assert_eq!(
            check_requirement(&state, &requirement, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );
        // The Corp's own set is untouched — OncePerTurn is per-side.
        assert_eq!(check_requirement(&state, &requirement, Side::Corp, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));
    }

    #[test]
    fn once_per_turn_requirement_resets_at_the_next_turn_start() {
        let mut state = game_state();
        state.phase = GamePhase::Action(Side::Runner);
        let requirement = EffectRequirement::OncePerTurn;
        state.runner.once_per_turn_used.insert(OncePerTurnKey { card: None, install: None, ability: None });
        assert_eq!(check_requirement(&state, &requirement, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Err(RulesError::RequirementNotMet));

        crate::rules::turn::enter_start_of_turn(&mut state, &CardRegistry::new(), &mut Vec::new(), Side::Runner).unwrap();

        assert_eq!(check_requirement(&state, &requirement, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));
    }

    #[test]
    fn zone_has_at_least_requirement_counts_the_acting_sides_zone() {
        let mut state = game_state();
        state.corp.hq = vec![CardId("a".to_string())];
        let requirement = EffectRequirement::ZoneHasAtLeast { zone: crate::dsl::CardZoneRef::OwnHq, count: 2, filter: None };
        assert_eq!(
            check_requirement(&state, &requirement, Side::Corp, &ResolutionContext::default(), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );
        state.corp.hq.push(CardId("b".to_string()));
        assert_eq!(check_requirement(&state, &requirement, Side::Corp, &ResolutionContext::default(), &CardRegistry::new()), Ok(()));
    }

    #[test]
    fn runner_credits_at_most_requirement() {
        let mut state = game_state();
        state.runner.resources.credits = Credits(7);
        assert_eq!(
            check_requirement(&state, &EffectRequirement::RunnerCreditsAtMost(6), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );

        state.runner.resources.credits = Credits(6);
        assert_eq!(check_requirement(&state, &EffectRequirement::RunnerCreditsAtMost(6), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));
    }

    #[test]
    fn not_requirement_inverts_the_inner_result() {
        let state = game_state();
        assert_eq!(
            check_requirement(&state, &EffectRequirement::Not(Box::new(EffectRequirement::IsTagged)), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Ok(())
        );

        let mut tagged = game_state();
        tagged.runner.tags = 1;
        assert_eq!(
            check_requirement(&tagged, &EffectRequirement::Not(Box::new(EffectRequirement::IsTagged)), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );
    }

    fn test_ice(card_id: &str, subroutine_count: usize, rezzed: bool) -> RunIce {
        test_ice_of_type(card_id, subroutine_count, rezzed, IceType::Barrier)
    }

    fn test_ice_of_type(
        card_id: &str,
        subroutine_count: usize,
        rezzed: bool,
        ice_type: IceType,
    ) -> RunIce {
        RunIce {
            install_id: crate::rules::InstallId::PLACEHOLDER,
            card_id: CardId(card_id.to_string()),
            ice_type,
            subroutines: (0..subroutine_count)
                .map(|id| EncounteredSubroutine {
                    id,
                    definition: SubroutineDef {
                        text: format!("Subroutine {id}"),
                        effect: Effect::EndTheRun,
                        only_breakable_by: None,
                    },
                    status: SubroutineStatus::Pending,
                    gained: false,
                })
                .collect(),
            rezzed,
        }
    }

    #[test]
    fn resolve_unbroken_subroutines_resolves_each_pending_subroutine_in_order() {
        let mut state = game_state();
        let mut ice = test_ice("ice_wall", 2, true);
        ice.subroutines[0].definition.effect = Effect::GiveTags(Amount::Fixed(2));
        ice.subroutines[1].definition.effect = Effect::GainCredits(Side::Corp, 3);
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![ice],
            jack_out_permitted: true,
            ..Default::default()
        });

        let events = resolve_unbroken_subroutines(&mut state, &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.tags, 2);
        assert_eq!(state.corp.resources.credits, Credits(8));

        let run = state.active_run.unwrap();
        assert_eq!(run.ice[0].subroutines[0].status, SubroutineStatus::Resolved);
        assert_eq!(run.ice[0].subroutines[1].status, SubroutineStatus::Resolved);

        assert_eq!(
            events,
            vec![
                GameEvent::SubroutineFired {
                    card_id: CardId("ice_wall".to_string()),
                    index: 0,
                    effect: Effect::GiveTags(Amount::Fixed(2)),
                },
                GameEvent::TagsGiven { side: Side::Runner, amount: 2, had: 0 },
                GameEvent::SubroutineFired {
                    card_id: CardId("ice_wall".to_string()),
                    index: 1,
                    effect: Effect::GainCredits(Side::Corp, 3),
                },
                GameEvent::CreditsGained { side: Side::Corp, amount: 3 },
                GameEvent::AbilityGainedCredits { side: Side::Corp, card: CardId("ice_wall".to_string()) },
            ]
        );
    }

    #[test]
    fn resolve_unbroken_subroutines_stops_at_end_the_run() {
        let mut state = game_state();
        let mut ice = test_ice("ice_wall", 2, true);
        ice.subroutines[0].definition.effect = Effect::EndTheRun;
        ice.subroutines[1].definition.effect = Effect::GiveTags(Amount::Fixed(5));
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![ice],
            jack_out_permitted: true,
            ..Default::default()
        });

        let events = resolve_unbroken_subroutines(&mut state, &CardRegistry::new()).unwrap();

        assert!(state.active_run.is_none());
        assert_eq!(state.runner.tags, 0);
        assert_eq!(
            events,
            vec![
                GameEvent::SubroutineFired {
                    card_id: CardId("ice_wall".to_string()),
                    index: 0,
                    effect: Effect::EndTheRun,
                },
                GameEvent::EncounterEnded { card_id: CardId("ice_wall".to_string()), install: crate::rules::state::InstallId(0), broken_with: Vec::new(), fully_broken: false, unbroken: 2, broken: 0 },
                GameEvent::RunEndedByEffect { server: ServerId::Hq },
            ]
        );
    }

    #[test]
    fn resolve_unbroken_subroutines_skips_already_handled_subroutines() {
        let mut state = game_state();
        let mut ice = test_ice("ice_wall", 2, true);
        ice.subroutines[0].status = SubroutineStatus::Broken;
        ice.subroutines[1].definition.effect = Effect::GiveTags(Amount::Fixed(1));
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![ice],
            jack_out_permitted: true,
            ..Default::default()
        });

        let events = resolve_unbroken_subroutines(&mut state, &CardRegistry::new()).unwrap();

        assert_eq!(events.len(), 2);
        let run = state.active_run.unwrap();
        assert_eq!(run.ice[0].subroutines[0].status, SubroutineStatus::Broken);
        assert_eq!(run.ice[0].subroutines[1].status, SubroutineStatus::Resolved);
    }

    #[test]
    fn modify_strength_lasts_the_encounter_and_emits_event() {
        let mut state = game_state();
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            jack_out_permitted: true,
            ..Default::default()
        });

        let mut registry = CardRegistry::new();
        registry.insert(crate::rules::test_support::ice_printing("ice_wall", 3));

        let events = evaluate_effect(&mut state, &Effect::ModifyStrength { delta: 2, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter }, &mut ResolutionContext::for_card(None), &registry).unwrap();

        let ice = state.active_run.as_ref().unwrap().ice[0].clone();
        assert_eq!(continuous::ice_strength(&state, &registry, &ice), 5);
        state.active_run.as_mut().unwrap().phase = RP::ApproachIce;
        assert_eq!(continuous::ice_strength(&state, &registry, &ice), 3, "\"for the remainder of this encounter\"");
        assert_eq!(
            events,
            vec![GameEvent::IceStrengthModified {
                card_id: CardId("ice_wall".to_string()),
                new_strength: 5,
                delta: 2,
            }]
        );
    }

    #[test]
    fn modify_strength_outside_encounter_ice_errors() {
        let mut state = game_state();
        state.active_run =
            Some(RunState {
                phase: RP::ApproachIce,
                jack_out_permitted: true,
                ..Default::default()
            });

        assert_eq!(
            evaluate_effect(&mut state, &Effect::ModifyStrength { delta: 2, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter }, &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::NotInEncounter)
        );
    }

    #[test]
    fn modify_strength_with_no_active_run_errors() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(&mut state, &Effect::ModifyStrength { delta: 2, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter }, &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::NoActiveRun)
        );
    }

    #[test]
    fn trash_card_this_card_without_acting_card_is_rejected_not_panicked() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(&mut state, &Effect::TrashCard(CardTarget::ThisCard), &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::MissingActingCardContext)
        );
    }

    #[test]
    fn trash_card_this_card_with_acting_card_moves_it_to_the_heap() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("gordian_blade", 2)];
        let acting = CardId("gordian_blade".to_string());

        let events =
            evaluate_effect(&mut state, &Effect::TrashCard(CardTarget::ThisCard), &mut ResolutionContext::for_card(Some(&acting)), &CardRegistry::new()).unwrap();

        assert!(state.runner.rig.is_empty());
        assert_eq!(state.runner.heap, vec![acting.clone()]);
        assert_eq!(events, vec![GameEvent::CardTrashed { side: Side::Runner, card: acting, from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None }]);
    }

    #[test]
    fn trash_card_corp_installed_moves_card_to_archives() {
        let mut state = game_state();
        state.corp.installed.push(InstalledCard {
            install_id: InstallId(1082),
            card: CardId("pad_campaign".to_string()),
            server: ServerId::Remote(0),
            rezzed: true,
            ..Default::default()
        });

        let events = evaluate_effect(
            &mut state,
            &Effect::TrashCard(CardTarget::CorpInstalled {
                card: CardId("pad_campaign".to_string()),
                server: ServerId::Remote(0),
            }), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert!(state.corp.installed.is_empty());
        // The install was rezzed, so the Runner had already seen it.
        assert_eq!(state.corp.archives, vec![ArchivedCard::faceup(CardId("pad_campaign".to_string()))]);
        assert_eq!(
            events,
            vec![GameEvent::CardTrashed { side: Side::Corp, card: CardId("pad_campaign".to_string()), from: crate::dsl::TrashedFrom::Installed, by: None, install: Some(crate::rules::TrashedInstall { server: ServerId::Remote(0), rezzed: true, installing: false }), damage: None }]
        );
    }

    #[test]
    fn trash_card_runner_rig_not_found_errors() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(&mut state, &Effect::TrashCard(CardTarget::RunnerRig(CardId("gordian_blade".to_string()))), &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::CardNotInRig { side: Side::Runner, card: CardId("gordian_blade".to_string()) })
        );
    }

    #[test]
    fn trash_card_runner_rig_moves_card_to_heap() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("gordian_blade", 2)];

        let events = evaluate_effect(
            &mut state,
            &Effect::TrashCard(CardTarget::RunnerRig(CardId("gordian_blade".to_string()))), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert!(state.runner.rig.is_empty());
        assert_eq!(state.runner.heap, vec![CardId("gordian_blade".to_string())]);
        assert_eq!(
            events,
            vec![GameEvent::CardTrashed { side: Side::Runner, card: CardId("gordian_blade".to_string()), from: crate::dsl::TrashedFrom::Installed, by: None, install: None, damage: None }]
        );
    }

    #[test]
    fn trash_card_top_of_stack_mills_from_the_correct_zone() {
        let mut state = game_state();
        state.corp.r_and_d = vec![CardId("ice_wall".to_string()), CardId("hedge_fund".to_string())];

        let events = evaluate_effect(
            &mut state,
            &Effect::TrashCard(CardTarget::TopOfStack { side: Side::Corp, zone: StackZone::RAndD }), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(state.corp.r_and_d, vec![CardId("ice_wall".to_string())]);
        // Milled off R&D — the Runner never saw it.
        assert_eq!(state.corp.archives, vec![ArchivedCard::facedown(CardId("hedge_fund".to_string()))]);
        assert_eq!(
            events,
            vec![GameEvent::CardTrashed { side: Side::Corp, card: CardId("hedge_fund".to_string()), from: crate::dsl::TrashedFrom::Deck, by: None, install: None, damage: None }]
        );
    }

    #[test]
    fn trash_card_top_of_stack_mismatched_zone_errors() {
        let mut state = game_state();
        state.corp.r_and_d = vec![CardId("hedge_fund".to_string())];

        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::TrashCard(CardTarget::TopOfStack { side: Side::Corp, zone: StackZone::Stack }), &mut ResolutionContext::for_card(None),
                &CardRegistry::new()),
            Err(RulesError::EmptyZone { side: Side::Corp, zone: StackZone::Stack })
        );
    }

    #[test]
    fn trash_card_top_of_stack_runner_mills_from_the_stack() {
        let mut state = game_state();
        state.runner.stack = vec![CardId("clone_chip".to_string()), CardId("sure_gamble".to_string())];

        let events = evaluate_effect(
            &mut state,
            &Effect::TrashCard(CardTarget::TopOfStack { side: Side::Runner, zone: StackZone::Stack }), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(state.runner.stack, vec![CardId("clone_chip".to_string())]);
        assert_eq!(state.runner.heap, vec![CardId("sure_gamble".to_string())]);
        assert_eq!(
            events,
            vec![
                GameEvent::CardTrashed { side: Side::Runner, card: CardId("sure_gamble".to_string()), from: crate::dsl::TrashedFrom::Deck, by: None, install: None, damage: None },
                // And the batch out of the stack (Buffer Drive's moment).
                GameEvent::CardsTrashedFromGripOrStack { cards: vec![CardId("sure_gamble".to_string())], by: None },
            ]
        );
    }

    #[test]
    fn trash_card_top_of_stack_with_empty_deck_trashes_nothing() {
        let mut state = game_state();
        // corp.r_and_d is empty by default in game_state() — a valid
        // side/zone combo, unlike the mismatched-combo case above, so
        // there is nothing to trash rather than something wrong.
        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::TrashCard(CardTarget::TopOfStack { side: Side::Corp, zone: StackZone::RAndD }), &mut ResolutionContext::for_card(None),
                &CardRegistry::new()),
            Ok(Vec::new())
        );
        assert!(state.corp.archives.is_empty());
    }

    #[test]
    fn pay_credits_deducts_and_errors_when_insufficient() {
        let mut state = game_state();
        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Corp, &Cost::Credits(3), Purpose::Other, None).unwrap();

        assert_eq!(state.corp.resources.credits, Credits(2));
        assert_eq!(events, vec![GameEvent::CreditsSpent { side: Side::Corp, amount: 3 }]);

        assert_eq!(
            pay_cost(&mut state, &CardRegistry::new(), Side::Corp, &Cost::Credits(10), Purpose::Other, None),
            Err(RulesError::NotEnoughCredits { side: Side::Corp, available: 2, requested: 10 })
        );
    }

    fn run_with_bad_publicity_credits(amount: u32) -> RunState {
        RunState {
            bad_publicity_credits: amount,
            phase: RP::ApproachIce,
            jack_out_permitted: true,
            ..Default::default()
        }
    }

    #[test]
    fn pay_credits_draws_from_bad_publicity_pool_before_the_wallet_during_a_run() {
        let mut state = game_state();
        state.active_run = Some(run_with_bad_publicity_credits(3));

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::Credits(5), Purpose::Other, None).unwrap();

        assert_eq!(state.active_run.as_ref().unwrap().bad_publicity_credits, 0);
        assert_eq!(state.runner.resources.credits, Credits(3)); // 5 wallet - (5 - 3 from BP)
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpentFromOutsidePool { side: Side::Runner, amount: 3, run_against: Some(state.active_run.as_ref().unwrap().server), from_installed: 0, first_host: None },
                GameEvent::BadPublicityCreditsSpent { amount: 3 },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 5 },
            ]
        );
    }

    #[test]
    fn pay_credits_with_no_active_run_ignores_bad_publicity_pool() {
        // Regression guard: behavior/events must be byte-identical to the
        // pre-Bad-Publicity path when there's no run to draw from.
        let mut state = game_state();
        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::Credits(2), Purpose::Other, None).unwrap();

        assert_eq!(state.runner.resources.credits, Credits(3));
        assert_eq!(events, vec![GameEvent::CreditsSpent { side: Side::Runner, amount: 2 }]);
    }

    #[test]
    fn pay_credits_with_zero_bad_publicity_credits_behaves_like_wallet_only() {
        let mut state = game_state();
        state.active_run = Some(run_with_bad_publicity_credits(0));

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::Credits(2), Purpose::Other, None).unwrap();

        assert_eq!(state.runner.resources.credits, Credits(3));
        assert_eq!(events, vec![GameEvent::CreditsSpent { side: Side::Runner, amount: 2 }]);
    }

    #[test]
    fn pay_credits_insufficient_across_both_pools_reports_combined_available_and_leaves_state_untouched() {
        let mut state = game_state();
        state.runner.resources.credits = Credits(1);
        state.active_run = Some(run_with_bad_publicity_credits(1));

        let result = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::Credits(5), Purpose::Other, None);

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Runner, available: 2, requested: 5 })
        );
        assert_eq!(state.runner.resources.credits, Credits(1));
        assert_eq!(state.active_run.as_ref().unwrap().bad_publicity_credits, 1);
    }

    #[test]
    fn pay_credits_corp_side_is_unaffected_by_runner_bad_publicity_pool() {
        let mut state = game_state();
        state.active_run = Some(run_with_bad_publicity_credits(10));

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Corp, &Cost::Credits(3), Purpose::Other, None).unwrap();

        assert_eq!(state.corp.resources.credits, Credits(2));
        assert_eq!(state.active_run.as_ref().unwrap().bad_publicity_credits, 10);
        assert_eq!(events, vec![GameEvent::CreditsSpent { side: Side::Corp, amount: 3 }]);
    }

    #[test]
    fn pay_clicks_spends_the_requested_amount() {
        let mut state = game_state();
        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::Clicks(2), Purpose::Other, None).unwrap();

        assert_eq!(state.runner.resources.clicks, Clicks(2));
        assert_eq!(events, vec![GameEvent::ClickSpent { side: Side::Runner }, GameEvent::ClickSpent { side: Side::Runner }]);
    }

    #[test]
    fn pay_clear_tags_zeroes_the_counter() {
        let mut state = game_state();
        state.runner.tags = 3;

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::ClearTags, Purpose::Other, None).unwrap();

        assert_eq!(state.runner.tags, 0);
        assert_eq!(events, vec![GameEvent::TagsCleared { side: Side::Runner, by: Side::Runner }]);
    }

    #[test]
    fn pay_trash_self_without_acting_card_is_rejected_not_panicked() {
        let mut state = game_state();
        assert_eq!(
            pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::TrashSelf, Purpose::Other, None),
            Err(RulesError::MissingActingCardContext)
        );
    }

    #[test]
    fn pay_trash_self_with_acting_card_trashes_it_to_the_heap() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("self_modifying_code", 0)];
        let acting = CardId("self_modifying_code".to_string());

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::TrashSelf, Purpose::Other, Some(&acting)).unwrap();

        assert!(state.runner.rig.is_empty());
        assert_eq!(state.runner.heap, vec![acting.clone()]);
        assert_eq!(events, vec![GameEvent::CardTrashed { side: Side::Runner, card: acting, from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Runner), install: None, damage: None }]);
    }

    /// A minimal `CardDefinition` carrying exactly the given `triggers` — everything
    /// else is irrelevant to `process_card_triggers` tests.
    fn card_with_triggers(id: &str, triggers: Vec<TriggeredEffect>) -> CardDefinition {
        CardDefinition {
            id: CardId(id.to_string()),
            title: id.to_string(),
            side: Side::Corp,
            card_type: CardType::Asset,
            triggers,
            is_playable: true,
            ..Default::default()
        }
    }

    #[test]
    fn process_card_triggers_fires_all_effects_of_a_matching_trigger_in_order() {
        let mut state = game_state();
        let registry = CardRegistry::from_cards(vec![card_with_triggers(
            "snare",
            vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnAccessed,
                effects: vec![Effect::GiveTags(Amount::Fixed(1)), Effect::GainCredits(Side::Corp, 2)],
                requirement: None,
            }],
        )]);

        let events = process_card_triggers(
            &mut state,
            &registry,
            &CardId("snare".to_string()),
            Trigger::OnAccessed,
            None,
        )
        .unwrap();

        assert_eq!(state.runner.tags, 1);
        assert_eq!(state.corp.resources.credits, Credits(7));
        assert_eq!(
            events,
            vec![
                GameEvent::TagsGiven { side: Side::Runner, amount: 1, had: 0 },
                GameEvent::CreditsGained { side: Side::Corp, amount: 2 },
                GameEvent::AbilityGainedCredits { side: Side::Corp, card: CardId("snare".to_string()) },
            ]
        );
    }

    /// One queued trigger stands for every `TriggeredEffect` of its card
    /// that names the trigger, so the filter the scan applied is asked
    /// again per effect — a card printed "on HQ, … / on R&D, …" resolves
    /// only the half the run was about.
    #[test]
    fn a_cards_filtered_triggers_fire_only_for_the_occurrence_each_means() {
        let on = |server: ServerId, credits: u32| TriggeredEffect {
            subject: Some(crate::dsl::Subject::Any),
            when: Some(crate::dsl::EventFilter::Server(vec![server])),
            acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
            text: None,
            trigger: Trigger::OnSuccessfulRun,
            effects: vec![Effect::GainCredits(Side::Runner, credits)],
            requirement: None,
        };
        let registry = CardRegistry::from_cards(vec![card_with_triggers("two_doors", vec![on(ServerId::Hq, 1), on(ServerId::RnD, 3)])]);
        let card = CardId("two_doors".to_string());

        let mut state = game_state();
        let succeeded = GameEvent::RunSucceeded { server: ServerId::RnD };
        let events = process_card_triggers(&mut state, &registry, &card, Trigger::OnSuccessfulRun, Some(&succeeded)).unwrap();
        assert!(events.contains(&GameEvent::CreditsGained { side: Side::Runner, amount: 3 }), "{events:?}");
        assert!(!events.contains(&GameEvent::CreditsGained { side: Side::Runner, amount: 1 }), "{events:?}");

        // A filter with no event to read admits nothing, rather than
        // everything.
        assert!(process_card_triggers(&mut state, &registry, &card, Trigger::OnSuccessfulRun, None).unwrap().is_empty());
    }

    #[test]
    fn process_card_triggers_ignores_non_matching_triggers() {
        let mut state = game_state();
        let registry = CardRegistry::from_cards(vec![card_with_triggers(
            "hedge_fund",
            vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnPlay,
                effects: vec![Effect::GainCredits(Side::Corp, 9)],
                requirement: None,
            }],
        )]);

        let events = process_card_triggers(
            &mut state,
            &registry,
            &CardId("hedge_fund".to_string()),
            Trigger::OnAccessed,
            None,
        )
        .unwrap();

        assert!(events.is_empty());
        assert_eq!(state.corp.resources.credits, Credits(5));
    }

    #[test]
    fn process_card_triggers_with_unregistered_card_yields_no_events() {
        let mut state = game_state();
        let registry = CardRegistry::new();

        let events = process_card_triggers(
            &mut state,
            &registry,
            &CardId("unregistered".to_string()),
            Trigger::OnAccessed,
            None,
        )
        .unwrap();

        assert!(events.is_empty());
    }

    #[test]
    fn add_counters_on_a_runner_rig_card_increments_its_counters() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("gorman_drip", 0)];
        let acting = CardId("gorman_drip".to_string());

        let events = evaluate_effect(&mut state, &Effect::AddCounters(crate::dsl::Amount::Fixed(2)), &mut ResolutionContext::for_card(Some(&acting)), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.rig[0].counters, 2);
        assert_eq!(events, vec![GameEvent::CountersAdded { card: acting, amount: 2 }]);
    }

    #[test]
    fn remove_counters_on_a_runner_rig_card_decrements_and_saturates_at_zero() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("gorman_drip", 0)];
        state.runner.rig[0].counters = 1;
        let acting = CardId("gorman_drip".to_string());

        let events = evaluate_effect(&mut state, &Effect::RemoveCounters(Amount::Fixed(3)), &mut ResolutionContext::for_card(Some(&acting)), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.rig[0].counters, 0);
        assert_eq!(events, vec![GameEvent::CountersRemoved { card: acting, amount: 3 }]);
    }

    #[test]
    fn add_counters_on_a_corp_installed_card_increments_its_counters() {
        let mut state = game_state();
        state.corp.installed = vec![InstalledCard {
            install_id: InstallId(1083),
            card: CardId("some_asset".to_string()),
            server: ServerId::Remote(0),
            rezzed: true,
            ..Default::default()
        }];
        let acting = CardId("some_asset".to_string());

        evaluate_effect(&mut state, &Effect::AddCounters(crate::dsl::Amount::Fixed(3)), &mut ResolutionContext::for_card(Some(&acting)), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.installed[0].counters, 3);
    }

    #[test]
    fn add_counters_without_acting_card_errors_unresolved_card_target() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(&mut state, &Effect::AddCounters(crate::dsl::Amount::Fixed(1)), &mut ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::UnresolvedCardTarget)
        );
    }

    #[test]
    fn add_counters_for_a_card_neither_installed_nor_rigged_errors() {
        let mut state = game_state();
        let acting = CardId("nowhere".to_string());
        assert_eq!(
            evaluate_effect(&mut state, &Effect::AddCounters(crate::dsl::Amount::Fixed(1)), &mut ResolutionContext::for_card(Some(&acting)), &CardRegistry::new()),
            Err(RulesError::CardNotEligibleForCounters(acting))
        );
    }

    #[test]
    fn boost_strength_for_the_encounter_lingers_until_it_ends() {
        // Boosting requires an encounter (`require_encounter`) — an
        // icebreaker's abilities are only usable while encountering ICE.
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 1);
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        let encountered = state.active_run.as_ref().unwrap().ice[0].install_id;
        assert_eq!(state.lingering.len(), 1);
        assert_eq!(state.lingering[0].until, Until::EndOfEncounter(encountered));
        assert_eq!(lingering::rig_strength(&state, &state.runner.rig[0]), 3);
        assert_eq!(
            events,
            vec![GameEvent::StrengthBoosted {
                card_id: acting,
                install: state.runner.rig[0].install_id,
                new_strength: 3,
                delta: 1,
                duration: EffectDuration::Encounter,
            }]
        );
    }

    /// ROADMAP Rules Audit T8: "until the end of this encounter" buffs used
    /// to survive an unbroken "end the run" subroutine, because only the
    /// normal ICE pass reset them. Whether one holds is read off the state
    /// now (`rules::lingering`), so there is no way for a run to end that
    /// leaves one running; a `Turn` pump is the turn's business and stays.
    #[test]
    fn end_the_run_ends_encounter_pumps_but_not_turn_pumps() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 1);
        let breaker = state.runner.rig[0].install_id;
        let encountered = state.active_run.as_ref().unwrap().ice[0].install_id;
        let pump = |amount, until| LingeringEffect { what: Lingering::Strength(amount), on: On::Install(breaker), until, source: CardId("corroder".to_string()) };
        state.lingering = vec![pump(3, Until::EndOfEncounter(encountered)), pump(1, Until::EndOfTurn(state.turn))];

        evaluate_effect(&mut state, &Effect::EndTheRun, &mut ResolutionContext::for_card(None), &CardRegistry::new())
            .expect("a run is active");

        assert!(state.active_run.is_none());
        assert!(state.last_completed_run.is_some(), "the ended run is still snapshotted for OnRunEnded");
        assert_eq!(lingering::strength(&state, breaker), 1);
        assert_eq!(state.lingering.len(), 1, "`end_run` swept what ended with it");
    }

    #[test]
    fn boost_strength_for_the_turn_lasts_the_turn() {
        // Boosting requires an encounter (`require_encounter`) — an
        // icebreaker's abilities are only usable while encountering ICE.
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 1);
        let acting = CardId("corroder".to_string());

        evaluate_effect(
            &mut state,
            &Effect::BoostStrength { amount: 2, duration: EffectDuration::Turn }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(state.lingering[0].until, Until::EndOfTurn(state.turn));
        assert_eq!(lingering::rig_strength(&state, &state.runner.rig[0]), 4);
        state.active_run = None;
        assert_eq!(lingering::rig_strength(&state, &state.runner.rig[0]), 4, "past the run");
        state.turn += 1;
        assert_eq!(lingering::rig_strength(&state, &state.runner.rig[0]), 2, "and not past the turn");
    }

    #[test]
    fn boost_strength_without_acting_card_errors_unresolved_card_target() {
        let mut state = game_state();
        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter }, &mut ResolutionContext::for_card(None),
                &CardRegistry::new()),
            Err(RulesError::UnresolvedCardTarget)
        );
    }

    #[test]
    fn boost_strength_acting_card_not_in_rig_errors_card_not_in_rig() {
        // In an encounter, so the rig lookup is the operative check rather
        // than `require_encounter` short-circuiting first.
        let mut state = ice_encounter_state(Vec::new(), 1);
        let acting = CardId("corroder".to_string());
        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter }, &mut ResolutionContext::for_card(Some(&acting)),
                &CardRegistry::new()),
            Err(RulesError::CardNotInRig { side: Side::Runner, card: acting })
        );
    }

    /// The engine-level half of gating icebreaker abilities to encounters.
    /// `EffectRequirement::DuringEncounter` on the ability stops it being
    /// *offered*; this stops the effect *resolving* however it was reached.
    /// Before both, Cleaver's "+1 strength" was a legal action on the
    /// Corp's turn — affordable, permitted, and pointless.
    #[test]
    fn boost_strength_outside_an_encounter_errors_not_in_encounter() {
        let mut state = game_state();
        state.runner.rig = vec![installed_runner_card("corroder", 2)];
        let acting = CardId("corroder".to_string());

        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter }, &mut ResolutionContext::for_card(Some(&acting)),
                &CardRegistry::new()),
            Err(RulesError::NoActiveRun)
        );
        assert!(state.lingering.is_empty(), "and nothing was mutated");
    }

    fn ice_encounter_state(rig: Vec<InstalledRunnerCard>, subroutine_count: usize) -> GameState {
        let mut state = game_state();
        state.runner.rig = rig;
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![test_ice("ice_wall", subroutine_count, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        state
    }

    #[test]
    fn break_subroutines_fixed_breaks_up_to_count_pending_lowest_id_first() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 3);
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(2), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        let ice = &state.active_run.unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Broken);
        assert_eq!(ice.subroutines[1].status, SubroutineStatus::Broken);
        assert_eq!(ice.subroutines[2].status, SubroutineStatus::Pending);
        assert_eq!(
            events,
            vec![
                GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 0, printed: true, ap: false },
                GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 1, strength: 0, printed: true, ap: false },
            ]
        );
    }

    #[test]
    fn break_subroutines_fixed_breaks_fewer_when_fewer_are_pending() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 1);
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(2), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(events.len(), 2, "the break and the full break");
        let ice = &state.active_run.unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Broken);
    }

    #[test]
    fn break_subroutines_all_breaks_every_pending_subroutine() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 3);
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines { count: SubroutineBreakCount::All, restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(events.len(), 4, "three breaks and the full break");
        let ice = state.active_run.unwrap().ice;
        assert!(ice[0].subroutines.iter().all(|s| s.status == SubroutineStatus::Broken));
    }

    #[test]
    fn break_subroutines_outside_encounter_ice_errors_not_in_encounter() {
        let mut state = game_state();
        state.active_run = Some(RunState {
            phase: RP::ApproachIce,
            jack_out_permitted: true,
            ..Default::default()
        });

        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BreakSubroutines { count: SubroutineBreakCount::All, restrict_to: None }, &mut ResolutionContext::for_card(Some(&CardId("corroder".to_string()))),
                &CardRegistry::new()),
            Err(RulesError::NotInEncounter)
        );
    }

    #[test]
    fn break_subroutines_with_insufficient_breaker_strength_errors_breaker_strength_too_low() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 1)], 1);
        let acting = CardId("corroder".to_string());
        let registry = CardRegistry::from_cards(vec![crate::rules::test_support::ice_printing("ice_wall", 3)]);

        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
                &registry),
            Err(RulesError::BreakerStrengthTooLow {
                breaker: acting,
                breaker_strength: 1,
                ice: CardId("ice_wall".to_string()),
                ice_strength: 3,
            })
        );
        let ice = &state.active_run.unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Pending);
    }

    #[test]
    fn break_subroutines_after_boost_succeeds_and_marks_subroutines_broken() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 1)], 1);
        let acting = CardId("corroder".to_string());
        let registry = CardRegistry::from_cards(vec![crate::rules::test_support::ice_printing("ice_wall", 2)]);

        // Too weak before boosting.
        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
                &registry),
            Err(RulesError::BreakerStrengthTooLow {
                breaker: acting.clone(),
                breaker_strength: 1,
                ice: CardId("ice_wall".to_string()),
                ice_strength: 2,
            })
        );

        evaluate_effect(
            &mut state,
            &Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter }, &mut ResolutionContext::for_card(Some(&acting)),
            &registry)
        .unwrap();

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
            &registry)
        .unwrap();

        assert_eq!(
            events,
            vec![GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 2, printed: true, ap: false }, GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: None }]
        );
        let ice = &state.active_run.unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Broken);
    }

    #[test]
    fn break_subroutines_skips_already_broken_subroutines() {
        let mut state = ice_encounter_state(vec![installed_runner_card("corroder", 2)], 2);
        state.active_run.as_mut().unwrap().ice[0].subroutines[0].status = SubroutineStatus::Broken;
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines { count: SubroutineBreakCount::All, restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(events, vec![GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 1, strength: 0, printed: true, ap: false }, GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: None }]);
    }

    fn ice_encounter_state_of_type(
        rig: Vec<InstalledRunnerCard>,
        subroutine_count: usize,
        ice_type: IceType,
    ) -> GameState {
        let mut state = game_state();
        state.runner.rig = rig;
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![test_ice_of_type("ice_wall", subroutine_count, true, ice_type)],
            jack_out_permitted: true,
            ..Default::default()
        });
        state
    }

    #[test]
    fn break_subroutines_restrict_to_matching_ice_type_succeeds() {
        let mut state =
            ice_encounter_state_of_type(vec![installed_runner_card("corroder", 2)], 1, IceType::Barrier);
        let acting = CardId("corroder".to_string());

        let events = evaluate_effect(
            &mut state,
            &Effect::BreakSubroutines {
                count: SubroutineBreakCount::Fixed(1),
                restrict_to: Some(IceType::Barrier),
            }, &mut ResolutionContext::for_card(Some(&acting)),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(
            events,
            vec![GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 0, printed: true, ap: false }, GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: None }]
        );
    }

    #[test]
    fn break_subroutines_restrict_to_mismatched_ice_type_errors_invalid_breaker_subtype() {
        let mut state =
            ice_encounter_state_of_type(vec![installed_runner_card("corroder", 2)], 1, IceType::CodeGate);
        let acting = CardId("corroder".to_string());

        assert_eq!(
            evaluate_effect(
                &mut state,
                &Effect::BreakSubroutines {
                    count: SubroutineBreakCount::Fixed(1),
                    restrict_to: Some(IceType::Barrier),
                }, &mut ResolutionContext::for_card(Some(&acting)),
                &CardRegistry::new()),
            Err(RulesError::InvalidBreakerSubtype {
                breaker: acting,
                ice: CardId("ice_wall".to_string()),
                expected: IceType::Barrier,
            })
        );
        let ice = &state.active_run.unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Pending);
    }

    #[test]
    fn break_subroutines_with_no_restrict_to_breaks_any_ice_type() {
        for ice_type in [IceType::Barrier, IceType::CodeGate, IceType::Sentry] {
            let mut state =
                ice_encounter_state_of_type(vec![installed_runner_card("mimic", 2)], 1, ice_type);
            let acting = CardId("mimic".to_string());

            let events = evaluate_effect(
                &mut state,
                &Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None }, &mut ResolutionContext::for_card(Some(&acting)),
                &CardRegistry::new())
            .unwrap();

            assert_eq!(
                events,
                vec![GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 0, printed: true, ap: false }, GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: None }]
            );
        }
    }

    #[test]
    fn trace_effect_parks_pending_state_and_does_not_resolve_immediately() {
        let mut state = game_state();
        let effect = Effect::Trace { base: Amount::Fixed(3), on_success: Box::new(Effect::GiveTags(Amount::Fixed(1))), on_failure: None };

        let events = evaluate_effect(&mut state, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(events, vec![GameEvent::TraceInitiated { base: 3, initiating_card: None }]);
        assert_eq!(state.runner.tags, 0, "on_success must not fire yet");
        let trace = state.active_trace.expect("trace should be parked");
        assert_eq!(trace.base_strength, 3);
        assert_eq!(trace.corp_bid, None);
        assert_eq!(trace.effect_on_success, Effect::GiveTags(Amount::Fixed(1)));
        assert_eq!(trace.resume, TraceResume::None);
    }

    #[test]
    fn trace_effect_while_already_active_errors() {
        let mut state = game_state();
        evaluate_effect(&mut state, &Effect::Trace { base: Amount::Fixed(3), on_success: Box::new(Effect::GiveTags(Amount::Fixed(1))), on_failure: None }, &mut ResolutionContext::for_card(None), &CardRegistry::new())
            .unwrap();

        let result =
            evaluate_effect(&mut state, &Effect::Trace { base: Amount::Fixed(5), on_success: Box::new(Effect::GiveTags(Amount::Fixed(2))), on_failure: None }, &mut ResolutionContext::for_card(None), &CardRegistry::new());

        assert_eq!(result, Err(RulesError::TraceAlreadyActive));
        assert_eq!(state.active_trace.unwrap().base_strength, 3, "original trace must be untouched");
    }

    #[test]
    fn resolve_unbroken_subroutines_stops_at_a_trace_subroutine_and_marks_resume() {
        let mut state = game_state();
        let mut ice = test_ice("ice_wall", 2, true);
        ice.subroutines[0].definition.effect =
            Effect::Trace { base: Amount::Fixed(2), on_success: Box::new(Effect::EndTheRun), on_failure: None };
        ice.subroutines[1].definition.effect = Effect::GiveTags(Amount::Fixed(5));
        state.active_run = Some(RunState {
            phase: RP::EncounterIce,
            ice: vec![ice],
            jack_out_permitted: true,
            ..Default::default()
        });

        let events = resolve_unbroken_subroutines(&mut state, &CardRegistry::new()).unwrap();

        let run = state.active_run.as_ref().unwrap();
        assert_eq!(run.ice[0].subroutines[0].status, SubroutineStatus::Resolved);
        assert_eq!(run.ice[0].subroutines[1].status, SubroutineStatus::Pending, "must not fire while trace pending");
        let trace = state.active_trace.expect("trace should be parked");
        assert_eq!(trace.resume, TraceResume::ResumeSubroutines);
        assert_eq!(
            events,
            vec![
                GameEvent::SubroutineFired {
                    card_id: CardId("ice_wall".to_string()),
                    index: 0,
                    effect: Effect::Trace { base: Amount::Fixed(2), on_success: Box::new(Effect::EndTheRun), on_failure: None },
                },
                // `resolve_unbroken_subroutines` now passes the firing ICE
                // itself as `acting_card` (needed for a subroutine effect
                // that self-references its own installed position, e.g.
                // Ansel 1.0/Brân 1.0's "directly inward from this ice") —
                // so a subroutine-initiated trace correctly records its
                // initiating card instead of always `None`.
                GameEvent::TraceInitiated { base: 2, initiating_card: Some(CardId("ice_wall".to_string())) },
            ]
        );
    }

    #[test]
    fn effect_if_evaluates_the_inner_effect_when_the_condition_holds() {
        let mut state = game_state();
        state.runner.tags = 1;
        let effect = Effect::EffectIf {
            condition: EffectRequirement::IsTagged,
            effect: Box::new(Effect::GainCredits(Side::Runner, 3)),
            otherwise: None,
        };

        let events = evaluate_effect(&mut state, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.resources.credits, Credits(8));
        assert_eq!(events, vec![GameEvent::CreditsGained { side: Side::Runner, amount: 3 }]);
    }

    #[test]
    fn effect_if_silently_no_ops_when_the_condition_fails() {
        let mut state = game_state();
        let effect = Effect::EffectIf {
            condition: EffectRequirement::IsTagged,
            effect: Box::new(Effect::GainCredits(Side::Runner, 3)),
            otherwise: None,
        };

        let events = evaluate_effect(&mut state, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.resources.credits, Credits(5), "no credits gained — condition wasn't met");
        assert!(events.is_empty());
    }

    #[test]
    fn effect_if_resolves_its_otherwise_when_the_condition_fails_and_only_then() {
        let effect = Effect::EffectIf {
            condition: EffectRequirement::IsTagged,
            effect: Box::new(Effect::GainCredits(Side::Runner, 3)),
            otherwise: Some(Box::new(Effect::GainCredits(Side::Runner, 1))),
        };
        let mut untagged = game_state();
        evaluate_effect(&mut untagged, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();
        assert_eq!(untagged.runner.resources.credits, Credits(6), "otherwise");
        let mut tagged = game_state();
        tagged.runner.tags = 1;
        evaluate_effect(&mut tagged, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();
        assert_eq!(tagged.runner.resources.credits, Credits(8), "the effect alone");
    }

    #[test]
    fn offer_paid_choice_parks_pending_state_and_does_not_resolve_immediately() {
        let mut state = game_state();
        let effect = Effect::OfferPaidChoice {
            side: Side::Runner,
            cost: Cost::Credits(4),
            if_paid: Box::new(Effect::Sequence(Vec::new())),
            if_declined: Box::new(Effect::GiveTags(Amount::Fixed(1))),
            text: None,
            if_able: false,
        };

        let events = evaluate_effect(&mut state, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.runner.tags, 0, "not resolved yet");
        assert_eq!(state.runner.resources.credits, Credits(5), "not paid yet");
        let pending = state.pending_paid_choice.expect("should be parked");
        assert_eq!(pending.side, Side::Runner);
        assert_eq!(pending.cost, Cost::Credits(4));
        assert_eq!(events, vec![GameEvent::PendingPaidChoiceOffered { side: Side::Runner }]);
    }

    #[test]
    fn present_choice_parks_pending_decision_and_does_not_resolve_immediately() {
        let mut state = game_state();
        let effect = Effect::PresentChoice {
            chooser: Side::Corp,
            options: vec![Effect::GainCredits(Side::Corp, 2), Effect::DrawCards(Side::Corp, 2)],
            texts: Vec::new(),
        };

        let events = evaluate_effect(&mut state, &effect, &mut ResolutionContext::for_card(None), &CardRegistry::new()).unwrap();

        assert_eq!(state.corp.resources.credits, Credits(5), "not resolved yet");
        let PendingDecision::ChooseEffect { chooser, options, .. } = state.pending_decision.expect("should be parked")
        else {
            panic!("expected a parked ChooseEffect");
        };
        assert_eq!(chooser, Side::Corp);
        assert_eq!(options.len(), 2);
        assert_eq!(events, vec![GameEvent::PendingChoicePresented { chooser: Side::Corp, option_count: 2 }]);
    }

    #[test]
    fn gain_credits_per_card_accessed_this_run_reads_the_last_completed_run() {
        let mut state = game_state();
        state.last_completed_run = Some(CompletedRun { server: ServerId::Hq, cards_accessed: 3, rnd_cards_accessed: 0, agendas_stolen: 0, persistent_trashed_upgrades: Vec::new(), accessed_cards: Vec::new(), on_end: Vec::new(), run_credits_left: 0, unsuccessful: false, successful: false, breached: None, initiated_by: None, event_counters: 0, ice_passed: 0, passed: Vec::new(), rezzed: Vec::new(), used: Vec::new(), last_encountered: None });

        let events = evaluate_effect(
            &mut state,
            &Effect::GainCreditsAmount(Side::Runner, Amount::CardsAccessedLastRun), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(state.runner.resources.credits, Credits(8));
        assert_eq!(events, vec![GameEvent::CreditsGained { side: Side::Runner, amount: 3 }]);
    }

    #[test]
    fn gain_credits_per_card_accessed_this_run_is_zero_with_no_completed_run() {
        let mut state = game_state();

        let events = evaluate_effect(
            &mut state,
            &Effect::GainCreditsAmount(Side::Runner, Amount::CardsAccessedLastRun), &mut ResolutionContext::for_card(None),
            &CardRegistry::new())
        .unwrap();

        assert_eq!(state.runner.resources.credits, Credits(5));
        // CR 9.12.2b: a "for each" that comes to 0 does not take place.
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn pay_cost_take_tags_gives_the_runner_tags() {
        let mut state = game_state();

        let events = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::TakeTags(1), Purpose::Other, None).unwrap();

        assert_eq!(state.runner.tags, 1);
        assert_eq!(events, vec![GameEvent::TagsGiven { side: Side::Runner, amount: 1, had: 0 }]);
    }

    #[test]
    fn pay_cost_any_of_directly_errors_cost_requires_choice() {
        let mut state = game_state();

        let result = pay_cost(&mut state, &CardRegistry::new(), Side::Runner, &Cost::AnyOf(vec![Cost::Clicks(1)]), Purpose::Other, None);

        assert_eq!(result, Err(RulesError::CostRequiresChoice));
    }

    #[test]
    fn rezzed_during_run_against_this_server_requirement_matches_only_the_active_run_server() {
        let mut state = game_state();
        state.corp.installed = vec![crate::rules::state::InstalledCard {
            install_id: InstallId(1084),
            card: CardId("ping".to_string()),
            slot: crate::rules::state::InstallSlot::Ice,
            rezzed: true,
            ..Default::default()
        }];
        let ping = CardId("ping".to_string());

        assert_eq!(
            check_requirement(
                &state,
                &EffectRequirement::RezzedDuringRunAgainstThisServer,
                Side::Corp, &ResolutionContext::for_card(Some(&ping)),
                &CardRegistry::new()
            ),
            Err(RulesError::RequirementNotMet),
            "no active run at all"
        );

        state.active_run = Some(active_run_state());
        state.active_run.as_mut().unwrap().server = ServerId::RnD;
        assert_eq!(
            check_requirement(
                &state,
                &EffectRequirement::RezzedDuringRunAgainstThisServer,
                Side::Corp, &ResolutionContext::for_card(Some(&ping)),
                &CardRegistry::new()
            ),
            Err(RulesError::RequirementNotMet),
            "run against a different server"
        );

        state.active_run.as_mut().unwrap().server = ServerId::Hq;
        assert_eq!(
            check_requirement(
                &state,
                &EffectRequirement::RezzedDuringRunAgainstThisServer,
                Side::Corp, &ResolutionContext::for_card(Some(&ping)),
                &CardRegistry::new()
            ),
            Ok(())
        );
    }

    /// A second `DealDamage` in the same `Sequence` overwrites the first's
    /// discards rather than accumulating them, so
    /// `LastDamageTrashedOddCostCard` always answers about the most recent
    /// damage — the "last" its name promises.
    #[test]
    fn a_second_deal_damage_replaces_the_first_ones_discards_in_the_context() {
        let mut registry = CardRegistry::new();
        for (id, cost) in [("odd_cost", 3u32), ("even_a", 2), ("even_b", 4)] {
            registry.insert(crate::cards::common::base_card(id, id, Side::Runner, crate::dsl::CardType::Event, cost));
        }

        let mut state = game_state();
        // Grip is drawn from randomly, so stack it with one card per hit to
        // make which card each `DealDamage` discards deterministic.
        state.runner.grip = vec![CardId("odd_cost".to_string())];
        let mut ctx = ResolutionContext::default();

        evaluate_effect(&mut state, &Effect::DealDamage(DamageType::Net, 1), &mut ctx, &registry).unwrap();
        assert_eq!(ctx.damage_discarded, vec![CardId("odd_cost".to_string())]);
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastDamageTrashedOddCostCard, Side::Corp, &ctx, &registry),
            Ok(()),
            "the odd-cost card was just discarded"
        );

        state.runner.grip = vec![CardId("even_a".to_string())];
        evaluate_effect(&mut state, &Effect::DealDamage(DamageType::Net, 1), &mut ctx, &registry).unwrap();
        assert_eq!(ctx.damage_discarded, vec![CardId("even_a".to_string())], "replaced, not appended");
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastDamageTrashedOddCostCard, Side::Corp, &ctx, &registry),
            Err(RulesError::RequirementNotMet),
            "the *last* damage trashed an even-cost card, so the earlier odd one must not carry over"
        );
    }

    #[test]
    fn last_damage_trashed_odd_cost_card_requirement_checks_registry_cost() {
        let state = game_state();
        let mut registry = CardRegistry::new();
        registry.insert(crate::cards::common::base_card(
            "odd_cost",
            "Odd Cost",
            Side::Runner,
            crate::dsl::CardType::Event,
            3,
        ));
        registry.insert(crate::cards::common::base_card(
            "even_cost",
            "Even Cost",
            Side::Runner,
            crate::dsl::CardType::Event,
            2,
        ));

        // The discards now live on the resolution in flight, not on
        // `GameState` — same assertions, read from the new home.
        let mut ctx = ResolutionContext {
            damage_discarded: vec![CardId("even_cost".to_string())],
            ..ResolutionContext::default()
        };
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastDamageTrashedOddCostCard, Side::Corp, &ctx, &registry),
            Err(RulesError::RequirementNotMet)
        );

        ctx.damage_discarded = vec![CardId("even_cost".to_string()), CardId("odd_cost".to_string())];
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastDamageTrashedOddCostCard, Side::Corp, &ctx, &registry),
            Ok(())
        );

        // A resolution that dealt no damage answers "not met" rather than
        // inheriting some earlier action's discards — the stale read the
        // old `GameState` field allowed.
        assert_eq!(
            check_requirement(
                &state,
                &EffectRequirement::LastDamageTrashedOddCostCard,
                Side::Corp,
                &ResolutionContext::default(),
                &registry
            ),
            Err(RulesError::RequirementNotMet)
        );
    }

    #[test]
    fn last_run_was_on_hq_or_rnd_requirement() {
        let mut state = game_state();
        state.last_completed_run = Some(CompletedRun { server: ServerId::Archives, cards_accessed: 0, rnd_cards_accessed: 0, agendas_stolen: 0, persistent_trashed_upgrades: Vec::new(), accessed_cards: Vec::new(), on_end: Vec::new(), run_credits_left: 0, unsuccessful: false, successful: false, breached: None, initiated_by: None, event_counters: 0, ice_passed: 0, passed: Vec::new(), rezzed: Vec::new(), used: Vec::new(), last_encountered: None });
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastRunWasOn(vec![ServerId::Hq, ServerId::RnD]), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );

        state.last_completed_run = Some(CompletedRun { server: ServerId::Hq, cards_accessed: 2, rnd_cards_accessed: 0, agendas_stolen: 0, persistent_trashed_upgrades: Vec::new(), accessed_cards: Vec::new(), on_end: Vec::new(), run_credits_left: 0, unsuccessful: false, successful: false, breached: None, initiated_by: None, event_counters: 0, ice_passed: 0, passed: Vec::new(), rezzed: Vec::new(), used: Vec::new(), last_encountered: None });
        assert_eq!(
            check_requirement(&state, &EffectRequirement::LastRunWasOn(vec![ServerId::Hq, ServerId::RnD]), Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Ok(())
        );
    }

    #[test]
    fn and_requirement_requires_both_sides() {
        let mut state = game_state();
        state.runner.tags = 1;
        let req = EffectRequirement::And(
            Box::new(EffectRequirement::IsTagged),
            Box::new(EffectRequirement::RunnerCreditsAtMost(10)),
        );
        assert_eq!(check_requirement(&state, &req, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()), Ok(()));

        state.runner.resources.credits = Credits(11);
        assert_eq!(
            check_requirement(&state, &req, Side::Runner, &ResolutionContext::for_card(None), &CardRegistry::new()),
            Err(RulesError::RequirementNotMet)
        );
    }
}
