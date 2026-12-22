use crate::cards::CardRegistry;
use crate::dsl::{AbilityDef, CardId, CardType, Cost, CounterKind, Prohibition, Trigger};
use crate::rules::ability;
use crate::rules::action::{PlayerAction, ServerTarget, TargetZone};
use crate::rules::dispatcher;
use crate::rules::error::RulesError;
use crate::rules::event::GameEvent;
use crate::rules::memory;
use crate::rules::paid_ability;
use crate::rules::payment::{self, Purpose};
use crate::rules::pending_choice;
use crate::rules::prevention;
use crate::rules::run::{self, RunAction, RunPhase, ServerId};
use crate::rules::setup;
use crate::rules::state::{ArchivedCard, GamePhase, GameState, InstallId, InstallSlot, InstalledCard, InstalledRunnerCard, ScoredAgenda, Side, WindowCheckpoint};
use crate::rules::trace;
use crate::rules::turn;
use crate::rules::turn_log;
use crate::rules::checkpoint;
use crate::rules::continuous;
use crate::rules::uninstall;

impl GameState {
    /// Ergonomic `state.step(registry, action)` alias for `apply_action`,
    /// for callers (MCTS/RL environments in particular) that read better as
    /// a method on the state being stepped. `apply_action` remains the one
    /// real implementation — every rejection rule lives there, not here —
    /// and `rules::legal_actions::legal_actions` is defined in terms of it
    /// (`candidate.is_ok()` under `apply_action`), so `step` rejecting
    /// exactly what's outside `legal_actions()` holds by construction, not
    /// as separately-enforced logic.
    pub fn step(
        &self,
        registry: &CardRegistry,
        action: PlayerAction,
    ) -> Result<(GameState, Vec<GameEvent>), RulesError> {
        apply_action(self, registry, action)
    }
}

/// The engine's one transition. Everything about the rules is in
/// `apply_action_once`; this is the part that asks the payer where a
/// payment comes from (`rules::payment`, `PendingPayment`).
///
/// A payment that has to ask unwinds the whole action with
/// `RulesError::PaymentChoiceNeeded`. That never leaves here: `state` —
/// untouched, this being a function of its inputs — is returned with the
/// question parked on it, and `ResolvePendingChoice` answers by applying
/// the parked action again with every answer so far recorded. Nothing else
/// is legal in between, the same as any other parked decision.
///
/// **An action parks only if it can succeed.** A handler pays and *then*
/// does the thing, so a payment's question arrives before an error in the
/// thing — Gordian Blade asked which credits should pay for breaking a
/// barrier it cannot break. Parked on the question alone, that action was
/// offered as legal (the probe saw `Ok`), and once taken every answer
/// replayed into the error: a player with no legal action at all, found by
/// the 256-seed view sweep at seed 173, two stages after the mechanism went
/// in. So before a question is parked, some sequence of answers is shown to
/// see the action through (`completes`); if none does, the action fails
/// with the error it would have failed with had nothing asked. The same
/// rule makes an *answer* legal only if the action can still be completed
/// after it, so whoever is asked can always answer.
pub fn apply_action(
    state: &GameState,
    registry: &CardRegistry,
    action: PlayerAction,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let Some(pending) = &state.pending_payment else {
        // What asks is known only once the action has been moved into a
        // handler, so parking needs a copy made beforehand — and a copy on
        // every application was the whole measured cost of this mechanism
        // (the legal-action probe applies every candidate). It is made only
        // where a question is possible at all (`payment::could_ask`).
        if !crate::rules::payment::could_ask(state, registry, &action) {
            #[cfg(debug_assertions)]
            let asked_by = format!("{action:?}");
            let applied = apply_action_once(state, registry, action);
            #[cfg(debug_assertions)]
            debug_assert!(
                !matches!(applied, Err(RulesError::PaymentChoiceNeeded { .. })),
                "a payment asked where `payment::could_ask` said none could: its necessary condition is not one ({asked_by}: {applied:?})"
            );
            return applied;
        }
        return settle_payment(state, registry, &action, Vec::new());
    };
    // A number for a question about pools, a card's position for a
    // question about cards; one answer a turn either way.
    let answer = match (&pending.question, action) {
        (crate::rules::payment::Ask::Pools(question), PlayerAction::ChooseNumber { amount }) => {
            if amount < question.min || amount > question.max {
                return Err(RulesError::ChosenNumberOutOfRange { amount, min: question.min, max: question.max });
            }
            amount
        }
        (crate::rules::payment::Ask::X { max }, PlayerAction::ChooseNumber { amount }) => {
            if amount > *max {
                return Err(RulesError::ChosenNumberOutOfRange { amount, min: 0, max: *max });
            }
            amount
        }
        (crate::rules::payment::Ask::Card(question), PlayerAction::ToggleCardSelection { position }) => {
            let position = u32::try_from(position).map_err(|_| RulesError::CardNotEligibleForSelection(position))?;
            if !question.eligible.contains(&position) {
                return Err(RulesError::CardNotEligibleForSelection(position as usize));
            }
            match left_the_hand(state, &pending.action, pending.side, &question.zone) {
                Some(taken) if position > taken => position - 1,
                _ => position,
            }
        }
        (crate::rules::payment::Ask::Install(question), PlayerAction::ToggleCardSelection { position }) => {
            let position = u32::try_from(position).map_err(|_| RulesError::CardNotEligibleForSelection(position))?;
            if !question.eligible.iter().any(|candidate| candidate.position == position) {
                return Err(RulesError::CardNotEligibleForSelection(position as usize));
            }
            position
        }
        (crate::rules::payment::Ask::Damage(question), PlayerAction::ToggleCardSelection { position }) => {
            let position = u32::try_from(position).map_err(|_| RulesError::CardNotEligibleForSelection(position))?;
            if !question.eligible.iter().any(|candidate| candidate.position == position) {
                return Err(RulesError::CardNotEligibleForSelection(position as usize));
            }
            position
        }
        (crate::rules::payment::Ask::Install(question), PlayerAction::ConfirmCardSelection) if question.may_stop => {
            crate::rules::install_trash::STOP
        }
        (crate::rules::payment::Ask::Interrupt { .. }, PlayerAction::ResolvePendingChoice { option_index }) => {
            let index = u32::try_from(option_index).map_err(|_| RulesError::InvalidChoiceIndex(option_index))?;
            if index != crate::rules::payment::INTERRUPT_USED && index != crate::rules::payment::INTERRUPT_DECLINED {
                return Err(RulesError::InvalidChoiceIndex(option_index));
            }
            index
        }
        (crate::rules::payment::Ask::Alternative { offered, .. }, PlayerAction::ResolvePendingChoice { option_index }) => {
            let index = u32::try_from(option_index).map_err(|_| RulesError::InvalidChoiceIndex(option_index))?;
            if !offered.contains(&index) {
                return Err(RulesError::InvalidChoiceIndex(option_index));
            }
            index
        }
        _ => return Err(RulesError::ActionBlockedByPendingPayment { side: pending.side }),
    };
    let mut answers = pending.answers.clone();
    answers.push(answer);
    let mut base = state.clone();
    base.pending_payment = None;
    settle_payment(&base, registry, &pending.action.clone(), answers)
}

/// Applies `action` to `base` — a state with nothing parked — with the
/// payer's `answers` so far. It happens, or fails, or asks again: and it is
/// parked on a further question only if that question has an answer that
/// sees the action through.
fn settle_payment(
    base: &GameState,
    registry: &CardRegistry,
    action: &PlayerAction,
    answers: Vec<u32>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    match replay_with(base, registry, action, &answers) {
        Ok((next, events)) => {
            // Every answer was given to a question this action asked, in
            // this state; one left over means the replay did not retrace
            // the application that asked, which purity forbids.
            debug_assert!(next.payment_answers.is_empty(), "a replayed payment left answers unused: {:?}", next.payment_answers);
            Ok((next, events))
        }
        Err(RulesError::PaymentChoiceNeeded { side, amount, question }) => {
            let mut search = Search::default();
            let answerable = some_answer_completes(base, registry, action, &answers, &question, answers.len(), &mut search);
            match (answerable, search.failure) {
                (true, _) => Ok(park_payment(base, action.clone(), side, answers, amount, question)),
                (false, Some(error)) => Err(error),
                // Nothing to answer with: `payment::plan` never asks with
                // an empty range, nor a card cost with no card to take.
                (false, None) => Err(RulesError::PaymentChoiceNeeded { side, amount, question }),
            }
        }
        Err(other) => Err(other),
    }
}

/// What a search for a way through a payment's questions has learnt so far.
#[derive(Default)]
struct Search {
    /// The first error met, which is what the action is refused with if no
    /// way goes through.
    failure: Option<RulesError>,
    /// The selections of like cards already tried, each keyed by where its
    /// run of picks began in the answers and the picks in ascending order.
    /// Everything reached here failed: a way that goes through ends the
    /// search.
    tried: std::collections::BTreeSet<(usize, Vec<u32>)>,
}

/// Whether `action` goes through once `answers` are given, answering any
/// further question every way until one way does. The search is over a
/// handful of numbers and a question or two, or a card or two out of a
/// grip, and the first way tried nearly always does; it runs only when a
/// payment has actually asked.
fn completes(
    base: &GameState,
    registry: &CardRegistry,
    action: &PlayerAction,
    answers: Vec<u32>,
    picks_from: usize,
    search: &mut Search,
) -> bool {
    match replay_with(base, registry, action, &answers) {
        Ok(_) => true,
        Err(RulesError::PaymentChoiceNeeded { question, .. }) => some_answer_completes(base, registry, action, &answers, &question, picks_from, search),
        Err(error) => {
            search.failure.get_or_insert(error);
            false
        }
    }
}

/// Whether some answer to `question`, asked after `answers`, sees `action`
/// through.
///
/// **An install's picks of like cards are searched as selections, not as
/// orders** (`Ask::Install`): `answers[picks_from..]` is the run of picks
/// the search itself has made in a row, and a selection reached a second
/// time, picked in another order, is not replayed. The picks name
/// positions that stand still — `rules::install_trash` collects them all
/// before it trashes any — so the same cards picked in two orders are the
/// same cards, and the search takes it that the order they are trashed in
/// never decides whether what follows can be paid. It is the one question
/// with no bound on its depth: "trash first" asks about every installed
/// program, and searched as orders an install the Runner could not afford
/// (Torch at 9[c] with 1[c], eight programs in the rig) replayed some
/// 110,000 orders to learn so — every time the action was merely *listed*,
/// which is where a planner's game stopped for good (blind-list pass,
/// seed 3, game 58; 13 November 2026). As selections it is 256. A cost's
/// cards (`Ask::Card`) are a fixed two or three and are left as they were.
/// Answers given before the search began are never reordered: they are
/// the payer's.
fn some_answer_completes(
    base: &GameState,
    registry: &CardRegistry,
    action: &PlayerAction,
    answers: &[u32],
    question: &crate::rules::payment::Ask,
    picks_from: usize,
    search: &mut Search,
) -> bool {
    let picking = matches!(question, crate::rules::payment::Ask::Install(_));
    question.answers().into_iter().any(|number| {
        let mut further = answers.to_vec();
        further.push(number);
        let pick = picking && number != crate::rules::install_trash::STOP;
        if pick {
            let mut selection = further[picks_from..].to_vec();
            selection.sort_unstable();
            if !search.tried.insert((picks_from, selection)) {
                return false;
            }
        }
        let picks_from = if pick { picks_from } else { further.len() };
        completes(base, registry, action, further, picks_from, search)
    })
}

fn replay_with(
    base: &GameState,
    registry: &CardRegistry,
    action: &PlayerAction,
    answers: &[u32],
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    if answers.is_empty() {
        return apply_action_once(base, registry, action.clone());
    }
    let mut replayed = base.clone();
    replayed.payment_answers = answers.to_vec();
    apply_action_once(&replayed, registry, action.clone())
}

/// Where in its hand the card an action plays or installs sat before the
/// action took it, when a payment's question is about that hand: the
/// question was asked mid-action, with the card gone, and is shown on the
/// state the action was applied to, with the card still there. Positions
/// cross that boundary through this (`park_payment` out, the answer in),
/// so a position always means the card at it in the hand a seat is shown.
/// Moshing never met it, because its three Sure Gambles were one answer;
/// Patchwork's trash from the grip, paid for an event played out of the
/// same grip, offered the card after the one it named.
fn left_the_hand(state: &GameState, action: &PlayerAction, side: Side, zone: &crate::dsl::CardZoneRef) -> Option<u32> {
    let card_id = match action {
        PlayerAction::PlayEvent { card_id }
        | PlayerAction::PlayOperation { card_id }
        | PlayerAction::InstallCard { card_id, .. }
        | PlayerAction::InstallHardware { card_id, .. }
        | PlayerAction::InstallProgram { card_id, .. }
        | PlayerAction::InstallResource { card_id, .. }
        | PlayerAction::InstallProgramOnIce { card_id, .. } => card_id,
        _ => return None,
    };
    let hand = match (side, zone) {
        (Side::Runner, crate::dsl::CardZoneRef::OwnGrip) => &state.runner.grip,
        (Side::Corp, crate::dsl::CardZoneRef::OwnHq) => &state.corp.hq,
        _ => return None,
    };
    hand.iter().position(|held| held == card_id).and_then(|position| u32::try_from(position).ok())
}

fn park_payment(
    state: &GameState,
    action: PlayerAction,
    side: Side,
    answers: Vec<u32>,
    amount: u32,
    mut question: crate::rules::payment::Ask,
) -> (GameState, Vec<GameEvent>) {
    if let crate::rules::payment::Ask::Card(card_question) = &mut question
        && let Some(taken) = left_the_hand(state, &action, side, &card_question.zone)
    {
        for position in &mut card_question.eligible {
            if *position >= taken {
                *position += 1;
            }
        }
    }
    let mut parked = state.clone();
    parked.pending_payment = Some(crate::rules::state::PendingPayment { side, action, answers, amount, question });
    (parked, vec![GameEvent::PaymentChoiceOffered { side }])
}

/// The handler `action` names, applied to `state`: the one `match` over
/// `PlayerAction` that `apply_action_once` runs between its guards and its
/// checkpoints. A function of its own so each arm's result is written
/// straight into the return value: inline, every arm's
/// `Result<(GameState, Vec<GameEvent>)>` took its own slot in
/// `apply_action_once`'s unoptimised frame, 531,716 bytes in all, past
/// clippy's `large_unopt_stack_frames` threshold (512,000, rustc
/// 1.102.0-beta.1).
fn resolve_action(
    state: &GameState,
    registry: &CardRegistry,
    action: PlayerAction,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    match action {
        PlayerAction::GainCreditClick { side } => gain_credit_click(state, registry, side),
        PlayerAction::DrawCardClick { side } => draw_card_click(state, registry, side),
        PlayerAction::InstallCard { card_id, zone, slot, trash_first, host } => {
            install_card(state, registry, card_id, zone, slot, trash_first, host)
        }
        PlayerAction::RezIce { ice } => rez_ice(state, registry, ice),
        PlayerAction::InitiateRun { server } => initiate_run(state, registry, server),
        PlayerAction::ContinueRun => continue_run(state, registry),
        PlayerAction::JackOut => jack_out(state, registry),
        PlayerAction::CompleteRun => complete_run(state, registry),
        PlayerAction::PlayEvent { card_id } => play_event(state, registry, card_id),
        PlayerAction::PlayOperation { card_id } => play_operation(state, registry, card_id),
        PlayerAction::InstallHardware { card_id, host } => install_hardware(state, registry, card_id, host),
        PlayerAction::InstallProgram { card_id, trash_first, host } => install_program(state, registry, card_id, trash_first, host),
        PlayerAction::InstallResource { card_id, host } => install_resource(state, registry, card_id, host),
        PlayerAction::InstallProgramOnIce { card_id, host, trash_first } => {
            install_program_on_ice(state, registry, card_id, host, trash_first)
        }
        PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index } => {
            break_subroutine_with_click(state, ice_id, subroutine_index, registry)
        }
        PlayerAction::EndTurn => turn::end_turn(state, registry),
        PlayerAction::DiscardCard { card_id } => turn::discard_card(state, card_id, registry),
        PlayerAction::KeepHand => setup::keep_hand(state, registry),
        PlayerAction::TakeMulligan => setup::take_mulligan(state, registry),
        PlayerAction::ActivateAbility { target, ability_index } => {
            activate_ability(state, registry, target, ability_index)
        }
        PlayerAction::ActivateHandAbility { card_id, ability_index } => activate_hand_ability(state, registry, card_id, ability_index),
        PlayerAction::AdvanceCard { target } => advance_card(state, registry, target),
        PlayerAction::ScoreAgenda { target } => score_agenda(state, registry, target),
        PlayerAction::RemoveTag => remove_tag(state, registry),
        PlayerAction::PurgeVirusCounters => purge_virus_counters(state, registry),
        PlayerAction::TrashResource { target } => trash_resource(state, registry, target),
        PlayerAction::SelectCardToAccess { candidate } => {
            select_card_to_access(state, registry, candidate)
        }
        PlayerAction::StealAgenda { card_id } => steal_agenda(state, registry, card_id),
        PlayerAction::TrashAccessedCard { card_id } => {
            trash_accessed_card(state, registry, card_id)
        }
        PlayerAction::PassAccessedCard { card_id } => {
            pass_accessed_card(state, registry, card_id)
        }
        PlayerAction::PayAccessTrigger { card_id } => {
            pay_access_trigger(state, registry, card_id)
        }
        PlayerAction::DeclineAccessTrigger { card_id } => {
            decline_access_trigger(state, registry, card_id)
        }
        PlayerAction::PassPriority { side } => pass_priority_action(state, registry, side),
        PlayerAction::SubmitCorpTraceBid { amount } => submit_corp_trace_bid(state, registry, amount),
        PlayerAction::SubmitRunnerTraceBid { amount } => submit_runner_trace_bid(state, registry, amount),
        PlayerAction::AcceptPendingPaidChoice { cost_option_index } => {
            accept_pending_paid_choice(state, registry, cost_option_index)
        }
        PlayerAction::DeclinePendingPaidChoice => decline_pending_paid_choice(state, registry),
        PlayerAction::ResolvePendingChoice { option_index } => resolve_pending_choice(state, registry, option_index),
        PlayerAction::ToggleCardSelection { position } => toggle_card_selection(state, registry, position),
        PlayerAction::ConfirmCardSelection => confirm_card_selection(state, registry),
        PlayerAction::ChooseServerForPendingDecision { server } => {
            choose_server_for_pending_decision(state, registry, server)
        }
        PlayerAction::ChooseTriggerToResolve { index } => {
            choose_trigger_to_resolve(state, registry, index)
        }
        PlayerAction::ChooseNumber { amount } => {
            let mut next = state.clone();
            let events = pending_choice::resolve_choose_number(&mut next, registry, amount)?;
            Ok((next, events))
        }
        PlayerAction::ChooseCardName { card } => {
            let mut next = state.clone();
            let events = pending_choice::resolve_choose_card_name(&mut next, registry, card)?;
            Ok((next, events))
        }
    }
}

fn apply_action_once(
    state: &GameState,
    registry: &CardRegistry,
    action: PlayerAction,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    #[cfg(debug_assertions)]
    let _dispatched = dispatcher::audit::open();
    // Nothing is legal once the game is over — checked before every other
    // guard, so it holds regardless of what `win::end_game` may have left
    // and makes `legal_actions` empty for free (`current_actor`'s answer no
    // longer matters). See `RulesError::GameIsOver`.
    if let GamePhase::GameOver(winner) = state.phase {
        return Err(RulesError::GameIsOver { winner });
    }
    // A trace admits no "stays legal during this" exceptions (unlike a
    // PaidAbilityWindow, which lets RezIce/BreakSubroutine/ActivateAbility
    // through) — nothing else should happen until both bids are in. A
    // single centralized guard here is simpler and harder to miss than
    // threading a per-handler check through ~15 existing functions.
    if let Some(trace) = &state.active_trace
        && !matches!(action, PlayerAction::SubmitCorpTraceBid { .. } | PlayerAction::SubmitRunnerTraceBid { .. })
    {
        let awaiting = trace.awaiting();
        return Err(RulesError::ActionBlockedByActiveTrace { awaiting });
    }
    // A parked `PendingPaidChoice`/`PendingDecision` admits no "stays legal
    // during this" exceptions either, mirroring `active_trace`'s guard
    // above exactly — see `Effect::OfferPaidChoice`/`PresentChoice`'s doc
    // comments.
    if let Some(side) = state.pending_paid_choice.as_ref().map(|p| p.side)
        && !matches!(action, PlayerAction::AcceptPendingPaidChoice { .. } | PlayerAction::DeclinePendingPaidChoice)
    {
        return Err(RulesError::ActionBlockedByPendingPaidChoice { side });
    }
    if let Some(side) = pending_choice::pending_decision_chooser(state)
        && !matches!(
            action,
            PlayerAction::ResolvePendingChoice { .. }
                | PlayerAction::ToggleCardSelection { .. }
                | PlayerAction::ConfirmCardSelection
                | PlayerAction::ChooseServerForPendingDecision { .. }
                | PlayerAction::ChooseTriggerToResolve { .. }
                | PlayerAction::ChooseNumber { .. }
                | PlayerAction::ChooseCardName { .. }
        )
    {
        return Err(RulesError::ActionBlockedByPendingDecision { side });
    }
    // While something is parked for prevention, the only things either
    // player may do are use an ability that prevents it and pass — an
    // interrupt window admits nothing else (`rules::prevention`). Last of
    // the parked-state guards: a decision a "would" trigger parked is
    // answered first, by the actions its own guard above lets through.
    // `activate_ability` holds the other half, that the ability is an
    // interrupt.
    let answering_something_else =
        state.active_trace.is_some() || state.pending_paid_choice.is_some() || pending_choice::pending_decision_chooser(state).is_some();
    if state.pending_prevention.is_some()
        && !answering_something_else
        && !matches!(action, PlayerAction::ActivateAbility { .. } | PlayerAction::PassPriority { .. })
    {
        return Err(RulesError::ActionBlockedByPrevention);
    }
    // Classified before the match consumes `action` — read by the run guard
    // immediately below as well as by `open_post_action_window` at the end.
    let action_kind = classify_action(state, registry, &action);
    let finishes_action = counts_as_turn_action(state, registry, &action).then(|| same_action(state, registry, &action)).flatten();
    // "Take another **different** action" (MirrorMorph): while the
    // prohibition holds, an action already taken this turn is refused, so
    // the action list offers only the others (`continuous::cannot`).
    if let Some((_, same)) = finishes_action
        && state.this_turn.times_taken(same) > 0
        && continuous::cannot(state, registry, Prohibition::RepeatAnAction)
    {
        return Err(RulesError::ActionRepeated);
    }
    // Always Be Running's first [click]: a run, or a run event played,
    // while no action has been taken this turn — the `while` of the
    // prohibition its card declares.
    if finishes_action.is_some_and(|(side, _)| side == Side::Runner)
        && !runs_or_plays_a_run_event(registry, &action)
        && continuous::cannot(state, registry, Prohibition::SpendClickButToRun)
    {
        return Err(RulesError::FirstClickNotARun);
    }
    // The action a run in progress is part of, finished once the run is.
    let run_was_part_of = state.active_run.as_ref().map(|run| run.finishes);
    // A run is itself an action in progress: no basic action may begin until
    // it resolves. Neither of the per-handler guards catches this — `phase`
    // stays `Action(Runner)` for the whole run, so `require_phase` never
    // bites, and `require_no_window` only bites at the checkpoints a window
    // actually opens at (`RunPhase::Initiation`, `RunPhase::Success` and
    // `AccessPhase::SelectNextCard` deliberately aren't any). Centralized for
    // the same reason as the `active_trace` guard above, and keyed off
    // `classify_action` so a new `PlayerAction` must be classified before it
    // compiles. Sits last of the four: the parked-state guards above are the
    // more specific "nothing but this resolves" cases and own their own
    // rejections, and a trace can be active mid-run.
    //
    // Only *actions* are suspended — the basic ones and a card's [click]
    // ability (CR 5.2.2a: an action is completed before another begins).
    // Run sub-actions, `RezIce`, every other paid ability and priority
    // passes stay legal — a run is what paid ability windows exist for.
    // `BreakSubroutineWithClick` spends a click without being an action:
    // "Lose [click]" is not a trigger cost beginning with one (CR 5.2.1a).
    if state.active_run.is_some() && matches!(action_kind, ActionKind::Action) {
        return Err(RulesError::ActionBlockedByActiveRun);
    }
    // The [click] an action costs is paid before it does anything, and a
    // checkpoint follows (CR 1.16.3), so "the first time the Runner spends
    // 1 or more [click] during their turn" (Sundew) resolves ahead of the
    // run the action begins — the run Sundew's second sentence is about.
    // Announced for the turn's first action alone: "the first time" is
    // all any card prints of it, and a later action would only cost a
    // clone of the state. Every action `counts_as_turn_action` counts
    // costs at least one [click] (CR 5.2.1); one the handler refuses
    // refuses the whole action, this with it.
    let spent;
    let (state, mut spent_events) = match finishes_action {
        Some((side, _)) if state.this_turn.times(crate::dsl::Trigger::OnClicksSpent) == 0 => {
            let mut next = state.clone();
            let mut events = Vec::new();
            dispatcher::emit(&mut next, registry, &mut events, GameEvent::ClicksSpentOnAction { side })?;
            spent = next;
            (&spent, events)
        }
        _ => (state, Vec::new()),
    };
    let resolved = resolve_action(state, registry, action)?;

    // Fire anything a dispatch had to queue because a trigger parked a
    // decision partway through (see `dispatcher::fire_plan`). Placed here,
    // after every handler, for the same reason the `active_trace` guard
    // above is centralized: one call is simpler and harder to miss than
    // threading it through ~15 handlers — and this placement additionally
    // covers trace and prevention-window resolution, which a
    // `pending_choice`-only drain would miss.
    //
    // A no-op in the overwhelmingly common case: the queue is empty unless
    // a trigger actually parked something.
    let (mut next, mut events) = resolved;
    // Recorded beside the [click] it announces.
    if !spent_events.is_empty() {
        let at = usize::from(matches!(events.first(), Some(GameEvent::ClickSpent { .. })));
        events.splice(at..at, spent_events.drain(..));
    }
    // The Runner's [click] this action took while a run was under way —
    // spent on a bioroid's subroutine, lost to Eli 1.0's cost — once for
    // the action (Seidr Laboratories). A run the action began is not under
    // way as its click is spent (CR 6.3.4: the run begins once the server is
    // announced and its costs are paid).
    if state.active_run.is_some() {
        let gone: u32 = events
            .iter()
            .map(|event| match event {
                GameEvent::ClickSpent { side: Side::Runner } => 1,
                GameEvent::ClicksLost { side: Side::Runner, amount, .. } => *amount,
                _ => 0,
            })
            .sum();
        if gone > 0 {
            dispatcher::emit(&mut next, registry, &mut events, GameEvent::ClicksGoneDuringRun { side: Side::Runner, amount: gone })?;
        }
    }
    // The action is finished once its handler returned — what Petty Cash's
    // "have not finished an action yet this turn" counts. Before the drain:
    // a deferred trigger is part of the same action, not a new one.
    if let Some((side, action)) = finishes_action {
        turn_log::record_action_finished(&mut next, action, &state.this_turn);
        // The [click] this action spent, off its own record — a purge's
        // three, a draw's one (CR 5.2.5a). The third on one action is a
        // moment (Jeeves Model Bioroids), heard ahead of the action's end.
        let clicks = events.iter().filter(|event| matches!(event, GameEvent::ClickSpent { side: spender } if *spender == side)).count() as u32;
        if turn_log::record_clicks_spent(&mut next, action, clicks) {
            dispatcher::emit(&mut next, registry, &mut events, GameEvent::ThirdClickOnOneAction { side, action })?;
        }
        match next.active_run.as_mut() {
            // It began a run, or a breach: it is finished when that is.
            Some(run) if run_was_part_of.is_none() => run.finishes = Some(action),
            _ => dispatcher::action_finished(&mut next, registry, &mut events, side, action)?,
        }
    } else if let Some(Some(action)) = run_was_part_of
        && next.active_run.is_none()
    {
        dispatcher::action_finished(&mut next, registry, &mut events, Side::Runner, action)?;
    }
    events.extend(dispatcher::drain_deferred_triggers(&mut next, registry)?);
    // A prevention left parked behind a decision that has now been answered
    // moves on here (`prevention::settle`), and what it was holding up — the
    // rest of a `Sequence`, queued as a continuation — drains after it.
    while let Some(settled) = prevention::settle(&mut next, registry)? {
        events.extend(settled);
        events.extend(dispatcher::drain_deferred_triggers(&mut next, registry)?);
    }
    // A turn-begins ability that parked held up the rest of the turn's
    // beginning — the Corp's mandatory draw, then the window
    // (`turn::finish_turn_beginning`, a no-op unless that is where the
    // game stands).
    events.extend(crate::rules::turn::finish_turn_beginning(&mut next, registry)?);
    // And a `before_first_turn` effect that parked held up the first turn
    // (`setup::finish_before_first_turn`, a no-op unless the game stands
    // before it).
    events.extend(crate::rules::setup::finish_before_first_turn(&mut next, registry)?);
    // What a host's cost set aside and the effect left is trashed (CR
    // 9.5.5, at the next checkpoint), once nothing it waits on is parked.
    ability::trash_set_aside_by_host(&mut next, &mut events);
    // The standing checks once more, for whatever changed them without an
    // event a card can hear — agenda points moved by a card's text, a
    // unique card turned faceup by one. After the drain: a deferred trigger
    // is part of this action.
    events.extend(checkpoint::state_based(&mut next, registry, None));
    // A static condition that is true now is marked pending and resolves
    // with this action (CR 9.6.7a) — Parasite trashing its host — then the
    // standing checks once more for what that changed.
    if checkpoint::static_conditions(&mut next, registry) {
        events.extend(dispatcher::drain_deferred_triggers(&mut next, registry)?);
        events.extend(checkpoint::state_based(&mut next, registry, None));
    }

    // The run's ICE list follows the board (`run::reconcile_ice`): a
    // handler or a deferred trigger may have installed, trashed, rezzed,
    // derezzed or swapped ICE on the attacked server. After the drain for
    // the same reason `memory::refresh` is. If that moved the run — the ICE
    // being encountered left play — it landed on a fresh checkpoint that
    // needs its window, exactly as a `ContinueRun` would give it.
    if let Some(moved) = run::reconcile_ice(&mut next, registry)? {
        events.extend(moved);
        events.extend(paid_ability::open_window_if_at_checkpoint(&mut next, registry));
    }

    // Refresh the Runner's memory report from what is now installed. Placed
    // here for the same reason as the drain above: memory is derived from
    // the board (`rules::memory`), and one call after every handler cannot
    // be forgotten the way a refund threaded through each of the five paths
    // a rig card leaves play by could. It runs after the drain because a
    // deferred trigger can itself trash or install a rig card.
    memory::refresh(&mut next, registry);
    // The memory-limit checkpoint, right after the report it reads: a
    // console trashed by the handler or by a deferred trigger can leave
    // more memory in use than exists, and the Runner must then trash a
    // program (`rules::memory::enforce_limit`). Ahead of the post-action
    // window so that window's "is anything blocked" check sees the parked
    // decision rather than opening over it.
    events.extend(memory::enforce_limit(&mut next, registry)?);
    events.extend(resume_run(&mut next, registry)?);
    // A run is an action still resolving (CR 5.2.2a), finished by whichever
    // step ended it, and the window after an action follows it (5.7.1e).
    let finished_a_run = state.active_run.is_some() && next.active_run.is_none();
    events.extend(open_post_action_window(&mut next, registry, &action_kind, finished_a_run));
    // A revealed card is visible "until the entire ability is finished
    // resolving" (CR 1.21.6): with nothing parked and nothing queued,
    // every ability this action began has finished.
    if !next.is_resolution_blocked() && next.deferred_triggers.is_empty() && next.pending_payment.is_none() {
        next.revealed.clear();
    }
    #[cfg(debug_assertions)]
    dispatcher::audit::check(&next, &events);
    Ok((next, events))
}

/// Opens a `WindowCheckpoint::PostAction` if the action just resolved was an
/// action and the opponent has something to do in the window.
///
/// The rules give both players a paid ability window after each action,
/// before the next (CR 5.6.2a, 5.7.1e), and the Corp may rez what is not
/// ice in both. Only the **opponent's** half is missing here: the acting
/// player can already fire their own paid abilities throughout
/// `Action(side)` (see `activate_ability`), and the Corp rez in its own
/// (`rez_ice`), so a window that nobody but the acting player could use
/// would be pure overhead.
///
/// Every guard below is load-bearing:
/// - **an action** — a basic one or a card's [click] ability, or the run
///   one began, when it ends (`finished_a_run`: its last step is not an
///   action, but the run was one); other run steps, priority passes,
///   other paid abilities and decision resolutions are not actions and
///   open nothing. This is also what stops a cascade: closing a window is
///   a `PassPriority`, which is not an action, so it cannot open another.
/// - **no run, no window, nothing parked, not over** — those flows own
///   their own checkpoints; layering one on top would strand them.
/// - **the opponent has something to do** — a paid ability they could use
///   (`paid_ability::has_usable_paid_ability`), or, for the Corp on the
///   Runner's turn, a card that is not ice it could rez
///   (`corp_could_rez_in_a_window`). The second is the (R) of 5.7.1e: the
///   window used to be opened for paid abilities only, so a Corp with an
///   upgrade to rez had no moment between the Runner's actions to rez it
///   (Rules Conformance D3).
fn open_post_action_window(
    state: &mut GameState,
    registry: &CardRegistry,
    kind: &ActionKind,
    finished_a_run: bool,
) -> Vec<GameEvent> {
    if !matches!(kind, ActionKind::Action) && !finished_a_run {
        return Vec::new();
    }
    let GamePhase::Action(side) = state.phase else { return Vec::new() };
    if state.active_run.is_some() || state.paid_ability_window.is_some() || state.is_resolution_blocked() {
        return Vec::new();
    }
    let opponent = side.other();
    let something_to_do = paid_ability::has_usable_paid_ability(state, registry, opponent)
        || (opponent == Side::Corp && corp_could_rez_in_a_window(state, registry));
    if !something_to_do {
        return Vec::new();
    }
    // Active player first, matching `open_window`'s convention.
    vec![paid_ability::open_window_for(state, side, WindowCheckpoint::PostAction { side })]
}

/// Whether the Corp has an installed card that is not ice it could rez in
/// a (R) window: facedown, of a type that is rezzed (an agenda only under
/// BANGUN), and priced within what it could pay — `rez_price`, the number
/// `rez_install` charges. A card with ways of its own to pay for its rez
/// counts without pricing them; it over-approximates in the direction
/// `has_usable_paid_ability` does, where an empty window costs two passes
/// and a missing one costs the Corp a rez the rules give it.
fn corp_could_rez_in_a_window(state: &GameState, registry: &CardRegistry) -> bool {
    state.corp.installed.iter().filter(|card| !card.rezzed).any(|card| {
        let Some(def) = registry.get(&card.card) else { return false };
        let rezzable = match def.card_type {
            CardType::Asset | CardType::Upgrade => true,
            CardType::Agenda => corp_may_install_agendas_faceup(state, registry),
            _ => false,
        };
        rezzable && (!def.rez_alternatives.is_empty() || {
            let (cost, available) = rez_price(state, registry, card.install_id, true, 0);
            available >= cost
        })
    })
}

/// Whether a `PlayerAction` is an *action* in the rules' sense (CR 5.2.1)
/// — the thing a post-action paid-ability window follows, and the thing an
/// active run suspends (`apply_action`'s `ActionBlockedByActiveRun` guard).
///
/// Deliberately an exhaustive `match` rather than a check for a
/// `ClickSpent` event: exhaustive so that adding a `PlayerAction` fails to
/// compile here and forces a decision, and explicit because spending a
/// click is not what makes an action. `ActivateAbility` is read off the
/// ability: one whose trigger cost begins with [click] is an action (CR
/// 9.5.2a — Telework Contract, Regolith Mining License, Topan), every
/// other paid ability is not. The click-cost abilities used to be `Other`,
/// on the ground that a run suspends actions and not click-spending, which
/// let a Runner use Pennyshaver mid-run and either player use Telework
/// Contract inside the other's window.
enum ActionKind {
    Action,
    Other,
}

/// Whether `action` is an *action* in the rules' sense — one of the things
/// a player spends their turn on — for `TurnLog::actions_finished`.
/// Every action `classify_action` names, and a run; not scoring, which
/// `classify_action` groups with the actions only for its window and run
/// guards.
fn counts_as_turn_action(state: &GameState, registry: &CardRegistry, action: &PlayerAction) -> bool {
    match action {
        PlayerAction::ScoreAgenda { .. } => false,
        PlayerAction::InitiateRun { .. } => true,
        other => matches!(classify_action(state, registry, other), ActionKind::Action),
    }
}

/// The basic action to run a server, or to play a run event — the two a
/// first [click] may go to under `Prohibition::SpendClickButToRun`.
fn runs_or_plays_a_run_event(registry: &CardRegistry, action: &PlayerAction) -> bool {
    match action {
        PlayerAction::InitiateRun { .. } => true,
        PlayerAction::PlayEvent { card_id } => registry.get(card_id).is_some_and(|definition| definition.subtypes.contains(&crate::dsl::CardSubtype::Run)),
        _ => false,
    }
}

/// Who took `action` and which action it was, for "that action" (CR
/// 5.2.5a, `turn_log::SameAction`) — asked only of what
/// `counts_as_turn_action` counts, each of which is taken by the active
/// player in their action phase.
fn same_action(state: &GameState, registry: &CardRegistry, action: &PlayerAction) -> Option<(Side, turn_log::SameAction)> {
    use turn_log::SameAction;
    let GamePhase::Action(side) = state.phase else { return None };
    let same = match action {
        PlayerAction::GainCreditClick { .. } => SameAction::GainCredit,
        PlayerAction::DrawCardClick { .. } => SameAction::Draw,
        PlayerAction::InstallCard { .. }
        | PlayerAction::InstallHardware { .. }
        | PlayerAction::InstallProgram { .. }
        | PlayerAction::InstallResource { .. }
        | PlayerAction::InstallProgramOnIce { .. } => SameAction::Install,
        PlayerAction::PlayEvent { .. } | PlayerAction::PlayOperation { .. } => SameAction::Play,
        PlayerAction::AdvanceCard { .. } => SameAction::Advance,
        PlayerAction::RemoveTag => SameAction::RemoveTag,
        PlayerAction::TrashResource { .. } => SameAction::TrashResource,
        PlayerAction::PurgeVirusCounters => SameAction::Purge,
        PlayerAction::InitiateRun { .. } => SameAction::Run,
        PlayerAction::ActivateAbility { target, ability_index } => SameAction::Ability { install: *target, index: u8::try_from(*ability_index).ok()? },
        PlayerAction::ActivateHandAbility { card_id, ability_index } => SameAction::FromHand {
            card: registry.get(card_id).and_then(|def| def.built_from).map_or(0, |id| id.0),
            index: u8::try_from(*ability_index).ok()?,
        },
        _ => return None,
    };
    Some((side, same))
}

/// Whether the paid ability `ActivateAbility { target, ability_index }`
/// names is an action (`AbilityDef::is_action`). `false` for a target or
/// index that names nothing, which `activate_ability` then refuses on its
/// own terms.
fn ability_is_action(state: &GameState, registry: &CardRegistry, target: InstallId, ability_index: usize) -> bool {
    crate::rules::active::ability_at(state, registry, target, ability_index)
        .and_then(|(card, index)| registry.get(card)?.abilities.get(index))
        .is_some_and(AbilityDef::is_action)
}

fn classify_action(state: &GameState, registry: &CardRegistry, action: &PlayerAction) -> ActionKind {
    match action {
        PlayerAction::GainCreditClick { .. }
        | PlayerAction::DrawCardClick { .. }
        | PlayerAction::InstallCard { .. }
        | PlayerAction::InstallHardware { .. }
        | PlayerAction::InstallProgram { .. }
        | PlayerAction::InstallResource { .. }
        | PlayerAction::InstallProgramOnIce { .. }
        | PlayerAction::PlayEvent { .. }
        | PlayerAction::PlayOperation { .. }
        | PlayerAction::AdvanceCard { .. }
        | PlayerAction::RemoveTag
        | PlayerAction::TrashResource { .. }
        | PlayerAction::PurgeVirusCounters => ActionKind::Action,

        // Every ability used from the hand is an action (`validate`).
        PlayerAction::ActivateHandAbility { .. } => ActionKind::Action,

        PlayerAction::ActivateAbility { target, ability_index } => {
            if ability_is_action(state, registry, *target, *ability_index) {
                ActionKind::Action
            } else {
                ActionKind::Other
            }
        }

        // Scoring costs no click and is not an action in the rules' sense,
        // but it shares both consequences of the classification: it
        // cannot happen while a run is in progress, and the Runner gets a
        // window to respond after it — which is where "when the Corp
        // scores an agenda" reactions live. Grouped here for those two
        // guards, not for the click.
        PlayerAction::ScoreAgenda { .. } => ActionKind::Action,

        // `InitiateRun` is a click action, but the run it starts owns the
        // checkpoints from here on. Classifying it `Other` also keeps the
        // central run guard off it: starting a second run is
        // `initiate_run`'s own `RunAlreadyInProgress`, a more specific
        // rejection than `ActionBlockedByActiveRun`.
        PlayerAction::InitiateRun { .. }
        // Run sub-actions, not actions.
        | PlayerAction::ContinueRun
        | PlayerAction::JackOut
        | PlayerAction::CompleteRun
        | PlayerAction::BreakSubroutineWithClick { .. }
        | PlayerAction::SelectCardToAccess { .. }
        | PlayerAction::StealAgenda { .. }
        | PlayerAction::TrashAccessedCard { .. }
        | PlayerAction::PassAccessedCard { .. }
        | PlayerAction::PayAccessTrigger { .. }
        | PlayerAction::DeclineAccessTrigger { .. }
        // Rez is not an action.
        | PlayerAction::RezIce { .. }
        // Turn structure and priority — each owns its own checkpoint.
        | PlayerAction::EndTurn
        | PlayerAction::DiscardCard { .. }
        | PlayerAction::KeepHand
        | PlayerAction::TakeMulligan
        | PlayerAction::PassPriority { .. }
        // Resolutions of something already parked.
        | PlayerAction::SubmitCorpTraceBid { .. }
        | PlayerAction::SubmitRunnerTraceBid { .. }
        | PlayerAction::AcceptPendingPaidChoice { .. }
        | PlayerAction::DeclinePendingPaidChoice
        | PlayerAction::ResolvePendingChoice { .. }
        | PlayerAction::ToggleCardSelection { .. }
        | PlayerAction::ConfirmCardSelection
        | PlayerAction::ChooseServerForPendingDecision { .. }
        | PlayerAction::ChooseTriggerToResolve { .. }
        | PlayerAction::ChooseNumber { .. }
        | PlayerAction::ChooseCardName { .. } => ActionKind::Other,
    }
}

/// The Runner's access decisions belong to the Runner's turn, with one
/// exception: an access a Corp card's text gives the Runner on the Corp's
/// own turn (Hangeki's "the Runner may access that card"), which is always
/// outside a breach. Gating every access action on `Action(Runner)` would
/// leave that access with no player able to act; widening the gate to "any
/// access in progress" is exact, because only an access outside a breach can
/// be in progress on the Corp's turn — a run cannot be.
fn require_runner_accessing(state: &GameState) -> Result<(), RulesError> {
    if run::accessing_outside_the_runners_turn(state) {
        return Ok(());
    }
    require_phase(state, GamePhase::Action(Side::Runner))
}

fn require_phase(state: &GameState, expected: GamePhase) -> Result<(), RulesError> {
    if state.phase != expected {
        return Err(RulesError::WrongPhase { expected, actual: state.phase });
    }
    Ok(())
}

fn spend_click(state: &mut GameState, side: Side) -> Result<(), RulesError> {
    let resources = state.resources_mut(side);
    let available = resources.clicks.0;
    resources.clicks = resources
        .clicks
        .spend(1)
        .ok_or(RulesError::NotEnoughClicks {
            side,
            available,
            requested: 1,
        })?;
    Ok(())
}

fn gain_credit_click(
    state: &GameState,
    registry: &CardRegistry,
    side: Side,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    spend_click(&mut next, side)?;
    next.resources_mut(side).credits = next.resources(side).credits.gain(1);

    let mut events = vec![GameEvent::ClickSpent { side }, GameEvent::CreditsGained { side, amount: 1 }];
    // CPC Generator's "spends [click] to gain 1[credit] (not through a
    // card effect)": the basic action's own moment, as the draw has one.
    dispatcher::emit(&mut next, registry, &mut events, GameEvent::BasicCreditActionTaken { side })?;
    Ok((next, events))
}

fn draw_card_click(state: &GameState, registry: &CardRegistry, side: Side) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    // See `PlayerAction::DrawCardClick { side: Side::Runner }`: the Corp's click-draw from an empty
    // R&D is refused rather than resolved as a deck-out. The Runner's is
    // *not* refused: a Runner never decks out, so clicking to draw from an
    // empty stack spends the click and draws nothing — the asymmetry is the
    // rules', not an oversight.
    if side == Side::Corp && state.corp.r_and_d.is_empty() {
        return Err(RulesError::EmptyZone { side, zone: crate::dsl::StackZone::RAndD });
    }
    let mut next = state.clone();
    spend_click(&mut next, side)?;

    let mut events = vec![GameEvent::ClickSpent { side }];
    match side {
        // Announced first, as every draw is (The Class Act's and Daily
        // Business Show's "you would draw"), and drawn once what heard it
        // is done — here, or after a selection it parked
        // (`prevention::settle`).
        Side::Runner => {
            let mut ctx = ability::ResolutionContext::for_card(None);
            events.extend(ability::runner_would_draw(&mut next, registry, 1, &mut ctx)?);
        }
        Side::Corp => {
            let mut ctx = ability::ResolutionContext::for_card(None);
            events.extend(ability::corp_would_draw(&mut next, registry, 1, &mut ctx)?);
        }
    }

    // The card drawn, when the draw finished here: the one the hand
    // gained, which every draw puts last.
    let hand = |state: &GameState| match side {
        Side::Corp => state.corp.hq.clone(),
        Side::Runner => state.runner.grip.clone(),
    };
    let card = (hand(&next).len() == hand(state).len() + 1).then(|| hand(&next).last().cloned()).flatten();
    let basic_draw_event = GameEvent::BasicDrawActionTaken { side, card };
    dispatcher::emit(&mut next, registry, &mut events, basic_draw_event)?;

    Ok((next, events))
}

fn install_card(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    zone: TargetZone,
    slot: InstallSlot,
    trash_first: bool,
    host: Option<InstallId>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    // Onto a Corp card that may host it (CR 1.13.6a), in that card's server
    // and root — never trashing first, since it is no card in the root.
    if let Some(host) = host {
        let card_def = registry.get(&card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
        let at_host = state.find_corp_install(host).is_some_and(|place| place.server == zone && place.slot == InstallSlot::Root);
        if trash_first || slot != InstallSlot::Root || !at_host || !continuous::may_install_onto(state, registry, card_def, host) {
            return Err(RulesError::CannotInstallOnto { card: card_id, host });
        }
    }
    let mut next = state.clone();
    spend_click(&mut next, side)?;

    let position = next
        .corp
        .hq
        .iter()
        .position(|c| *c == card_id)
        .ok_or_else(|| RulesError::CardNotInHand {
            side,
            card: card_id.clone(),
        })?;
    next.corp.hq.remove(position);

    let mut events = vec![GameEvent::ClickSpent { side }];
    events.extend(place_corp_card(&mut next, registry, card_id, zone, slot, true, 0, trash_first, true, 0, host)?);
    Ok((next, events))
}

/// The placement half every Corp install shares — `install_card` (the
/// click action) and `pending_choice::resolve_choose_server`'s install
/// branch (`Effect::PromptInstallCorpCard`, Ansel 1.0): type/slot
/// validation, the like cards trashed first (`install_trash`: the forced
/// ones always, the Corp's own picks when `trash_first`), the
/// per-protecting-ICE install tax (when `pay_cost`, less `discount` —
/// Mercia B4LL4RD's "paying 1[c] less"), the unique rule, the outermost
/// ICE insertion, and the `CardInstalled` event with its identity dispatch.
/// The caller owns getting the card *out* of wherever it was (HQ by id, an
/// origin zone by position) and its own guards.
#[allow(clippy::too_many_arguments)]
pub(crate) fn place_corp_card(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    zone: TargetZone,
    slot: InstallSlot,
    pay_cost: bool,
    discount: u32,
    trash_first: bool,
    from_hq: bool,
    inward: u32,
    host: Option<InstallId>,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Corp;
    // The registry lookup stays even though the printed cost is not paid
    // here: a card the engine cannot describe is not installable.
    let card_def = registry.get(&card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    // A new remote past A Teia: IP Recovery's "Limit 2 remote servers":
    // the install is refused, whoever offered it.
    if let ServerId::Remote(n) = zone
        && !super::legal_actions::existing_remote_ids(next).contains(&n)
        && !super::legal_actions::may_add_remote(next, registry)
    {
        return Err(RulesError::RemoteServerLimit { limit: crate::rules::continuous::remote_server_limit(next, registry).unwrap_or(0) });
    }
    // The slot must fit the card. `install_card_candidates` only ever
    // offers matching pairs, but `apply_action` is the authority, not
    // `legal_actions` (AGENTS.md): a remote client submits here directly,
    // and without this an agenda in an ICE slot became a 0-strength barrier
    // the run encountered. Agendas and assets are remote-only; upgrades may
    // root on a central.
    // Unscheduled Maintenance's "The Corp cannot install more than 1 piece
    // of ice each turn": refused here, whoever offered the install.
    if matches!(card_def.card_type, CardType::Ice(_)) && continuous::cannot(next, registry, Prohibition::InstallIce) {
        return Err(RulesError::IceInstallProhibited);
    }
    match (slot, &card_def.card_type) {
        (InstallSlot::Ice, CardType::Ice(_)) | (InstallSlot::Root, CardType::Upgrade) => {}
        // Ice installed onto a card that hosts it (Awakening Center) sits
        // in its host's root and protects nothing: no ice install cost, and
        // no position among the server's ice (CR 1.13.6a).
        (InstallSlot::Root, CardType::Ice(_)) if host.is_some() => {}
        (InstallSlot::Ice, _) => return Err(RulesError::CardTypeMismatch { card: card_id, expected: "ice" }),
        (InstallSlot::Root, CardType::Agenda | CardType::Asset) => {
            if !matches!(zone, ServerId::Remote(_)) {
                return Err(RulesError::NotInstallableInCentralServer { card: card_id });
            }
        }
        (InstallSlot::Root, _) => {
            return Err(RulesError::CardTypeMismatch { card: card_id, expected: "an agenda, asset or upgrade" });
        }
    }
    // The Red Room's "Central server only."
    if !card_def.may_be_installed_in(zone) {
        return Err(RulesError::InstallRestricted { card: card_id });
    }
    // Step 8.5.16c, before the cost: a remote holds one agenda or asset
    // and a root one region, so the old one goes (CR 8.5.6a, 3.6.5d), and
    // with `trash_first` whatever else the Corp picks. The second region
    // was refused until Rules Conformance B, and the agenda-or-asset
    // install-over was the only trash an install made.
    // Asked before anything is trashed: an install over the only card of
    // a remote leaves a remote of one card, and that server was not
    // created (CR 8.5.16e).
    let creates = creates_server(next, zone);
    // A card hosted on another (Worlds Plaza's) is not in the root for
    // the one asset or agenda a remote holds, so it trashes nothing.
    let mut events = match host {
        Some(_) => Vec::new(),
        None => crate::rules::install_trash::before_corp_install(next, registry, &card_id, card_def, zone, slot, trash_first)?,
    };
    // Installing costs the Corp nothing for an agenda, asset or upgrade,
    // and 1[c] per piece of ICE already protecting the server for ICE —
    // the printed `cost` is the *rez* cost and is paid by `rez_ice`. This
    // used to pay `card_def.cost` here as well, so every Corp card cost
    // double and the escalating ICE tax did not exist (ROADMAP Rules
    // Audit T3).
    // A root install has no install cost (CR 1.16.6c), but the table may
    // add one as an additional cost (Diwan's server), which a hosted card
    // is not installed in the root of.
    let install_cost = match (pay_cost, slot) {
        (true, InstallSlot::Ice) => continuous::ice_install_cost(next, registry, zone).saturating_sub(discount),
        (true, InstallSlot::Root) if host.is_none() => continuous::additional_install_cost_in(next, registry, zone).saturating_sub(discount),
        _ => 0,
    };
    if install_cost > 0 {
        let purpose = if slot == InstallSlot::Ice { Purpose::InstallIce(card_def, zone) } else { Purpose::Install(card_def) };
        events.extend(ability::pay_cost(next, registry, side, &Cost::Credits(install_cost), purpose, Some(&card_id))?);
    }
    let install_id = next.allocate_install_id();
    let new_card = InstalledCard {
        card: card_id.clone(),
        install_id,
        server: zone,
        slot,
        // "Install only faceup." — installed faceup without a rez: no rez
        // cost and no `OnRez` (CR 3.2.3a: neither rezzed nor unrezzed),
        // written as the one flag a faceup Corp install has.
        rezzed: card_def.installs_faceup,
        advancement_tokens: 0,
        counters: 0,
        installed_this_turn: true,
        seen_by_runner: false,
        this_turn: Default::default(),
        host,
    };
    // New ICE is installed in the **outermost** position (Null Signal
    // Games' install rule): `corp.installed`'s vec order per server is
    // outermost-to-innermost (`run::start_run` reads it positionally, and
    // position 0 is approached first), so the new piece goes in front of
    // the server's existing ICE, not at the end. Appending — what this
    // did for every install until the fidelity audit — put each new ICE
    // *innermost*, silently reversing the approach order of every stacked
    // server. Root installs have no order and simply append; Brân 1.0's
    // "directly inward from this ice" pins its own position via
    // `Effect::InstallFromZoneIgnoringCost::insert_after` instead.
    //
    // "In any position" (CR 6.2.2d, Timely Public Release) is `inward`:
    // that many of the server's pieces of ice stay outward of the new one,
    // so 0 is the outermost position above and the count the innermost,
    // directly after the last of them. Every other install passes 0.
    let ice_here: Vec<usize> = if slot == InstallSlot::Ice {
        next.corp.installed.iter().enumerate().filter(|(_, c)| c.server == zone && c.slot == InstallSlot::Ice).map(|(index, _)| index).collect()
    } else {
        Vec::new()
    };
    match (ice_here.get(inward as usize), ice_here.last()) {
        (Some(&index), _) => next.corp.installed.insert(index, new_card),
        (None, Some(&innermost)) => next.corp.installed.insert(innermost + 1, new_card),
        (None, None) => next.corp.installed.push(new_card),
    }
    if creates {
        dispatcher::emit(next, registry, &mut events, GameEvent::ServerCreated { server: zone })?;
    }
    let installed_event = GameEvent::CardInstalled {
        side,
        install: install_id,
        card: Some(card_id),
        server: zone,
        from_hq,
    };

    // Haas-Bioroid: Engineering the Future-style identity reaction — "the
    // first time each turn" is `first_each_turn` on the identity's own
    // `TriggeredEffect`, judged in the listener scan, so this dispatch is
    // unconditional here.
    dispatcher::emit(next, registry, &mut events, installed_event)?;

    Ok(events)
}

/// Whether a card installed into `zone` now would create it (CR 8.5.16e:
/// "If the card is to be the first card in the root of or protecting a new
/// remote server, that server is created") — a remote nothing is installed
/// in. Asked before the install, by each place a Corp card is installed,
/// which then emits `GameEvent::ServerCreated` (Turtlebacks).
pub(crate) fn creates_server(state: &GameState, zone: TargetZone) -> bool {
    matches!(zone, ServerId::Remote(_)) && !state.corp.installed.iter().any(|installed| installed.server == zone)
}

/// Every server `card_def` could legally and affordably be installed into
/// right now — the offer `Effect::PromptInstallCorpCard` parks as
/// `PendingDecision::ChooseServer::allowed_servers`. Agendas and assets
/// are remote-only; ICE and upgrades may also take a central. An ICE
/// destination whose per-protecting-ICE tax the Corp cannot pay is not
/// offered at all — a fresh remote is always free, so the offer is never
/// empty for an installable type. Computed at park time and safe to trust
/// at resolution: a parked decision blocks every other action, so nothing
/// can change in between.
pub(crate) fn corp_install_destinations(state: &GameState, registry: &CardRegistry, card_def: &crate::dsl::CardDefinition, ignore_costs: bool, discount: u32) -> Vec<ServerId> {
    // Signal Jamming's "cards cannot be installed": nowhere to offer.
    if continuous::cannot(state, registry, Prohibition::CorpInstall) {
        return Vec::new();
    }
    // Unscheduled Maintenance: no more ice this turn, so nowhere for it.
    if matches!(card_def.card_type, CardType::Ice(_)) && continuous::cannot(state, registry, Prohibition::InstallIce) {
        return Vec::new();
    }
    let existing = super::legal_actions::existing_remote_ids(state);
    let mut remotes: Vec<ServerId> = existing.iter().copied().map(ServerId::Remote).collect();
    if super::legal_actions::may_add_remote(state, registry) {
        remotes.push(ServerId::Remote(super::legal_actions::fresh_remote_id(&existing)));
    }
    // A root destination the table taxes (Diwan) is offered only where the
    // Corp can pay, as an ice destination is.
    let affordable_root = |zones: &mut Vec<ServerId>| {
        if !ignore_costs {
            zones.retain(|zone| {
                let cost = continuous::additional_install_cost_in(state, registry, *zone).saturating_sub(discount);
                cost == 0 || cost <= state.corp.resources.credits.0 || cost <= payment::available(state, registry, Side::Corp, Purpose::Install(card_def))
            });
        }
    };
    match card_def.card_type {
        CardType::Agenda | CardType::Asset => {
            let mut zones = remotes;
            affordable_root(&mut zones);
            zones
        }
        CardType::Upgrade => {
            let mut zones = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
            zones.extend(remotes);
            zones.retain(|zone| card_def.may_be_installed_in(*zone));
            affordable_root(&mut zones);
            zones
        }
        CardType::Ice(_) => {
            let mut zones = vec![ServerId::Hq, ServerId::RnD, ServerId::Archives];
            zones.extend(remotes);
            // Priced as `place_corp_card` prices it, discount and all:
            // before Reanimation Protocol's 10[credit] the only discount
            // was Mercia B4LL4RD's 1[credit], and a server that discount
            // made affordable was not offered.
            if !ignore_costs {
                // The pool first: `available` scans every source, and this
                // is asked for every piece of ice in HQ on every action list.
                zones.retain(|zone| {
                    let cost = continuous::ice_install_cost(state, registry, *zone).saturating_sub(discount);
                    cost <= state.corp.resources.credits.0 || cost <= payment::available(state, registry, Side::Corp, Purpose::InstallIce(card_def, *zone))
                });
            }
            zones
        }
        _ => Vec::new(),
    }
}

/// How many pieces of ICE already protect `server` — the install cost of
/// the next one.
pub(crate) fn ice_protecting(state: &GameState, server: TargetZone) -> u32 {
    state.corp.installed.iter().filter(|c| c.server == server && c.slot == InstallSlot::Ice).count() as u32
}

fn rez_ice(
    state: &GameState,
    registry: &CardRegistry,
    ice: InstallId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    // The install is resolved first, and the card's identity comes *from*
    // it — the caller names a position on the table, not a card, so
    // everything below works from what is actually installed there.
    let installed = state.corp.installed.iter().find(|c| c.install_id == ice).ok_or(RulesError::InstallNotFound(ice))?;
    if installed.rezzed {
        return Err(RulesError::AlreadyRezzed { card: installed.card.clone() });
    }
    let ice_id = installed.card.clone();
    let card_def = registry
        .get(&ice_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(ice_id.clone()))?;

    // When a card may be rezzed depends on what it is. ICE is rezzed only
    // while the Runner is approaching *that* ICE — never on the Corp's own
    // turn, never at some other window. Assets and upgrades are rezzed
    // whenever the Corp has priority in their own action phase, or in a
    // window marked (R) (CR 9.2.7c): every one the engine opens but the
    // encounter's (6.9.3b) — and there is none in a breach (7.2). This used to let ICE be rezzed
    // at any of those moments too (ROADMAP Rules Audit T10), which is how
    // a heuristic Corp rezzed its whole board pre-emptively at home.
    // Rime's "during runs against this server, you can rez this ice any
    // time you could rez non-ice cards" (`continuous::rezzed_as_non_ice`)
    // adds those moments to its approach, so it falls through to them.
    let is_ice = matches!(card_def.card_type, CardType::Ice(_));
    let approached = state.active_run.as_ref().is_some_and(|run| run.phase == RunPhase::ApproachIce && run.ice.get(run.position).is_some_and(|at| at.install_id == ice));
    if is_ice && !approached && !continuous::rezzed_as_non_ice(state, registry, ice) {
        return Err(RulesError::IceNotBeingApproached { card: ice_id });
    }
    if !(is_ice && approached) {
        if state.paid_ability_window.is_none() {
            require_phase(state, GamePhase::Action(side))?;
        } else if !paid_ability::window_permits_rez(state) {
            return Err(RulesError::NotPermittedInThisWindow);
        }
    }
    // An agenda is never flipped faceup on the table — except under
    // BANGUN: When Disaster Strikes, whose "you may install agendas
    // faceup" is modelled as permission to rez one (see
    // `CardDefinition::may_install_agendas_faceup`). Nothing rejected this
    // before, so *any* Corp could turn an installed agenda faceup for
    // nothing: an agenda's printed `cost` is 0, and the branch above lets
    // a non-ice card rez in the Corp's own action phase.
    if card_def.card_type == CardType::Agenda && !corp_may_install_agendas_faceup(state, registry) {
        return Err(RulesError::CardTypeMismatch { card: ice_id, expected: "rezzable" });
    }

    let mut next = state.clone();
    // The card's own ways to pay for its rez (`rez_alternatives`) are
    // read by `rez_install`, the one door, so a card's text that rezzes a
    // card and pays for it meets them as this action does.
    let events = rez_install(&mut next, registry, ice, true, 0)?;
    // Rez stays priority-independent (either side can act regardless of
    // whose priority it currently is), but still gives the other side a
    // fresh chance to respond if a window is open — Netrunner/Null Signal
    // Games priority rule 4.
    paid_ability::note_window_action(&mut next, side);
    Ok((next, events))
}

/// Whether the Corp's identity permits rezzing an installed agenda —
/// BANGUN's "you may install agendas faceup".
fn corp_may_install_agendas_faceup(state: &GameState, registry: &CardRegistry) -> bool {
    state
        .corp
        .identity
        .as_ref()
        .and_then(|id| registry.get(id))
        .is_some_and(|def| def.may_install_agendas_faceup)
}

/// What rezzing `ice` would cost right now and what the Corp could put
/// towards it: `(cost, available, whether a region's hosted credits count)`.
///
/// Split out of `rez_priced` because `rez_install` has to price each of a
/// card's `rez_alternatives` *before* offering it. Offering one the Corp
/// cannot complete is not a harmless dead end: `Effect::RezInstalled` is
/// lenient, so the rez would quietly not happen while the action counted
/// as applied — a random Corp then re-rezzes the same ice forever. The
/// view-path sweep found exactly that at seed 19 (Pork Chops, Biawak with
/// nothing to forfeit) as `BudgetExhausted` after 10,000 actions. It also
/// stops the Corp from forfeiting an agenda for a rez it then cannot pay
/// the rest of.
fn rez_price(
    state: &GameState,
    registry: &CardRegistry,
    ice: InstallId,
    pay_cost: bool,
    discount: u32,
) -> (u32, u32) {
    let Some(installed) = state.corp.installed.iter().find(|c| c.install_id == ice) else { return (0, 0) };
    let Some(card_def) = registry.get(&installed.card) else { return (0, 0) };
    // What the table adds while it stands (Fransofia Ward) and what is
    // lingering (Tread Lightly), never allowed to take the cost below 0.
    let added = continuous::rez_cost_delta(state, registry, ice);
    let rez_cost = if pay_cost {
        // A discount past any price is the whole of it (Ob Superheavy
        // Logistics' "ignoring credit costs" is `u32::MAX`), never a wrap.
        (card_def.cost as i32 + added).max(0).saturating_sub(i32::try_from(discount).unwrap_or(i32::MAX)).max(0) as u32
    } else {
        0
    };
    // What the Corp could put towards it is `rules::payment`'s answer for
    // a rez of *this* install — the credit pool, and the hosted credits of
    // a region in its server that says so (Mahkota Langit Grid).
    (rez_cost, payment::available(state, registry, Side::Corp, Purpose::Rez(ice)))
}

/// Flips an installed Corp card faceup and pays for it — the half of
/// `rez_ice` that is not about *when* a rez is allowed, shared with
/// `Effect::RezInstalled` (Send a Message rezzing for free, Mycoweb
/// rezzing 2[c] cheaper) and the install-and-rez of
/// `PromptInstallCorpCard` (Reanimation Protocol). The timing rules stay
/// in the action handler: a card effect rezzes ice the Runner is not
/// approaching, which is exactly what `rez_ice` must refuse.
///
/// `pay_cost: false` is "ignoring all costs" — CR 1.16.5c: "all elements
/// of the relevant cost are removed, including additional costs" — so
/// nothing is paid, Bloop's derez and Plutus's forfeit included.
/// Otherwise the printed cost, plus the run's and the rig's rez-cost
/// modifiers, less `discount`, is paid — from a region's hosted rez
/// credits first (Mahkota Langit Grid), then the wallet, and
/// `RulesError::NotEnoughCredits` if that is not enough — **and the
/// card's own ways to pay for its rez are met here** (`CardDefinition::
/// rez_alternatives`): Biawak's "you can forfeit 1 agenda ... to pay for
/// 10[c] of its rez cost", Plutus's "as an additional cost to rez this
/// asset, forfeit 1 agenda or reveal and trash 3 cards from HQ", Bloop's
/// "derez another piece of harmonic ice". Each way the Corp could complete
/// is offered, the Corp is asked which when more than one is
/// (`payment::Ask::Alternative`, by replay), its cost is paid beside the
/// rez's credits, and a card whose ways are all unavailable cannot be
/// rezzed at all (`NoAvailableRezAlternative`). Biawak lists a plain rez
/// beside its forfeit, which is exactly the difference between an optional
/// discount and an additional cost. The ways used to be read by `rez_ice`
/// alone, ahead of this call, so Mycoweb's "paying 2[credit] less" rezzed
/// Bloop for 1[c] and derezzed nothing — an additional cost a discount
/// does not remove (CR 1.16.5a: "any other costs ... still apply
/// normally"). `discount` stacks with the way's own: Biawak through
/// Mycoweb, forfeiting, costs 14 − 10 − 2.
///
/// `Effect::RezInstalled` and the install-and-rez are the callers that
/// *swallow* `NotEnoughCredits`, `RezRestricted` and
/// `NoAvailableRezAlternative` (a card offering an unaffordable rez must
/// resolve, not fail and strand the decision that parked it; CR 1.16.4b–c,
/// the card is not rezzed); the click action reports them.
pub(crate) fn rez_install(
    next: &mut GameState,
    registry: &CardRegistry,
    ice: InstallId,
    pay_cost: bool,
    discount: u32,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Corp;
    let installed = next.corp.installed.iter().find(|c| c.install_id == ice).ok_or(RulesError::InstallNotFound(ice))?;
    let ice_id = installed.card.clone();
    // Mitosis's "You cannot … rez either of those cards this turn": first,
    // ahead of any way to pay, since a forbidden rez asks nothing.
    if continuous::cannot_install(next, registry, Prohibition::Rez, ice) {
        return Err(RulesError::RezRestricted { card: ice_id });
    }
    // DDoS's "The Corp cannot rez the outermost piece of ice during a run":
    // which piece is outermost is the run's, asked now.
    if next.active_run.as_ref().is_some_and(|run| run.ice.first().is_some_and(|outermost| outermost.install_id == ice))
        && continuous::cannot(next, registry, Prohibition::RezOutermostIce)
    {
        return Err(RulesError::RezRestricted { card: ice_id });
    }
    let card_def = registry.get(&ice_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(ice_id.clone()))?;
    // Blackmail's "The Corp cannot rez ice during that run".
    if matches!(card_def.card_type, CardType::Ice(_)) && continuous::cannot(next, registry, Prohibition::RezIce) {
        return Err(RulesError::RezRestricted { card: ice_id });
    }
    // EMP Device's "cannot rez more than 1 piece of ice for the remainder
    // of this run": a piece of ice already rezzed in this run is the one.
    if matches!(card_def.card_type, CardType::Ice(_)) && continuous::cannot(next, registry, Prohibition::RezSecondIce) {
        let rezzed_ice = next.active_run.as_ref().is_some_and(|run| {
            run.rezzed.iter().any(|install| next.find_corp_install(*install).is_some_and(|card| card.slot == crate::rules::state::InstallSlot::Ice))
        });
        if rezzed_ice {
            return Err(RulesError::RezRestricted { card: ice_id });
        }
    }
    // Another card's additional cost to rez (Hacktivist Meeting's random
    // trash from HQ), asked ahead of any payment so a rez that cannot be
    // finished takes nothing, and paid before the card turns faceup. A rez
    // ignoring all costs pays none of it (CR 1.16.5c).
    let additional = if pay_cost { continuous::rez_costs(next, registry, ice) } else { Vec::new() };
    if !additional.iter().all(|(cost, source, source_install)| ability::cost_is_affordable(next, registry, side, cost, Purpose::Other, &additional_cost_context(source, *source_install))) {
        return Err(RulesError::RezRestricted { card: ice_id });
    }
    if !pay_cost || card_def.rez_alternatives.is_empty() {
        if additional.is_empty() {
            return rez_priced(next, registry, ice, pay_cost, discount);
        }
        let (cost, available) = rez_price(next, registry, ice, pay_cost, discount);
        if available < cost {
            return Err(RulesError::NotEnoughCredits { side, available, requested: cost });
        }
        let paid = pay_additional_rez_costs(next, registry, &additional)?;
        let mut events = paid.clone();
        events.extend(rez_priced(next, registry, ice, pay_cost, discount)?);
        events.extend(ability::dispatch_cost_events(next, registry, &paid)?);
        return Ok(events);
    }

    let ctx = ability::ResolutionContext::for_card(Some(&ice_id));
    let mut cheapest = u32::MAX;
    let mut wallet = 0;
    let offered: Vec<u32> = card_def
        .rez_alternatives
        .iter()
        .enumerate()
        .filter(|(_, alternative)| {
            alternative.cost.as_ref().is_none_or(|cost| ability::cost_is_affordable(next, registry, side, cost, Purpose::Other, &ctx))
        })
        // …and priced: an alternative the Corp cannot finish paying is
        // not offered. See `rez_price`.
        .filter(|(_, alternative)| {
            let (cost, available) = rez_price(next, registry, ice, true, discount.saturating_add(alternative.discount));
            if cost < cheapest {
                cheapest = cost;
                wallet = available;
            }
            available >= cost
        })
        .map(|(index, _)| index as u32)
        .collect();
    let chosen = match offered.len() {
        // Nothing available at all is the card's own restriction;
        // something available but unaffordable is the ordinary
        // "cannot pay", reported as such so the two read differently.
        0 if cheapest == u32::MAX => return Err(RulesError::NoAvailableRezAlternative { card: ice_id }),
        0 => return Err(RulesError::NotEnoughCredits { side, available: wallet, requested: cheapest }),
        // One way to pay is not a choice; take it rather than ask.
        1 => offered[0],
        // Which way is part of paying, so it is asked the way the rest
        // of the payment is — by replay (`payment::Ask::Alternative`),
        // ahead of anything the way it names asks in turn.
        _ if next.payment_answers.is_empty() => {
            let count = offered.len() as u32;
            return Err(RulesError::PaymentChoiceNeeded {
                side,
                amount: count,
                question: crate::rules::payment::Ask::Alternative { card: ice_id.clone(), offered },
            });
        }
        _ => {
            let answer = next.payment_answers.remove(0);
            if !offered.contains(&answer) {
                return Err(RulesError::InvalidChoiceIndex(answer as usize));
            }
            answer
        }
    };
    let alternative = &card_def.rez_alternatives[chosen as usize];
    let mut paid = pay_additional_rez_costs(next, registry, &additional)?;
    if let Some(cost) = &alternative.cost {
        paid.extend(ability::pay_cost_ctx(next, registry, side, cost, Purpose::Other, &ctx)?);
    }
    let mut events = paid.clone();
    events.extend(rez_priced(next, registry, ice, true, discount.saturating_add(alternative.discount))?);
    events.extend(ability::dispatch_cost_events(next, registry, &paid)?);
    Ok(events)
}

/// What a cost another card imposes on a rez is paid as: that card, at its
/// install when it has one (as `score_install` pays Word on the Street's).
fn additional_cost_context<'a>(source: &'a CardId, install: Option<InstallId>) -> ability::ResolutionContext<'a> {
    match install {
        Some(install) => ability::ResolutionContext::for_install(install, source),
        None => ability::ResolutionContext::for_card(Some(source)),
    }
}

/// Pays every additional cost to rez that `rez_install` found affordable,
/// returning the payments' events for its caller to dispatch after the rez.
fn pay_additional_rez_costs(next: &mut GameState, registry: &CardRegistry, costs: &[(Cost, CardId, Option<InstallId>)]) -> Result<Vec<GameEvent>, RulesError> {
    let mut events = Vec::new();
    for (cost, source, source_install) in costs {
        events.extend(ability::pay_cost_ctx(next, registry, Side::Corp, cost, Purpose::Other, &additional_cost_context(source, *source_install))?);
    }
    Ok(events)
}

/// The rez itself, at a settled price: `rez_install` once the card's own
/// ways to pay have been read. Never called around it.
fn rez_priced(
    next: &mut GameState,
    registry: &CardRegistry,
    ice: InstallId,
    pay_cost: bool,
    discount: u32,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Corp;
    let installed = next.corp.installed.iter().find(|c| c.install_id == ice).ok_or(RulesError::InstallNotFound(ice))?;
    if installed.rezzed {
        return Err(RulesError::AlreadyRezzed { card: installed.card.clone() });
    }
    let (ice_id, server) = (installed.card.clone(), installed.server);
    // The lookup stays a hard error even though the price comes from
    // `rez_price`: a card the engine cannot describe is not rezzable.
    let card_def = registry.get(&ice_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(ice_id.clone()))?;
    // "Rez only during your turn", asked as the card: here rather than in
    // `rez_ice`, so a card's text that rezzes it is refused too.
    if let Some(requirement) = &card_def.rez_requirement {
        let ctx = ability::ResolutionContext::for_install(ice, &ice_id);
        if ability::check_requirement(next, requirement, side, &ctx, registry).is_err() {
            return Err(RulesError::RezRestricted { card: ice_id });
        }
    }

    let (rez_cost, available) = rez_price(next, registry, ice, pay_cost, discount);
    if available < rez_cost {
        return Err(RulesError::NotEnoughCredits { side, available, requested: rez_cost });
    }
    // A rez starts a new rezzed period: what the last one chose is gone
    // (`lingering::Until::WhileRezzed`).
    crate::rules::lingering::forget_rezzed_period(next, ice);
    let rezzed = next.corp.installed.iter_mut().find(|c| c.install_id == ice).expect("resolved above");
    rezzed.rezzed = true;
    // Face up is seen: a card derezzed later stays one the Runner knows.
    rezzed.seen_by_runner = true;
    if let Some(run) = next.active_run.as_mut() {
        run.rezzed.push(ice);
    }
    let mut events = ability::pay_cost(next, registry, side, &Cost::Credits(rez_cost), Purpose::Rez(ice), Some(&ice_id))?;
    // Comprehensive Rules 1.10.5b: recurring credits are first placed "as
    // soon as the card is turned faceup" — after its own cost is paid, so a
    // region's credits never pay for the region, and ahead of the dispatch
    // below, so a "when you rez" ability finds them there. Every Corp
    // install is constructed facedown and this is the one place one is
    // turned faceup, which is what makes this the one call.
    events.extend(payment::place_recurring(next, registry, side, Some(ice), &ice_id)?);

    // The run's own view of this ICE (`RunIce::rezzed`) is not touched
    // here: `run::reconcile_ice` re-reads it from the install at the
    // `apply_action` choke point and again before the `Continue` that
    // would encounter it. A hand-rolled flip used to sit here; nothing
    // reads `run.ice` between this point and that reconcile.

    let rezzed_event = GameEvent::IceRezzed { card: ice_id, server, install: ice };
    dispatcher::emit(next, registry, &mut events, rezzed_event)?;
    Ok(events)
}

fn initiate_run(
    state: &GameState,
    registry: &CardRegistry,
    server: ServerTarget,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    if state.active_run.is_some() {
        return Err(RulesError::RunAlreadyInProgress);
    }
    // Without this, a run could be initiated mid-`StartOfTurn`/`EndOfTurn`
    // window (whose checkpoint keeps `state.phase` at `Action(Runner)`/
    // unrelated), leaving it orphaned once the window closes and hands
    // control to the other side — `active_run.is_some()` alone used to be
    // enough here since only run-checkpoint windows existed, all of which
    // already implied an active run; that invariant no longer holds.
    paid_ability::require_no_window(state)?;

    let mut next = state.clone();
    spend_click(&mut next, side)?;
    let paid = run::start_run_by_the_basic_action(&mut next, registry, server)?;

    let run_initiated_event = GameEvent::RunInitiated { server };
    let mut events = vec![GameEvent::ClickSpent { side }];
    events.extend(paid.iter().cloned());
    events.push(run_initiated_event.clone());
    events.extend(dispatcher::dispatch_event(&mut next, registry, &run_initiated_event)?);
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);

    Ok((next, events))
}

fn continue_run(state: &GameState, registry: &CardRegistry) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    // Gabriel Santiago-style identity reaction (a run on HQ just succeeded;
    // "the first time each turn" is `first_each_turn` on the identity's
    // own `TriggeredEffect`, judged in the listener scan — the dispatch
    // itself is unconditional) and any `OnEncounter`/`OnSuccessfulRun`
    // reactions are dispatched inside `run::advance_run` itself now, so
    // every caller (this handler, and `paid_ability::close_window`'s
    // window-mediated auto-continue) gets them uniformly.
    let mut events = run::advance_run(&mut next, RunAction::Continue, registry)?;
    events.extend(paid_ability::open_window_if_at_checkpoint(&mut next, registry));

    Ok((next, events))
}

fn jack_out(state: &GameState, registry: &CardRegistry) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    // The window before the decision (CR 6.9.4b) comes first: the Runner
    // decides once the Corp has had its chance, never inside it. Asked
    // only where the decision is open, so a jack-out anywhere else keeps
    // its own refusal (`IllegalJackOutWindow`). With the window closed
    // there is none to leave behind, which a window the Runner could
    // once jack out of (the approach's, having seen the rez) did.
    if state.active_run.as_ref().is_some_and(|run| run.jack_out_permitted) {
        paid_ability::require_no_window(state)?;
    }
    let mut next = state.clone();
    // Armored Servers' "as an additional cost to jack out": paid by the
    // Runner's own decision to jack out, and only once the run allows one
    // (`run::jack_out`'s refusals are asked of the state before paying).
    if state.active_run.as_ref().is_some_and(|run| !run.jack_out_permitted) {
        return Err(RulesError::IllegalJackOutWindow { phase: state.active_run.as_ref().map_or(RunPhase::Ended, |run| run.phase) });
    }
    // "Prohibited" is asked before anything is paid or parked, as the
    // run's own jack-out asks it (Whirlpool, and Labyrinthine Servers'
    // "for the remainder of this run").
    if state.active_run.is_none() {
        return Err(RulesError::NoActiveRun);
    }
    if continuous::cannot(state, registry, crate::dsl::Prohibition::JackOut) {
        return Err(RulesError::JackOutProhibited);
    }
    let cost_events = ability::pay_additional_costs(&mut next, registry, crate::dsl::CostedStep::JackOut)?;
    let mut events = cost_events.clone();
    // The jack-out is chosen and imminent (CR 6.9.4c): Labyrinthine
    // Servers may prevent it, and the run then goes on from here.
    match crate::rules::prevention::jack_out(&mut next, registry)? {
        Some(asked) => events.extend(asked),
        None => events.extend(crate::rules::prevention::jack_out_now(&mut next, registry)?),
    }
    events.extend(ability::dispatch_cost_events(&mut next, registry, &cost_events)?);

    Ok((next, events))
}

fn complete_run(
    state: &GameState,
    registry: &CardRegistry,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let active_run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
    if active_run.phase != RunPhase::Success {
        return Err(RulesError::RunNotConcluded { phase: active_run.phase });
    }
    if active_run.declared_successful {
        return Err(RulesError::RunAlreadyConcluded { phase: active_run.phase });
    }
    let redirect = active_run.redirect_on_approach.filter(|_| active_run.redirect_at_success);

    let mut next = state.clone();
    // "If that run would be declared successful, change the attacked server
    // to HQ" (Sneakdoor Beta): the run moves before it is declared, so what
    // is declared, and breached, is the run on HQ — and a card that says
    // runs on HQ cannot be declared successful withholds it.
    let mut redirected = Vec::new();
    if let Some(target) = redirect {
        let from = run::redirect_to(&mut next, registry, target)?;
        redirected.push(GameEvent::RunRedirected { from, to: target });
    }
    let server = next.active_run.as_ref().map_or(active_run.server, |run| run.server);
    // The success phase is reached, whatever is declared (CR 6.8.4a).
    if let Some(run) = next.active_run.as_mut() {
        run.reached_success_phase = true;
    }
    // This is the Runner committing past the approach-server step, and it
    // is the moment the run becomes *successful*: `RunSucceeded` fires
    // here — Jailbreak's rider, Docklands Pass, every "when your run is
    // successful" trigger, the turn log's count of it — and not at
    // `ServerApproached`, where it used to, so a run Anoetic Void or
    // Manegarm Skunkworks ends at approach never counts (ROADMAP Rules
    // Audit T9).
    // There is no jack-out to close here: the Runner's last chance to
    // leave was the movement phase before the server was approached. (With
    // approach and success merged, a random Runner once jacked out of half
    // its successful runs from the window that used to open here.)
    // A card that says runs here cannot be declared successful withholds
    // the declaration and nothing else (CR 6.9.5a, 6.8.4a): no
    // `RunSucceeded`, so nothing that hears one, and no "if successful"
    // replacement of the breach (Account Siphon's) — but the breach itself
    // is 6.9.5b, and follows at once, with nothing that could have parked
    // ahead of it.
    if !continuous::may_be_declared_successful(&next, registry, server) {
        if let Some(run) = next.active_run.as_mut() {
            run.access_replacement = None;
            run.access_replacement_card = None;
            run.access_replacement_install = None;
        }
        let mut events = redirected;
        events.push(GameEvent::RunNotDeclaredSuccessful { server });
        events.extend(run::breach(&mut next, registry)?);
        return Ok((next, events));
    }
    if let Some(run) = next.active_run.as_mut() {
        run.declared_successful = true;
    }
    if !next.runner.servers_run_successfully.contains(&server) {
        next.runner.servers_run_successfully.push(server);
    }
    let succeeded = GameEvent::RunSucceeded { server };
    let mut events = redirected;
    events.push(succeeded.clone());
    events.extend(dispatcher::dispatch_event(&mut next, registry, &succeeded)?);
    // The breach follows (CR 6.9.5b) with no paid ability window between:
    // the one that used to let the Corp rez an upgrade in the root after
    // the run had succeeded (Rules Conformance D2). It is `resume_run`'s,
    // at the end of this action, after whatever the success queued has
    // resolved — or at the end of the action that answers a decision a
    // "when successful" ability parked. One that ended the run, or the
    // game, leaves nothing to breach.
    Ok((next, events))
}

/// Takes the run's next automatic step once nothing is parked: the
/// initiation's paid ability window (CR 6.9.1e), and the breach of a run
/// declared successful (6.9.5b). Each follows something that may park a
/// decision first — "when a run begins" and "when successful" abilities —
/// so it is asked at the end of every action (`apply_action`), after the
/// deferred triggers have drained, and does nothing while a decision, a
/// window or a finished game stands in the way.
///
/// The initiation's window is opened here rather than by the two things
/// that start a run: `InitiateRun` is one, and `Effect::InitiateRun`, a
/// step in a card's text that has more of the card to resolve after it
/// (the rest of a `Sequence`), is the other.
fn resume_run(state: &mut GameState, registry: &CardRegistry) -> Result<Vec<GameEvent>, RulesError> {
    if !matches!(state.phase, GamePhase::Action(_)) || state.resolution_halted() || state.paid_ability_window.is_some() {
        return Ok(Vec::new());
    }
    let Some(run) = state.active_run.as_ref() else { return Ok(Vec::new()) };
    match run.phase {
        RunPhase::Initiation => Ok(paid_ability::open_window_if_at_checkpoint(state, registry).into_iter().collect()),
        // A replaced breach whose replacement parked and has resolved
        // without accessing (`RunState::replacement_parked`): the run
        // ends, as it would have had nothing parked.
        RunPhase::Success if run.replacement_parked => {
            run::end_run(state);
            Ok(Vec::new())
        }
        // A breach whose beginning parked something waits here too, a
        // breach with no run included (`run::access::access_server`).
        RunPhase::Success if run.declared_successful || run.breached.is_some() => run::breach(state, registry),
        // A card that left while it was being accessed (Ganked!) ended its
        // access; the breach goes on once what it began is over.
        RunPhase::AccessingCard => run::move_on_if_left(state, registry),
        _ => Ok(Vec::new()),
    }
}

/// Removes `card_id` from `side`'s hand for a play or install. The
/// Runner's hand for this purpose is `RunnerState::playable_hand`: the
/// grip first, then any card hosted "as if it were in your grip" (Bling),
/// which is taken off its host instead.
fn take_from_grip(state: &mut GameState, side: Side, card_id: &CardId) -> Result<(), RulesError> {
    let hand = match side {
        Side::Runner => &mut state.runner.grip,
        Side::Corp => &mut state.corp.hq,
    };
    if let Some(position) = hand.iter().position(|c| c == card_id) {
        hand.remove(position);
        return Ok(());
    }
    if side == Side::Runner {
        for host in state.runner.rig.iter_mut().filter(|c| c.hosted_cards_playable) {
            if let Some(position) = host.hosted_cards.iter().position(|c| c == card_id) {
                host.take_hosted(position);
                return Ok(());
            }
        }
    }
    Err(RulesError::CardNotInHand { side, card: card_id.clone() })
}

/// The zone an operation is played out of. HQ is the click action's; an
/// effect names its zone (`Effect::PlayOperation::from`): Archives for
/// Plutus and Petty Cash, R&D for Consulting Visit's "search R&D for an
/// operation and play it". Was a `from_archives` flag until R&D made a
/// third zone, which a flag cannot say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperationOrigin {
    Hq,
    Archives,
    RAndD,
}

/// Which of a play's costs the card playing it waives (`Effect::
/// PlayOperation`): none, the printed additional cost alone — Planned
/// Assault's and Accelerated Diagnostics' "(paying its play cost),
/// ignoring any additional costs" — or all of them, Bryan Stinson's and
/// The Shadow Net's "ignoring all costs". One word for the three rather
/// than two flags, because an "all costs" that kept an additional cost
/// is no play the rules describe (CR 1.16.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waived {
    Nothing,
    AdditionalCosts,
    AllCosts,
}

impl Waived {
    pub(crate) fn of(ignoring_costs: bool, ignoring_additional_costs: bool) -> Waived {
        if ignoring_costs {
            Waived::AllCosts
        } else if ignoring_additional_costs {
            Waived::AdditionalCosts
        } else {
            Waived::Nothing
        }
    }

    fn price(self) -> bool {
        self == Waived::AllCosts
    }

    fn additional(self) -> bool {
        self != Waived::Nothing
    }
}

/// The Runner's zones an event is played out of: the grip (the click
/// action, Comet), the heap (The Shadow Net) and the stack — Planned
/// Assault's "search your stack for a run event and play that run event",
/// the selection's `then`, so the card never passes through the grip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventOrigin {
    Grip,
    Heap,
    Stack,
}

impl EventOrigin {
    pub(crate) fn of(zone: &crate::dsl::CardZoneRef) -> Option<EventOrigin> {
        match zone {
            crate::dsl::CardZoneRef::OwnGrip => Some(EventOrigin::Grip),
            crate::dsl::CardZoneRef::OwnHeap => Some(EventOrigin::Heap),
            crate::dsl::CardZoneRef::OwnStack => Some(EventOrigin::Stack),
            _ => None,
        }
    }

    fn zone(self, state: &GameState) -> &Vec<CardId> {
        match self {
            EventOrigin::Grip => &state.runner.grip,
            EventOrigin::Heap => &state.runner.heap,
            EventOrigin::Stack => &state.runner.stack,
        }
    }
}

impl OperationOrigin {
    /// The origin a selection's zone names, or `None` for a zone no
    /// operation is played out of.
    pub(crate) fn of(zone: &crate::dsl::CardZoneRef) -> Option<OperationOrigin> {
        match zone {
            crate::dsl::CardZoneRef::OwnHq => Some(OperationOrigin::Hq),
            crate::dsl::CardZoneRef::OwnArchives => Some(OperationOrigin::Archives),
            crate::dsl::CardZoneRef::OwnRAndD => Some(OperationOrigin::RAndD),
            _ => None,
        }
    }

    fn holds(self, state: &GameState, card_id: &CardId) -> bool {
        match self {
            OperationOrigin::Hq => state.corp.hq.contains(card_id),
            OperationOrigin::Archives => state.corp.archives_contains(card_id),
            OperationOrigin::RAndD => state.corp.r_and_d.contains(card_id),
        }
    }
}

/// Where a `PlayOperation` takes its card from: HQ first, then Archives
/// for a card playable from there (`CorpState::playable_hand`'s order).
fn operation_origin(state: &GameState, card_id: &CardId) -> Option<OperationOrigin> {
    if state.corp.hq.contains(card_id) {
        Some(OperationOrigin::Hq)
    } else if state.corp.playable_from_archives.contains(card_id) && state.corp.archives_contains(card_id) {
        Some(OperationOrigin::Archives)
    } else {
        None
    }
}

/// `take_from_grip` for the Corp with the operation's zone named — Petty
/// Cash played from Archives, Consulting Visit's search of R&D. Kept apart
/// from `take_from_grip` so the discard, install and every other HQ-only
/// path cannot reach into another zone by accident.
fn take_operation(state: &mut GameState, card_id: &CardId, from: OperationOrigin) -> Result<(), RulesError> {
    let missing = || RulesError::CardNotInHand { side: Side::Corp, card: card_id.clone() };
    match from {
        OperationOrigin::Hq => take_from_grip(state, Side::Corp, card_id)?,
        OperationOrigin::Archives => {
            let position = state.corp.archives.iter().position(|a| &a.card == card_id).ok_or_else(missing)?;
            state.corp.archives.remove(position);
        }
        OperationOrigin::RAndD => {
            let position = state.corp.r_and_d.iter().position(|card| card == card_id).ok_or_else(missing)?;
            state.corp.r_and_d.remove(position);
        }
    }
    Ok(())
}

fn play_event(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    spend_click(&mut next, side)?;
    let mut events = vec![GameEvent::ClickSpent { side }];
    events.extend(play_event_card(&mut next, registry, card_id, EventOrigin::Grip, Waived::Nothing)?);
    Ok((next, events))
}

/// Whether the Runner could play `card_id` out of `from` right now, click aside — the offer half of The Shadow
/// Net's "Play an event from your heap, ignoring all costs" and Comet's
/// "you may play another event (without spending a click)", as
/// `can_play_operation` is Plutus's. The click action asks its own
/// questions.
pub(crate) fn can_play_event_from(state: &GameState, registry: &CardRegistry, card_id: &CardId, from: EventOrigin, waived: Waived) -> bool {
    let Some(card_def) = registry.get(card_id) else { return false };
    from.zone(state).contains(card_id)
        && !(from == EventOrigin::Heap && continuous::heap_is_locked(state, registry))
        && card_def.card_type == CardType::Event
        && !(crate::rules::current::is_current(card_def) && continuous::cannot(state, registry, Prohibition::PlayCurrents))
        && (waived.price() || payment::available(state, registry, Side::Runner, Purpose::Play(card_def)) >= continuous::play_cost_of(state, registry, card_def))
        && (waived.additional() || continuous::additional_play_cost_of(state, registry, card_def).as_ref().is_none_or(|cost| {
            ability::cost_is_affordable(state, registry, Side::Runner, cost, Purpose::Other, &ability::ResolutionContext::for_card(Some(card_id)))
        }))
        && card_def.play_requirement.as_ref().is_none_or(|requirement| {
            ability::check_requirement(state, requirement, Side::Runner, &ability::ResolutionContext::for_card(Some(card_id)), registry).is_ok()
        })
}

/// The play half every event shares — the click action above and
/// `Effect::PlayOperation` from the heap (The Shadow Net), which spends no
/// click: `play_operation_card`'s Runner twin. "Ignoring all costs" pays neither the price nor a
/// printed additional cost, and the `play_requirement` still holds (CR
/// 1.16.6), as Bryan Stinson's operation does.
pub(crate) fn play_event_card(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    from: EventOrigin,
    waived: Waived,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Runner;
    let scored_before = next.runner.scored_agendas.iter().filter(|scored| scored.card == card_id).count();
    match from {
        EventOrigin::Grip => take_from_grip(next, side, &card_id)?,
        EventOrigin::Heap | EventOrigin::Stack => {
            if from == EventOrigin::Heap && continuous::heap_is_locked(next, registry) {
                return Err(RulesError::HeapLocked { card: card_id });
            }
            let zone = if from == EventOrigin::Heap { &mut next.runner.heap } else { &mut next.runner.stack };
            let position = zone.iter().position(|c| c == &card_id).ok_or_else(|| RulesError::CardNotInHand { side, card: card_id.clone() })?;
            zone.remove(position);
        }
    }

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    // `apply_action` owns the type check (see `install_card`); before it,
    // any grip card could be "played" as an event and sent to the heap.
    if card_def.card_type != CardType::Event {
        return Err(RulesError::CardTypeMismatch { card: card_id, expected: "an event" });
    }
    // The News Now Hour's "The Runner cannot play current events".
    if crate::rules::current::is_current(card_def) && continuous::cannot(next, registry, Prohibition::PlayCurrents) {
        return Err(RulesError::PlayProhibited { card: card_id });
    }
    // Hard play-legality gate (e.g. Scorched Earth's "the Runner must be
    // tagged") — checked before its credit cost is paid, mirroring
    // `activate_ability`'s identical placement for `AbilityDef::requirement`.
    if let Some(requirement) = &card_def.play_requirement {
        ability::check_requirement(next, requirement, side, &ability::ResolutionContext::for_card(Some(&card_id)), registry)?;
    }

    let mut events = Vec::new();
    // Priced as the table stands (`continuous::play_cost_of`): Tailgate's
    // own discount is read here and by nothing else.
    let price = if waived.price() { 0 } else { continuous::play_cost_of(next, registry, card_def) };
    let additional = if waived.additional() { None } else { continuous::additional_play_cost_of(next, registry, card_def) };
    // The price's events too are dispatched after the effect, as every
    // payer's are: Mystic Maemi's credits spent on the play are credits
    // spent from an installed card (Keiko, The Twinning).
    let price_events = ability::pay_cost(next, registry, side, &Cost::Credits(price), Purpose::Play(card_def), Some(&card_id))?;
    events.extend(price_events.clone());
    // A Double's extra click (or any other printed additional cost) is
    // part of paying to play, so it lands here with the credits — before
    // `OnPlay` — and an unaffordable one fails the play before anything
    // resolves, which is what makes `legal_actions`' probe drop it.
    let mut cost_events = Vec::new();
    let mut x = None;
    if let Some(additional) = &additional {
        // Brute-Force-Hack costs X: read as `play_operation_card` reads
        // Psychographics', and spent to play.
        let purpose = if additional.names_x() { Purpose::Play(card_def) } else { Purpose::Other };
        x = additional.names_x().then(|| next.payment_answers.first().copied()).flatten();
        cost_events = ability::pay_cost(next, registry, side, additional, purpose, Some(&card_id))?;
        events.extend(cost_events.clone());
    }
    let paid_with: Vec<CardId> = cost_events
        .iter()
        .filter_map(|event| match event {
            GameEvent::CardTrashed { card, .. } | GameEvent::CardAddedToHand { card: Some(card), .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    // A current is filed as it is played, as `play_operation_card` files
    // one, so it is in play while its play is heard (`rules::current`).
    let current = crate::rules::current::is_current(card_def) && !card_def.removed_after_play;
    if current {
        crate::rules::current::file(next, registry, &mut events, side, card_id.clone())?;
    }
    let played_event = GameEvent::EventPlayed { side, card: card_id.clone(), paid_with, x };
    dispatcher::emit(next, registry, &mut events, played_event)?;
    // As `play_operation_card` does: the cost's events after.
    events.extend(ability::dispatch_cost_events(next, registry, &price_events)?);
    events.extend(ability::dispatch_cost_events(next, registry, &cost_events)?);
    // A played Event is trashed once it resolves — it goes to the Heap,
    // faceup, exactly as `play_operation` archives an Operation. This used
    // to be missing, so every Event the Runner played left the game: the
    // Heap under-reported by one card per Event, and the card-conservation
    // sweep in `netrunner_session` could not have passed. One that says
    // "Remove this event from the game" leaves it instead.
    // One its own text added to the score area as an agenda (Notoriety)
    // left the play as it resolved, and is trashed by nothing.
    let scored_as_it_resolved = next.runner.scored_agendas.iter().filter(|scored| scored.card == card_id).count()
        > scored_before;
    // "After the first one resolves" (Comet): an event's resolution ends
    // as an operation's does, announced behind whatever it parked, and
    // ahead of the trash that follows it (CR 3.7.1).
    dispatcher::finished_resolving(next, registry, &mut events, side, card_id.clone())?;
    if scored_as_it_resolved || current {
        // Nothing to file: it is where it will stay.
    } else if card_def.removed_after_play {
        next.runner.removed_from_game.push(card_id.clone());
        events.push(GameEvent::CardRemovedFromGame { side, card: card_id });
    } else {
        // Trashed as it finishes resolving (CR 3.7.1): the rules' trash,
        // and a moment (Aniccam's "an event is trashed"), heard with the
        // card already in the heap — once whatever it parked has resolved.
        dispatcher::event_trashed(next, registry, &mut events, side, card_id)?;
    }

    Ok(events)
}

/// Corp-only mirror of `play_event`: spends 1 click and the card's
/// registry-defined credit cost, moves `card_id` out of HQ into Archives
/// (Operations are trashed as part of being played, same as real
/// Netrunner/Null Signal Games rules), then resolves its
/// `OnPlay` triggers. `card_id`'s registry `CardType` must be `Operation`
/// (`RulesError::CardNotOperation` otherwise) — checked before paying the
/// credit cost, so an ineligible card never mutates `next`'s credits.
fn play_operation(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    // Which zone the click action may play from is Petty Cash's own rule
    // (`CardDefinition::playable_from_archives`); a card effect declares
    // its zone instead — see `Effect::PlayOperation`.
    let from = operation_origin(state, &card_id)
        .ok_or_else(|| RulesError::CardNotInHand { side, card: card_id.clone() })?;
    let mut next = state.clone();
    spend_click(&mut next, side)?;
    let mut events = vec![GameEvent::ClickSpent { side }];
    // Petty Cash, the one card the click action plays out of Archives,
    // prints "After it resolves, remove it from the game".
    events.extend(play_operation_card(&mut next, registry, card_id, from, Waived::Nothing, from == OperationOrigin::Archives)?);
    Ok((next, events))
}

/// Whether the Corp could play `card_id` out of `from` right now, click aside: it is an
/// operation, it is there, its `play_requirement` holds and its cost is
/// affordable — the offer half of `CardFilter::PlayableOperation`, paired
/// with `play_operation_card`'s own guards the way `can_install_runner_
/// card_from_grip` pairs with its install. It does **not** ask whether the
/// card carries Petty Cash's own permission to be played from Archives:
/// that is the click action's rule, and Plutus grants the permission
/// itself.
pub(crate) fn can_play_operation(state: &GameState, registry: &CardRegistry, card_id: &CardId, from: OperationOrigin, waived: Waived) -> bool {
    let Some(card_def) = registry.get(card_id) else { return false };
    let present = from.holds(state, card_id);
    present
        && card_def.card_type == CardType::Operation
        && (waived.price() || payment::available(state, registry, Side::Corp, Purpose::Play(card_def)) >= continuous::play_cost_of(state, registry, card_def))
        // Touch-ups' additional click, which the Corp must still have
        // after the one this play costs — `Effect::PlayOperationFromHq`
        // spends no click, so what is checked is simply that the cost is
        // payable now.
        && (waived.additional() || continuous::additional_play_cost_of(state, registry, card_def).as_ref().is_none_or(|cost| {
            ability::cost_is_affordable(state, registry, Side::Corp, cost, Purpose::Other, &ability::ResolutionContext::for_card(Some(card_id)))
        }))
        && card_def.play_requirement.as_ref().is_none_or(|requirement| {
            ability::check_requirement(state, requirement, Side::Corp, &ability::ResolutionContext::for_card(Some(card_id)), registry).is_ok()
        })
}

/// The play half every operation shares — the click action above and
/// `Effect::PlayOperationFromHq` (Humanoid Resources' "You may play 1
/// operation from HQ"), which spends no click. Takes the card out of HQ or
/// Archives, checks its type and `play_requirement`, pays its cost, files
/// it (Archives faceup, or out of the game where the card that played it
/// says so) and
/// dispatches `OperationPlayed`.
pub(crate) fn play_operation_card(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    from: OperationOrigin,
    waived: Waived,
    remove_from_game: bool,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Corp;
    let from_archives = from == OperationOrigin::Archives;
    take_operation(next, &card_id, from)?;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Operation {
        return Err(RulesError::CardNotOperation { card: card_id });
    }
    if let Some(requirement) = &card_def.play_requirement {
        ability::check_requirement(next, requirement, side, &ability::ResolutionContext::for_card(Some(&card_id)), registry)?;
    }

    // Priced before the play is counted, so Synchrocyclotron's "the first
    // double operation you play each turn" reads a turn with none yet.
    // "Ignoring all costs" (Bryan Stinson): no price and no printed
    // additional cost, the requirement above still asked.
    let price = if waived.price() { 0 } else { continuous::play_cost_of(next, registry, card_def) };
    let additional = if waived.additional() { None } else { continuous::additional_play_cost_of(next, registry, card_def) };
    let price_events = ability::pay_cost(next, registry, side, &Cost::Credits(price), Purpose::Play(card_def), Some(&card_id))?;
    let mut events = price_events.clone();
    // A Double's extra click (or any other printed additional cost) is
    // part of paying to play, so it lands with the credits and before
    // `OnPlay` — the same placement `play_event` gives it. Touch-ups is
    // the Corp's first Double; an unaffordable one fails the play, which
    // is what makes `legal_actions`' probe drop it.
    let mut cost_events = Vec::new();
    let mut x = None;
    // Where each piece of ice stood before the cost, so the one it trashes
    // is placed: Mutate's "in the same position as the ice that was
    // trashed" (`OperationPlayed::in_place_of`).
    let ice_before: Vec<(InstallId, crate::rules::event::IcePlace)> = match &additional {
        Some(_) => ice_places(next),
        None => Vec::new(),
    };
    if let Some(additional) = &additional {
        // "Psychographics costs X": X is the first answer the payment will
        // take (CR 1.16.2c), read before paying takes it, as an ability's
        // is (`activate_ability`) — and its credits are spent to play.
        let purpose = if additional.names_x() { Purpose::Play(card_def) } else { Purpose::Other };
        x = additional.names_x().then(|| next.payment_answers.first().copied()).flatten();
        cost_events = ability::pay_cost(next, registry, side, additional, purpose, Some(&card_id))?;
        events.extend(cost_events.clone());
    }
    // A played Operation resolved in the open, so the Runner has seen it.
    // One whose player's card says so leaves the game instead (Petty
    // Cash's and Plutus's "after it resolves, remove it from the game",
    // `remove_from_game`), and so does one that
    // says so (Hypoxia's "Remove this operation from the game",
    // `removed_after_play`) — placed now rather than after the dispatch so
    // an `OnPlay` that parks a decision still sees the card where it will
    // end up; nothing reads it back either way.
    if remove_from_game || card_def.removed_after_play {
        next.corp.removed_from_game.push(card_id.clone());
        events.push(GameEvent::CardRemovedFromGame { side, card: card_id.clone() });
    } else if crate::rules::current::is_current(card_def) {
        // A current stays in the play area, active, until another is
        // played or an agenda is stolen (`rules::current`).
        crate::rules::current::file(next, registry, &mut events, side, card_id.clone())?;
    } else if card_def.not_trashed_until_your_next_turn || card_def.becomes_a_condition() {
        // A lockdown stays in the play area, active, and is heard there:
        // its own `OnPlay` resolves as the copy with this handle
        // (`listeners::moments` pins the play to it), so a choice it makes
        // lasts while this copy stays (CR 9.10.3c). A condition waits
        // there too, while it resolves, until it is hosted
        // (`Effect::HostThisAsCondition`, CR 8.6.6b: not trashed).
        let handle = next.allocate_install_id();
        next.corp.play_area.push(crate::rules::PlayedOperation { card: card_id.clone(), handle, counters: 0, text_of: None });
    } else {
        crate::rules::turn_log::file_in_archives(next, ArchivedCard::faceup(card_id.clone()));
    }
    // `dispatch_event` resolves both `OnPlay` and, for Transaction-subtype
    // Operations, the Weyland Consortium: Building a Better World-style
    // identity reaction (unconditional — no per-turn gate, unlike
    // `OnSuccessfulRun`/`OnInstall` above) from this one event.
    let forfeited = ability::forfeited_by(&cost_events);
    let in_place_of = ice_before.iter().find(|(install, _)| next.find_corp_install(*install).is_none()).map(|(_, place)| *place);
    let played_event = GameEvent::OperationPlayed { side, card: card_id.clone(), from_archives, x, forfeited, in_place_of };
    dispatcher::emit(next, registry, &mut events, played_event)?;
    // The additional cost's own events, after the effect as every payer
    // dispatches them (`ability::dispatch_cost_events`): Unleash's "remove
    // 1 tag" is a tag removed, which Synapse Global hears.
    events.extend(ability::dispatch_cost_events(next, registry, &price_events)?);
    events.extend(ability::dispatch_cost_events(next, registry, &cost_events)?);
    // "Whenever you finish resolving an operation" (Nuvem SA).
    dispatcher::finished_resolving(next, registry, &mut events, side, card_id)?;

    Ok(events)
}

/// Every installed piece of ice and where it stands among the ice of its
/// server, outermost 0 (`corp.installed`'s order is install order, which
/// is the ice's order outward in: `run::build_run_ice`).
fn ice_places(state: &GameState) -> Vec<(InstallId, crate::rules::event::IcePlace)> {
    let mut counts: Vec<(ServerId, u32)> = Vec::new();
    let mut places = Vec::new();
    for card in state.corp.installed.iter().filter(|card| card.slot == InstallSlot::Ice) {
        let position = match counts.iter_mut().find(|(server, _)| *server == card.server) {
            Some((_, count)) => {
                *count += 1;
                *count - 1
            }
            None => {
                counts.push((card.server, 1));
                0
            }
        };
        places.push((card.install_id, crate::rules::event::IcePlace { server: card.server, position }));
    }
    places
}

/// Seeds a newly-installed rig card's `base_strength` from the registry's
/// printed `strength`. `0` for Hardware/non-strength
/// Programs (`CardDefinition::strength` is `None`).
/// Takes `&mut GameState` solely to mint the card's `install_id` — every
/// rig install funnels through here, so allocating inside makes it
/// structurally impossible for one of the four call sites to forget and
/// leave a `PLACEHOLDER` on a live install.
fn seed_rig_card(
    state: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<InstalledRunnerCard, RulesError> {
    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    let base_strength = card_def.strength.unwrap_or(0);
    Ok(InstalledRunnerCard {
        install_id: state.allocate_install_id(),
        base_strength,
        card: card_id,
        counters: 0,
        credits: 0,
        virus_counters: 0,
        virus_placed_on_turn: None,
        hosted_on_ice: None,
        hosted_on_rig_card: None,
        hosted_cards: Vec::new(),
        hosted_counters: Vec::new(),
        turned_facedown: 0,
        hosted_cards_playable: card_def.hosted_cards_playable_from_grip,
        this_turn: Default::default(),
    })
}

/// Puts `card_id` into the rig — the one way a Runner card gets there —
/// and places the recurring credits it prints (`payment::place_recurring`,
/// Comprehensive Rules 1.10.5b: "first placed on a card as soon as it
/// becomes active", a step of installing it). `host` is the ice a Trojan
/// is installed on.
///
/// Seven install handlers each seeded a card and pushed it themselves,
/// and the credits were an `OnInstall` trigger that heard the install
/// afterwards. Returned events go *ahead* of the caller's `*Installed`
/// event: the credits are there when a "when you install" ability looks.
fn install_into_rig(
    state: &mut GameState,
    registry: &CardRegistry,
    card_id: &CardId,
    host: Option<InstallId>,
) -> Result<Vec<GameEvent>, RulesError> {
    // "Install only if…", asked here because every Runner install comes
    // through: the basic actions, a card's text, Hackerspace's host. Nothing
    // paid before it changes what it asks, and a refusal unwinds the action.
    if !install_requirement_met(state, registry, card_id) {
        return Err(RulesError::InstallRequirementUnmet { card: card_id.clone() });
    }
    // Tithonium's "cannot host cards".
    if let Some(host) = host
        && continuous::cannot_host(state, registry, host)
    {
        return Err(RulesError::HostCannotHost(host));
    }
    let mut rig_card = seed_rig_card(state, registry, card_id.clone())?;
    rig_card.hosted_on_ice = host;
    let install = rig_card.install_id;
    state.runner.rig.push(rig_card);
    payment::place_recurring(state, registry, Side::Runner, Some(install), card_id)
}

/// Swaps the rig install `outgoing` with a copy of `incoming` from the
/// grip (CR 8.8.4b): the installed card goes to the grip, anything hosted
/// on it is trashed, and the grip card becomes installed in the place it
/// left — the same position in the rig and the same host — with no install
/// cost paid and no like card trashed. "When installed" abilities hear it
/// (8.8.4b: the trigger conditions for installing are met), so its
/// `*Installed` event is emitted with nothing paid. The devas' "Swap this
/// program with a deva program from your grip". Nothing when either card
/// is gone by the time it resolves (8.8.2: no legal exchange).
pub(crate) fn swap_rig_card_with_grip_card(state: &mut GameState, registry: &CardRegistry, outgoing: InstallId, incoming: &CardId) -> Result<Vec<GameEvent>, RulesError> {
    let Some(position) = state.runner.rig.iter().position(|card| card.install_id == outgoing) else { return Ok(Vec::new()) };
    let Some(in_grip) = state.runner.grip.iter().position(|card| card == incoming) else { return Ok(Vec::new()) };
    let definition = registry.get(incoming).ok_or_else(|| RulesError::CardNotFoundInRegistry(incoming.clone()))?;
    let (on_ice, on_rig_card) = (state.runner.rig[position].hosted_on_ice, state.runner.rig[position].hosted_on_rig_card);
    state.runner.grip.remove(in_grip);
    let removed = crate::rules::pending_choice::remove_installed_card(state, registry, Side::Runner, &crate::dsl::CardZoneRef::OwnInstalled, outgoing)?
        .ok_or(RulesError::InstallNotFound(outgoing))?;
    let mut events = removed.cascade;
    state.runner.grip.push(removed.card.clone());
    dispatcher::emit(state, registry, &mut events, GameEvent::CardAddedToHand { side: Side::Runner, card: Some(removed.card), install: outgoing, faceup: true })?;
    let mut rig_card = seed_rig_card(state, registry, incoming.clone())?;
    rig_card.hosted_on_ice = on_ice;
    rig_card.hosted_on_rig_card = on_rig_card;
    let install = rig_card.install_id;
    let at = position.min(state.runner.rig.len());
    state.runner.rig.insert(at, rig_card);
    events.extend(payment::place_recurring(state, registry, Side::Runner, Some(install), incoming)?);
    let installed = match definition.card_type {
        CardType::Program => GameEvent::ProgramInstalled { side: Side::Runner, card: incoming.clone(), memory_cost: definition.memory_cost.unwrap_or(0) as u8, credits_paid: 0, from_heap: false, from_grip: true },
        CardType::Hardware => GameEvent::HardwareInstalled { side: Side::Runner, card: incoming.clone(), credits_paid: 0, from_heap: false, from_grip: true },
        _ => GameEvent::ResourceInstalled { side: Side::Runner, card: incoming.clone(), credits_paid: 0, x: None, from_heap: false, from_grip: true },
    };
    dispatcher::emit(state, registry, &mut events, installed)?;
    Ok(events)
}

/// Turns one copy of `card_id` among the Runner's facedown installed
/// cards faceup (`Effect::TurnFaceup`, Assimilator's): it regains its
/// characteristics and becomes active where it is (CR 8.1.4e), so into the
/// rig with its recurring credits (1.10.5b) and without `install_into_rig`,
/// which is an install — "install only if" is not asked, and no "when
/// installed" ability hears it. An event, or a Trojan, which is hosted on
/// no ice, may not stand in the rig and is trashed (10.3.1e). The memory
/// limit, the console rule and uniqueness are the checkpoint's, as for
/// any card that becomes active. Nothing when no such copy is there now.
///
/// A copy turned facedown where it stood (`RunnerState::rig_facedown`,
/// Apocalypse's) is asked first: it goes back as the same object it was
/// (CR 1.12.5), its handle, counters and hosted cards with it — a Trojan
/// back onto its ice, or trashed if the ice has left the table since.
pub(crate) fn turn_runner_card_faceup(state: &mut GameState, registry: &CardRegistry, card_id: &CardId) -> Result<Vec<GameEvent>, RulesError> {
    if let Some(position) = state.runner.rig_facedown.iter().position(|installed| &installed.card == card_id) {
        let record = state.runner.rig_facedown.remove(position);
        let install = record.install_id;
        if record.hosted_on_ice.is_some_and(|ice| state.find_corp_install(ice).is_none()) {
            state.runner.heap.push(record.card.clone());
            state.runner.heap.extend(record.hosted_cards);
            let mut events = Vec::new();
            let trashed = GameEvent::CardTrashed { side: Side::Runner, card: card_id.clone(), from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Runner), install: None, damage: None };
            dispatcher::emit(state, registry, &mut events, trashed)?;
            return Ok(events);
        }
        state.runner.rig.push(record);
        return payment::place_recurring(state, registry, Side::Runner, Some(install), card_id);
    }
    let Some(position) = state.runner.installed_facedown.iter().position(|card| card == card_id) else { return Ok(Vec::new()) };
    let card_def = registry.get(card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    state.runner.installed_facedown.remove(position);
    if matches!(card_def.card_type, CardType::Event) || card_def.installs_on_ice {
        state.runner.heap.push(card_id.clone());
        let mut events = Vec::new();
        let trashed = GameEvent::CardTrashed { side: Side::Runner, card: card_id.clone(), from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Runner), install: None, damage: None };
        dispatcher::emit(state, registry, &mut events, trashed)?;
        return Ok(events);
    }
    let rig_card = seed_rig_card(state, registry, card_id.clone())?;
    let install = rig_card.install_id;
    state.runner.rig.push(rig_card);
    payment::place_recurring(state, registry, Side::Runner, Some(install), card_id)
}

/// Turns the rig card `install` facedown where it is (`Effect::
/// TurnFacedown`, Apocalypse's): off the rig, where every reader asks only
/// about active cards, and into `RunnerState::rig_facedown` as the same
/// object (CR 1.12.5) — still installed (8.1.4d), with its counters and the
/// cards it hosts. Programs hosted on it are installed cards of their own
/// and are turned by their own entries. The memory limit and every
/// standing effect it gave are the checkpoint's and the scan's, which no
/// longer find it. Nothing when it is not in the rig.
pub(crate) fn turn_runner_card_facedown(state: &mut GameState, install: InstallId) {
    if let Some(position) = state.runner.rig.iter().position(|installed| installed.install_id == install) {
        let record = state.runner.rig.remove(position);
        state.runner.rig_facedown.push(record);
    }
}

/// Whether `card_id`'s "Install only if…" holds now
/// (`CardDefinition::install_requirement`), asked as the card. The door
/// (`install_into_rig`) and every gate that offers a text install ask it,
/// so they cannot disagree.
pub(crate) fn install_requirement_met(state: &GameState, registry: &CardRegistry, card_id: &CardId) -> bool {
    if continuous::cannot(state, registry, Prohibition::Install) {
        return false;
    }
    let Some(definition) = registry.get(card_id) else { return true };
    // A prohibition about the card being installed (Apex: Invasive
    // Predator's "You cannot install non-virtual resources"), read off the
    // card as an install's price is. A facedown install is of a card with
    // no characteristics (CR 8.1.4a), and never asks.
    if continuous::cannot_install_card(state, registry, definition) {
        return false;
    }
    let Some(requirement) = definition.install_requirement.as_ref() else { return true };
    let ctx = ability::ResolutionContext::for_card(Some(card_id));
    ability::check_requirement(state, requirement, Side::Runner, &ctx, registry).is_ok()
}

/// The credit cost installing `card_def` from the grip would charge right
/// now — the preview `can_install_runner_card_from_grip` needs, and the
/// same question the real install puts (`continuous::install_cost_of`):
/// "the first time each turn" is read off the turn, so asking spends
/// nothing and there is no second path to disagree with.
///
/// Every install path prices through the layer now. There used to be an
/// `InstallKind` here saying which paths Kate's and DZMZ Optimizer's
/// discounts reached, and a per-card discount only the two program paths
/// remembered to subtract; which installs an effect is about is the card's
/// own `Scope::Installing` filter.
pub(crate) fn preview_runner_install_cost(
    state: &GameState,
    registry: &CardRegistry,
    card_def: &crate::dsl::CardDefinition,
) -> u32 {
    continuous::install_cost_of(state, registry, card_def)
}

/// Whether `card_id` could be installed out of the grip by an effect right
/// now — the eligibility gate `CardFilter::InstallableRunnerCard` and
/// `Effect::InstallRunnerCardFromGrip` share, so a selection never offers
/// an install its resolution would refuse: an installable type (a
/// non-Trojan Program, Hardware or Resource — a Trojan's host is a choice
/// no parked effect models yet), affordable, and for a program able to fit
/// once programs are trashed to make room (CR 3.9.3b). The click is no part
/// of it: an effect install costs none.
pub(crate) fn can_install_runner_card_from_grip(
    state: &GameState,
    registry: &CardRegistry,
    card_id: &CardId,
) -> bool {
    can_install_runner_card_from_zone(state, registry, card_id, RunnerCardSource::Grip)
}

/// Where an effect-driven Runner install takes its card from. The grip
/// (Pantograph, Mutual Favor) and the heap (Scrounge, Magdalene
/// Keino-Chemutai) are the only two zones a Runner card is ever installed
/// out of by card text; pricing, budgets and the console rule are the same
/// for both, only the removal differs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunnerCardSource {
    Grip,
    Heap,
    /// The stack, searched — Muse's "search your stack, heap, or grip".
    Stack,
    /// The cards hosted on this rig install (`InstalledRunnerCard::
    /// hosted_cards`) — Madani.
    Hosted(InstallId),
    /// The Runner's set-aside cards (`RunnerState::set_aside`) — The
    /// Wizard's Chest.
    SetAside,
    /// The cards brought outside the deck (`RunnerState::brought`) —
    /// Adam's directives, installed as the game begins (CR 1.5.3b).
    Brought,
}

impl RunnerCardSource {
    fn zone(self, state: &GameState) -> Option<&Vec<CardId>> {
        match self {
            RunnerCardSource::Grip => Some(&state.runner.grip),
            RunnerCardSource::Heap => Some(&state.runner.heap),
            RunnerCardSource::SetAside => Some(&state.runner.set_aside),
            RunnerCardSource::Brought => Some(&state.runner.brought),
            RunnerCardSource::Stack => Some(&state.runner.stack),
            RunnerCardSource::Hosted(host) => crate::rules::pending_choice::hosted_cards_of(state, Some(host)),
        }
    }

    /// Takes a copy of `card` out of this source, and says it did. Out of a
    /// host, the copy with the fewest counters on it (`InstalledRunnerCard::
    /// hosted_counters`, Personal Workshop's countdown) — the one whose
    /// counters ran out, when one did — taken with its counters.
    fn take(self, state: &mut GameState, card: &CardId) -> Option<()> {
        if let RunnerCardSource::Hosted(host) = self
            && let Some(host) = state.runner.rig.iter_mut().find(|c| c.install_id == host)
        {
            let position = (0..host.hosted_cards.len()).filter(|&at| host.hosted_cards[at] == *card).min_by_key(|&at| host.counters_on_hosted(at))?;
            host.take_hosted(position);
            return Some(());
        }
        let zone = self.zone_mut(state)?;
        let position = zone.iter().position(|c| c == card)?;
        zone.remove(position);
        Some(())
    }

    fn zone_mut(self, state: &mut GameState) -> Option<&mut Vec<CardId>> {
        match self {
            RunnerCardSource::Grip => Some(&mut state.runner.grip),
            RunnerCardSource::Heap => Some(&mut state.runner.heap),
            RunnerCardSource::SetAside => Some(&mut state.runner.set_aside),
            RunnerCardSource::Brought => Some(&mut state.runner.brought),
            RunnerCardSource::Stack => Some(&mut state.runner.stack),
            RunnerCardSource::Hosted(host) => crate::rules::pending_choice::hosted_cards_of_mut(state, Some(host)),
        }
    }
}

/// `can_install_runner_card_from_grip`, generalised over the source zone.
pub(crate) fn can_install_runner_card_from_zone(
    state: &GameState,
    registry: &CardRegistry,
    card_id: &CardId,
    source: RunnerCardSource,
) -> bool {
    can_install_runner_card_from_zone_with_discount(state, registry, card_id, source, 0)
}

/// `cost` less an effect's `discount`, never below 0; a negative discount
/// is a surcharge (Masterwork (v37)'s "paying 1[credit] more").
fn discounted(cost: u32, discount: i32) -> u32 {
    (i64::from(cost) - i64::from(discount)).clamp(0, i64::from(u32::MAX)) as u32
}

/// `can_install_runner_card_from_zone` with an effect-granted discount off
/// the price (Illumination's "paying 1[c] less"); 0 for every other install.
pub(crate) fn can_install_runner_card_from_zone_with_discount(
    state: &GameState,
    registry: &CardRegistry,
    card_id: &CardId,
    source: RunnerCardSource,
    discount: i32,
) -> bool {
    if !source.zone(state).is_some_and(|zone| zone.contains(card_id)) || !install_requirement_met(state, registry, card_id) {
        return false;
    }
    if source == RunnerCardSource::Heap && continuous::heap_is_locked(state, registry) {
        return false;
    }
    let Some(card_def) = registry.get(card_id) else { return false };
    match card_def.card_type {
        // A program that does not fit is installed by trashing programs to
        // make room (CR 3.9.3b), so it is out only if trashing every one
        // would not be enough; a second console trashes the first (CR
        // 3.8.5b). Both were refusals until Rules Conformance B.
        CardType::Program => {
            if card_def.installs_on_ice || !crate::rules::install_trash::program_could_fit(state, registry, card_def) {
                return false;
            }
        }
        // A card that installs only onto another (The Personal Touch) has
        // no place a text install could put it: none in the pool lets the
        // Runner choose a host (`CardDefinition::installs_onto`).
        CardType::Hardware | CardType::Resource if card_def.installs_onto.is_some() => return false,
        CardType::Hardware | CardType::Resource => {}
        _ => return false,
    }
    let leaving = (source == RunnerCardSource::Grip).then_some(card_id);
    payment::available(state, registry, Side::Runner, Purpose::Install(card_def)) + payment::interrupt_could_lower(state, registry, Side::Runner, card_def, leaving)
        >= discounted(preview_runner_install_cost(state, registry, card_def), discount)
}

/// `Effect::InstallRunnerCardFromGrip`'s working half: takes `card_id`
/// from the grip, prices it (consuming the same discounts a click install
/// would), pays, seeds and pushes the rig entry, and fires the type's
/// installed event — Pantograph's "you may install 1 card from your grip",
/// Mutual Favor's "you may install that program". A fourth sibling of the
/// three click handlers below rather than a refactor of them: each of
/// those validates the *action's declared* type and owns its own error
/// shape, which `legal_actions` probes, while this path dispatches on the
/// card's actual type after `can_install_runner_card_from_grip` has
/// already vouched for it. A pricing change must touch this and
/// `preview_runner_install_cost` together.
pub(crate) fn install_runner_card_from_grip_paying_cost(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<Vec<GameEvent>, RulesError> {
    install_runner_card_from_zone_paying_cost(next, registry, card_id, RunnerCardSource::Grip)
}

/// `install_runner_card_from_grip_paying_cost`, generalised over the
/// source zone — see `RunnerCardSource`.
pub(crate) fn install_runner_card_from_zone_paying_cost(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    source: RunnerCardSource,
) -> Result<Vec<GameEvent>, RulesError> {
    install_runner_card_from_zone_with_discount(next, registry, card_id, source, 0)
}

/// `install_runner_card_from_zone_paying_cost` with an effect-granted
/// discount — see `can_install_runner_card_from_zone_with_discount`.
pub(crate) fn install_runner_card_from_zone_with_discount(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    source: RunnerCardSource,
    discount: i32,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Runner;
    if source == RunnerCardSource::Heap && continuous::heap_is_locked(next, registry) {
        return Err(RulesError::HeapLocked { card: card_id });
    }
    source.take(next, &card_id).ok_or_else(|| RulesError::CardNotInHand { side, card: card_id.clone() })?;
    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?
        .clone();
    let mut events = Vec::new();
    let paid;
    match card_def.card_type {
        CardType::Program => {
            let memory_cost = card_def.memory_cost.unwrap_or(0);
            events.extend(crate::rules::install_trash::before_program_install(next, registry, &card_id, memory_cost, false)?);
            let cost = discounted(continuous::install_cost_of(next, registry, &card_def), discount);
            paid = ability::pay_cost(next, registry, side, &Cost::Credits(cost), Purpose::Install(&card_def), Some(&card_id))?;
            events.extend(paid.iter().cloned());
            events.extend(install_into_rig(next, registry, &card_id, None)?);
            let installed_event = GameEvent::ProgramInstalled { side, card: card_id, memory_cost: memory_cost as u8, credits_paid: cost, from_heap: source == RunnerCardSource::Heap, from_grip: source == RunnerCardSource::Grip };
            dispatcher::emit(next, registry, &mut events, installed_event)?;
        }
        CardType::Hardware => {
            let cost = discounted(continuous::install_cost_of(next, registry, &card_def), discount);
            paid = ability::pay_cost(next, registry, side, &Cost::Credits(cost), Purpose::Install(&card_def), Some(&card_id))?;
            events.extend(paid.iter().cloned());
            events.extend(install_into_rig(next, registry, &card_id, None)?);
            let installed_event = GameEvent::HardwareInstalled { side, card: card_id, credits_paid: cost, from_heap: source == RunnerCardSource::Heap, from_grip: source == RunnerCardSource::Grip };
            dispatcher::emit(next, registry, &mut events, installed_event)?;
        }
        CardType::Resource => {
            let cost = discounted(continuous::install_cost_of(next, registry, &card_def), discount);
            paid = ability::pay_cost(next, registry, side, &Cost::Credits(cost), Purpose::Install(&card_def), Some(&card_id))?;
            events.extend(paid.iter().cloned());
            events.extend(install_into_rig(next, registry, &card_id, None)?);
            let installed_event = GameEvent::ResourceInstalled { side, card: card_id, credits_paid: cost, x: None, from_heap: source == RunnerCardSource::Heap, from_grip: source == RunnerCardSource::Grip };
            dispatcher::emit(next, registry, &mut events, installed_event)?;
        }
        _ => return Err(RulesError::CardTypeMismatch { card: card_id, expected: "a program, hardware or resource" }),
    }
    // A text install can happen mid-run, paid for from outside the credit
    // pool (Methuselah's "during runs"), which Shackleton Grid hears —
    // after the install it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(next, registry, &paid)?);
    Ok(events)
}

/// Where `install_program_onto` puts a program: a piece of ice for a
/// Trojan, or a rig card hosting it (`InstalledRunnerCard::
/// hosted_on_rig_card`, as Hackerspace hosts a resource).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramHost {
    Ice(InstallId),
    RigCard(InstallId),
}

/// Whether `card_id` could be installed out of `source` onto a host of
/// this kind right now: a program, a Trojan exactly when the host is ice,
/// able to fit once programs are trashed to make room (CR 3.9.3b), and
/// affordable. The gate `Effect::InstallProgramOnHost` asks before it
/// installs, as `can_install_runner_card_from_zone` is for the rig.
pub(crate) fn can_install_program_onto(state: &GameState, registry: &CardRegistry, card_id: &CardId, source: RunnerCardSource, onto_ice: bool, ignoring_install_cost: bool) -> bool {
    if !source.zone(state).is_some_and(|zone| zone.contains(card_id)) || !install_requirement_met(state, registry, card_id) {
        return false;
    }
    if source == RunnerCardSource::Heap && continuous::heap_is_locked(state, registry) {
        return false;
    }
    let Some(card_def) = registry.get(card_id) else { return false };
    card_def.card_type == CardType::Program
        && card_def.installs_on_ice == onto_ice
        && crate::rules::install_trash::program_could_fit(state, registry, card_def)
        && (ignoring_install_cost
            || payment::available(state, registry, Side::Runner, Purpose::Install(card_def))
            + payment::interrupt_could_lower(state, registry, Side::Runner, card_def, (source == RunnerCardSource::Grip).then_some(card_id))
            >= preview_runner_install_cost(state, registry, card_def))
}

/// Installs the program `card_id` out of `source` onto `host`, paying its
/// cost — Muse's "If that program is a trojan, install it on a piece of
/// ice. Otherwise, install it on this program." The text install's steps
/// (`install_runner_card_from_zone_with_discount`): the memory limit's
/// trash (CR 8.5.16c), the price, the rig entry, `ProgramInstalled`; with
/// the host set on the entry, as `install_program_on_ice` and Hackerspace's
/// resource install set theirs.
pub(crate) fn install_program_onto(
    next: &mut GameState,
    registry: &CardRegistry,
    card_id: CardId,
    source: RunnerCardSource,
    host: ProgramHost,
    ignoring_install_cost: bool,
) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Runner;
    let card_def = registry.get(&card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?.clone();
    if card_def.card_type != CardType::Program {
        return Err(RulesError::CardTypeMismatch { card: card_id, expected: "a program" });
    }
    if source == RunnerCardSource::Heap && continuous::heap_is_locked(next, registry) {
        return Err(RulesError::HeapLocked { card: card_id });
    }
    source.take(next, &card_id).ok_or_else(|| RulesError::CardNotInHand { side, card: card_id.clone() })?;
    let memory_cost = card_def.memory_cost.unwrap_or(0);
    let mut events = crate::rules::install_trash::before_program_install(next, registry, &card_id, memory_cost, false)?;
    let cost = if ignoring_install_cost { 0 } else { continuous::install_cost_of(next, registry, &card_def) };
    let paid = ability::pay_cost(next, registry, side, &Cost::Credits(cost), Purpose::Install(&card_def), Some(&card_id))?;
    events.extend(paid.iter().cloned());
    let on_ice = match host {
        ProgramHost::Ice(ice) => Some(ice),
        ProgramHost::RigCard(_) => None,
    };
    events.extend(install_into_rig(next, registry, &card_id, on_ice)?);
    if let (ProgramHost::RigCard(rig_host), Some(installed)) = (host, next.runner.rig.last_mut()) {
        installed.hosted_on_rig_card = Some(rig_host);
    }
    let installed_event = GameEvent::ProgramInstalled { side, card: card_id, memory_cost: memory_cost as u8, credits_paid: cost, from_heap: source == RunnerCardSource::Heap, from_grip: source == RunnerCardSource::Grip };
    dispatcher::emit(next, registry, &mut events, installed_event)?;
    events.extend(ability::dispatch_cost_events(next, registry, &paid)?);
    Ok(events)
}

fn install_hardware(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    host: Option<InstallId>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    spend_click(&mut next, side)?;
    take_from_grip(&mut next, side, &card_id)?;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Hardware {
        return Err(RulesError::CardTypeMismatch { card: card_id, expected: "hardware" });
    }
    // "Limit 1 console per player" is not checked here: a second console
    // is installed, and the checkpoint the install's event runs trashes
    // the older one (CR 3.8.5b, 10.3.1d; `checkpoint::enforce_consoles`).
    // It was refused until Rules Conformance B.

    // Asked with the card already out of the grip, as `install_resource`
    // asks: the host must be there and admit it.
    match host {
        Some(host) if next.find_rig_install(host).is_none() || !continuous::may_install_onto(&next, registry, card_def, host) => {
            return Err(RulesError::CannotInstallOnto { card: card_id, host });
        }
        None if card_def.installs_onto.is_some() => return Err(RulesError::MustBeInstalledOnto(card_id)),
        _ => {}
    }
    let cost = continuous::install_cost_onto(&next, registry, card_def, host);

    let mut events = vec![GameEvent::ClickSpent { side }];
    let paid = ability::pay_cost(&mut next, registry, side, &Cost::Credits(cost), Purpose::Install(card_def), Some(&card_id))?;
    events.extend(paid.iter().cloned());
    events.extend(install_into_rig(&mut next, registry, &card_id, None)?);
    if let Some(host) = host
        && let Some(installed) = next.runner.rig.last_mut()
    {
        installed.hosted_on_rig_card = Some(host);
    }
    // A console's memory is deliberately *not* applied here: memory is derived
    // from what is installed (`memory::available_memory`), so a console's
    // "+1[mu]" takes effect by virtue of the console being in the rig and
    // goes away when it leaves. This used to add the bonus one-way, which
    // meant a trashed console kept granting memory forever.
    //
    // Its "+1 maximum hand size" is the same: `turn::max_hand_size` asks
    // `continuous::hand_size`, which finds the card in the rig or does not.
    //
    // Dispatched like a Program or Resource install — a piece of hardware
    // can react to its own install (GAMEDRAGON™ Pro). Nothing did before,
    // so this used to be a bare push.
    let installed_event = GameEvent::HardwareInstalled { side, card: card_id, credits_paid: cost, from_heap: false, from_grip: true };
    dispatcher::emit(&mut next, registry, &mut events, installed_event)?;

    // Paid off a card, the spend is the Runner's to hear (The Twinning)
    // — after the effect it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);
    Ok((next, events))
}

fn install_program(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    trash_first: bool,
    host: Option<InstallId>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;

    let mut next = state.clone();
    spend_click(&mut next, side)?;
    take_from_grip(&mut next, side, &card_id)?;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Program {
        return Err(RulesError::CardTypeMismatch { card: card_id, expected: "a program" });
    }
    // A trojan installs *on* a piece of ICE (`InstallProgramOnIce`), never
    // into the rig on its own. `legal_actions` never offers this pairing,
    // but the handler is the authority — see `RulesError::
    // TrojanMustBeHostedOnIce` for what a hostless trojan did.
    if card_def.installs_on_ice {
        return Err(RulesError::TrojanMustBeHostedOnIce(card_id));
    }
    // The registry is the only authority on the memory cost — the action no
    // longer carries one that could disagree with it. Step 8.5.16c comes
    // before the price: the programs the memory limit makes the Runner
    // trash, and with `trash_first` any they choose (CR 3.9.3b, 8.5.6c).
    // An install over the limit was refused until Rules Conformance B.
    let memory_cost = card_def.memory_cost.unwrap_or(0);
    let mut events = vec![GameEvent::ClickSpent { side }];
    // Onto a host (Djinn), asked with the card out of the grip as
    // `install_hardware` asks; what such a host takes it takes outside the
    // memory limit, so step 8.5.16c has nothing to make room for.
    match host {
        Some(host) if trash_first || next.find_rig_install(host).is_none() || !continuous::may_install_onto(&next, registry, card_def, host) => {
            return Err(RulesError::CannotInstallOnto { card: card_id, host });
        }
        Some(_) => {}
        None => events.extend(crate::rules::install_trash::before_program_install(&mut next, registry, &card_id, memory_cost, trash_first)?),
    }

    // The card's own discount (see `per_card_install_discount`) stacks
    // independently on top of the once-per-turn discount above.
    let cost = continuous::install_cost_onto(&next, registry, card_def, host);

    let paid = ability::pay_cost(&mut next, registry, side, &Cost::Credits(cost), Purpose::Install(card_def), Some(&card_id))?;
    events.extend(paid.iter().cloned());
    events.extend(install_into_rig(&mut next, registry, &card_id, None)?);
    if let Some(host) = host
        && let Some(installed) = next.runner.rig.last_mut()
    {
        installed.hosted_on_rig_card = Some(host);
    }
    // Noise: Hacker Extraordinaire-style identity reaction (Virus-subtype
    // Programs only, unconditional otherwise — no per-turn gate) resolved by
    // `dispatch_event` from this one event. `memory_cost` is a record of
    // what this install actually reserved, read from the registry — it used
    // to be whatever the caller named, which `legal_actions` always set to 0.
    let installed_event =
        GameEvent::ProgramInstalled { side, card: card_id, memory_cost: memory_cost as u8, credits_paid: cost, from_heap: false, from_grip: true };
    dispatcher::emit(&mut next, registry, &mut events, installed_event)?;

    // Paid off a card, the spend is the Runner's to hear (The Twinning)
    // — after the effect it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);
    Ok((next, events))
}

/// Resolves `PlayerAction::InstallProgramOnIce`, per its doc comment.
/// Mirrors `install_program` almost exactly (same memory/cost handling,
/// same `ProgramInstalled` event so `OnCardInstalled`/Cookbook-style
/// dispatch keeps working uniformly for a hosted Trojan) — the only two
/// differences are the `installs_on_ice`/host-is-ICE validation up front,
/// and stamping `hosted_on_ice` on the seeded rig card afterward.
fn install_program_on_ice(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    host: InstallId,
    trash_first: bool,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Program {
        return Err(RulesError::CardTypeMismatch { card: card_id, expected: "a program" });
    }
    if !card_def.installs_on_ice {
        return Err(RulesError::NotATrojanProgram(card_id));
    }
    // Resolved by install, never by card: an unrezzed piece of ICE is a
    // legal host, and the Runner is not entitled to know which card it is.
    // Its `CardId` is read out here only so the rig entry and the events
    // below can record the host — nothing derived from it is shown to the
    // Runner that their `ClientView` did not already carry.
    let host_install =
        state.corp.installed.iter().find(|c| c.install_id == host).ok_or(RulesError::InstallNotFound(host))?;
    if host_install.slot != InstallSlot::Ice {
        return Err(RulesError::HostIsNotIce(host_install.card.clone()));
    }
    if card_def.host_must_be_rezzed && !host_install.rezzed {
        return Err(RulesError::HostIsNotRezzed(host));
    }

    let memory_cost = card_def.memory_cost.unwrap_or(0);

    let mut next = state.clone();
    spend_click(&mut next, side)?;
    take_from_grip(&mut next, side, &card_id)?;
    // Same step 8.5.16c as `install_program`. The host validation above has
    // to precede it because a bad host is the more specific complaint.
    let mut events = vec![GameEvent::ClickSpent { side }];
    events.extend(crate::rules::install_trash::before_program_install(&mut next, registry, &card_id, memory_cost, trash_first)?);

    let cost = continuous::install_cost_of(&next, registry, card_def);

    let paid = ability::pay_cost(&mut next, registry, side, &Cost::Credits(cost), Purpose::Install(card_def), Some(&card_id))?;
    events.extend(paid.iter().cloned());
    events.extend(install_into_rig(&mut next, registry, &card_id, Some(host))?);
    let installed_event = GameEvent::ProgramInstalled { side, card: card_id, memory_cost: memory_cost as u8, credits_paid: cost, from_heap: false, from_grip: true };
    dispatcher::emit(&mut next, registry, &mut events, installed_event)?;

    // Paid off a card, the spend is the Runner's to hear (The Twinning)
    // — after the effect it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);
    Ok((next, events))
}

/// Resolves `PlayerAction::InstallResource`, per its doc comment. Mirrors
/// `install_hardware` (no memory-unit reservation), but — like
/// `install_program` — dispatches its own installed-event afterward, since
/// a Resource is the only Runner install kind so far whose `OnInstall`
/// trigger needs to fire against the just-installed card itself (e.g. Red
/// Team/Telework Contract's "when you install this resource, load N
/// credits onto it").
fn install_resource(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    host: Option<InstallId>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    spend_click(&mut next, side)?;
    take_from_grip(&mut next, side, &card_id)?;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Resource {
        return Err(RulesError::CardNotResource { card: card_id });
    }
    // Asked of the table with the card already out of the grip, as the
    // price is: the host must still be there and still say so.
    if let Some(host) = host
        && (next.find_rig_install(host).is_none() || !continuous::may_install_onto(&next, registry, card_def, host))
    {
        return Err(RulesError::CannotInstallOnto { card: card_id, host });
    }
    let cost = continuous::install_cost_onto(&next, registry, card_def, host);

    let mut events = vec![GameEvent::ClickSpent { side }];
    // An install cost of X is named first (CR 1.16.2c), so X is the first
    // answer the payment takes — read before paying takes it, as an
    // ability's is.
    let mut paid = Vec::new();
    let mut x = None;
    if let Some(additional) = &card_def.additional_install_cost {
        x = additional.names_x().then(|| next.payment_answers.first().copied()).flatten();
        paid.extend(ability::pay_cost(&mut next, registry, side, additional, Purpose::Install(card_def), Some(&card_id))?);
    }
    paid.extend(ability::pay_cost(&mut next, registry, side, &Cost::Credits(cost), Purpose::Install(card_def), Some(&card_id))?);
    events.extend(paid.iter().cloned());
    events.extend(install_into_rig(&mut next, registry, &card_id, None)?);
    if let Some(host) = host
        && let Some(installed) = next.runner.rig.last_mut()
    {
        installed.hosted_on_rig_card = Some(host);
    }
    let credits_paid = cost + x.unwrap_or(0);
    let installed_event = GameEvent::ResourceInstalled { side, card: card_id, credits_paid, x, from_heap: false, from_grip: true };
    dispatcher::emit(&mut next, registry, &mut events, installed_event)?;

    // Paid off a card, the spend is the Runner's to hear (The Twinning)
    // — after the effect it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);
    Ok((next, events))
}


/// `PlayerAction::BreakSubroutineWithClick`'s handler: the bioroid rule,
/// "[click]: break 1 subroutine on this ICE". Cross-checks `ice_id`
/// against the ICE actually being encountered before delegating —
/// `transition_subroutine` identifies the `RunIce` positionally and cannot
/// catch a caller-supplied mismatch on its own.
///
/// This and `Effect::BreakSubroutines` (an icebreaker's paid ability) are
/// the only two ways a subroutine is broken. A third, `PlayerAction::
/// BreakSubroutine`, used to break any subroutine on any ICE for nothing —
/// no breaker, no strength, no cost — and was offered at every encounter,
/// which made ICE a no-op card class and every icebreaker worthless
/// (ROADMAP Rules Audit T1). It is deleted rather than gated: gating it
/// would have duplicated `BreakSubroutines`.
fn break_subroutine_with_click(
    state: &GameState,
    ice_id: CardId,
    subroutine_index: usize,
    registry: &CardRegistry,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;

    let run = state.active_run.as_ref().ok_or(RulesError::NoActiveRun)?;
    if run.phase != RunPhase::EncounterIce {
        return Err(RulesError::NotInEncounter);
    }
    let current_ice = run.ice.get(run.position).ok_or(RulesError::NotInEncounter)?;
    if current_ice.card_id != ice_id {
        return Err(RulesError::MismatchedIceId {
            expected: current_ice.card_id.clone(),
            actual: ice_id,
        });
    }
    // The click is the ice's own ability ("[click]: Break 1 subroutine on
    // this ice"), so ice that has lost its abilities offers it no more.
    if !registry.get(&ice_id).is_some_and(|c| c.click_breakable) || crate::rules::active::lost_abilities(state, registry, current_ice.install_id) {
        return Err(RulesError::IceNotClickBreakable(ice_id));
    }
    // A subroutine only a printed subtype may break (Semak-samun's
    // "except using a fracter") is not clickable through either — a click
    // is no fracter.
    if current_ice.subroutines.get(subroutine_index).is_some_and(|s| s.definition.only_breakable_by.is_some()) {
        return Err(RulesError::SubroutineNotBreakableByThis { ice: ice_id, index: subroutine_index });
    }
    // A printed subroutine past the ice's `BreakLimit` is not clickable
    // either: a click is no icebreaker, so no exception covers it.
    let printed = current_ice.subroutines.get(subroutine_index).is_some_and(|s| !s.gained);
    let limit = continuous::breaks_left(state, registry, current_ice, None).filter(|_| printed);
    if limit == Some(0) {
        return Err(RulesError::SubroutineNotBreakableByThis { ice: ice_id, index: subroutine_index });
    }

    let mut next = state.clone();
    spend_click(&mut next, side)?;
    let mut events = vec![GameEvent::ClickSpent { side }];
    // Armored Servers' additional cost to break, as an icebreaker's break
    // pays it (`ability::break_pending`).
    let cost_events = ability::pay_additional_costs(&mut next, registry, crate::dsl::CostedStep::BreakSubroutine)?;
    events.extend(cost_events.clone());
    // The break is imminent (Tyr's Hand): asked first, and broken when the
    // asking is over, from what is left of it. A subroutine that is not
    // there or not pending is refused as the break itself would refuse it.
    match current_ice.subroutines.get(subroutine_index).map(|subroutine| subroutine.status) {
        None => return Err(RulesError::InvalidSubroutineIndex(subroutine_index)),
        Some(run::SubroutineStatus::Pending) => {}
        Some(_) => return Err(RulesError::SubroutineAlreadyHandled),
    }
    if let Some(asked) = crate::rules::prevention::subroutines_broken(&mut next, registry, &[(subroutine_index, limit.is_some())], None)? {
        events.extend(asked);
    } else {
        if limit.is_some() && let Some(run) = next.active_run.as_mut() {
            run.this_encounter.limited_breaks += 1;
        }
        events.extend(run::advance_run(&mut next, RunAction::BreakSubroutine(subroutine_index), registry)?);
    }
    events.extend(ability::dispatch_cost_events(&mut next, registry, &cost_events)?);
    paid_ability::note_window_action(&mut next, side);

    Ok((next, events))
}

/// Pays and resolves the `ability_index`-th `AbilityDef` on `card_id`, per
/// `PlayerAction::ActivateAbility`'s doc comment. Symmetric like
/// `turn::end_turn`/`turn::discard_card` — the acting side is derived rather
/// than taken as a parameter. Outside a Paid Ability Window, this is
/// derived from `state.phase` exactly as before (unchanged behavior).
/// Inside one, either side may respond — *which* side is still resolved by
/// zone (Corp `installed && rezzed` vs Runner `rig`, disjoint by
/// construction, so unambiguous), but *whether* they're allowed to act now
/// is gated by `window.active_priority` instead.
/// The resolution context an activated ability runs in: pinned to its
/// install, or — for an identity, which has none — to the card alone, so
/// nothing downstream goes looking for a rig position that does not exist.
fn ability_ctx<'a>(is_identity: bool, target: InstallId, card_id: &'a CardId) -> ability::ResolutionContext<'a> {
    if is_identity {
        ability::ResolutionContext::for_card(Some(card_id))
    } else {
        ability::ResolutionContext::for_install(target, card_id)
    }
}

/// `ability_ctx` for asking and spending paid ability `index`'s
/// requirement: its use limit is keyed by the printed ability
/// (`OncePerTurnKey::ability`).
fn use_ctx<'a>(is_identity: bool, target: InstallId, card_id: &'a CardId, card: &crate::dsl::CardDefinition, index: usize) -> ability::ResolutionContext<'a> {
    ability_ctx(is_identity, target, card_id).using(card, index)
}

fn activate_ability(
    state: &GameState,
    registry: &CardRegistry,
    target: InstallId,
    ability_index: usize,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    // An `InstallId` answers "whose card is this?" directly. This used to
    // scan both zones for a `CardId` and lean on their being "disjoint by
    // construction"; the id makes the owning zone a property of the target
    // rather than an inference from it.
    // An identity is always active and has no install of its own — see
    // `InstallId::CORP_IDENTITY`/`RUNNER_IDENTITY`.
    let corp_install = state.find_corp_install(target);
    // …or a scored agenda, whose abilities are used from the score area:
    // Proprionegation's "hosted agenda counter: the Runner moves to the
    // outermost position of Archives". A scored agenda is always active —
    // it is faceup in front of its owner, with no rez state to check.
    // …or an agenda the Runner stole, whose ability is the Corp's to use
    // from the Runner's score area (Oracle Thinktank).
    let scored = state.corp.find_scored(target).or_else(|| state.runner.find_stolen(target));
    // …or a condition counter, faceup and active on its host (CR 1.13.6d):
    // MCA Informant's "[click], 2[credit]: Trash this resource", which the
    // Runner uses (`AbilityDef::used_by`).
    let condition = state.corp.conditions.iter().find(|condition| condition.handle == target);
    // …or a current in the play area, active there, with the text of an
    // agenda it gained (Media Blitz's Government Takeover).
    let in_play = state.corp.play_area.iter().find(|played| played.handle == target);
    let corp_card = if target == InstallId::CORP_IDENTITY {
        state.corp.identity.clone()
    } else {
        corp_install
            .map(|c| c.card.clone())
            .or_else(|| scored.map(|s| s.card.clone()))
            .or_else(|| condition.map(|c| c.card.clone()))
            .or_else(|| in_play.map(|played| played.card.clone()))
    };
    let corp_active = corp_install.is_some_and(|c| c.rezzed)
        || scored.is_some()
        || condition.is_some()
        || in_play.is_some()
        || (target == InstallId::CORP_IDENTITY && corp_card.is_some());
    let runner_card = match target {
        InstallId::RUNNER_IDENTITY => state.runner.identity.clone(),
        InstallId::RUN_EVENT => run::run_event(state, registry).cloned(),
        // A rig card's abilities, or those of the identity it gains the
        // text of (DJ Fenris's).
        // …or a condition counter the Runner's event became (On the
        // Lam's "[interrupt] → [trash]: Prevent up to 3 tags").
        _ => state.rig_abilities_card(target).cloned().or_else(|| state.runner.conditions.iter().find(|condition| condition.handle == target).map(|condition| condition.card.clone())),
    };
    let runner_active = runner_card.is_some();
    // Neutralize All Threats (CR 7.1.5d): no card's ability of the
    // Runner's while the basic trash of the card they access is theirs to
    // pay for.
    if runner_active && !corp_active
        && let Some(card) = must_trash_now(state, registry)
    {
        return Err(RulesError::MustTrashIfAble { card });
    }
    // Neither an identity nor the run's event has an install of its own.
    let is_identity = matches!(target, InstallId::CORP_IDENTITY | InstallId::RUNNER_IDENTITY | InstallId::RUN_EVENT);

    // Whose card it is, read off where the install is — an install id names
    // one card on one side of the table. It used to be read off the phase
    // outside a window, which placed only the acting side's own cards: an
    // ability the other side uses on a card the *acting* side does not own
    // (Rotary's "Only the Corp can use this ability", a Runner card the
    // Corp uses on its own turn) was never found. The checks below still
    // hold the user, once `used_by` has named them, to their own action
    // phase or their priority.
    let side = match &state.paid_ability_window {
        Some(window) => {
            if corp_active {
                Side::Corp
            } else if runner_active {
                Side::Runner
            } else {
                // Neither zone has it — fall through to the CardNotActive
                // check below either way; `window.active_priority` here is
                // only used to shape that error's payload.
                window.active_priority
            }
        }
        None => match state.phase {
            GamePhase::Action(_) if corp_card.is_some() => Side::Corp,
            GamePhase::Action(_) if runner_card.is_some() => Side::Runner,
            GamePhase::Action(side) => side,
            actual => return Err(RulesError::NotInActionPhase { actual }),
        },
    };

    let (active, card) = match side {
        Side::Corp => (corp_active, corp_card),
        Side::Runner => (runner_active, runner_card),
    };
    if !active {
        // Two different failures, kept distinct: an install the acting side
        // owns but cannot use right now (an unrezzed Corp card) is named,
        // because that side can see it; an id matching nothing on the table
        // has no card to name at all.
        return match card {
            Some(card) => Err(RulesError::CardNotActive { side, card }),
            None => Err(RulesError::InstallNotFound(target)),
        };
    }
    let card_id = card.expect("an active install always resolves to a card");
    // A card that has lost its abilities has none to use (CR 9.1.9a).
    if crate::rules::active::lost_abilities(state, registry, target) {
        return Err(RulesError::AbilitiesLost { card: card_id });
    }
    // Whose words the index names (`active::ability_texts`): the card's
    // own, or a text it has gained — Media Blitz's agenda, an icebreaker
    // Baba Yaga hosts — resolved as this install from here on.
    let Some((card_id, ability_index)) = crate::rules::active::ability_at(state, registry, target, ability_index).map(|(card, index)| (card.clone(), index)) else {
        return Err(RulesError::InvalidAbilityIndex(ability_index));
    };

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    let ability = card_def
        .abilities
        .get(ability_index)
        .ok_or(RulesError::InvalidAbilityIndex(ability_index))?;
    // An agenda the Runner stole is inactive in their score area unless
    // its text says otherwise (CR 3.2.3, 4.5.4) — Oracle Thinktank's
    // requirement is that text. Found there for that one card, every
    // other stolen agenda's ability was offered to the Corp: a stolen
    // Private Security Force's meat damage, and the Corp could not even
    // be named as its owner by the action list.
    if scored.is_some()
        && state.corp.find_scored(target).is_none()
        && !ability.requirement.as_ref().is_some_and(crate::dsl::EffectRequirement::works_from_runners_score_area)
    {
        return Err(RulesError::CardNotActive { side, card: card_id });
    }
    // An ability used from the hand is not there to use on the table (CR
    // 9.1.8b): `ActivateHandAbility` is its door.
    if ability.trigger != Trigger::Paid || ability.from_hand {
        return Err(RulesError::AbilityNotManuallyActivatable(ability_index));
    }
    // N-Pot's "only the Runner can use this ability": the card is the
    // Corp's, but the Runner pays and acts. Resolved before the priority
    // and phase checks below, so they are applied to the side that will
    // actually be spending.
    let side = ability.used_by.unwrap_or(side);
    // Hákarl 1.0's "the Runner cannot use paid abilities printed on
    // bioroid ice": asked of the user, so a bioroid's ability the Corp
    // uses is untouched, and here rather than in the action list, which
    // probes this.
    if side == Side::Runner
        && card_def.side == Side::Corp
        && matches!(card_def.card_type, CardType::Ice(_))
        && card_def.subtypes.contains(&crate::dsl::CardSubtype::Bioroid)
        && continuous::cannot(state, registry, crate::dsl::Prohibition::BioroidIceAbilities)
    {
        return Err(RulesError::AbilityProhibited { card: card_id });
    }
    // Navi Mumbai City Grid's "the Runner cannot use paid abilities on
    // their installed cards except for mid-access abilities and abilities
    // on icebreakers".
    if side == Side::Runner
        && card_def.side == Side::Runner
        && state.find_rig_install(target).is_some()
        && !ability.access
        && !card_def.subtypes.contains(&crate::dsl::CardSubtype::Icebreaker)
        && continuous::cannot(state, registry, crate::dsl::Prohibition::InstalledCardAbilities)
    {
        return Err(RulesError::AbilityProhibited { card: card_id });
    }
    // Vikram 1.0's and Jak Sinclair's "cannot use programs": every paid
    // ability a program prints, a breaker's too. Wendigo's "the Runner
    // cannot use the chosen program" is the same word bound to one install
    // (`Effect::Prohibit::this_install` under the selection's `then`).
    if side == Side::Runner
        && card_def.side == Side::Runner
        && card_def.card_type == CardType::Program
        && (continuous::cannot(state, registry, crate::dsl::Prohibition::UsePrograms)
            || crate::rules::lingering::prohibits_install(state, crate::dsl::Prohibition::UsePrograms, target))
    {
        return Err(RulesError::AbilityProhibited { card: card_id });
    }
    // A [click] ability is an action (CR 9.5.2a), taken in the action
    // window of its user's turn: never in a paid ability window, which
    // admits no actions (CR 9.2.7b). Mid-run it is refused already, by
    // `apply_action`'s run guard; with a window open the side resolved
    // above is whoever holds priority, so this is also what keeps the
    // Runner off Pennyshaver in the Corp's post-action window.
    if ability.is_action() {
        paid_ability::require_no_window(state)?;
    }
    // An interrupt window admits interrupts only, and an interrupt is used
    // only about what is parked. That used to be `Effect::Prevent`'s own
    // refusal alone, which is enough when the prevention is the effect;
    // No One Home's waits behind a trace, which would start anywhere — in
    // the window at the end of the Runner's turn, in the sweep — and only
    // fail to prevent anything once the trace was lost.
    let interrupting = state.pending_prevention.is_some();
    let about_what_is_parked = |word: &crate::dsl::Preventable| {
        state.pending_prevention.as_ref().is_some_and(|pending| prevention::matches(word, &pending.what, state, registry))
    };
    match ability.effect.prevents() {
        Some(word) if !about_what_is_parked(&word) => return Err(RulesError::NothingToPrevent),
        None if interrupting => return Err(RulesError::ActionBlockedByPrevention),
        _ => {}
    }
    // A mid-access ability is the Runner's, at step 7.2.2 of an access and
    // nowhere else (CR 9.3.6b); and a breach opens no paid ability window
    // (CR 7.2, 7.5), so nothing else is used during one but an interrupt.
    // The second half is what the active player's standing permission
    // below would otherwise let through: the Runner fired their credit
    // abilities between accesses to pay a trash cost, in a window the
    // rules do not have.
    if ability.access {
        if side != Side::Runner || !run::at_mid_access_window(state) {
            return Err(RulesError::NotInMidAccessWindow);
        }
    } else if run::breaching(state) && !interrupting {
        return Err(RulesError::NotPermittedInThisWindow);
    }
    if let Some(window) = &state.paid_ability_window {
        if window.active_priority != side {
            return Err(RulesError::NotYourPriority { expected: window.active_priority, actual: side });
        }
    } else if let GamePhase::Action(acting) = state.phase
        && acting != side
    {
        return Err(RulesError::NotInActionPhase { actual: state.phase });
    }
    if let Some(requirement) = &ability.requirement {
        ability::check_requirement(state, requirement, side, &use_ctx(is_identity, target, &card_id, card_def, ability_index), registry)?;
    }

    let mut next = state.clone();
    let mut events = Vec::new();
    // Taken before the cost, which may trash the card the effect reads
    // (Fermenter): see `ResolutionContext::last_known`.
    let last_known = ability::last_known(&next, &ability_ctx(is_identity, target, &card_id), registry);
    // Set aside, not trashed, when the cost uninstalls the card and the
    // effect acts on what it hosts (CR 9.5.5): Read-Write Share's hosted
    // cards go into the stack, and a "whenever you trash" hears nothing.
    // Into a zone of the state's, not the resolution's, because the effect
    // may park (Street Peddler's choice); what it leaves is trashed as the
    // action ends (`ability::trash_set_aside_by_host`).
    if let (Some(cost), Some(host)) = (&ability.cost, next.runner.rig.iter_mut().find(|c| c.install_id == target))
        && cost.uninstalls_its_source()
        && ability.effect.acts_on_hosted_cards()
    {
        let cards = std::mem::take(&mut host.hosted_cards);
        host.hosted_counters.clear();
        host.turned_facedown = 0;
        next.runner.set_aside_by_host = Some(crate::rules::state::SetAsideByHost { host: target, cards, facedown: card_def.hosts_facedown });
    }
    let mut cost_events = Vec::new();
    let mut chosen_x = None;
    if let Some(cost) = &ability.cost {
        // A conditional per-ability discount (e.g. Marjanah: "-1 to use if
        // you made a successful run this turn") only meaningfully applies
        // to `Cost::Credits` — re-evaluated fresh every activation, no
        // once-per-turn consumption, unlike `first_install_discount`.
        let discounted = match (cost, &ability.cost_discount_if) {
            (Cost::Credits(amount), Some((requirement, discount)))
                if ability::check_requirement(&next, requirement, side, &ability_ctx(is_identity, target, &card_id), registry).is_ok() =>
            {
                Cost::Credits(amount.saturating_sub(*discount))
            }
            _ => cost.clone(),
        };
        // An X cost is asked first (CR 1.16.2c), so X is the first answer
        // the payment will take — read before paying takes it.
        chosen_x = discounted.names_x().then(|| next.payment_answers.first().copied()).flatten();
        cost_events = ability::pay_cost_ctx(&mut next, registry, side, &discounted, Purpose::Ability(card_def, ability_ctx(is_identity, target, &card_id).acting_install), &ability_ctx(is_identity, target, &card_id))?;
        events.extend(cost_events.iter().cloned());
    }
    // X is written into the effect as any chosen number is.
    let effect = match chosen_x {
        Some(x) => ability.effect.clone().with_chosen_number(x),
        None => ability.effect.clone(),
    };
    // So is the agenda the cost forfeited (Quarantine System's "for each
    // printed agenda point on the forfeited agenda"), which a choice parked
    // ahead of what reads it would otherwise outlive.
    let effect = match ability::forfeited_by(&cost_events) {
        Some(agenda) => ability::with_forfeited_agenda(effect, &agenda, registry),
        None => effect,
    };
    // "When used" abilities meet their condition as the cost is paid (CR
    // 9.5.7b), so the use is heard with the cost's events, after the effect
    // — the Payment Rule's order for every cost — rather than dispatched
    // into the middle of the resolution it announces.
    // What the cost took, heard with it (F2P's 2[credit], which GameNET
    // hears as a Corp card's ability making the Runner spend).
    if let Some(took) = ability::took_credits(&cost_events, side, Some(&card_id)) {
        events.push(took.clone());
        cost_events.push(took);
    }
    let activated = GameEvent::AbilityActivated { side, card_id: card_id.clone(), ability_index, install: (!is_identity).then_some(target), action: ability.is_action() };
    events.push(activated.clone());
    cost_events.push(activated);
    // Cold Read's "a program you used during that run": every use of an
    // installed Runner card is an activation of its ability (CR 9.1.6).
    if side == Side::Runner
        && !is_identity
        && let Some(run) = next.active_run.as_mut().filter(|run| !run.used.contains(&target))
    {
        run.used.push(target);
    }
    // What the cost took besides the card itself (Rosetta 2.0's program
    // removed from the game), so the effect can read its printed cost, as
    // an event's additional cost is read (`EventPlayed::paid_with`).
    let paid_with: Vec<CardId> = cost_events
        .iter()
        .filter_map(|event| match event {
            GameEvent::CardTrashed { card, .. } | GameEvent::CardAddedToHand { card: Some(card), .. } | GameEvent::CardRemovedFromGame { card, .. } => Some(card),
            _ => None,
        })
        .filter(|card| **card != card_id)
        .cloned()
        .collect();
    let mut effect_ctx = ability::ResolutionContext { last_known, paid_with, ..ability_ctx(is_identity, target, &card_id) };
    let resolved = ability::evaluate_effect(&mut next, &effect, &mut effect_ctx, registry)?;
    // A break paid for by losing [click] (Eli 1.0's, Zed 2.0's own), which
    // Zed 2.0's last subroutine asks of the run.
    if matches!(ability.cost, Some(Cost::LoseClicks(_)))
        && resolved.iter().any(|event| matches!(event, GameEvent::SubroutineBroken { .. }))
        && let Some(run) = next.active_run.as_mut()
    {
        run.click_lost_to_break = true;
    }
    events.extend(resolved);
    events.extend(ability::dispatch_cost_events(&mut next, registry, &cost_events)?);
    // `check_requirement` above only reads — without this, a `Paid`
    // ability's `EffectRequirement::OncePerTurn` (e.g. Telework Contract's
    // click ability) would never actually get marked used and could be
    // activated any number of times per turn. Mirrors
    // `process_card_triggers`'s own check-then-consume ordering.
    if let Some(requirement) = &ability.requirement {
        ability::consume_requirement(&mut next, requirement, side, &use_ctx(is_identity, target, &card_id, card_def, ability_index));
    }
    if interrupting {
        paid_ability::note_interrupt(&mut next, side);
        events.extend(prevention::after_interrupt(&mut next, registry)?);
    } else {
        paid_ability::note_window_action(&mut next, side);
    }

    Ok((next, events))
}

/// `PlayerAction::ActivateHandAbility`: an ability a card in its owner's
/// hand says is used from there (`AbilityDef::from_hand`, CR 9.1.8b) —
/// Tocsin's "[click], 1[credit], reveal and trash this ice from HQ:". An
/// action (`validate` holds every such ability to one), so it is taken in
/// its owner's action window and nowhere else, like a [click] ability on
/// the table; the rest is `activate_ability`'s order — requirement, cost,
/// effect, then the cost's events. The card has no install, so the effect
/// resolves as the card (`ResolutionContext::for_card`).
fn activate_hand_ability(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
    ability_index: usize,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let card_def = registry.get(&card_id).ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    let side = card_def.side;
    let in_hand = match side {
        Side::Corp => state.corp.hq.contains(&card_id),
        Side::Runner => state.runner.grip.contains(&card_id),
    };
    if !in_hand {
        return Err(RulesError::CardNotInHand { side, card: card_id });
    }
    let ability = card_def.abilities.get(ability_index).ok_or(RulesError::InvalidAbilityIndex(ability_index))?;
    if ability.trigger != Trigger::Paid || !ability.from_hand {
        return Err(RulesError::AbilityNotManuallyActivatable(ability_index));
    }
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    let ctx = ability::ResolutionContext::for_card(Some(&card_id)).using(card_def, ability_index);
    if let Some(requirement) = &ability.requirement {
        ability::check_requirement(state, requirement, side, &ctx, registry)?;
    }

    let mut next = state.clone();
    let mut events = Vec::new();
    let mut cost_events = Vec::new();
    if let Some(cost) = &ability.cost {
        cost_events = ability::pay_cost_ctx(&mut next, registry, side, cost, Purpose::Ability(card_def, ctx.acting_install), &ctx)?;
        events.extend(cost_events.iter().cloned());
    }
    // Heard with the cost's events, as `activate_ability`'s is.
    let activated = GameEvent::AbilityActivated { side, card_id: card_id.clone(), ability_index, install: None, action: ability.is_action() };
    events.push(activated.clone());
    cost_events.push(activated);
    let mut effect_ctx = ability::ResolutionContext::for_card(Some(&card_id));
    events.extend(ability::evaluate_effect(&mut next, &ability.effect, &mut effect_ctx, registry)?);
    events.extend(ability::dispatch_cost_events(&mut next, registry, &cost_events)?);
    if let Some(requirement) = &ability.requirement {
        ability::consume_requirement(&mut next, requirement, side, &ctx);
    }
    // "Whenever you finish resolving … an action on an expendable card"
    // (Nuvem SA): Tocsin's, used from HQ.
    if ability.is_action() && card_def.subtypes.contains(&crate::dsl::CardSubtype::Expendable) {
        dispatcher::finished_resolving(&mut next, registry, &mut events, side, card_id)?;
    }
    paid_ability::note_window_action(&mut next, side);
    Ok((next, events))
}

/// The Corp's basic action "[click], 1[credit]: Advance 1 installed card"
/// (CR 5.2.6f), per `PlayerAction::AdvanceCard`'s doc comment: the click
/// and the credit, then `advance`. Corp-only, like `install_card`/
/// `rez_ice`.
fn advance_card(
    state: &GameState,
    registry: &CardRegistry,
    target: InstallId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    if continuous::cannot(state, registry, Prohibition::Advance) {
        return Err(RulesError::AdvanceProhibited);
    }
    // Resolved before any cost is paid: `pay_cost` wants the acting card,
    // and a stale `InstallId` must not cost the Corp a click and a credit.
    let card_id = state.find_corp_install(target).ok_or(RulesError::InstallNotFound(target))?.card.clone();
    let mut next = state.clone();
    spend_click(&mut next, side)?;

    let mut events = vec![GameEvent::ClickSpent { side }];
    events.extend(ability::pay_cost(&mut next, registry, side, &Cost::Credits(1), Purpose::Advance(target), Some(&card_id))?);
    events.extend(advance(&mut next, registry, target)?);
    Ok((next, events))
}

/// Whether the Corp can advance the install `target` as the table stands
/// — **the one predicate** `advance` and the action list both ask, so the
/// mask never offers an advance the engine refuses. CR 1.18.3: an agenda,
/// or a card that says it can be advanced (an `advancement_requirement`,
/// `0` for "you can advance this ice"), "even while it is unrezzed" —
/// unless the card's own text narrows that: Tyrant's, Woodcutter's and
/// Salvage's "You can advance this ice **if it is rezzed**" is a standing
/// `Cannot(Advance)` the card says about itself while it is not
/// (`continuous::cannot_install`, read off the copy, as Vulnerability
/// Audit's "You cannot score this agenda if it was installed this turn"
/// is). Rejected: a `bool` beside `advancement_requirement`, which is the
/// standing-effect field the Continuous Effect Rule forbids. The Corp's
/// own prohibition on advancing anything (The Price of Freedom) is the
/// basic action's and stays there.
pub(crate) fn may_be_advanced(state: &GameState, registry: &CardRegistry, target: InstallId) -> bool {
    state.find_corp_install(target).and_then(|installed| registry.get(&installed.card)).is_some_and(|card| card.advancement_requirement.is_some())
        && !continuous::cannot_install(state, registry, Prohibition::Advance, target)
}

/// Advances `target` — CR 1.18.1, "to advance a card is to place an
/// advancement counter from the bank on it" — **the one place a card is
/// advanced**, so that `Trigger::OnAdvance` hears every advancement
/// wherever it comes from. CR 1.18.1 goes on: "the Corp typically
/// advances cards with a basic action during their action phase, but card
/// abilities can also advance cards", and the basic action
/// (`advance_card`) is the only caller today because no card in the
/// embedded catalog advances by its text: every "advance" printed there is
/// a card saying it can be (1.18.3), a listener ("whenever you advance",
/// "did not install or advance this turn"), or a *placement* of counters,
/// which is not advancing (1.18.2, `Effect::PlaceAdvancementCounters`).
/// Measured 1 October 2026 over the catalog's fifteen sets; the Rules
/// Audit's "advancing vs placing" entry has the record. A card ability
/// that advances would be an `Effect` calling this and nothing else —
/// never a counter written beside its own `CardAdvanced`, which is how a
/// second advancing path would have missed the dispatch. The call was the
/// tail of `advance_card`, under the click and the credit, where an effect
/// could not reach it.
///
/// CR 1.18.3: "the Corp can only advance certain installed cards" — an
/// agenda, or a card whose text says it can be, which a card file says
/// with an `advancement_requirement` (`0` for "you can advance this
/// ice"), and not one whose own text says "not now" (`may_be_advanced`);
/// everything else is `CardNotAdvanceable`. No "was this the first
/// advancement?" flag is recorded: the event carries
/// `advancement_tokens`, and `EffectRequirement::
/// WasFirstAdvancementThisCard` reads it from the
/// `ability::ResolutionContext` the dispatch builds.
pub(crate) fn advance(next: &mut GameState, registry: &CardRegistry, target: InstallId) -> Result<Vec<GameEvent>, RulesError> {
    let card_id = next.find_corp_install(target).ok_or(RulesError::InstallNotFound(target))?.card.clone();
    if registry.get(&card_id).is_none() {
        return Err(RulesError::CardNotFoundInRegistry(card_id));
    }
    if !may_be_advanced(next, registry, target) {
        return Err(RulesError::CardNotAdvanceable { card: card_id });
    }
    let installed = next.corp.installed.iter_mut().find(|c| c.install_id == target).ok_or(RulesError::InstallNotFound(target))?;

    installed.advancement_tokens += 1;
    let advancement_tokens = installed.advancement_tokens;
    let install = installed.install_id;
    let mut events = Vec::new();
    let advanced_event = GameEvent::CardAdvanced { install, card: Some(card_id), advancement_tokens };
    dispatcher::emit(next, registry, &mut events, advanced_event)?;
    Ok(events)
}

/// Resolves `PlayerAction::ScoreAgenda`, per its doc comment. Corp-only,
/// costs 1 click, no rez requirement.
fn score_agenda(
    state: &GameState,
    registry: &CardRegistry,
    target: InstallId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_phase(state, GamePhase::Action(Side::Corp))?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = score_install(&mut next, registry, target, true)?;
    Ok((next, events))
}

/// Whether the Corp could score `target` now, whoever asks — Big Deal's
/// "You may score that card, **if able**" (`EffectRequirement::Scorable`),
/// offered only when it is. Everything `score_install` refuses, asked
/// without paying: an agenda, not forbidden, its requirement met as the
/// table stands, and its additional costs to score affordable. Not the
/// action's phase and window, which are the action's (`score_agenda`), not
/// the score's: a card's text scores in the middle of its own resolution.
pub(crate) fn scorable(state: &GameState, registry: &CardRegistry, target: InstallId) -> bool {
    scorable_with(state, registry, target, true)
}

/// [`scorable`], asking the advancement requirement only when
/// `requirement` (Research Grant's score of another copy waives it).
pub(crate) fn scorable_with(state: &GameState, registry: &CardRegistry, target: InstallId, requirement: bool) -> bool {
    let Some(installed) = state.find_corp_install(target) else { return false };
    let Some(card_def) = registry.get(&installed.card) else { return false };
    if card_def.card_type != CardType::Agenda || continuous::cannot_install(state, registry, Prohibition::ScoreAgendas, target) {
        return false;
    }
    let required = continuous::advancement_requirement(state, registry, target).unwrap_or(0);
    (!requirement || (installed.advancement_tokens as i32) >= required)
        && continuous::score_costs(state, registry, target).iter().all(|(cost, source, source_install)| {
            let ctx = match source_install {
                Some(install) => ability::ResolutionContext::for_install(*install, source),
                None => ability::ResolutionContext::for_card(Some(source)),
            };
            ability::cost_is_affordable(state, registry, Side::Corp, cost, Purpose::Other, &ctx)
        })
}

/// Scores the agenda at `target` into `next`: the score itself, which the
/// action (`score_agenda`) and a card's text (`Effect::Score`, Big Deal)
/// share, so a score by text pays the same costs, keeps the same
/// dividends and is heard as the same `AgendaScored`. Was the body of
/// `score_agenda` until a card scored outside the action phase.
/// `requirement` is whether the advancement requirement is asked: always,
/// but for Research Grant's score of another copy.
pub(crate) fn score_install(next: &mut GameState, registry: &CardRegistry, target: InstallId, requirement: bool) -> Result<Vec<GameEvent>, RulesError> {
    let side = Side::Corp;
    let state: &GameState = next;
    // Luminal Transubstantiation's lockout. Asked here and by
    // `legal_actions`, of the same predicate, so the two can't disagree.
    if continuous::cannot_install(state, registry, Prohibition::ScoreAgendas, target) {
        return Err(RulesError::CannotScoreAgendasThisTurn);
    }

    let position = state
        .corp
        .installed
        .iter()
        .position(|installed| installed.install_id == target)
        .ok_or(RulesError::InstallNotFound(target))?;
    // Advancement lives on the *install*, so with two copies of one agenda
    // installed this reads the tokens on the copy the Corp actually chose —
    // the first-match-by-card lookup this replaced could score the wrong one.
    let card_id = state.corp.installed[position].card.clone();
    let advancement_tokens = state.corp.installed[position].advancement_tokens;
    let server = state.corp.installed[position].server;

    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Agenda {
        return Err(RulesError::CardNotAgenda { card: card_id });
    }
    // As the table stands (Ontological Dependence), and signed: a
    // requirement lowered to 0 or below is met by no counters (CR 1.17.3a).
    let required = continuous::advancement_requirement(state, registry, target).unwrap_or(0);
    if requirement && (advancement_tokens as i32) < required {
        return Err(RulesError::AdvancementRequirementNotMet {
            card: card_id,
            current: advancement_tokens,
            required,
        });
    }
    let agenda_points = continuous::agenda_points_in(state, registry, card_def, Side::Corp, None);

    // No click is spent. Scoring is not one of the Corp's actions in
    // Netrunner: an agenda with enough advancement may be scored any time
    // the Corp has priority during their own turn, including on zero clicks
    // before ending it. This used to `spend_click`, "matching AdvanceCard's
    // shape" — and it changed what was scorable: a 5/3 advanced with the
    // turn's last click could not be scored until the next turn (ROADMAP
    // Rules Audit T6).
    let installed_this_turn = state.corp.installed[position].installed_this_turn;
    // Advanced this turn, by the copy's own record (`turn_log::CopyTurn`).
    // A counter placed by a card's text is not advancing (CR 1.18.2), and
    // the log counts only `CardAdvanced` as `OnAdvance`.
    let advanced_this_turn = state.corp.installed[position].this_turn.count(state.turn, crate::dsl::Trigger::OnAdvance) > 0;
    // Additional costs to score (Word on the Street), paid with the score
    // and followed by a checkpoint before the agenda moves (CR 1.16.10b–c).
    // Scoring has no cost of its own to add them to, and a Corp that will
    // not pay them simply does not score (CR 1.17.3b), so an unpayable one
    // refuses the score, which is what keeps it off the action list.
    let mut cost_events = Vec::new();
    for (cost, source, source_install) in continuous::score_costs(next, registry, target) {
        let ctx = match source_install {
            Some(install) => ability::ResolutionContext::for_install(install, &source),
            None => ability::ResolutionContext::for_card(Some(&source)),
        };
        cost_events.extend(ability::pay_cost_ctx(next, registry, side, &cost, Purpose::Other, &ctx)?);
    }
    let mut events = cost_events.clone();
    if !cost_events.is_empty() {
        events.extend(checkpoint::state_based(next, registry, None));
        if next.is_over() {
            return Ok(events);
        }
    }
    // Scored is uninstalled (CR 1.17.5), so it leaves by the door. No
    // agenda prints an interrupt about leaving, so nothing is announced.
    // The agenda is named by its install, not by `position`: a cost that
    // trashed a card ahead of it (Azef Protocol's) moved it down the list.
    let install_id = target;
    let (_, mut announced) = uninstall::corp_install(next, registry, install_id)?.ok_or(RulesError::InstallNotFound(install_id))?;
    announced.extend(ability::trash_conditions_on(next, install_id));
    // Dividends: every advancement counter past the requirement becomes
    // `dividends` agenda counters on the scored copy (Off the Books) — the
    // requirement as it was when the score began, before the agenda moved
    // (CR 10.13.2), which is `required` above.
    let past = (advancement_tokens as i32 - required).max(0) as u32;
    let agenda_counters = card_def.dividends.unwrap_or(0).saturating_mul(past);
    next.corp.scored_agendas.push(ScoredAgenda {
        card: card_id.clone(),
        install_id,
        agenda_counters,
        scored_on_turn: next.turn,
        installed_on_scoring_turn: installed_this_turn,
        advanced_on_scoring_turn: advanced_this_turn,
        as_agenda: None,
    });
    next.corp.resources.agenda_points = next.corp.resources.agenda_points.gain(agenda_points as i32);

    let scored_event = GameEvent::AgendaScored { card: card_id.clone(), agenda_points, server, advancement_tokens };
    events.extend(announced);
    events.push(scored_event.clone());
    if agenda_counters > 0 {
        events.push(GameEvent::CountersAdded { card: card_id.clone(), amount: agenda_counters });
    }
    // `dispatch_event` fires the agenda's own "on score" text (e.g. Hostile
    // Takeover), then the Corp identity's reactive ability if one is set
    // (e.g. Jinteki: Personal Evolution) — unconditional dispatch, no
    // per-turn gate.
    // The win is the checkpoint's, and it comes first: `dispatch_event`
    // checks the score areas before it plans a trigger.
    events.extend(dispatcher::dispatch_event(next, registry, &scored_event)?);
    // The Runner's currents expire, after the score is heard.
    crate::rules::current::agenda_moved(next, registry, &mut events, Side::Corp)?;
    // The additional cost's own events, after, as every payer dispatches
    // them (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(next, registry, &cost_events)?);

    Ok(events)
}

/// Scores `card`, an agenda in HQ, by a card's text (`Effect::ScoreFromHq`,
/// Plan B). Scoring moves the card to the score area (CR 8.2.9); one that is
/// not installed was never advanced, so it lands with no agenda counters
/// from Dividends and its "when scored" trigger reads no advancement. A
/// no-op when the card is no longer in HQ or is not an agenda, and refused,
/// as every score is, while the Corp cannot score agendas. The rest is
/// `score_install`'s landing, in the same order: the points, the event, its
/// triggers, then the Runner's currents.
pub(crate) fn score_from_hq(next: &mut GameState, registry: &CardRegistry, card: &CardId) -> Result<Vec<GameEvent>, RulesError> {
    let Some(position) = next.corp.hq.iter().position(|held| held == card) else { return Ok(Vec::new()) };
    let card_def = registry.get(card).ok_or_else(|| RulesError::CardNotFoundInRegistry(card.clone()))?;
    if card_def.card_type != CardType::Agenda {
        return Ok(Vec::new());
    }
    if continuous::cannot(next, registry, Prohibition::ScoreAgendas) {
        return Err(RulesError::CannotScoreAgendasThisTurn);
    }
    let agenda_points = continuous::agenda_points_in(next, registry, card_def, Side::Corp, None);
    next.corp.hq.remove(position);
    let install_id = next.allocate_install_id();
    next.corp.scored_agendas.push(ScoredAgenda {
        card: card.clone(),
        install_id,
        agenda_counters: 0,
        scored_on_turn: next.turn,
        installed_on_scoring_turn: false,
        advanced_on_scoring_turn: false,
        as_agenda: None,
    });
    next.corp.resources.agenda_points = next.corp.resources.agenda_points.gain(agenda_points as i32);
    let scored_event = GameEvent::AgendaScored { card: card.clone(), agenda_points, server: ServerId::Hq, advancement_tokens: 0 };
    let mut events = vec![scored_event.clone()];
    events.extend(dispatcher::dispatch_event(next, registry, &scored_event)?);
    crate::rules::current::agenda_moved(next, registry, &mut events, Side::Corp)?;
    Ok(events)
}

/// Resolves `PlayerAction::RemoveTag`, per its doc comment. Runner-only.
fn remove_tag(state: &GameState, registry: &CardRegistry) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Runner;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    // A tag the Runner is only considered to have cannot be removed (CR
    // 1.9.4: MCA Informant's, Acme Consulting's), so the action asks for
    // one they were given; asked of `continuous::tags`, it was offered
    // with none and took a tag the Runner did not have.
    if state.runner.tags == 0 {
        return Err(RulesError::RunnerNotTagged);
    }

    let mut next = state.clone();
    spend_click(&mut next, side)?;

    let mut events = vec![GameEvent::ClickSpent { side }];
    let credits = continuous::remove_tag_credits(state, registry);
    let paid = ability::pay_cost(&mut next, registry, side, &Cost::Credits(credits), Purpose::RemoveTag, None)?;
    events.extend(paid.iter().cloned());

    next.runner.tags -= 1;
    let removed = GameEvent::TagRemoved { side, by: side };
    // The Corp's identity may react to a tag coming off however it went
    // (Synapse Global: Faster than Thought).
    dispatcher::emit(&mut next, registry, &mut events, removed)?;

    // Paid off a card, the spend is the Runner's to hear (The Twinning)
    // — after the effect it paid for (`ability::dispatch_cost_events`).
    events.extend(ability::dispatch_cost_events(&mut next, registry, &paid)?);
    Ok((next, events))
}

/// Resolves `PlayerAction::PurgeVirusCounters`, per its doc comment.
/// Corp-only, 3 clicks — the Corp's entire turn.
///
/// Scans both sides: `counter_kind` describes what a card's `counters`
/// field holds, so "every virus counter in play" is exactly "every
/// installed/rigged card whose registry `counter_kind` is `Virus`",
/// regardless of who controls it. No card in the current pool is a Corp
/// card with virus counters, but nothing here assumes that.
///
/// Zeroing an already-zero card is a no-op that still reports the card as
/// purged — matching the physical action (you sweep the board, not
/// individual tokens) and keeping the emitted event a straightforward
/// "these are the virus cards that were on the table."
fn purge_virus_counters(
    state: &GameState,
    registry: &CardRegistry,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;

    let mut next = state.clone();
    let mut events = ability::pay_cost(&mut next, registry, side, &Cost::Clicks(3), Purpose::Other, None)?;
    let purged = purge_all_virus_counters(&mut next, registry);
    dispatcher::emit(&mut next, registry, &mut events, purged)?;

    Ok((next, events))
}

/// The purge itself, shared by the basic action and
/// `Effect::PurgeVirusCounters` (Flyswatter): zeroes the counters of every
/// installed or rigged card whose registry `counter_kind` is `Virus` and
/// reports which cards were swept.
pub(crate) fn purge_all_virus_counters(state: &mut GameState, registry: &CardRegistry) -> GameEvent {
    let holds_virus_counters =
        |card_id: &CardId| registry.get(card_id).and_then(|c| c.counter_kind) == Some(CounterKind::Virus);

    let mut purged = Vec::new();
    let mut removed = 0;
    // What a host keeps on the program it hosts (Progenitor), asked of
    // each rig card before any counter goes.
    let kept: Vec<(InstallId, u32)> = state
        .runner
        .rig
        .iter()
        .filter_map(|rigged| {
            let card = registry.get(&rigged.card)?;
            let keep = continuous::kept_through_purge(state, registry, card, rigged.install_id);
            (keep > 0).then_some((rigged.install_id, keep))
        })
        .collect();
    let keeps = |install: InstallId| kept.iter().find(|(kept, _)| *kept == install).map_or(0, |(_, keep)| *keep);
    for installed in state.corp.installed.iter_mut().filter(|c| holds_virus_counters(&c.card)) {
        removed += installed.counters;
        installed.counters = 0;
        purged.push(installed.card.clone());
    }
    for rigged in state.runner.rig.iter_mut().filter(|c| holds_virus_counters(&c.card)) {
        let left = rigged.counters.min(keeps(rigged.install_id));
        removed += rigged.counters - left;
        rigged.counters = left;
        purged.push(rigged.card.clone());
    }
    // And the ones beside another kind (Contaminate's), which the card
    // keeps.
    for rigged in state.runner.rig.iter_mut().filter(|c| c.virus_counters > 0) {
        removed += rigged.virus_counters;
        rigged.virus_counters = 0;
        purged.push(rigged.card.clone());
    }
    GameEvent::VirusCountersPurged { cards: purged, removed }
}

/// Resolves `PlayerAction::TrashResource`, per its doc comment. Corp-only.
fn trash_resource(
    state: &GameState,
    registry: &CardRegistry,
    target: InstallId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let side = Side::Corp;
    require_phase(state, GamePhase::Action(side))?;
    paid_ability::require_no_window(state)?;
    if !state.runner.is_tagged() {
        return Err(RulesError::RunnerNotTagged);
    }

    // Resolved before the click and 2 credits are spent, so a stale
    // `InstallId` costs the Corp nothing.
    let card_id = state.find_rig_install(target).ok_or(RulesError::InstallNotFound(target))?.card.clone();
    let card_def = registry
        .get(&card_id)
        .ok_or_else(|| RulesError::CardNotFoundInRegistry(card_id.clone()))?;
    if card_def.card_type != CardType::Resource {
        return Err(RulesError::CardNotResource { card: card_id });
    }
    // Jarogniew Mercs while another resource is installed: refused, which
    // is what keeps it off the action list.
    if !continuous::may_trash(state, registry, target, side) {
        return Err(RulesError::CannotBeTrashed(target));
    }

    let mut next = state.clone();
    spend_click(&mut next, side)?;

    let mut events = vec![GameEvent::ClickSpent { side }];
    let credits = continuous::basic_trash_credits(state, registry, target);
    events.extend(ability::pay_cost(&mut next, registry, side, &Cost::Credits(credits), Purpose::Other, None)?);
    // Additional costs to trash it (Sebastião Souza Pessoa, Manuel Lattes
    // de Moura), paid with the click and the credits: all of them or none
    // (CR 1.16.10b), so one the Corp cannot pay refuses the action, which is
    // what keeps it off the action list. The trash is the action's effect,
    // not a cost, so no checkpoint of its own (CR 1.16.10c).
    let mut cost_events = Vec::new();
    for (cost, source, source_install) in continuous::basic_trash_costs(&next, registry, target) {
        let ctx = match source_install {
            Some(install) => ability::ResolutionContext::for_install(install, &source),
            None => ability::ResolutionContext::for_card(Some(&source)),
        };
        cost_events.extend(ability::pay_cost_ctx(&mut next, registry, side, &cost, Purpose::Other, &ctx)?);
    }
    events.extend(cost_events.iter().cloned());

    let position = next
        .runner
        .rig
        .iter()
        .position(|c| c.install_id == target)
        .ok_or(RulesError::InstallNotFound(target))?;
    let removed = next.runner.rig.remove(position);
    ability::file_trashed_rig_card(&mut next, registry, removed.card.clone());
    // The Corp's own basic action: it carries the trash out.
    dispatcher::emit(&mut next, registry, &mut events, GameEvent::CardTrashed { side: Side::Runner, card: card_id, from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Corp), install: None, damage: None })?;
    events.extend(ability::cascade_trash_hosted_on_rig_card(&mut next, registry, &removed));
    events.extend(ability::dispatch_cost_events(&mut next, registry, &cost_events)?);

    Ok((next, events))
}

/// Resolves `PlayerAction::SelectCardToAccess`, per its doc comment.
/// Runner-only, like every other access-resolution action.
fn select_card_to_access(
    state: &GameState,
    registry: &CardRegistry,
    candidate: run::AccessCandidate,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    // Never actually open when this is legal in practice — a window only
    // opens at `PendingChoice`/`PendingInteractiveTrigger`, never at
    // `SelectNextCard` (the only phase this action is legal in) — but kept
    // for consistency with every other access-resolution action below.
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = run::resolve_select_card(&mut next, &candidate, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::StealAgenda`, per its doc comment. Runner-only,
/// like every other access-resolution action.
fn steal_agenda(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = run::resolve_steal(&mut next, &card_id, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::TrashAccessedCard`, per its doc comment.
fn trash_accessed_card(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = run::resolve_trash(&mut next, &card_id, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::PassAccessedCard`, per its doc comment.
fn pass_accessed_card(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    paid_ability::require_no_window(state)?;
    // "They must trash it, if able" (Mumbad Virtual Tour): the pass is
    // refused while the trash would be accepted — paid for, or asking how
    // to pay, which is a trash that can be made.
    let installed = state.active_run.as_ref().and_then(|run| run.access_state.as_ref()).is_some_and(|access| access.pending_install.is_some());
    if installed
        && continuous::must_be_trashed_when_accessed(state, registry, &card_id)
        && matches!(trash_accessed_card(state, registry, card_id.clone()), Ok(_) | Err(RulesError::PaymentChoiceNeeded { .. }))
    {
        return Err(RulesError::MustTrashIfAble { card: card_id });
    }
    // Neutralize All Threats' "You must trash that card by paying its
    // trash cost, if able", of a card wherever it was accessed.
    if let Some(card) = must_trash_now(state, registry) {
        return Err(RulesError::MustTrashIfAble { card });
    }
    let mut next = state.clone();
    let events = run::resolve_pass(&mut next, &card_id, registry)?;
    Ok((next, events))
}

/// The card at its access decision, while a card's text says it must be
/// trashed with the basic trash ability if able (`AccessState::must_trash`,
/// CR 7.1.5d) and that trash would be accepted — paid for, or asking how to
/// pay, which is a trash that can be made. `None` otherwise, so the pass
/// and the Runner's abilities are open again once the trash cannot be paid.
fn must_trash_now(state: &GameState, registry: &CardRegistry) -> Option<CardId> {
    let access = state.active_run.as_ref()?.access_state.as_ref()?;
    let crate::rules::run::AccessPhase::PendingChoice { card_id, .. } = &access.phase else { return None };
    (access.must_trash && matches!(trash_accessed_card(state, registry, card_id.clone()), Ok(_) | Err(RulesError::PaymentChoiceNeeded { .. }))).then(|| card_id.clone())
}

/// Resolves `PlayerAction::PayAccessTrigger`, per its doc comment.
fn pay_access_trigger(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = run::resolve_pay_access_trigger(&mut next, &card_id, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::DeclineAccessTrigger`, per its doc comment.
fn decline_access_trigger(
    state: &GameState,
    registry: &CardRegistry,
    card_id: CardId,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    require_runner_accessing(state)?;
    paid_ability::require_no_window(state)?;
    let mut next = state.clone();
    let events = run::resolve_decline_access_trigger(&mut next, &card_id, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::PassPriority`, per its doc comment. No
/// `require_phase` call — legality is fully governed by
/// `paid_ability::pass_priority`'s own `NotInPaidAbilityWindow`/
/// `NotYourPriority` checks, since the whole point of a window is letting
/// the *non*-active-turn side (e.g. Corp during the Runner's run) act, so
/// gating on `GamePhase::Action(side)` would wrongly reject their pass.
fn pass_priority_action(
    state: &GameState,
    registry: &CardRegistry,
    side: Side,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = paid_ability::pass_priority(&mut next, registry, side)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::SubmitCorpTraceBid`, per its doc comment.
fn submit_corp_trace_bid(state: &GameState, registry: &CardRegistry, amount: u32) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = trace::submit_corp_bid(&mut next, registry, amount)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::SubmitRunnerTraceBid`, per its doc comment.
fn submit_runner_trace_bid(
    state: &GameState,
    registry: &CardRegistry,
    amount: u32,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = trace::submit_runner_bid(&mut next, amount, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::AcceptPendingPaidChoice`, per its doc comment.
fn accept_pending_paid_choice(
    state: &GameState,
    registry: &CardRegistry,
    cost_option_index: Option<usize>,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_accept(&mut next, registry, cost_option_index)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::DeclinePendingPaidChoice`, per its doc comment.
fn decline_pending_paid_choice(
    state: &GameState,
    registry: &CardRegistry,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_decline(&mut next, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::ResolvePendingChoice`, per its doc comment.
fn resolve_pending_choice(
    state: &GameState,
    registry: &CardRegistry,
    option_index: usize,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_choice(&mut next, registry, option_index)?;
    Ok((next, events))
}

fn choose_trigger_to_resolve(
    state: &GameState,
    registry: &CardRegistry,
    index: usize,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_choose_trigger_to_resolve(&mut next, registry, index)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::ToggleCardSelection`, per its doc comment.
fn toggle_card_selection(
    state: &GameState,
    registry: &CardRegistry,
    position: usize,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_toggle_card_selection(&mut next, registry, position)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::ConfirmCardSelection`, per its doc comment.
fn confirm_card_selection(
    state: &GameState,
    registry: &CardRegistry,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_confirm_card_selection(&mut next, registry)?;
    Ok((next, events))
}

/// Resolves `PlayerAction::ChooseServerForPendingDecision`, per its doc comment.
fn choose_server_for_pending_decision(
    state: &GameState,
    registry: &CardRegistry,
    server: ServerTarget,
) -> Result<(GameState, Vec<GameEvent>), RulesError> {
    let mut next = state.clone();
    let events = pending_choice::resolve_choose_server(&mut next, registry, server)?;
    Ok((next, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::test_support::{fixture_install_id, install_of};

    /// An `InstallId` nothing on the table carries — `allocate_install_id`
    /// counts from 1, so this is safely past any fixture's installs.
    const ABSENT_INSTALL: InstallId = InstallId(9_999);
    use crate::dsl::{
        AbilityDef, EffectDuration, CardDefinition, CardType, Cost, Effect, IceType, SubroutineBreakCount,
        SubroutineDef, TriggeredEffect,
    };
    use crate::rules::run::{AccessPhase, EncounteredSubroutine, RunIce, RunState, ServerId, SubroutineStatus};
    use crate::rules::state::{AgendaPoints, Clicks, Credits, PaidAbilityWindow, PlayerResources, WindowCheckpoint};

    /// An empty registry, for every test that doesn't exercise
    /// `PlayerAction::ActivateAbility` and so doesn't need real card
    /// definitions.
    fn registry() -> CardRegistry {
        CardRegistry::new()
    }

    /// See `turn::tests::close_all_windows`'s doc comment — same helper,
    /// duplicated here since that one lives in a private `mod tests`.
    fn close_all_windows(mut state: GameState, registry: &CardRegistry) -> (GameState, Vec<GameEvent>) {
        let mut events = Vec::new();
        while let Some(window) = &state.paid_ability_window {
            let side = window.active_priority;
            let (next, ev) = apply_action(&state, registry, PlayerAction::PassPriority { side })
                .expect("pass priority should succeed");
            state = next;
            events.extend(ev);
        }
        (state, events)
    }

    /// Builds a `RunIce` with `subroutine_count` placeholder `Pending`
    /// subroutines — identity/effect content doesn't matter for tests using
    /// this, only status transitions and counts do.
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

    fn corp_state(clicks: u32, credits: u32) -> GameState {
        GameState {
            corp: crate::rules::state::CorpState {
                resources: PlayerResources {
                    credits: Credits(credits),
                    clicks: Clicks(clicks),
                    agenda_points: AgendaPoints(0),
                },
                ..Default::default()
            },
            runner: crate::rules::state::RunnerState {
                resources: PlayerResources {
                    credits: Credits(0),
                    clicks: Clicks(0),
                    agenda_points: AgendaPoints(0),
                },
                memory_units: crate::rules::state::MemoryUnits(0),
                ..Default::default()
            },
            phase: GamePhase::Action(Side::Corp),
            ..Default::default()
        }
    }

    /// Advancing is `advance`, one function the basic action calls after
    /// its click and credit — so a card ability that advances (CR 1.18.1:
    /// "card abilities can also advance cards"; none in the pool prints
    /// one yet) reaches an "on advance" listener by calling it and nothing
    /// else. Here it is called bare: no click spent, no credit paid, and
    /// the identity still hears the advancement; and CR 1.18.3 holds at
    /// the door, not only at the action.
    #[test]
    fn advancing_through_the_one_door_is_heard_without_a_click_or_a_credit() {
        let mut registry = CardRegistry::new();
        registry.insert(CardDefinition {
            id: CardId("built_to_last".to_string()),
            title: "Built to Last".to_string(),
            side: Side::Corp,
            card_type: CardType::Identity,
            triggers: vec![TriggeredEffect {
                subject: None,
                when: None,
                acts_on_subject: false,
                first_each_turn: false, first_each_encounter: false, granted: false,
                from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnAdvance,
                effects: vec![Effect::GainCredits(Side::Corp, 2)],
                requirement: None,
            }],
            ..Default::default()
        });
        registry.insert(CardDefinition {
            id: CardId("an_agenda".to_string()),
            title: "An Agenda".to_string(),
            side: Side::Corp,
            card_type: CardType::Agenda,
            advancement_requirement: Some(3),
            agenda_points: Some(2),
            ..Default::default()
        });
        registry.insert(CardDefinition {
            id: CardId("an_asset".to_string()),
            title: "An Asset".to_string(),
            side: Side::Corp,
            card_type: CardType::Asset,
            ..Default::default()
        });
        let mut state = corp_state(0, 0);
        state.corp.identity = Some(CardId("built_to_last".to_string()));
        state.corp.installed = vec![
            InstalledCard { card: CardId("an_agenda".to_string()), install_id: InstallId(1), server: ServerId::Remote(0), ..Default::default() },
            InstalledCard { card: CardId("an_asset".to_string()), install_id: InstallId(2), server: ServerId::Remote(1), ..Default::default() },
        ];

        let events = advance(&mut state, &registry, InstallId(1)).expect("advance by the door");
        assert_eq!(state.find_corp_install(InstallId(1)).map(|c| c.advancement_tokens), Some(1));
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardAdvanced { advancement_tokens: 1, .. })));
        assert_eq!(state.corp.resources.credits, Credits(2), "the identity heard it, and nothing else was paid");
        assert_eq!(state.corp.resources.clicks, Clicks(0), "no click: the door is not the action");

        // CR 1.18.3: only an agenda or a card that says it can be advanced.
        assert!(
            matches!(advance(&mut state, &registry, InstallId(2)), Err(RulesError::CardNotAdvanceable { .. })),
            "an asset that does not say it can be advanced"
        );
    }

    /// `stack_size`/`grip_size` are filled with distinct placeholder `CardId`s
    /// (identity doesn't matter for the tests using this — only counts do).
    fn runner_state(clicks: u32, stack_size: u32, grip_size: u32) -> GameState {
        GameState {
            corp: crate::rules::state::CorpState {
                resources: PlayerResources {
                    credits: Credits(0),
                    clicks: Clicks(0),
                    agenda_points: AgendaPoints(0),
                },
                ..Default::default()
            },
            runner: crate::rules::state::RunnerState {
                resources: PlayerResources {
                    credits: Credits(0),
                    clicks: Clicks(clicks),
                    agenda_points: AgendaPoints(0),
                },
                memory_units: crate::rules::state::MemoryUnits(0),
                grip: (0..grip_size).map(|i| CardId(format!("grip_card_{i}"))).collect(),
                stack: (0..stack_size).map(|i| CardId(format!("stack_card_{i}"))).collect(),
                ..Default::default()
            },
            phase: GamePhase::Action(Side::Runner),
            ..Default::default()
        }
    }

    fn corp_state_with_hq_and_installed(
        clicks: u32,
        credits: u32,
        hq: Vec<CardId>,
        installed: Vec<InstalledCard>,
    ) -> GameState {
        let mut state = corp_state(clicks, credits);
        state.corp.hq = hq;
        state.corp.installed = installed;
        state
    }

    /// No `memory_units` parameter: it is derived from the rig by
    /// `rules::memory` and refreshed by `apply_action`, so a fixture that
    /// set it would only be overwritten. A test needing a tight budget
    /// gives its card a large `memory_cost` instead — see
    /// `runner_install_program_with_insufficient_memory_returns_insufficient_memory`.
    fn runner_state_with_grip(clicks: u32, credits: u32, grip: Vec<CardId>) -> GameState {
        let mut state = runner_state(clicks, 0, 0);
        state.runner.resources.credits = Credits(credits);
        state.runner.memory_units =
            crate::rules::state::MemoryUnits(crate::rules::memory::RUNNER_BASE_MEMORY_UNITS);
        state.runner.grip = grip;
        state
    }

    /// A played Event is trashed to the Heap once it resolves. It used to
    /// vanish — `play_event` took it from the grip and put it nowhere — so
    /// the Heap under-counted by one card per Event played.
    #[test]
    fn a_played_event_goes_to_the_heap() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(4, 5, vec![card_id.clone()]);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("sure_gamble", Side::Runner, CardType::Event, 0, None));

        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::PlayEvent { card_id: card_id.clone() }).expect("event plays");

        assert!(next.runner.grip.is_empty());
        assert_eq!(next.runner.heap, vec![card_id]);
    }

    /// Rules Audit T4: the Corp's click-to-draw. Spends a click, moves the
    /// top of R&D into HQ, fires the basic-draw event for its side, and is
    /// refused (and not offered) on an empty R&D.
    #[test]
    fn corp_can_draw_with_a_click_but_not_from_an_empty_rnd() {
        let mut state = corp_state(3, 5);
        state.corp.r_and_d = vec![CardId("bottom".to_string()), CardId("top".to_string())];
        let (next, events) = apply_action(&state, &registry(), PlayerAction::DrawCardClick { side: Side::Corp })
            .expect("the Corp draws with a click");
        assert_eq!(next.corp.resources.clicks, Clicks(2));
        assert_eq!(next.corp.hq, vec![CardId("top".to_string())]);
        assert_eq!(next.corp.r_and_d, vec![CardId("bottom".to_string())]);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::AboutToResolve { what: crate::rules::state::WouldHappen::Draw { side: Side::Corp, amount: 1 } },
                GameEvent::CardDrawn { side: Side::Corp },
                GameEvent::DrewCard { side: Side::Corp, card: CardId("top".to_string()) },
                GameEvent::DrawFinished { side: Side::Corp, count: 1 },
                GameEvent::BasicDrawActionTaken { side: Side::Corp, card: Some(CardId("top".to_string())) },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Draw },
            ]
        );

        let mut empty = corp_state(3, 5);
        empty.corp.r_and_d.clear();
        assert!(apply_action(&empty, &registry(), PlayerAction::DrawCardClick { side: Side::Corp }).is_err());
        assert!(!crate::rules::legal_actions(&empty, &registry()).contains(&PlayerAction::DrawCardClick { side: Side::Corp }));
        assert!(
            !crate::rules::legal_actions(&state, &registry()).contains(&PlayerAction::DrawCardClick { side: Side::Runner }),
            "the Runner's draw is not the Corp's"
        );
    }

    #[test]
    fn corp_gain_credit_click_spends_click_and_gains_credit() {
        let state = corp_state(3, 5);
        let (next, events) = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp })
            .expect("action should succeed");

        assert_eq!(next.corp.resources.clicks, Clicks(2));
        assert_eq!(next.corp.resources.credits, Credits(6));
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CreditsGained {
                    side: Side::Corp,
                    amount: 1
                },
                GameEvent::BasicCreditActionTaken { side: Side::Corp },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::GainCredit },
            ]
        );

        // Original state is untouched.
        assert_eq!(state.corp.resources.clicks, Clicks(3));
        assert_eq!(state.corp.resources.credits, Credits(5));
    }

    #[test]
    fn runner_draw_card_click_spends_click_and_draws_card() {
        let state = runner_state(4, 10, 5);
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::DrawCardClick { side: Side::Runner }).expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(3));
        assert_eq!(next.runner.stack.len(), 9);
        assert_eq!(next.runner.grip.len(), 6);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::AboutToResolve { what: crate::rules::WouldHappen::Draw { side: Side::Runner, amount: 1 } },
                GameEvent::CardDrawn { side: Side::Runner },
                GameEvent::DrewCard { side: Side::Runner, card: CardId("stack_card_9".to_string()) },
                GameEvent::DrawFinished { side: Side::Runner, count: 1 },
                GameEvent::BasicDrawActionTaken { side: Side::Runner, card: Some(CardId("stack_card_9".to_string())) },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Draw },
            ]
        );
    }

    #[test]
    fn spending_click_with_zero_clicks_returns_error() {
        let state = corp_state(0, 5);
        let result = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughClicks {
                side: Side::Corp,
                available: 0,
                requested: 1,
            })
        );
    }

    #[test]
    fn acting_out_of_turn_returns_error() {
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Runner });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_draw_card_click_with_empty_stack_does_not_underflow() {
        let state = runner_state(2, 0, 3);
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::DrawCardClick { side: Side::Runner }).expect("action should succeed");

        assert_eq!(next.runner.stack.len(), 0);
        assert_eq!(next.runner.grip.len(), 3);
        assert_eq!(next.runner.resources.clicks, Clicks(1));
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::BasicDrawActionTaken { side: Side::Runner, card: None },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Draw },
            ]
        );
    }

    #[test]
    fn corp_install_card_moves_card_from_hq_to_installed_and_spends_click_and_credits() {
        let card_id = CardId("ice_wall".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, vec![card_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("ice_wall", Side::Corp, CardType::Ice(crate::dsl::IceType::Barrier), 1, None));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard {
                card_id: card_id.clone(),
                zone: ServerId::Hq,
                slot: InstallSlot::Ice, trash_first: false, host: None,
            },
        )
        .expect("action should succeed");

        assert_eq!(next.corp.resources.clicks, Clicks(2));
        // The first ICE on a server installs for free; the printed cost is
        // the rez cost and is paid by `RezIce`.
        assert_eq!(next.corp.resources.credits, Credits(5));
        assert!(next.corp.hq.is_empty());
        assert_eq!(
            next.corp.installed,
            vec![InstalledCard {
                card: card_id.clone(),
                // The first install of a fresh state — `allocate_install_id`
                // counts from 1, leaving 0 as the fixture placeholder.
                install_id: InstallId(1),
                slot: InstallSlot::Ice,
                // Seamless Launch's eligibility marker — set by every
                // install, cleared at the Corp's next turn start.
                installed_this_turn: true,
                seen_by_runner: false,
                ..Default::default()
            }]
        );
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CardInstalled {
                    side: Side::Corp,
                    install: next.corp.installed[0].install_id,
                    card: Some(card_id),
                    server: ServerId::Hq, from_hq: true,
                },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Install },
            ]
        );

        // Original state is untouched.
        assert_eq!(state.corp.hq, vec![CardId("ice_wall".to_string())]);
        assert!(state.corp.installed.is_empty());
    }

    /// Rules Audit T3: ICE costs 1[c] per piece of ICE already protecting
    /// that server — counted per server, so ICE elsewhere is free of charge.
    #[test]
    fn ice_install_costs_one_credit_per_ice_already_protecting_the_server() {
        let card_id = CardId("ice_wall".to_string());
        let already = |server, id| InstalledCard {
            card: CardId("ice_wall".to_string()),
            install_id: InstallId(id),
            server,
            slot: InstallSlot::Ice,
            ..Default::default()
        };
        let state = corp_state_with_hq_and_installed(
            3,
            5,
            vec![card_id.clone()],
            vec![already(ServerId::Hq, 1), already(ServerId::Hq, 2), already(ServerId::RnD, 3)],
        );
        let mut registry = CardRegistry::new();
        registry.insert(test_card("ice_wall", Side::Corp, CardType::Ice(crate::dsl::IceType::Barrier), 4, None));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard { card_id: card_id.clone(), zone: ServerId::Hq, slot: InstallSlot::Ice, trash_first: false, host: None },
        )
        .expect("third ICE on HQ costs 2");
        assert_eq!(next.corp.resources.credits, Credits(3), "two ICE already on HQ; the one on R&D does not count");
        assert!(events.contains(&GameEvent::CreditsSpent { side: Side::Corp, amount: 2 }));
    }

    /// Rules Audit T7: ◆. A second copy of a unique card replaces the first
    /// — the Runner's to the Heap, the Corp's to Archives — and a
    /// non-unique card is untouched by the rule.
    #[test]
    fn a_second_active_copy_of_a_unique_card_trashes_the_first() {
        let mut pennyshaver = test_card("pennyshaver", Side::Runner, CardType::Hardware, 0, None);
        pennyshaver.unique = true;
        let mut spin_doctor = test_card("spin_doctor", Side::Corp, CardType::Asset, 0, None);
        spin_doctor.unique = true;
        let registry = CardRegistry::from_cards(vec![pennyshaver, spin_doctor, test_card("sure_gamble", Side::Runner, CardType::Hardware, 0, None)]);

        let penny = CardId("pennyshaver".to_string());
        let mut state = runner_state_with_grip(4, 5, vec![penny.clone(), penny.clone()]);
        state.runner.rig = Vec::new();
        let (state, _) = apply_action(&state, &registry, PlayerAction::InstallHardware { card_id: penny.clone(), host: None }).unwrap();
        assert_eq!(state.runner.rig.len(), 1);
        let (state, events) = apply_action(&state, &registry, PlayerAction::InstallHardware { card_id: penny.clone(), host: None }).unwrap();
        assert_eq!(state.runner.rig.len(), 1, "the second copy replaced the first");
        assert_eq!(state.runner.heap, vec![penny.clone()]);
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardTrashed { side: Side::Runner, card, .. } if *card == penny)));

        let doctor = CardId("spin_doctor".to_string());
        let installed = vec![InstalledCard {
            card: doctor.clone(),
            install_id: InstallId(1),
            server: ServerId::Remote(0),
            slot: InstallSlot::Root,
            rezzed: true,
            ..Default::default()
        }];
        let mut state = corp_state_with_hq_and_installed(3, 5, vec![doctor.clone()], installed);
        state.next_install_id = 2;
        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard { card_id: doctor.clone(), zone: ServerId::Remote(1), slot: InstallSlot::Root, trash_first: false, host: None },
        )
        .unwrap();
        // A facedown card is not active, so the second copy sits beside the
        // first: the ◆ rule is about active cards, and used to be applied
        // at install, which trashed a copy the rules leave alone.
        assert_eq!(next.corp.installed.len(), 2, "two copies, one of them facedown");
        assert!(!events.iter().any(|e| matches!(e, GameEvent::CardTrashed { side: Side::Corp, card, .. } if *card == doctor.clone())));

        // Rezzing it is what makes it active — and the older copy goes.
        let second = next.corp.installed.iter().find(|c| !c.rezzed).expect("the new copy is facedown").install_id;
        let (next, events) = apply_action(&next, &registry, PlayerAction::RezIce { ice: second }).unwrap();
        assert_eq!(next.corp.installed.len(), 1);
        assert_eq!(next.corp.installed[0].server, ServerId::Remote(1), "the copy that became active stays");
        assert_eq!(next.corp.archives, vec![ArchivedCard::faceup(doctor.clone())], "a rezzed copy lands faceup");
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardTrashed { side: Side::Corp, card, .. } if *card == doctor)));
    }

    /// Rules Audit T5: a remote holds one agenda or asset, so installing a
    /// second one trashes the first — faceup if it was rezzed, facedown if
    /// not. An upgrade is not an occupant in this sense and does not block.
    #[test]
    fn installing_an_agenda_or_asset_over_a_remotes_occupant_trashes_the_occupant() {
        let agenda = CardId("offworld_office".to_string());
        let asset = CardId("pad_campaign".to_string());
        let upgrade = CardId("manegarm_skunkworks".to_string());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("offworld_office", Side::Corp, CardType::Agenda, 0, Some(4)));
        registry.insert(test_card("pad_campaign", Side::Corp, CardType::Asset, 2, None));
        registry.insert(test_card("manegarm_skunkworks", Side::Corp, CardType::Upgrade, 2, None));
        let installed = vec![
            InstalledCard {
                card: asset.clone(),
                install_id: InstallId(1),
                server: ServerId::Remote(0),
                slot: InstallSlot::Root,
                rezzed: true,
                ..Default::default()
            },
            InstalledCard {
                card: upgrade.clone(),
                install_id: InstallId(2),
                server: ServerId::Remote(0),
                slot: InstallSlot::Root,
                ..Default::default()
            },
        ];
        let state = corp_state_with_hq_and_installed(3, 5, vec![agenda.clone()], installed);

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard { card_id: agenda.clone(), zone: ServerId::Remote(0), slot: InstallSlot::Root, trash_first: false, host: None },
        )
        .expect("installing over is legal");

        let remote_root: Vec<&CardId> =
            next.corp.installed.iter().filter(|c| c.server == ServerId::Remote(0)).map(|c| &c.card).collect();
        assert_eq!(remote_root, vec![&upgrade, &agenda], "the asset left, the upgrade stayed, the agenda arrived");
        assert_eq!(next.corp.archives, vec![ArchivedCard::faceup(asset.clone())], "a rezzed occupant lands faceup");
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardTrashed { side: Side::Corp, card, .. } if *card == asset)));

        // An unrezzed occupant lands facedown, and an upgrade installs
        // alongside without trashing anything.
        let mut next = next;
        next.corp.hq.push(agenda.clone());
        let (next, _) = apply_action(
            &next,
            &registry,
            PlayerAction::InstallCard { card_id: agenda.clone(), zone: ServerId::Remote(0), slot: InstallSlot::Root, trash_first: false, host: None },
        )
        .expect("a second copy over the first");
        assert_eq!(next.corp.archives.last().map(|a| a.facedown), Some(true));
        let mut next = next;
        next.corp.hq.push(upgrade.clone());
        let (next, events) = apply_action(
            &next,
            &registry,
            PlayerAction::InstallCard { card_id: upgrade.clone(), zone: ServerId::Remote(0), slot: InstallSlot::Root, trash_first: false, host: None },
        )
        .expect("upgrades stack");
        assert!(!events.iter().any(|e| matches!(e, GameEvent::CardTrashed { .. })));
        assert_eq!(next.corp.installed.iter().filter(|c| c.server == ServerId::Remote(0)).count(), 3);
    }

    /// Rules Audit T3: agendas, assets and upgrades install for free — the
    /// printed cost is what rezzing costs.
    #[test]
    fn root_installs_cost_no_credits_regardless_of_printed_cost() {
        let card_id = CardId("pad_campaign".to_string());
        let state = corp_state_with_hq_and_installed(3, 0, vec![card_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("pad_campaign", Side::Corp, CardType::Asset, 2, None));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard { card_id, zone: ServerId::Remote(0), slot: InstallSlot::Root, trash_first: false, host: None },
        )
        .expect("a broke Corp can still install an asset");
        assert_eq!(next.corp.resources.credits, Credits(0));
        assert!(!events.iter().any(|e| matches!(e, GameEvent::CreditsSpent { .. })));
    }

    #[test]
    fn corp_install_card_not_in_registry_returns_card_not_found_in_registry() {
        let card_id = CardId("ice_wall".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, vec![card_id.clone()], Vec::new());

        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallCard { card_id: card_id.clone(), zone: ServerId::Hq, slot: InstallSlot::Ice, trash_first: false, host: None },
        );

        assert_eq!(result, Err(RulesError::CardNotFoundInRegistry(card_id)));
    }

    #[test]
    fn corp_install_card_with_insufficient_credits_for_the_ice_tax_returns_not_enough_credits() {
        let card_id = CardId("ice_wall".to_string());
        // One ICE already on HQ makes the next one cost 1, which a Corp on
        // zero credits cannot pay. (The printed cost is irrelevant here.)
        let already = InstalledCard {
            card: card_id.clone(),
            install_id: InstallId(1),
            server: ServerId::Hq,
            slot: InstallSlot::Ice,
            ..Default::default()
        };
        let state = corp_state_with_hq_and_installed(3, 0, vec![card_id.clone()], vec![already]);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("ice_wall", Side::Corp, CardType::Ice(crate::dsl::IceType::Barrier), 1, None));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::InstallCard { card_id, zone: ServerId::Hq, slot: InstallSlot::Ice, trash_first: false, host: None },
        );

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Corp, available: 0, requested: 1 })
        );
    }

    #[test]
    fn runner_turn_install_card_returns_not_your_turn() {
        let card_id = CardId("ice_wall".to_string());
        let state = runner_state(3, 5, 3);
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallCard { card_id, zone: ServerId::Hq, slot: InstallSlot::Ice, trash_first: false, host: None },
        );

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn corp_install_card_with_card_not_in_hq_returns_card_not_in_hand() {
        let card_id = CardId("ice_wall".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), Vec::new());
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallCard {
                card_id: card_id.clone(),
                zone: ServerId::Hq,
                slot: InstallSlot::Ice, trash_first: false, host: None,
            },
        );

        assert_eq!(
            result,
            Err(RulesError::CardNotInHand { side: Side::Corp, card: card_id })
        );
    }

    #[test]
    fn corp_install_card_with_zero_clicks_returns_not_enough_clicks() {
        let card_id = CardId("ice_wall".to_string());
        let state = corp_state_with_hq_and_installed(0, 5, vec![card_id.clone()], Vec::new());
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallCard { card_id, zone: ServerId::Hq, slot: InstallSlot::Ice, trash_first: false, host: None },
        );

        assert_eq!(
            result,
            Err(RulesError::NotEnoughClicks { side: Side::Corp, available: 0, requested: 1 })
        );
    }

    /// An asset rezzes on the Corp's own turn for its printed cost. (ICE
    /// does not — see the test after this one.)
    #[test]
    fn corp_rez_asset_flips_installed_card_and_pays_registry_cost() {
        let card_id = CardId("pad_campaign".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1045),
            card: card_id.clone(),
            slot: InstallSlot::Root,
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let registry = CardRegistry::from_cards(vec![test_card("pad_campaign", Side::Corp, CardType::Asset, 1, None)]);
        let (next, events) = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &card_id.0) })
            .expect("action should succeed");

        assert!(next.corp.installed[0].rezzed);
        assert_eq!(next.corp.resources.clicks, Clicks(3));
        assert_eq!(next.corp.resources.credits, Credits(4));
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Corp, amount: 1 },
                GameEvent::IceRezzed { card: card_id, server: ServerId::Remote(0), install: next.corp.installed[0].install_id },
            ]
        );
    }

    /// Rules Audit T10: ICE is rezzed only while the Runner is approaching
    /// it. On the Corp's own turn, with no run, the same install is refused
    /// — pre-emptive rezzing at home is not a thing.
    #[test]
    fn ice_cannot_be_rezzed_on_the_corps_own_turn() {
        let card_id = CardId("ice_wall".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1145),
            card: card_id.clone(),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let registry = CardRegistry::from_cards(vec![test_card("ice_wall", Side::Corp, CardType::Ice(IceType::Barrier), 1, None)]);

        let result = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &card_id.0) });
        assert_eq!(result, Err(RulesError::IceNotBeingApproached { card: card_id }));
        assert!(
            !crate::rules::legal_actions(&state, &registry).iter().any(|a| matches!(a, PlayerAction::RezIce { .. })),
            "and it is not offered"
        );
    }

    #[test]
    fn corp_rez_with_insufficient_credits_returns_not_enough_credits() {
        let card_id = CardId("pad_campaign".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1046),
            card: card_id.clone(),
            slot: InstallSlot::Root,
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 0, Vec::new(), installed);
        let registry = CardRegistry::from_cards(vec![test_card("pad_campaign", Side::Corp, CardType::Asset, 1, None)]);
        let result = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &card_id.0) });

        assert_eq!(result, Err(RulesError::NotEnoughCredits { side: Side::Corp, available: 0, requested: 1 }));
    }

    #[test]
    fn corp_rez_ice_for_card_missing_from_registry_returns_card_not_found_in_registry() {
        let card_id = CardId("ice_wall".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1047),
            card: card_id.clone(),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let result = apply_action(&state, &registry(), PlayerAction::RezIce { ice: install_of(&state, &card_id.0) });

        assert_eq!(result, Err(RulesError::CardNotFoundInRegistry(card_id)));
    }

    #[test]
    fn runner_turn_rez_of_an_asset_outside_a_window_returns_not_your_turn() {
        let mut state = runner_state(3, 5, 3);
        state.corp.installed = vec![InstalledCard {
            install_id: InstallId(1146),
            card: CardId("pad_campaign".to_string()),
            slot: InstallSlot::Root,
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let registry = CardRegistry::from_cards(vec![test_card("pad_campaign", Side::Corp, CardType::Asset, 1, None)]);
        let result = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, "pad_campaign") });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn corp_rez_ice_with_an_id_nothing_is_installed_under_returns_install_not_found() {
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), Vec::new());
        let result = apply_action(&state, &registry(), PlayerAction::RezIce { ice: ABSENT_INSTALL });

        // No `CardId` in the error: the whole point of an `InstallId` is
        // that the actor may not know what card it named.
        assert_eq!(result, Err(RulesError::InstallNotFound(ABSENT_INSTALL)));
    }

    #[test]
    fn corp_rez_ice_already_rezzed_returns_already_rezzed() {
        let card_id = CardId("ice_wall".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1048),
            card: card_id.clone(),
            slot: InstallSlot::Ice,
            rezzed: true,
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let result = apply_action(&state, &registry(), PlayerAction::RezIce { ice: install_of(&state, &card_id.0) });

        assert_eq!(result, Err(RulesError::AlreadyRezzed { card: card_id }));
    }

    #[test]
    fn corp_can_rez_ice_during_run_approach_ice_even_though_phase_is_runner_action() {
        let card_id = CardId("ice_wall".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1049),
            card: card_id.clone(),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let mut state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![RunIce { install_id: InstallId(1049), ..test_ice("ice_wall", 1, false) }],
            jack_out_permitted: true,
            ..Default::default()
        });

        let registry = CardRegistry::from_cards(vec![test_card("ice_wall", Side::Corp, CardType::Ice(IceType::Barrier), 0, None)]);
        let (next, events) = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &card_id.0) })
            .expect("Corp should be able to rez ICE during the Runner's run");

        assert!(next.corp.installed[0].rezzed);
        assert!(next.active_run.as_ref().unwrap().ice[0].rezzed);
        assert_eq!(next.corp.resources.clicks, Clicks(3));
        assert_eq!(next.corp.resources.credits, Credits(5));
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Corp, amount: 0 },
                GameEvent::IceRezzed { card: card_id, server: ServerId::Hq, install: next.corp.installed[0].install_id },
            ]
        );
    }

    /// Rules Audit T10: only the ICE at the run's current position is
    /// rezzable — an inner ICE the run has not reached is not, even
    /// mid-run. (This used to pass as "pre-emptive" rezzing.)
    #[test]
    fn corp_cannot_rez_ice_the_run_has_not_reached() {
        let outer = CardId("outer_ice".to_string());
        let inner = CardId("inner_ice".to_string());
        // Explicit ids: two installs sharing the `Default` placeholder
        // would both answer to the same `InstallId`, and this test's whole
        // point is that the *inner* one is what gets rezzed.
        let installed = vec![
            InstalledCard {
                card: outer.clone(),
                install_id: InstallId(1),
                slot: InstallSlot::Ice,
                ..Default::default()
            },
            InstalledCard {
                card: inner.clone(),
                install_id: InstallId(2),
                slot: InstallSlot::Ice,
                ..Default::default()
            },
        ];
        let mut state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![
                RunIce { install_id: InstallId(1), ..test_ice("outer_ice", 1, false) },
                RunIce { install_id: InstallId(2), ..test_ice("inner_ice", 1, false) },
            ],
            jack_out_permitted: true,
            ..Default::default()
        });

        let registry = CardRegistry::from_cards(vec![
            test_card("outer_ice", Side::Corp, CardType::Ice(IceType::Barrier), 0, None),
            test_card("inner_ice", Side::Corp, CardType::Ice(IceType::Barrier), 0, None),
        ]);
        let result = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &inner.0) });
        assert_eq!(result, Err(RulesError::IceNotBeingApproached { card: inner }));

        let (next, _events) = apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, &outer.0) })
            .expect("the approached ICE rezzes");
        let run = next.active_run.unwrap();
        assert!(run.ice[0].rezzed);
        assert!(!run.ice[1].rezzed);
    }

    /// Rules Audit T9: a run ended at the approach-server step by an
    /// "when the Runner approaches this server" ability was never
    /// successful — no `RunSucceeded`, no "when your run is successful"
    /// payout, no successful run in the turn log. And when nothing ends
    /// it there, success arrives on `CompleteRun`, not before.
    #[test]
    fn a_run_ended_at_approach_is_not_successful_and_success_arrives_on_commit() {
        use crate::dsl::{Trigger, TriggeredEffect};
        let void = CardDefinition {
            id: CardId("anoetic_void".to_string()),
            title: "Anoetic Void".to_string(),
            side: Side::Corp,
            card_type: CardType::Upgrade,
            triggers: vec![TriggeredEffect { subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false, text: None, trigger: Trigger::OnApproachServer, effects: vec![Effect::EndTheRun], requirement: None }],
            is_playable: true,
            ..Default::default()
        };
        let payout = CardDefinition {
            id: CardId("payout".to_string()),
            title: "Payout".to_string(),
            side: Side::Runner,
            card_type: CardType::Resource,
            triggers: vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnSuccessfulRun,
                effects: vec![Effect::GainCredits(Side::Runner, 1)],
                requirement: None,
            }],
            is_playable: true,
            ..Default::default()
        };
        let registry = CardRegistry::from_cards(vec![void, payout]);

        let mut state = runner_state(3, 5, 3);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![InstalledRunnerCard { card: CardId("payout".to_string()), ..Default::default() }];
        state.corp.installed = vec![InstalledCard {
            install_id: InstallId(1),
            card: CardId("anoetic_void".to_string()),
            server: ServerId::Remote(0),
            slot: InstallSlot::Root,
            rezzed: true,
            ..Default::default()
        }];

        let (state, _) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Remote(0) }).unwrap();
        let (ended, events) = crate::rules::test_support::through_movement(&state, &registry).unwrap();
        assert!(events.contains(&GameEvent::ServerApproached { server: ServerId::Remote(0) }));
        assert!(events.contains(&GameEvent::RunEndedByEffect { server: ServerId::Remote(0) }));
        assert!(!events.iter().any(|e| matches!(e, GameEvent::RunSucceeded { .. })), "{events:?}");
        assert!(ended.active_run.is_none());
        assert_eq!(ended.runner.resources.credits, Credits(5), "no successful-run payout");
        assert_eq!(ended.this_turn.times(Trigger::OnSuccessfulRun), 0);

        // Without the Void, approaching is still not succeeding; committing is.
        let mut state = state;
        state.corp.installed.clear();
        let (approached, events) = crate::rules::test_support::through_movement(&state, &registry).unwrap();
        assert!(!events.iter().any(|e| matches!(e, GameEvent::RunSucceeded { .. })));
        assert_eq!(approached.runner.resources.credits, Credits(5));
        assert_eq!(
            crate::rules::legal_actions(&approached, &registry),
            vec![PlayerAction::CompleteRun],
            "the last chance to jack out was the movement phase, before the approach"
        );
        let (committed, events) = apply_action(&approached, &registry, PlayerAction::CompleteRun).unwrap();
        assert!(events.contains(&GameEvent::RunSucceeded { server: ServerId::Remote(0) }));
        assert_eq!(committed.runner.resources.credits, Credits(6), "the payout fires on commit");
        assert_eq!(committed.this_turn.times(Trigger::OnSuccessfulRun), 1);
        assert!(
            !crate::rules::legal_actions(&committed, &registry).contains(&PlayerAction::JackOut),
            "a successful run cannot be jacked out of"
        );
    }

    #[test]
    fn runner_initiate_run_starts_run_and_spends_click() {
        let state = runner_state(3, 5, 3);
        let (next, events) = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert_eq!(
            next.active_run,
            Some(RunState {
                finishes: Some(crate::rules::turn_log::SameAction::Run),
                ..Default::default()
            })
        );
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::RunInitiated { server: ServerId::Hq },
                // The initiation's paid ability window (CR 6.9.1e).
                GameEvent::PaidAbilityWindowOpened { side: Side::Runner },
            ]
        );

        // Original state is untouched.
        assert_eq!(state.active_run, None);
    }

    #[test]
    fn runner_initiate_run_populates_ice_from_installed_ice_outermost_first() {
        let outer = InstalledCard {
            install_id: InstallId(1050),
            card: CardId("outer_ice".to_string()),
            slot: InstallSlot::Ice,
            ..Default::default()
        };
        let inner = InstalledCard {
            install_id: InstallId(1051),
            card: CardId("inner_ice".to_string()),
            slot: InstallSlot::Ice,
            rezzed: true,
            ..Default::default()
        };
        let state = corp_state_with_hq_and_installed(0, 0, Vec::new(), vec![outer, inner]);
        let mut state = state;
        state.phase = GamePhase::Action(Side::Runner);
        state.runner = runner_state(3, 5, 3).runner;

        let mut registry = CardRegistry::new();
        registry.insert(test_card("outer_ice", Side::Corp, CardType::Ice(IceType::Barrier), 1, None));
        let mut inner_card = test_card("inner_ice", Side::Corp, CardType::Ice(IceType::Barrier), 1, None);
        inner_card.strength = Some(2);
        inner_card.subroutines =
            vec![SubroutineDef { text: "End the run.".to_string(), effect: Effect::EndTheRun, only_breakable_by: None }];
        registry.insert(inner_card);

        let (next, _events) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("action should succeed");

        let ice = next.active_run.unwrap().ice;
        assert_eq!(ice.len(), 2);
        assert_eq!(ice[0].card_id, CardId("outer_ice".to_string()));
        assert!(ice[0].subroutines.is_empty());
        assert!(!ice[0].rezzed);
        assert_eq!(ice[1].card_id, CardId("inner_ice".to_string()));
        assert_eq!(ice[1].subroutines.len(), 1);
        assert!(ice[1].rezzed);
    }

    #[test]
    fn runner_initiate_run_ignores_root_installs_and_other_servers_ice() {
        let installed = vec![
            InstalledCard {
                install_id: InstallId(1052),
                card: CardId("some_upgrade".to_string()),
                ..Default::default()
            },
            InstalledCard {
                install_id: InstallId(1053),
                card: CardId("remote_ice".to_string()),
                server: ServerId::Remote(0),
                slot: InstallSlot::Ice,
                rezzed: true,
                ..Default::default()
            },
        ];
        let mut state = corp_state_with_hq_and_installed(0, 0, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.runner = runner_state(3, 5, 3).runner;

        let (next, _events) = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("action should succeed");

        assert!(next.active_run.unwrap().ice.is_empty());
    }

    #[test]
    fn runner_initiate_run_with_unregistered_ice_returns_card_not_found_in_registry() {
        let installed = vec![InstalledCard {
            install_id: InstallId(1054),
            card: CardId("mystery_ice".to_string()),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let mut state = corp_state_with_hq_and_installed(0, 0, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.runner = runner_state(3, 5, 3).runner;

        let result = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq });

        assert_eq!(result, Err(RulesError::CardNotFoundInRegistry(CardId("mystery_ice".to_string()))));
    }

    #[test]
    fn runner_initiate_run_with_registered_ice_missing_strength_and_subroutines_still_builds_blank_defaults() {
        let installed = vec![InstalledCard {
            install_id: InstallId(1055),
            card: CardId("vanilla_ice".to_string()),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let mut state = corp_state_with_hq_and_installed(0, 0, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.runner = runner_state(3, 5, 3).runner;
        let registry = CardRegistry::from_cards(vec![test_card("vanilla_ice", Side::Corp, CardType::Ice(IceType::Barrier), 0, None)]);

        let (next, _events) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("action should succeed");

        let ice = next.active_run.unwrap().ice;
        assert_eq!(
            ice,
            vec![RunIce {
                install_id: InstallId(1055),
                card_id: CardId("vanilla_ice".to_string()),
                ice_type: IceType::Barrier,
                subroutines: Vec::new(),
                rezzed: false,
            }]
        );
    }

    #[test]
    fn corp_turn_initiate_run_returns_not_your_turn() {
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_initiate_run_with_run_already_active_returns_run_already_in_progress() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::RnD });

        assert_eq!(result, Err(RulesError::RunAlreadyInProgress));
    }

    #[test]
    fn runner_initiate_run_with_zero_clicks_returns_not_enough_clicks() {
        let state = runner_state(0, 5, 3);
        let result = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughClicks { side: Side::Runner, available: 0, requested: 1 })
        );
    }

    #[test]
    fn runner_jack_out_ends_run_clears_active_run_no_click_cost() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::JackOut).expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(3));
        assert_eq!(next.active_run, None);
        assert_eq!(events, vec![GameEvent::RunJackedOut { server: ServerId::Hq }]);
    }

    #[test]
    fn corp_turn_jack_out_returns_not_your_turn() {
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::JackOut);

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_jack_out_with_no_active_run_returns_no_active_run() {
        let state = runner_state(3, 5, 3);
        let result = apply_action(&state, &registry(), PlayerAction::JackOut);

        assert_eq!(result, Err(RulesError::NoActiveRun));
    }

    #[test]
    fn runner_jack_out_during_initial_approach_returns_illegal_jack_out_window() {
        let installed = vec![InstalledCard {
            install_id: InstallId(1056),
            card: CardId("ice_wall".to_string()),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let mut state = corp_state_with_hq_and_installed(0, 0, Vec::new(), installed);
        state.phase = GamePhase::Action(Side::Runner);
        state.runner = runner_state(3, 5, 3).runner;
        let registry = CardRegistry::from_cards(vec![test_card("ice_wall", Side::Corp, CardType::Ice(IceType::Barrier), 0, None)]);

        let (after_initiate, _) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("initiate run should succeed");
        let result = apply_action(&after_initiate, &registry, PlayerAction::JackOut);

        assert_eq!(result, Err(RulesError::IllegalJackOutWindow { phase: RunPhase::Initiation }));
        assert!(after_initiate.active_run.is_some());
    }

    #[test]
    fn runner_jack_out_succeeds_on_ice_less_server_before_the_approach() {
        let state = runner_state(3, 5, 3);

        let (after_initiate, _) = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("initiate run should succeed");
        let (after_continue, _) = crate::rules::test_support::continue_run(&after_initiate, &registry())
            .expect("continue run should succeed");
        assert_eq!(after_continue.active_run.as_ref().unwrap().phase, RunPhase::Movement);

        let (after_jack_out, events) = apply_action(&after_continue, &registry(), PlayerAction::JackOut)
            .expect("jack out should succeed in the movement phase");

        assert_eq!(after_jack_out.active_run, None);
        // The run was the action, and it is finished now it is over.
        assert_eq!(events, vec![GameEvent::RunJackedOut { server: ServerId::Hq }, GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Run }]);
    }

    #[test]
    fn runner_jack_out_on_concluded_run_propagates_run_already_concluded() {
        // `RunPhase::AccessingCard` — genuinely terminal for `JackOut`,
        // unlike `RunPhase::Success` (legal there — the "approach server"
        // jack-out window; see `runner_jack_out_succeeds_on_ice_less_server_before_access`).
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::AccessingCard,
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(&state, &registry(), PlayerAction::JackOut);

        assert_eq!(
            result,
            Err(RulesError::RunAlreadyConcluded { phase: RunPhase::AccessingCard })
        );
    }

    #[test]
    fn runner_can_initiate_run_again_after_jacking_out() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });

        let (after_jack_out, _) =
            apply_action(&state, &registry(), PlayerAction::JackOut).expect("jack out should succeed");
        let (after_initiate, _) = apply_action(
            &after_jack_out,
            &registry(),
            PlayerAction::InitiateRun { server: ServerId::RnD },
        )
        .expect("initiating a new run should succeed");

        assert_eq!(
            after_initiate.active_run,
            Some(RunState {
                finishes: Some(crate::rules::turn_log::SameAction::Run),
                server: ServerId::RnD,
                phase: RunPhase::Initiation,
                position: 0,
                // `initiate_run` always starts a fresh run with the
                // jack-out window closed (Netrunner/Null Signal Games rule 1) — it only opens
                // via `continue_run`, which this test never calls.
                jack_out_permitted: false,
                ..Default::default()
            })
        );
    }

    #[test]
    fn runner_complete_run_clears_active_run_after_success() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::Success,
            jack_out_permitted: true,
            ..Default::default()
        });
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::CompleteRun).expect("action should succeed");

        // The success, then the breach with no window between (CR 6.9.5):
        // an empty HQ presents nothing, so the run is over.
        assert_eq!(next.runner.resources.clicks, Clicks(3));
        assert_eq!(next.active_run, None);
        assert_eq!(events, vec![GameEvent::RunSucceeded { server: ServerId::Hq }, GameEvent::BreachBegun { server: ServerId::Hq }, GameEvent::RunCompleted { server: ServerId::Hq }]);
    }

    #[test]
    fn runner_complete_run_before_success_returns_run_not_concluded() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(&state, &registry(), PlayerAction::CompleteRun);

        assert_eq!(
            result,
            Err(RulesError::RunNotConcluded { phase: RunPhase::ApproachIce })
        );
    }

    #[test]
    fn corp_turn_complete_run_returns_not_your_turn() {
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::CompleteRun);

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_complete_run_with_no_active_run_returns_no_active_run() {
        let state = runner_state(3, 5, 3);
        let result = apply_action(&state, &registry(), PlayerAction::CompleteRun);

        assert_eq!(result, Err(RulesError::NoActiveRun));
    }

    #[test]
    fn runner_can_initiate_run_again_after_completing_previous_run() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::Success,
            jack_out_permitted: true,
            ..Default::default()
        });

        let (after_complete, _) =
            apply_action(&state, &registry(), PlayerAction::CompleteRun).expect("complete run should succeed");
        let (after_initiate, _) = apply_action(
            &after_complete,
            &registry(),
            PlayerAction::InitiateRun { server: ServerId::RnD },
        )
        .expect("initiating a new run should succeed");

        assert_eq!(
            after_initiate.active_run,
            Some(RunState {
                finishes: Some(crate::rules::turn_log::SameAction::Run),
                server: ServerId::RnD,
                phase: RunPhase::Initiation,
                position: 0,
                // `initiate_run` always starts a fresh run with the
                // jack-out window closed (Netrunner/Null Signal Games rule 1) — it only opens
                // via `continue_run`, which this test never calls.
                jack_out_permitted: false,
                ..Default::default()
            })
        );
    }

    #[test]
    fn runner_complete_run_against_hq_parks_the_run_awaiting_an_access_choice() {
        let mut state = runner_state(3, 5, 3);
        state.corp.hq = vec![CardId("hedge_fund".to_string())];
        state.active_run = Some(RunState {
            phase: RunPhase::Success,
            jack_out_permitted: false,
            ..Default::default()
        });
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::CompleteRun).expect("action should succeed");

        // Not an Agenda and not in the (empty) registry, so nothing is
        // stealable/trashable — but the run still waits for
        // `PassAccessedCard` rather than completing on its own. No window
        // opens for the presented card, nor before the breach: an access
        // has the Runner's mid-access window only (CR 7.2.2, 9.2.10), and
        // that is this decision.
        assert_eq!(
            events,
            vec![
                GameEvent::RunSucceeded { server: ServerId::Hq },
                GameEvent::BreachBegun { server: ServerId::Hq },
                GameEvent::CardAccessed {
                    card: CardId("hedge_fund".to_string()),
                    server: ServerId::Hq,
                    install: None,
                },
            ]
        );
        assert_eq!(next.paid_ability_window, None);
        assert_eq!(
            next.active_run,
            Some(RunState {
                declared_successful: true,
                reached_success_phase: true,
                breached: Some(ServerId::Hq),
                cards_accessed_count: 1,
                access_state: Some(run::AccessState { pending_install: None, pending_install_rezzed: false, outside_breach: None, left: false, took: false, must_trash: false,
                    // Set when the card was presented, and left in place
                    // for the rest of its `PendingChoice`.
                    currently_accessing: Some(CardId("hedge_fund".to_string())),
                    server: ServerId::Hq,
                    candidates: Vec::new(), from_zone: Vec::new(),
                    resolved_cards: Vec::new(),
                    phase: run::AccessPhase::PendingChoice {
                        card_id: CardId("hedge_fund".to_string()),
                        trash_cost: None,
                        mandatory_steal: false,
                        steal_cost: None, trash_also: None,
                    },
                }),
                phase: RunPhase::AccessingCard,
                // A successful run cannot be jacked out of.
                jack_out_permitted: false,
                ..Default::default()
            })
        );
    }

    #[test]
    fn runner_complete_run_against_empty_hq_completes_immediately() {
        let mut state = runner_state(3, 5, 3);
        state.active_run = Some(RunState {
            phase: RunPhase::Success,
            jack_out_permitted: true,
            ..Default::default()
        });
        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::CompleteRun).expect("action should succeed");

        assert_eq!(next.active_run, None);
        assert_eq!(events, vec![GameEvent::RunSucceeded { server: ServerId::Hq }, GameEvent::BreachBegun { server: ServerId::Hq }, GameEvent::RunCompleted { server: ServerId::Hq }]);
    }

    #[test]
    fn corp_end_turn_via_apply_action_hands_control_to_runner() {
        let state = corp_state(0, 5);
        let (next, mut events) =
            apply_action(&state, &registry(), PlayerAction::EndTurn).expect("action should succeed");
        let (next, close_events) = close_all_windows(next, &registry());
        events.extend(close_events);

        assert_eq!(next.phase, GamePhase::Action(Side::Runner));
        assert_eq!(next.runner.resources.clicks, Clicks(4));
        assert!(events.contains(&GameEvent::TurnEnded { side: Side::Corp }));
        assert!(events.contains(&GameEvent::TurnStarted { side: Side::Runner, clicks: 4 }));
    }

    #[test]
    fn runner_continue_run_steps_through_phases_with_no_click_cost() {
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            ice: vec![test_ice("ice_wall", 0, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        // Initiation -> ApproachIce, opening a Paid Ability Window there.
        let (state, events) =
            crate::rules::test_support::continue_run(&state, &registry()).expect("continue should succeed");
        assert_eq!(state.runner.resources.clicks, Clicks(3));
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::ApproachIce);
        assert_eq!(
            events,
            vec![
                GameEvent::IceApproached { server: ServerId::Hq, position: 0 },
                GameEvent::PaidAbilityWindowOpened { side: Side::Runner },
            ]
        );

        // A second ContinueRun is blocked while the window is open.
        let blocked = crate::rules::test_support::continue_run(&state, &registry());
        assert_eq!(
            blocked,
            Err(RulesError::BlockedByPaidAbilityWindow { priority: Side::Runner })
        );

        // Both sides pass -> window closes -> auto-commits ApproachIce ->
        // EncounterIce (ice is rezzed), opening a fresh window there.
        let (state, _) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Runner })
            .expect("pass should succeed");
        let (state, events) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Corp })
            .expect("pass should succeed");
        assert_eq!(state.runner.resources.clicks, Clicks(3));
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::EncounterIce);
        assert_eq!(
            events,
            vec![
                GameEvent::PriorityPassed { side: Side::Corp },
                GameEvent::PaidAbilityWindowClosed,
                GameEvent::IceEncountered {
                    card_id: CardId("ice_wall".to_string()),
                    strength: 0,
                    subroutine_count: 0,
                },
                // No subroutines at all: fully broken as the encounter begins, by
                // no object (CR 6.5.7c).
                GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: None },
                GameEvent::PaidAbilityWindowOpened { side: Side::Runner },
            ]
        );

        // Both sides pass again -> window closes -> auto-resolves (0
        // pending) -> passes the ICE into the movement phase, where the
        // Runner decides alone, so no window opens.
        let (state, _) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Runner })
            .expect("pass should succeed");
        let (state, events) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Corp })
            .expect("pass should succeed");
        assert_eq!(state.runner.resources.clicks, Clicks(3));
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Movement);
        assert!(state.paid_ability_window.is_none());
        assert_eq!(
            events,
            vec![
                GameEvent::PriorityPassed { side: Side::Corp },
                GameEvent::PaidAbilityWindowClosed,
                // Fully broken as it was encountered, having none (CR 6.5.7c).
                GameEvent::EncounterEnded { card_id: CardId("ice_wall".to_string()), install: crate::rules::state::InstallId(0), broken_with: Vec::new(), fully_broken: true, unbroken: 0, broken: 0 },
                GameEvent::IcePassed { server: ServerId::Hq, position: 0, after_fully_breaking: true, rezzed_as: vec![crate::dsl::IceType::Barrier], printed_broken_with: Default::default(), rezzed_bioroid: false, subroutines_resolved: 0, fully_broken_by: None },
            ]
        );

        // Going on opens movement's window; when it closes the server is
        // approached, and that opens none.
        let (state, events) = crate::rules::test_support::continue_run(&state, &registry()).expect("go on");
        assert_eq!(events, vec![GameEvent::PaidAbilityWindowOpened { side: Side::Runner }]);
        let (state, _) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Runner }).unwrap();
        let (state, events) = apply_action(&state, &registry(), PlayerAction::PassPriority { side: Side::Corp }).unwrap();
        assert_eq!(state.runner.resources.clicks, Clicks(3));
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Success);
        assert_eq!(
            events,
            vec![
                GameEvent::PriorityPassed { side: Side::Corp },
                GameEvent::PaidAbilityWindowClosed,
                GameEvent::ServerApproached { server: ServerId::Hq },
            ]
        );
    }

    #[test]
    fn runner_continue_run_with_subroutines_pending_propagates_error() {
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        let result = crate::rules::test_support::continue_run(&state, &registry());

        assert_eq!(result, Err(RulesError::SubroutinesStillPending { pending: 1 }));
    }

    #[test]
    fn corp_turn_continue_run_returns_not_your_turn() {
        let state = corp_state(3, 5);
        let result = crate::rules::test_support::continue_run(&state, &registry());

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_continue_run_with_no_active_run_returns_no_active_run() {
        let state = runner_state(3, 0, 0);
        let result = crate::rules::test_support::continue_run(&state, &registry());

        assert_eq!(result, Err(RulesError::NoActiveRun));
    }

    #[test]
    fn runner_play_event_removes_card_from_grip_and_spends_click_and_credits() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("sure_gamble", Side::Runner, CardType::Event, 5, None));

        let (next, events) = apply_action(&state, &registry, PlayerAction::PlayEvent { card_id: card_id.clone() })
            .expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert_eq!(next.runner.resources.credits, Credits(0));
        assert!(next.runner.grip.is_empty());
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 5 },
                GameEvent::EventPlayed { side: Side::Runner, card: card_id.clone(), paid_with: Vec::new(), x: None },
                GameEvent::FinishedResolving { side: Side::Runner, card: card_id.clone() },
                // Trashed as it finishes resolving (CR 3.7.1).
                GameEvent::CardTrashed { side: Side::Runner, card: card_id, from: crate::dsl::TrashedFrom::PlayArea, by: None, install: None, damage: None },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Play },
            ]
        );

        // Original state is untouched.
        assert_eq!(state.runner.grip, vec![CardId("sure_gamble".to_string())]);
    }

    #[test]
    fn runner_play_event_fires_on_play_trigger_and_grants_credits() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut registry = CardRegistry::new();
        let mut card = test_card("sure_gamble", Side::Runner, CardType::Event, 5, None);
        card.triggers = vec![TriggeredEffect {
            subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
            text: None,
            trigger: Trigger::OnPlay,
            effects: vec![Effect::GainCredits(Side::Runner, 9)],
            requirement: None,
        }];
        registry.insert(card);

        let (next, events) = apply_action(&state, &registry, PlayerAction::PlayEvent { card_id: card_id.clone() })
            .expect("action should succeed");

        // Paid 5 to play, then the OnPlay trigger grants 9 back — net +4.
        assert_eq!(next.runner.resources.credits, Credits(9));
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 5 },
                GameEvent::EventPlayed { side: Side::Runner, card: card_id, paid_with: Vec::new(), x: None },
                GameEvent::TriggerFired { card: CardId("sure_gamble".to_string()), trigger: crate::dsl::Trigger::OnPlay },
                GameEvent::CreditsGained { side: Side::Runner, amount: 9 },
                GameEvent::AbilityGainedCredits { side: Side::Runner, card: CardId("sure_gamble".to_string()) },
                GameEvent::FinishedResolving { side: Side::Runner, card: CardId("sure_gamble".to_string()) },
                // Trashed as it finishes resolving (CR 3.7.1).
                GameEvent::CardTrashed { side: Side::Runner, card: CardId("sure_gamble".to_string()), from: crate::dsl::TrashedFrom::PlayArea, by: None, install: None, damage: None },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Play },
            ]
        );
    }

    #[test]
    fn runner_play_event_not_in_registry_returns_card_not_found_in_registry() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);

        let result = apply_action(&state, &registry(), PlayerAction::PlayEvent { card_id: card_id.clone() });

        assert_eq!(result, Err(RulesError::CardNotFoundInRegistry(card_id)));
    }

    #[test]
    fn runner_play_event_with_insufficient_credits_for_registry_cost_returns_not_enough_credits() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(3, 0, vec![card_id.clone()]);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("sure_gamble", Side::Runner, CardType::Event, 5, None));

        let result = apply_action(&state, &registry, PlayerAction::PlayEvent { card_id });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Runner, available: 0, requested: 5 })
        );
    }

    #[test]
    fn corp_turn_play_event_returns_not_your_turn() {
        let card_id = CardId("sure_gamble".to_string());
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::PlayEvent { card_id });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_play_event_with_card_not_in_grip_returns_card_not_in_hand() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(3, 5, Vec::new());
        let result = apply_action(&state, &registry(), PlayerAction::PlayEvent { card_id: card_id.clone() });

        assert_eq!(
            result,
            Err(RulesError::CardNotInHand { side: Side::Runner, card: card_id })
        );
    }

    #[test]
    fn runner_play_event_with_zero_clicks_returns_not_enough_clicks() {
        let card_id = CardId("sure_gamble".to_string());
        let state = runner_state_with_grip(0, 5, vec![card_id.clone()]);
        let result = apply_action(&state, &registry(), PlayerAction::PlayEvent { card_id });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughClicks { side: Side::Runner, available: 0, requested: 1 })
        );
    }

    #[test]
    fn corp_play_operation_fires_on_play_trigger_and_moves_card_to_archives() {
        let card_id = CardId("hedge_fund".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, vec![card_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        let mut card = test_card("hedge_fund", Side::Corp, CardType::Operation, 5, None);
        card.triggers = vec![TriggeredEffect {
            subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
            text: None,
            trigger: Trigger::OnPlay,
            effects: vec![Effect::GainCredits(Side::Corp, 9)],
            requirement: None,
        }];
        registry.insert(card);

        let (next, events) =
            apply_action(&state, &registry, PlayerAction::PlayOperation { card_id: card_id.clone() })
                .expect("action should succeed");

        assert_eq!(next.corp.resources.clicks, Clicks(2));
        // Paid 5 to play, then the OnPlay trigger grants 9 back — net +4.
        assert_eq!(next.corp.resources.credits, Credits(9));
        assert!(next.corp.hq.is_empty());
        // A played Operation resolves in the open.
        assert_eq!(next.corp.archives, vec![ArchivedCard::faceup(card_id.clone())]);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CreditsSpent { side: Side::Corp, amount: 5 },
                GameEvent::OperationPlayed { side: Side::Corp, card: card_id.clone(), from_archives: false, x: None, forfeited: None, in_place_of: None },
                GameEvent::TriggerFired { card: CardId("hedge_fund".to_string()), trigger: crate::dsl::Trigger::OnPlay },
                GameEvent::CreditsGained { side: Side::Corp, amount: 9 },
                GameEvent::AbilityGainedCredits { side: Side::Corp, card: CardId("hedge_fund".to_string()) },
                GameEvent::FinishedResolving { side: Side::Corp, card: card_id.clone() },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Play },
            ]
        );

        // Original state is untouched.
        assert_eq!(state.corp.hq, vec![card_id]);
        assert!(state.corp.archives.is_empty());
    }

    #[test]
    fn corp_play_operation_not_in_registry_returns_card_not_found_in_registry() {
        let card_id = CardId("hedge_fund".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, vec![card_id.clone()], Vec::new());

        let result = apply_action(&state, &registry(), PlayerAction::PlayOperation { card_id: card_id.clone() });

        assert_eq!(result, Err(RulesError::CardNotFoundInRegistry(card_id)));
    }

    #[test]
    fn corp_play_operation_with_insufficient_credits_for_registry_cost_returns_not_enough_credits() {
        let card_id = CardId("hedge_fund".to_string());
        let state = corp_state_with_hq_and_installed(3, 0, vec![card_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("hedge_fund", Side::Corp, CardType::Operation, 5, None));

        let result = apply_action(&state, &registry, PlayerAction::PlayOperation { card_id });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Corp, available: 0, requested: 5 })
        );

        // Whole-action atomicity: the failed pay_cost never lands, so
        // nothing about `next` is ever returned/observed here.
    }

    #[test]
    fn corp_play_operation_with_zero_clicks_returns_not_enough_clicks() {
        let card_id = CardId("hedge_fund".to_string());
        let state = corp_state_with_hq_and_installed(0, 5, vec![card_id.clone()], Vec::new());

        let result = apply_action(&state, &registry(), PlayerAction::PlayOperation { card_id });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughClicks { side: Side::Corp, available: 0, requested: 1 })
        );
    }

    #[test]
    fn corp_play_operation_with_card_not_in_hq_returns_card_not_in_hand() {
        let card_id = CardId("hedge_fund".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), Vec::new());

        let result = apply_action(&state, &registry(), PlayerAction::PlayOperation { card_id: card_id.clone() });

        assert_eq!(result, Err(RulesError::CardNotInHand { side: Side::Corp, card: card_id }));
    }

    #[test]
    fn corp_play_operation_with_non_operation_card_returns_card_not_operation() {
        let ice_id = CardId("ice_wall".to_string());
        let agenda_id = CardId("priority_requisition".to_string());
        let state =
            corp_state_with_hq_and_installed(3, 5, vec![ice_id.clone(), agenda_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("ice_wall", Side::Corp, CardType::Ice(IceType::Barrier), 1, None));
        registry.insert(test_card("priority_requisition", Side::Corp, CardType::Agenda, 0, Some(5)));

        assert_eq!(
            apply_action(&state, &registry, PlayerAction::PlayOperation { card_id: ice_id.clone() }),
            Err(RulesError::CardNotOperation { card: ice_id })
        );
        assert_eq!(
            apply_action(&state, &registry, PlayerAction::PlayOperation { card_id: agenda_id.clone() }),
            Err(RulesError::CardNotOperation { card: agenda_id })
        );
    }

    #[test]
    fn runner_turn_play_operation_returns_not_your_turn() {
        let card_id = CardId("hedge_fund".to_string());
        let state = runner_state(3, 5, 3);
        let result = apply_action(&state, &registry(), PlayerAction::PlayOperation { card_id });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn ordinary_actions_are_blocked_while_a_trace_is_active() {
        let mut state = corp_state(3, 5);
        state.active_trace = Some(crate::rules::state::TraceState {
            initiating_card: None,
            initiating_install: None,
            base_strength: 2,
            corp_bid: None,
            effect_on_success: Effect::GiveTags(crate::dsl::Amount::Fixed(1)),
            resume: crate::rules::state::TraceResume::None,
            runner_first: false,
            runner_bid: None,
            effect_on_failure: None,
        });

        let result = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp });

        assert_eq!(result, Err(RulesError::ActionBlockedByActiveTrace { awaiting: Side::Corp }));
    }

    #[test]
    fn trace_as_operation_end_to_end() {
        let card_id = CardId("sea_source".to_string());
        let state = corp_state_with_hq_and_installed(3, 5, vec![card_id.clone()], Vec::new());
        let mut registry = CardRegistry::new();
        let mut card = test_card("sea_source", Side::Corp, CardType::Operation, 0, None);
        card.triggers = vec![TriggeredEffect {
            subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
            text: None,
            trigger: Trigger::OnPlay,
            effects: vec![Effect::Trace { base: crate::dsl::Amount::Fixed(2), on_success: Box::new(Effect::GiveTags(crate::dsl::Amount::Fixed(1))), on_failure: None }],
            requirement: None,
        }];
        registry.insert(card);

        let (after_play, play_events) =
            apply_action(&state, &registry, PlayerAction::PlayOperation { card_id: card_id.clone() })
                .expect("playing the operation should succeed");
        assert!(after_play.active_trace.is_some(), "trace should be parked awaiting the Corp's bid");
        assert_eq!(
            play_events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CreditsSpent { side: Side::Corp, amount: 0 },
                GameEvent::OperationPlayed { side: Side::Corp, card: card_id.clone(), from_archives: false, x: None, forfeited: None, in_place_of: None },
                GameEvent::TriggerFired { card: CardId("sea_source".to_string()), trigger: crate::dsl::Trigger::OnPlay },
                GameEvent::TraceInitiated { base: 2, initiating_card: Some(card_id) },
            ]
        );

        // Only trace-bid actions are legal while the trace is pending.
        assert_eq!(
            apply_action(&after_play, &registry, PlayerAction::GainCreditClick { side: Side::Corp }),
            Err(RulesError::ActionBlockedByActiveTrace { awaiting: Side::Corp })
        );

        let (after_corp_bid, _) = apply_action(&after_play, &registry, PlayerAction::SubmitCorpTraceBid { amount: 0 })
            .expect("corp bid should succeed");
        let (after_runner_bid, bid_events) =
            apply_action(&after_corp_bid, &registry, PlayerAction::SubmitRunnerTraceBid { amount: 0 })
                .expect("runner bid should succeed");

        assert!(after_runner_bid.active_trace.is_none());
        assert_eq!(after_runner_bid.runner.tags, 1, "runner underbid a strength-2 trace with 0 link/bid");
        assert_eq!(
            bid_events,
            vec![
                GameEvent::CreditsSpent { side: Side::Runner, amount: 0 },
                GameEvent::TraceRunnerBidSubmitted { runner_bid: 0, total_strength: 0 },
                GameEvent::TraceSuccessful { corp_total: 2, runner_total: 0 },
                GameEvent::TagsGiven { side: Side::Runner, amount: 1, had: 0 },
                // The operation finishes resolving once its trace has: the
                // announcement waited on the queue behind it.
                GameEvent::FinishedResolving { side: Side::Corp, card: CardId("sea_source".to_string()) },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Play },
            ]
        );
    }

    #[test]
    fn runner_install_hardware_moves_card_from_grip_to_rig_and_spends_click() {
        let card_id = CardId("clone_chip".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        reg.insert(test_card("clone_chip", Side::Runner, CardType::Hardware, 0, None));
        let (next, events) = apply_action(
            &state,
            &reg,
            PlayerAction::InstallHardware { card_id: card_id.clone(), host: None },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert!(next.runner.grip.is_empty());
        assert_eq!(
            next.runner.rig,
            // The engine allocates the id; the fixture helper derives its
            // own from the card name, so the expectation names it directly.
            // The copy's turn has its install counted (Euler's "if this
            // program was installed this turn").
            vec![InstalledRunnerCard { install_id: InstallId(1), this_turn: next.runner.rig[0].this_turn, ..installed_runner_card("clone_chip", 0) }]
        );
        assert_eq!(next.runner.rig[0].this_turn.count(next.turn, crate::dsl::Trigger::OnInstall), 1);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 0 },
                GameEvent::HardwareInstalled { side: Side::Runner, card: card_id, credits_paid: 0, from_heap: false, from_grip: true },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Install },
            ]
        );
    }

    #[test]
    fn corp_turn_install_hardware_returns_not_your_turn() {
        let card_id = CardId("clone_chip".to_string());
        let state = corp_state(3, 5);
        let result = apply_action(&state, &registry(), PlayerAction::InstallHardware { card_id, host: None });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_install_hardware_with_card_not_in_grip_returns_card_not_in_hand() {
        let card_id = CardId("clone_chip".to_string());
        let state = runner_state_with_grip(3, 5, Vec::new());
        let result = apply_action(&state, &registry(), PlayerAction::InstallHardware { card_id: card_id.clone(), host: None });

        assert_eq!(
            result,
            Err(RulesError::CardNotInHand { side: Side::Runner, card: card_id })
        );
    }

    #[test]
    fn runner_install_program_moves_card_and_reserves_memory() {
        let card_id = CardId("gordian_blade".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        // Declares a cost, so this test actually exercises reservation —
        // the amount now comes from the registry, not from the action.
        let mut blade = test_card("gordian_blade", Side::Runner, CardType::Program, 0, None);
        blade.memory_cost = Some(3);
        reg.insert(blade);
        let (next, events) = apply_action(
            &state,
            &reg,
            PlayerAction::InstallProgram { card_id: card_id.clone(), trash_first: false, host: None },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert!(next.runner.grip.is_empty());
        assert_eq!(
            next.runner.rig,
            // The engine allocates the id; the fixture helper derives its
            // own from the card name, so the expectation names it directly.
            // The copy's turn has its install counted (Euler's "if this
            // program was installed this turn").
            vec![InstalledRunnerCard { install_id: InstallId(1), this_turn: next.runner.rig[0].this_turn, ..installed_runner_card("gordian_blade", 0) }]
        );
        assert_eq!(next.runner.memory_units, crate::rules::state::MemoryUnits(1));
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 0 },
                GameEvent::ProgramInstalled {
                    side: Side::Runner,
                    card: card_id,
                    memory_cost: 3,
                    credits_paid: 0,
                    from_heap: false,
                    from_grip: true,
                },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::Install },
            ]
        );
    }

    #[test]
    fn corp_turn_install_program_returns_not_your_turn() {
        let card_id = CardId("gordian_blade".to_string());
        let state = corp_state(3, 5);
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallProgram { card_id, trash_first: false, host: None },
        );

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_install_program_with_card_not_in_grip_returns_card_not_in_hand() {
        let card_id = CardId("gordian_blade".to_string());
        let state = runner_state_with_grip(3, 5, Vec::new());
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::InstallProgram { card_id: card_id.clone(), trash_first: false, host: None },
        );

        assert_eq!(
            result,
            Err(RulesError::CardNotInHand { side: Side::Runner, card: card_id })
        );
    }

    /// Insufficiency now comes from the **card**, not from a hand-set
    /// field: `memory_units` is a report derived from what is installed
    /// (`rules::memory`), so setting it directly no longer expresses
    /// anything. A program costing more than the base budget of 4 is the
    /// honest way to reach the error.
    #[test]
    fn runner_install_program_with_insufficient_memory_returns_insufficient_memory() {
        let card_id = CardId("gordian_blade".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        let mut oversized = test_card("gordian_blade", Side::Runner, CardType::Program, 0, None);
        oversized.memory_cost = Some(5);
        reg.insert(oversized);

        let result =
            apply_action(&state, &reg, PlayerAction::InstallProgram { card_id: card_id.clone(), trash_first: false, host: None });

        assert_eq!(result, Err(RulesError::InsufficientMemory { available: 4, requested: 5 }));

        // Rejected before anything is spent: the card is still in the grip,
        // and the click and credits are untouched.
        assert_eq!(state.runner.grip, vec![card_id]);
        assert_eq!(state.runner.resources.clicks, Clicks(3));
        assert_eq!(state.runner.resources.credits, Credits(5));
    }

    #[test]
    fn install_program_seeds_base_strength_from_registry() {
        let card_id = CardId("corroder".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        let mut corroder = test_card("corroder", Side::Runner, CardType::Program, 0, None);
        corroder.strength = Some(2);
        reg.insert(corroder);

        let (next, _events) = apply_action(
            &state,
            &reg,
            PlayerAction::InstallProgram { card_id: card_id.clone(), trash_first: false, host: None },
        )
        .expect("action should succeed");

        assert_eq!(
            next.runner.rig,
            // The engine allocates the id; the fixture helper derives its
            // own from the card name, so the expectation names it directly.
            // The copy's turn has its install counted (Euler's "if this
            // program was installed this turn").
            vec![InstalledRunnerCard { install_id: InstallId(1), this_turn: next.runner.rig[0].this_turn, ..installed_runner_card("corroder", 2) }]
        );
    }

    #[test]
    fn install_program_with_matching_registry_memory_cost_succeeds() {
        let card_id = CardId("corroder".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        let mut corroder = test_card("corroder", Side::Runner, CardType::Program, 0, None);
        corroder.memory_cost = Some(1);
        reg.insert(corroder);

        let (next, _events) = apply_action(
            &state,
            &reg,
            PlayerAction::InstallProgram { card_id: card_id.clone(), trash_first: false, host: None },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.memory_units, crate::rules::state::MemoryUnits(3));
    }


    #[test]
    fn install_hardware_seeds_zero_base_strength_for_non_strength_card() {
        let card_id = CardId("clone_chip".to_string());
        let state = runner_state_with_grip(3, 5, vec![card_id.clone()]);
        let mut reg = registry();
        reg.insert(test_card("clone_chip", Side::Runner, CardType::Hardware, 0, None));

        let (next, _events) = apply_action(
            &state,
            &reg,
            PlayerAction::InstallHardware { card_id: card_id.clone(), host: None },
        )
        .expect("action should succeed");

        assert_eq!(
            next.runner.rig,
            // The engine allocates the id; the fixture helper derives its
            // own from the card name, so the expectation names it directly.
            // The copy's turn has its install counted (Euler's "if this
            // program was installed this turn").
            vec![InstalledRunnerCard { install_id: InstallId(1), this_turn: next.runner.rig[0].this_turn, ..installed_runner_card("clone_chip", 0) }]
        );
    }

    /// A bioroid's "[click]: break 1 subroutine" — the one free-standing
    /// break action left. The registry must say the ICE is click-breakable.
    fn click_breakable_registry() -> CardRegistry {
        let mut registry = CardRegistry::new();
        let mut ice = test_card("ice_wall", Side::Corp, CardType::Ice(crate::dsl::IceType::Barrier), 0, None);
        ice.click_breakable = true;
        registry.insert(ice);
        registry
    }

    #[test]
    fn runner_click_break_decrements_pending_on_current_ice() {
        let ice_id = CardId("ice_wall".to_string());
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 2, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);
        let (next, events) = apply_action(
            &state,
            &click_breakable_registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index: 0 },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2), "the click is the cost");
        let ice = &next.active_run.as_ref().unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Broken);
        assert_eq!(ice.subroutines[1].status, SubroutineStatus::Pending);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 0, printed: true, ap: false },
                // The click was spent during a run (Seidr Laboratories hears it).
                GameEvent::ClicksGoneDuringRun { side: Side::Runner, amount: 1 },
            ]
        );
    }

    #[test]
    fn corp_turn_click_break_returns_not_your_turn() {
        let ice_id = CardId("ice_wall".to_string());
        let state = corp_state(3, 5);
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index: 0 },
        );

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    #[test]
    fn runner_click_break_with_no_active_run_returns_no_active_run() {
        let ice_id = CardId("ice_wall".to_string());
        let state = runner_state(3, 0, 0);
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index: 0 },
        );

        assert_eq!(result, Err(RulesError::NoActiveRun));
    }

    #[test]
    fn runner_click_break_with_index_out_of_range_returns_invalid_subroutine_index() {
        let ice_id = CardId("ice_wall".to_string());
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(
            &state,
            &click_breakable_registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index: 1 },
        );

        assert_eq!(result, Err(RulesError::InvalidSubroutineIndex(1)));
    }

    #[test]
    fn runner_click_break_outside_encounter_ice_returns_not_in_encounter() {
        let ice_id = CardId("ice_wall".to_string());
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id, subroutine_index: 0 },
        );

        assert_eq!(result, Err(RulesError::NotInEncounter));
    }

    #[test]
    fn runner_click_break_with_mismatched_ice_id_returns_error() {
        let mut state = runner_state(3, 0, 0);
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        let result = apply_action(
            &state,
            &registry(),
            PlayerAction::BreakSubroutineWithClick { ice_id: CardId("some_other_ice".to_string()), subroutine_index: 0 },
        );

        assert_eq!(
            result,
            Err(RulesError::MismatchedIceId {
                expected: CardId("ice_wall".to_string()),
                actual: CardId("some_other_ice".to_string()),
            })
        );
    }

    #[test]
    fn actions_issued_during_game_over_fail_with_game_is_over() {
        let mut state = corp_state(3, 5);
        state.phase = GamePhase::GameOver(Side::Runner);

        let result = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp });

        assert_eq!(result, Err(RulesError::GameIsOver { winner: Side::Runner }));
    }

    /// The GameOver guard is the *first* check in `apply_action`, so it
    /// holds for actions with no phase check of their own (`PassPriority`,
    /// the pending-choice resolvers) — the ones `legal_actions` used to keep
    /// offering after a win, and one of which could revert it.
    #[test]
    fn every_action_issued_during_game_over_fails_with_game_is_over() {
        let mut state = corp_state(3, 5);
        state.phase = GamePhase::GameOver(Side::Runner);
        // A leftover window: exactly the state a flatline under a
        // start-of-turn window used to leave behind.
        paid_ability::open_window_for(&mut state, Side::Corp, WindowCheckpoint::StartOfTurn { side: Side::Corp });

        for action in [
            PlayerAction::EndTurn,
            PlayerAction::PassPriority { side: Side::Corp },
            PlayerAction::ResolvePendingChoice { option_index: 0 },
            PlayerAction::ConfirmCardSelection,
        ] {
            assert_eq!(
                apply_action(&state, &registry(), action.clone()),
                Err(RulesError::GameIsOver { winner: Side::Runner }),
                "{action:?}"
            );
        }
        assert!(crate::rules::legal_actions(&state, &registry()).is_empty());
    }

    /// A rig entry seeded with `base_strength` and no active buffs — used
    /// by `activate_ability`/install tests that need a card already in the
    /// Runner's rig.
    /// Carries `InstallId(1)` rather than the `Default` placeholder, for two
    /// reasons: it is what `seed_rig_card` allocates for the first install
    /// of a fresh state, so an assertion against a real install matches; and
    /// a fixture built with it is *addressable*, which every action naming
    /// a rig card now requires. Every current caller builds a one-card rig;
    /// a fixture with two would need distinct ids.
    fn installed_runner_card(card_id: &str, base_strength: i32) -> InstalledRunnerCard {
        InstalledRunnerCard {
            card: CardId(card_id.to_string()),
            install_id: fixture_install_id(card_id),
            base_strength,
            ..Default::default()
        }
    }

    /// A minimal `CardDefinition` with the given install/play `cost` and
    /// `advancement_requirement`, no abilities — used by the
    /// `InstallCard`/`PlayEvent`/`AdvanceCard` cost/advancement tests, which
    /// only care about those two fields.
    fn test_card(
        card_id: &str,
        side: Side,
        card_type: CardType,
        cost: u32,
        advancement_requirement: Option<u32>,
    ) -> CardDefinition {
        CardDefinition {
            id: CardId(card_id.to_string()),
            title: card_id.to_string(),
            side,
            card_type,
            cost,
            advancement_requirement,
            is_playable: true,
            ..Default::default()
        }
    }

    /// A minimal `CardDefinition` whose only `abilities` entry is the given
    /// `trigger`/`cost`/`effect` — everything about the card besides its id,
    /// side, and that one ability is irrelevant to `activate_ability`'s
    /// logic, so it's held to placeholder values.
    fn test_card_with_ability(
        card_id: &str,
        side: Side,
        trigger: Trigger,
        cost: Option<Cost>,
        effect: Effect,
    ) -> CardDefinition {
        CardDefinition {
            id: CardId(card_id.to_string()),
            title: card_id.to_string(),
            side,
            card_type: CardType::Program,
            abilities: vec![AbilityDef { text: None, trigger, cost, requirement: None, effect, cost_discount_if: None, used_by: None, access: false, from_hand: false, part_of: None }],
            is_playable: true,
            ..Default::default()
        }
    }

    #[test]
    fn runner_activate_ability_pumps_icebreaker_and_deducts_credits() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.credits, Credits(4));
        assert_eq!(crate::rules::continuous::ice_strength(&next, &registry, &next.active_run.as_ref().unwrap().ice[0]), 1);
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Runner, amount: 1 },
                GameEvent::AbilityTookCredits { side: Side::Runner, card: card_id.clone() },
                GameEvent::AbilityActivated { side: Side::Runner, card_id: card_id.clone(), ability_index: 0, install: Some(install_of(&state, &card_id.0)), action: false },
                GameEvent::IceStrengthModified {
                    card_id: CardId("ice_wall".to_string()),
                    new_strength: 1,
                    delta: 1,
                },
            ]
        );
    }

    #[test]
    fn runner_activate_ability_boosts_own_rig_card_strength_and_deducts_credits() {
        let card_id = CardId("corroder".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("corroder", 2)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "corroder",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter },
        ));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.credits, Credits(4));
        assert_eq!(crate::rules::lingering::rig_strength(&next, &next.runner.rig[0]), 3);
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Runner, amount: 1 },
                GameEvent::AbilityTookCredits { side: Side::Runner, card: card_id.clone() },
                GameEvent::AbilityActivated { side: Side::Runner, card_id: card_id.clone(), ability_index: 0, install: Some(install_of(&state, &card_id.0)), action: false },
                GameEvent::StrengthBoosted {
                    install: install_of(&state, &card_id.0),
                    card_id,
                    new_strength: 3,
                    delta: 1,
                    duration: EffectDuration::Encounter,
                },
            ]
        );
    }

    #[test]
    fn runner_activate_ability_cost_trash_self_trashes_card_and_still_applies_its_effect() {
        let card_id = CardId("self_modifying_code".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(0);
        state.runner.rig = vec![installed_runner_card("self_modifying_code", 0)];

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "self_modifying_code",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::TrashSelf),
            Effect::GainCredits(Side::Runner, 5),
        ));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed");

        assert!(next.runner.rig.is_empty());
        assert_eq!(next.runner.heap, vec![card_id.clone()]);
        assert_eq!(next.runner.resources.credits, Credits(5));
        assert_eq!(
            events,
            vec![
                GameEvent::CardTrashed { side: Side::Runner, card: card_id.clone(), from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Runner), install: None, damage: None },
                GameEvent::AbilityActivated { side: Side::Runner, card_id: card_id.clone(), ability_index: 0, install: Some(install_of(&state, &card_id.0)), action: false },
                GameEvent::CreditsGained { side: Side::Runner, amount: 5 },
                GameEvent::AbilityGainedCredits { side: Side::Runner, card: card_id },
            ]
        );
    }

    #[test]
    fn runner_activate_ability_breaks_subroutine_via_break_subroutines_when_strong_enough() {
        let card_id = CardId("corroder".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("corroder", 2)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "corroder",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BreakSubroutines {
                count: SubroutineBreakCount::Fixed(1),
                restrict_to: Some(IceType::Barrier),
            },
        ));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed");

        assert_eq!(next.runner.resources.credits, Credits(4));
        assert_eq!(next.active_run.unwrap().ice[0].subroutines[0].status, SubroutineStatus::Broken);
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Runner, amount: 1 },
                GameEvent::AbilityTookCredits { side: Side::Runner, card: card_id.clone() },
                GameEvent::AbilityActivated { side: Side::Runner, card_id: card_id.clone(), ability_index: 0, install: Some(install_of(&state, &card_id.0)), action: false },
                GameEvent::SubroutineBroken { card_id: CardId("ice_wall".to_string()), index: 0, strength: 0, printed: true, ap: false },
                // Corroder broke every subroutine, so it fully broke the ice
                // too (CR 6.5.7b).
                GameEvent::IceFullyBroken { card_id: CardId("ice_wall".to_string()), position: 0, by: Some(install_of(&state, &card_id.0)) },
            ]
        );
    }

    #[test]
    fn runner_activate_ability_break_subroutines_fails_and_rolls_back_cost_when_too_weak() {
        let card_id = CardId("corroder".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("corroder", 1)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });

        let mut registry = CardRegistry::new();
        registry.insert(crate::rules::test_support::ice_printing("ice_wall", 3));
        registry.insert(test_card_with_ability(
            "corroder",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BreakSubroutines {
                count: SubroutineBreakCount::Fixed(1),
                restrict_to: Some(IceType::Barrier),
            },
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );

        assert_eq!(
            result,
            Err(RulesError::BreakerStrengthTooLow {
                breaker: card_id,
                breaker_strength: 1,
                ice: CardId("ice_wall".to_string()),
                ice_strength: 3,
            })
        );
        // Whole-action atomicity: `activate_ability` operates on a cloned
        // `next` and only returns it on success, so the credit spent while
        // paying the cost is rolled back along with everything else when
        // the effect itself errors afterward.
        assert_eq!(state.runner.resources.credits, Credits(5));
    }

    #[test]
    fn runner_activate_ability_corroder_breaks_subroutine_on_matching_barrier_ice() {
        let card_id = CardId("corroder".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("corroder", 2)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice_of_type("ice_wall", 1, true, IceType::Barrier)],
            jack_out_permitted: true,
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "corroder",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BreakSubroutines {
                count: SubroutineBreakCount::Fixed(1),
                restrict_to: Some(IceType::Barrier),
            },
        ));

        let (next, _events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("Corroder should break a subroutine on Barrier ICE");

        assert_eq!(next.active_run.unwrap().ice[0].subroutines[0].status, SubroutineStatus::Broken);
    }

    #[test]
    fn runner_activate_ability_corroder_fails_and_rolls_back_cost_against_wrong_subtype() {
        for wrong_type in [IceType::CodeGate, IceType::Sentry] {
            let card_id = CardId("corroder".to_string());
            let mut state = runner_state(3, 0, 0);
            state.runner.resources.credits = Credits(5);
            state.runner.rig = vec![installed_runner_card("corroder", 2)];
            state.active_run = Some(RunState {
                phase: RunPhase::EncounterIce,
                ice: vec![test_ice_of_type("some_ice", 1, true, wrong_type)],
                jack_out_permitted: true,
                ..Default::default()
            });

            let mut registry = CardRegistry::new();
            registry.insert(test_card_with_ability(
                "corroder",
                Side::Runner,
                Trigger::Paid,
                Some(Cost::Credits(1)),
                Effect::BreakSubroutines {
                    count: SubroutineBreakCount::Fixed(1),
                    restrict_to: Some(IceType::Barrier),
                },
            ));

            let result = apply_action(
                &state,
                &registry,
                PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
            );

            assert_eq!(
                result,
                Err(RulesError::InvalidBreakerSubtype {
                    breaker: card_id,
                    ice: CardId("some_ice".to_string()),
                    expected: IceType::Barrier,
                })
            );
            // Same whole-action atomicity as the strength-too-low case.
            assert_eq!(state.runner.resources.credits, Credits(5));
        }
    }

    #[test]
    fn runner_activate_ability_universal_breaker_breaks_subroutines_on_any_ice_type() {
        for ice_type in [IceType::Barrier, IceType::CodeGate, IceType::Sentry] {
            let card_id = CardId("mimic".to_string());
            let mut state = runner_state(3, 0, 0);
            state.runner.resources.credits = Credits(5);
            state.runner.rig = vec![installed_runner_card("mimic", 2)];
            state.active_run = Some(RunState {
                phase: RunPhase::EncounterIce,
                ice: vec![test_ice_of_type("some_ice", 1, true, ice_type)],
                jack_out_permitted: true,
                ..Default::default()
            });
            crate::rules::test_support::install_the_runs_ice(&mut state);

            let mut registry = CardRegistry::new();
            registry.insert(test_card_with_ability(
                "mimic",
                Side::Runner,
                Trigger::Paid,
                Some(Cost::Credits(1)),
                Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None },
            ));

            let (next, _events) = apply_action(
                &state,
                &registry,
                PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
            )
            .expect("a universal breaker should break subroutines regardless of ICE subtype");

            assert_eq!(next.active_run.unwrap().ice[0].subroutines[0].status, SubroutineStatus::Broken);
        }
    }

    #[test]
    fn activate_ability_during_window_by_priority_holder_succeeds_and_resets_passes() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);
        // A window is open with one pass already in (Corp holds priority
        // after the Runner's first pass); the Runner activates instead.
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Runner,
            consecutive_passes: 1,
            return_phase: Box::new(GamePhase::Action(Side::Runner)),
            checkpoint: WindowCheckpoint::Run,
        });

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let (next, _events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed");

        let window = next.paid_ability_window.expect("window should stay open");
        assert_eq!(window.consecutive_passes, 0, "firing a paid ability resets the pass counter");
        assert_eq!(window.active_priority, Side::Corp, "priority toggles to the other side");
    }

    #[test]
    fn activate_ability_during_window_by_non_priority_side_returns_not_your_priority() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            ..Default::default()
        });
        // Corp currently holds priority — the Runner tries to act anyway.
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Corp,
            consecutive_passes: 1,
            return_phase: Box::new(GamePhase::Action(Side::Runner)),
            checkpoint: WindowCheckpoint::Run,
        });

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );

        assert_eq!(
            result,
            Err(RulesError::NotYourPriority { expected: Side::Corp, actual: Side::Runner })
        );
    }

    #[test]
    fn gain_credit_click_is_blocked_while_a_paid_ability_window_is_open() {
        let mut state = corp_state(3, 5);
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Runner,
            consecutive_passes: 0,
            return_phase: Box::new(GamePhase::Action(Side::Corp)),
            checkpoint: WindowCheckpoint::Run,
        });

        let result = apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp });

        assert_eq!(
            result,
            Err(RulesError::BlockedByPaidAbilityWindow { priority: Side::Runner })
        );
    }

    #[test]
    fn rez_ice_by_non_priority_side_during_window_still_succeeds_and_resets_passes() {
        let installed = vec![InstalledCard {
            install_id: InstallId(1057),
            card: CardId("ice_wall".to_string()),
            slot: InstallSlot::Ice,
            ..Default::default()
        }];
        let mut state = runner_state(3, 0, 0);
        state.corp.installed = installed;
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![RunIce { install_id: InstallId(1057), ..test_ice("ice_wall", 0, false) }],
            ..Default::default()
        });
        // It's the Runner's priority, but Rez is priority-independent —
        // the Corp can still act, and doing so should give the Runner a
        // fresh chance to respond (reset passes, toggle priority to Runner).
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Runner,
            consecutive_passes: 1,
            return_phase: Box::new(GamePhase::Action(Side::Runner)),
            checkpoint: WindowCheckpoint::Run,
        });
        let registry = CardRegistry::from_cards(vec![test_card("ice_wall", Side::Corp, CardType::Ice(IceType::Barrier), 0, None)]);

        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::RezIce { ice: install_of(&state, "ice_wall") })
                .expect("action should succeed");

        let window = next.paid_ability_window.expect("window should stay open");
        assert_eq!(window.consecutive_passes, 0);
        assert_eq!(window.active_priority, Side::Runner);
        assert!(next.corp.installed[0].rezzed);
        assert!(next.active_run.unwrap().ice[0].rezzed);
    }

    #[test]
    fn corp_activate_ability_on_unrezzed_asset_returns_card_not_active() {
        let card_id = CardId("pad_campaign".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1058),
            card: card_id.clone(),
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "pad_campaign",
            Side::Corp,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::GainCredits(Side::Corp, 1),
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );

        assert_eq!(result, Err(RulesError::CardNotActive { side: Side::Corp, card: card_id }));
    }

    #[test]
    fn runner_activate_ability_with_insufficient_credits_propagates_pay_cost_error() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(0);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice("ice_wall", 0, true)],
            jack_out_permitted: true,
            ..Default::default()
        });

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Runner, available: 0, requested: 1 })
        );
    }

    #[test]
    fn runner_activate_ability_with_invalid_index_returns_invalid_ability_index() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 1 },
        );

        assert_eq!(result, Err(RulesError::InvalidAbilityIndex(1)));
    }

    #[test]
    fn runner_activate_ability_on_non_paid_trigger_returns_not_manually_activatable() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "gordian_blade",
            Side::Runner,
            Trigger::OnEncounter,
            Some(Cost::Credits(1)),
            Effect::ModifyStrength { delta: 1, ice: crate::dsl::StrengthOf::Encountered, duration: crate::dsl::EffectDuration::Encounter },
        ));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );

        assert_eq!(result, Err(RulesError::AbilityNotManuallyActivatable(0)));
    }

    #[test]
    fn corp_advance_card_adds_advancement_token_and_charges_click_and_credit() {
        let card_id = CardId("priority_requisition".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1059),
            card: card_id.clone(),
            server: ServerId::Remote(0),
            advancement_tokens: 1,
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("priority_requisition", Side::Corp, CardType::Agenda, 0, Some(5)));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::AdvanceCard { target: install_of(&state, &card_id.0) },
        )
        .expect("action should succeed");

        assert_eq!(next.corp.resources.clicks, Clicks(2));
        assert_eq!(next.corp.resources.credits, Credits(4));
        assert_eq!(next.corp.installed[0].advancement_tokens, 2);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CreditsSpent { side: Side::Corp, amount: 1 },
                GameEvent::CardAdvanced {
                    install: InstallId(1059),
                    card: Some(card_id),
                    advancement_tokens: 2,
                },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Advance },
            ]
        );
    }

    #[test]
    fn corp_advance_card_on_non_agenda_returns_card_not_advanceable() {
        let card_id = CardId("pad_campaign".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1060),
            card: card_id.clone(),
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), installed);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("pad_campaign", Side::Corp, CardType::Asset, 2, None));

        let result = apply_action(
            &state,
            &registry,
            PlayerAction::AdvanceCard { target: install_of(&state, &card_id.0) },
        );

        assert_eq!(result, Err(RulesError::CardNotAdvanceable { card: card_id }));
    }

    #[test]
    fn corp_advance_card_on_an_absent_install_returns_install_not_found() {
        let state = corp_state_with_hq_and_installed(3, 5, Vec::new(), Vec::new());
        let mut registry = CardRegistry::new();
        registry.insert(test_card("priority_requisition", Side::Corp, CardType::Agenda, 0, Some(5)));

        let result =
            apply_action(&state, &registry, PlayerAction::AdvanceCard { target: ABSENT_INSTALL });

        assert_eq!(result, Err(RulesError::InstallNotFound(ABSENT_INSTALL)));
        // Rejected before anything is spent — a stale target the Corp was
        // offered a moment ago must not cost it a click and a credit.
        assert_eq!(state.corp.resources.clicks, Clicks(3));
        assert_eq!(state.corp.resources.credits, Credits(5));
    }

    #[test]
    fn runner_turn_advance_card_returns_not_your_turn() {
        let state = runner_state(3, 0, 0);

        let result = apply_action(&state, &registry(), PlayerAction::AdvanceCard { target: ABSENT_INSTALL });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn corp_advance_card_with_insufficient_credits_returns_not_enough_credits() {
        let card_id = CardId("priority_requisition".to_string());
        let installed = vec![InstalledCard {
            install_id: InstallId(1061),
            card: card_id.clone(),
            server: ServerId::Remote(0),
            ..Default::default()
        }];
        let state = corp_state_with_hq_and_installed(3, 0, Vec::new(), installed);
        let mut registry = CardRegistry::new();
        registry.insert(test_card("priority_requisition", Side::Corp, CardType::Agenda, 0, Some(5)));

        let result = apply_action(&state, &registry, PlayerAction::AdvanceCard { target: install_of(&state, &card_id.0) });

        assert_eq!(
            result,
            Err(RulesError::NotEnoughCredits { side: Side::Corp, available: 0, requested: 1 })
        );
    }

    #[test]
    fn runner_remove_tag_spends_click_and_credits_and_removes_one_tag() {
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.tags = 2;

        let (next, events) = apply_action(&state, &registry(), PlayerAction::RemoveTag).expect("action should succeed");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert_eq!(next.runner.resources.credits, Credits(3));
        assert_eq!(next.runner.tags, 1);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Runner },
                GameEvent::ClicksSpentOnAction { side: Side::Runner },
                GameEvent::CreditsSpent { side: Side::Runner, amount: 2 },
                GameEvent::TagRemoved { side: Side::Runner, by: Side::Runner },
                GameEvent::ActionFinished { side: Side::Runner, action: crate::rules::turn_log::SameAction::RemoveTag },
            ]
        );
    }

    #[test]
    fn runner_remove_tag_with_zero_tags_returns_runner_not_tagged() {
        let state = runner_state(3, 0, 0);

        let result = apply_action(&state, &registry(), PlayerAction::RemoveTag);

        assert_eq!(result, Err(RulesError::RunnerNotTagged));
    }

    #[test]
    fn corp_turn_remove_tag_returns_wrong_phase() {
        let mut state = corp_state(3, 5);
        state.runner.tags = 1;

        let result = apply_action(&state, &registry(), PlayerAction::RemoveTag);

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Runner),
                actual: GamePhase::Action(Side::Corp),
            })
        );
    }

    /// A card that holds `counter_kind` counters — the only field
    /// `purge_virus_counters` reads to decide what it targets.
    fn card_with_counter_kind(card_id: &str, side: Side, counter_kind: CounterKind) -> CardDefinition {
        CardDefinition {
            counter_kind: Some(counter_kind),
            ..test_card(card_id, side, CardType::Program, 0, None)
        }
    }

    fn rig_card_with_counters(card_id: &str, counters: u32) -> InstalledRunnerCard {
        // Inherits its id from `installed_runner_card`.
        InstalledRunnerCard { counters, ..installed_runner_card(card_id, 0) }
    }

    /// Registry + state with two virus programs (counters loaded) and one
    /// credit-counter card, so every purge test can assert both that
    /// viruses are wiped and that non-viruses are untouched.
    fn purge_fixture() -> (GameState, CardRegistry) {
        let mut registry = CardRegistry::new();
        registry.insert(card_with_counter_kind("botulus", Side::Runner, CounterKind::Virus));
        registry.insert(card_with_counter_kind("leech", Side::Runner, CounterKind::Virus));
        registry.insert(card_with_counter_kind("nico_campaign", Side::Runner, CounterKind::Credit));

        let mut state = corp_state(3, 5);
        state.runner.rig = vec![
            rig_card_with_counters("botulus", 3),
            rig_card_with_counters("leech", 2),
            rig_card_with_counters("nico_campaign", 4),
        ];
        (state, registry)
    }

    fn counters_of(state: &GameState, card_id: &str) -> u32 {
        state.runner.rig.iter().find(|c| c.card.0 == card_id).expect("card should be in the rig").counters
    }

    #[test]
    fn corp_purge_zeroes_every_virus_card_at_once_and_spends_three_clicks() {
        let (state, registry) = purge_fixture();

        let (next, events) =
            apply_action(&state, &registry, PlayerAction::PurgeVirusCounters).expect("action should succeed");

        assert_eq!(counters_of(&next, "botulus"), 0);
        assert_eq!(counters_of(&next, "leech"), 0);
        assert_eq!(next.corp.resources.clicks, Clicks(0), "purge costs the Corp's whole turn");
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::VirusCountersPurged {
                    cards: vec![CardId("botulus".to_string()), CardId("leech".to_string())],
                    removed: 5,
                },
                // Three [click] on one action (Jeeves Model Bioroids').
                GameEvent::ThirdClickOnOneAction { side: Side::Corp, action: crate::rules::turn_log::SameAction::Purge },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::Purge },
            ]
        );
    }

    #[test]
    fn corp_purge_leaves_non_virus_counters_untouched() {
        let (state, registry) = purge_fixture();

        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::PurgeVirusCounters).expect("action should succeed");

        assert_eq!(counters_of(&next, "nico_campaign"), 4, "a Credit-counter card is not a virus");
    }

    /// Purging an empty board is legal in real Netrunner — a pointless but
    /// permitted way to spend a turn. Deliberately not an error, unlike
    /// `RemoveTag`'s `RunnerNotTagged`; see `PlayerAction::
    /// PurgeVirusCounters`'s doc comment.
    #[test]
    fn corp_purge_with_nothing_to_purge_succeeds_and_still_costs_three_clicks() {
        let state = corp_state(3, 5);

        let (next, events) =
            apply_action(&state, &registry(), PlayerAction::PurgeVirusCounters).expect("an empty purge is still legal");

        assert_eq!(next.corp.resources.clicks, Clicks(0));
        // Behind it, the third [click] on one action and the action's end.
        assert_eq!(events.iter().rev().nth(2), Some(&GameEvent::VirusCountersPurged { cards: Vec::new(), removed: 0 }));
    }

    #[test]
    fn corp_purge_without_three_clicks_returns_not_enough_clicks() {
        let (mut state, registry) = purge_fixture();
        state.corp.resources.clicks = Clicks(2);

        let result = apply_action(&state, &registry, PlayerAction::PurgeVirusCounters);

        assert_eq!(result, Err(RulesError::NotEnoughClicks { side: Side::Corp, available: 2, requested: 3 }));
        assert_eq!(counters_of(&state, "botulus"), 3, "a rejected purge must not have mutated anything");
    }

    #[test]
    fn runner_turn_purge_returns_wrong_phase() {
        let (mut state, registry) = purge_fixture();
        state.phase = GamePhase::Action(Side::Runner);

        let result = apply_action(&state, &registry, PlayerAction::PurgeVirusCounters);

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn corp_purge_during_an_open_paid_ability_window_is_rejected() {
        let (mut state, registry) = purge_fixture();
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Corp,
            consecutive_passes: 0,
            checkpoint: WindowCheckpoint::Run,
            return_phase: Box::new(state.phase),
        });

        let result = apply_action(&state, &registry, PlayerAction::PurgeVirusCounters);

        assert!(result.is_err(), "purge is a basic click action, not a paid ability");
    }

    /// End-to-end proof that `apply_action`'s drain closes the loop: a
    /// trigger parks a choice, the rest of the dispatch is queued, and
    /// resolving that choice through a real `PlayerAction` fires the
    /// remainder — no separate "now drain" step from the caller.
    ///
    /// The dispatch-level halves of this live in `dispatcher::tests`; this
    /// one exists because the drain is wired at the `apply_action` choke
    /// point, which those can't reach.
    #[test]
    fn resolving_a_parked_choice_drains_the_triggers_it_deferred() {
        let mut registry = CardRegistry::new();
        registry.insert(CardDefinition {
            triggers: vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnTurnStart,
                effects: vec![Effect::PresentChoice {
                    chooser: Side::Corp,
                    options: vec![Effect::GainCredits(Side::Corp, 5), Effect::Sequence(Vec::new())],
                    texts: Vec::new(),
                }],
                requirement: None,
            }],
            ..test_card("parks_a_choice", Side::Corp, CardType::Asset, 0, None)
        });
        registry.insert(CardDefinition {
            triggers: vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnTurnStart,
                effects: vec![Effect::GainCredits(Side::Corp, 1)],
                requirement: None,
            }],
            ..test_card("pad_campaign", Side::Corp, CardType::Asset, 0, None)
        });

        let mut state = corp_state(3, 0);
        let rezzed = |id: &str| InstalledCard {
            install_id: fixture_install_id(id),
            card: CardId(id.to_string()),
            rezzed: true,
            ..Default::default()
        };
        state.corp.installed = vec![rezzed("parks_a_choice"), rezzed("pad_campaign")];
        state.deferred_triggers = vec![crate::rules::state::DeferredTrigger { announce: None, install: None, target_install: None,
            card: CardId("pad_campaign".to_string()),
            trigger: Trigger::OnTurnStart,
            target: None, event: None,
            continuation: None,
            heard: Default::default(),
            not_the_first_this_turn: false,
            fired: 0,
        }];
        state.pending_decision = Some(crate::rules::state::PendingDecision::ChooseEffect {
            option_texts: Vec::new(),
            chooser: Side::Corp,
            options: vec![Effect::GainCredits(Side::Corp, 5), Effect::Sequence(Vec::new())],
            source_card: Some(CardId("parks_a_choice".to_string())),
            prompting_card: None,
            source_install: None,
            resume: crate::rules::state::PendingChoiceResume::None,
        });

        // Take the do-nothing option, so the only credits gained come from
        // the deferred PAD Campaign trigger.
        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::ResolvePendingChoice { option_index: 1 })
                .expect("resolving the parked choice should succeed");

        assert_eq!(next.corp.resources.credits, Credits(1), "the deferred trigger fired on resolution");
        assert!(next.deferred_triggers.is_empty(), "and the queue drained");
        assert!(next.pending_decision.is_none());
    }

    /// Picking an order resolves *both* triggers, in the order picked, and
    /// costs only one decision for two triggers — once one is left there is
    /// no order to choose, so it drains automatically.
    ///
    /// Runs through real `apply_action` calls, so it also exercises
    /// `current_actor` naming the chooser and the drain firing the
    /// remainder — the precedence invariant that has deadlocked this engine
    /// before.
    #[test]
    fn choosing_a_trigger_order_resolves_both_in_that_order_with_one_decision() {
        let mut registry = CardRegistry::new();
        let reactor = |id: &str, amount: u32| CardDefinition {
            triggers: vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnTurnStart,
                effects: vec![Effect::GainCredits(Side::Corp, amount)],
                requirement: None,
            }],
            ..test_card(id, Side::Corp, CardType::Asset, 0, None)
        };
        registry.insert(reactor("pad_campaign", 1));
        registry.insert(reactor("nico_campaign", 3));

        let mut state = corp_state(3, 0);
        let rezzed = |id: &str| InstalledCard {
            install_id: InstallId(1063),
            card: CardId(id.to_string()),
            rezzed: true,
            ..Default::default()
        };
        state.corp.installed = vec![rezzed("pad_campaign"), rezzed("nico_campaign")];
        state.pending_decision = Some(crate::rules::state::PendingDecision::ChooseTriggerOrder {
            chooser: Side::Corp,
            pending: vec![
                crate::rules::state::DeferredTrigger { announce: None, install: None, target_install: None,
                    card: CardId("pad_campaign".to_string()),
                    trigger: Trigger::OnTurnStart,
                    target: None, event: None,
                    continuation: None,
                    heard: Default::default(),
                    not_the_first_this_turn: false,
                    fired: 0,
                },
                crate::rules::state::DeferredTrigger { announce: None, install: None, target_install: None,
                    card: CardId("nico_campaign".to_string()),
                    trigger: Trigger::OnTurnStart,
                    target: None, event: None,
                    continuation: None,
                    heard: Default::default(),
                    not_the_first_this_turn: false,
                    fired: 0,
                },
            ],
            resume: crate::rules::state::PendingChoiceResume::None,
        });

        assert_eq!(
            crate::rules::current_actor(&state),
            Some(Side::Corp),
            "the chooser must be the one named to act"
        );

        // Pick the *second* card first — the point of the feature.
        let (next, events) = apply_action(&state, &registry, PlayerAction::ChooseTriggerToResolve { index: 1 })
            .expect("choosing a pending trigger should succeed");
        assert!(
            events.contains(&GameEvent::TriggerOrderChosen {
                chooser: Side::Corp,
                card: CardId("nico_campaign".to_string()),
                trigger: Trigger::OnTurnStart,
            }),
            "the event names the card and trigger the index resolved to"
        );

        assert!(next.pending_decision.is_none(), "one trigger left is no choice, so no second decision");
        assert!(next.deferred_triggers.is_empty(), "and it drained in the same action");
        assert_eq!(next.corp.resources.credits, Credits(4), "both fired: 3 then 1");

        let gains: Vec<&GameEvent> =
            events.iter().filter(|e| matches!(e, GameEvent::CreditsGained { .. })).collect();
        assert_eq!(
            gains,
            vec![
                &GameEvent::CreditsGained { side: Side::Corp, amount: 3 },
                &GameEvent::CreditsGained { side: Side::Corp, amount: 1 },
            ],
            "the chosen card resolved first, ahead of its install order"
        );
    }

    /// Two copies of one card are two separate pending triggers. Under the
    /// old `card_id` payload both collapsed onto the first entry, so the
    /// second copy could never be ordered ahead of the first; by position
    /// each is its own pick and the remainder re-parks in its own order.
    #[test]
    fn choosing_by_index_resolves_the_second_copy_of_a_card() {
        let mut registry = CardRegistry::new();
        let reactor = |id: &str, amount: u32| CardDefinition {
            triggers: vec![TriggeredEffect {
                subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                text: None,
                trigger: Trigger::OnTurnStart,
                effects: vec![Effect::GainCredits(Side::Corp, amount)],
                requirement: None,
            }],
            ..test_card(id, Side::Corp, CardType::Asset, 0, None)
        };
        registry.insert(reactor("pad_campaign", 1));
        registry.insert(reactor("nico_campaign", 3));

        let mut state = corp_state(3, 0);
        let rezzed = |id: &str, install: u32| InstalledCard {
            install_id: InstallId(install),
            card: CardId(id.to_string()),
            rezzed: true,
            ..Default::default()
        };
        state.corp.installed = vec![rezzed("pad_campaign", 1), rezzed("pad_campaign", 2), rezzed("nico_campaign", 3)];
        // The two copies are told apart only by the event they carry — the
        // same shape a real dispatch produces, since `DeferredTrigger` has
        // no install handle.
        let due = |id: &str, clicks: u32| crate::rules::state::DeferredTrigger { announce: None, install: None, target_install: None,
            card: CardId(id.to_string()),
            trigger: Trigger::OnTurnStart,
            target: None,
            event: Some(GameEvent::TurnStarted { side: Side::Corp, clicks }),
            continuation: None,
            heard: Default::default(),
            not_the_first_this_turn: false,
            fired: 0,
        };
        state.pending_decision = Some(crate::rules::state::PendingDecision::ChooseTriggerOrder {
            chooser: Side::Corp,
            pending: vec![due("pad_campaign", 1), due("pad_campaign", 2), due("nico_campaign", 3)],
            resume: crate::rules::state::PendingChoiceResume::None,
        });

        let legal = crate::rules::legal_actions(&state, &registry);
        assert_eq!(
            legal,
            vec![
                PlayerAction::ChooseTriggerToResolve { index: 0 },
                PlayerAction::ChooseTriggerToResolve { index: 1 },
                PlayerAction::ChooseTriggerToResolve { index: 2 },
            ],
            "every pending entry is its own pick, duplicates included"
        );

        let (next, _events) = apply_action(&state, &registry, PlayerAction::ChooseTriggerToResolve { index: 1 })
            .expect("the second copy is a legal pick");

        assert_eq!(next.corp.resources.credits, Credits(1), "exactly one pad_campaign fired");
        match next.pending_decision.as_ref() {
            Some(crate::rules::state::PendingDecision::ChooseTriggerOrder { pending, .. }) => {
                assert_eq!(pending, &vec![due("pad_campaign", 1), due("nico_campaign", 3)], "the *second* copy was removed");
            }
            other => panic!("two remain, so the order is still to be chosen; got {other:?}"),
        }

        assert!(
            matches!(
                apply_action(&state, &registry, PlayerAction::ChooseTriggerToResolve { index: 3 }),
                Err(RulesError::TriggerChoiceOutOfRange { index: 3, pending: 3 })
            ),
            "an index past the end is refused, and the decision stays parked"
        );
    }

    /// One card can owe several triggers to one event: an install is both
    /// an `OnInstall` and an `OnCardInstalled`. By `CardId` both named the
    /// first entry, so the second trigger could never go first; by position
    /// the player orders them individually. (It was written about
    /// `OnSuccessfulRun` and `OnSuccessfulRunOnHq`, which are one trigger
    /// now: two `TriggeredEffect`s of one trigger are one entry, resolved
    /// in the order the card lists them.)
    #[test]
    fn one_card_with_two_triggers_for_one_event_is_orderable_per_trigger() {
        let mut registry = CardRegistry::new();
        registry.insert(CardDefinition {
            triggers: vec![
                TriggeredEffect {
                    subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                    text: None,
                    trigger: Trigger::OnInstall,
                    effects: vec![Effect::GainCredits(Side::Runner, 1)],
                    requirement: None,
                },
                TriggeredEffect {
                    subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false,
                    text: None,
                    trigger: Trigger::OnCardInstalled,
                    effects: vec![Effect::GainCredits(Side::Runner, 3)],
                    requirement: None,
                },
            ],
            ..test_card("docklands_style_pass", Side::Runner, CardType::Resource, 0, None)
        });

        let mut state = corp_state(3, 0);
        state.runner.rig = vec![InstalledRunnerCard {
            card: CardId("docklands_style_pass".to_string()),
            install_id: InstallId(7),
            ..Default::default()
        }];
        let due = |trigger: Trigger| crate::rules::state::DeferredTrigger { announce: None, install: None, target_install: None,
            card: CardId("docklands_style_pass".to_string()),
            trigger,
            target: None,
            event: None,
            continuation: None,
            heard: Default::default(),
            not_the_first_this_turn: false,
            fired: 0,
        };
        state.pending_decision = Some(crate::rules::state::PendingDecision::ChooseTriggerOrder {
            chooser: Side::Runner,
            pending: vec![due(Trigger::OnInstall), due(Trigger::OnCardInstalled)],
            resume: crate::rules::state::PendingChoiceResume::None,
        });
        assert_eq!(crate::rules::current_actor(&state), Some(Side::Runner));

        let (next, events) = apply_action(&state, &registry, PlayerAction::ChooseTriggerToResolve { index: 1 })
            .expect("the card's second trigger is a legal first pick");

        let gains: Vec<&GameEvent> = events.iter().filter(|e| matches!(e, GameEvent::CreditsGained { .. })).collect();
        assert_eq!(
            gains,
            vec![
                &GameEvent::CreditsGained { side: Side::Runner, amount: 3 },
                &GameEvent::CreditsGained { side: Side::Runner, amount: 1 },
            ],
            "the second trigger resolved first, then the remaining one drained"
        );
        assert!(
            events.contains(&GameEvent::TriggerOrderChosen {
                chooser: Side::Runner,
                card: CardId("docklands_style_pass".to_string()),
                trigger: Trigger::OnCardInstalled,
            }),
            "the event says which of the card's triggers was picked"
        );
        assert!(next.pending_decision.is_none());
    }

    /// `apply_action` is the authority on legality, not `legal_actions`:
    /// a remote client submits straight into it. Every install/play
    /// handler therefore checks the card's type against what the action
    /// does, instead of trusting the candidate generator to have paired
    /// them. Before this, an agenda submitted with `InstallSlot::Ice` was
    /// installed as ICE and encountered as a 0-strength barrier.
    #[test]
    fn install_and_play_handlers_reject_a_card_of_the_wrong_type() {
        let mut registry = CardRegistry::new();
        registry.insert(test_card("agenda", Side::Corp, CardType::Agenda, 0, Some(3)));
        registry.insert(test_card("ice", Side::Corp, CardType::Ice(crate::dsl::IceType::Barrier), 0, None));
        registry.insert(test_card("event", Side::Runner, CardType::Event, 0, None));
        registry.insert(test_card("hardware", Side::Runner, CardType::Hardware, 0, None));
        registry.insert(test_card("program", Side::Runner, CardType::Program, 0, None));
        registry.insert(test_card("resource", Side::Runner, CardType::Resource, 0, None));
        let card = |id: &str| CardId(id.to_string());

        let mut corp = corp_state(3, 5);
        corp.corp.hq = vec![card("agenda"), card("ice")];
        let install = |card_id: &str, zone: ServerId, slot: InstallSlot| {
            apply_action(&corp, &registry, PlayerAction::InstallCard { card_id: card(card_id), zone, slot, trash_first: false, host: None })
        };
        assert_eq!(
            install("agenda", ServerId::Remote(0), InstallSlot::Ice).err(),
            Some(RulesError::CardTypeMismatch { card: card("agenda"), expected: "ice" })
        );
        assert_eq!(
            install("ice", ServerId::Remote(0), InstallSlot::Root).err(),
            Some(RulesError::CardTypeMismatch { card: card("ice"), expected: "an agenda, asset or upgrade" })
        );
        assert_eq!(
            install("agenda", ServerId::Hq, InstallSlot::Root).err(),
            Some(RulesError::NotInstallableInCentralServer { card: card("agenda") })
        );
        assert!(install("agenda", ServerId::Remote(0), InstallSlot::Root).is_ok(), "the matching pair still works");
        assert!(install("ice", ServerId::Hq, InstallSlot::Ice).is_ok());

        let mut runner = runner_state(4, 0, 0);
        runner.runner.grip = vec![card("event"), card("hardware"), card("program"), card("resource")];
        let play = |action: PlayerAction| apply_action(&runner, &registry, action).err();
        assert_eq!(
            play(PlayerAction::PlayEvent { card_id: card("resource") }),
            Some(RulesError::CardTypeMismatch { card: card("resource"), expected: "an event" })
        );
        assert_eq!(
            play(PlayerAction::InstallHardware { card_id: card("program"), host: None }),
            Some(RulesError::CardTypeMismatch { card: card("program"), expected: "hardware" })
        );
        assert_eq!(
            play(PlayerAction::InstallProgram { card_id: card("hardware"), trash_first: false, host: None }),
            Some(RulesError::CardTypeMismatch { card: card("hardware"), expected: "a program" })
        );
        assert_eq!(
            play(PlayerAction::InstallResource { card_id: card("event"), host: None }),
            Some(RulesError::CardNotResource { card: card("event") })
        );
        assert_eq!(play(PlayerAction::PlayEvent { card_id: card("event") }), None);
        assert_eq!(play(PlayerAction::InstallHardware { card_id: card("hardware"), host: None }), None);
        assert_eq!(play(PlayerAction::InstallProgram { card_id: card("program"), trash_first: false, host: None }), None);
        assert_eq!(play(PlayerAction::InstallResource { card_id: card("resource"), host: None }), None);
    }

    /// Corp state whose Runner opponent holds one usable paid ability
    /// (1 credit for 1 credit, no requirement — deliberately not an
    /// icebreaker ability, which `DuringEncounter` would gate out).
    fn corp_turn_with_runner_paid_ability(runner_credits: u32) -> (GameState, CardRegistry) {
        let mut registry = CardRegistry::new();
        registry.insert(CardDefinition {
            abilities: vec![AbilityDef {
                text: None,
                trigger: Trigger::Paid,
                cost: Some(Cost::Credits(1)),
                requirement: None,
                effect: Effect::GainCredits(Side::Runner, 1),
                cost_discount_if: None, used_by: None, access: false, from_hand: false, part_of: None }],
            ..test_card("pennyshaver", Side::Runner, CardType::Hardware, 0, None)
        });

        let mut state = corp_state(3, 5);
        state.runner.resources.credits = Credits(runner_credits);
        state.runner.rig = vec![installed_runner_card("pennyshaver", 0)];
        (state, registry)
    }

    #[test]
    fn a_click_action_opens_a_post_action_window_when_the_opponent_can_respond() {
        let (state, registry) = corp_turn_with_runner_paid_ability(5);

        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Corp })
                .expect("gain credit should succeed");

        let window = next.paid_ability_window.as_ref().expect("a post-action window should be open");
        assert_eq!(window.checkpoint, WindowCheckpoint::PostAction { side: Side::Corp });
        assert_eq!(window.active_priority, Side::Corp, "active player holds priority first");
        assert_eq!(next.phase, GamePhase::Action(Side::Corp), "the window does not change the phase");
    }

/// The Runner's turn, with a [click] ability of theirs installed
    /// ("[click]: gain 1[credit]", Pennyshaver's shape) and a Corp asset
    /// whose credit ability gives the Corp something to do in a window.
    fn runner_turn_with_a_click_ability() -> (GameState, CardRegistry) {
        let mut registry = CardRegistry::new();
        registry.insert(CardDefinition {
            abilities: vec![AbilityDef {
                text: None,
                trigger: Trigger::Paid,
                cost: Some(Cost::Clicks(1)),
                requirement: None,
                effect: Effect::GainCredits(Side::Runner, 1),
                cost_discount_if: None, used_by: None, access: false, from_hand: false, part_of: None }],
            ..test_card("pennyshaver", Side::Runner, CardType::Hardware, 0, None)
        });
        registry.insert(CardDefinition {
            abilities: vec![AbilityDef {
                text: None,
                trigger: Trigger::Paid,
                cost: Some(Cost::Credits(1)),
                requirement: None,
                effect: Effect::GainCredits(Side::Corp, 1),
                cost_discount_if: None, used_by: None, access: false, from_hand: false, part_of: None }],
            ..test_card("corp_bank", Side::Corp, CardType::Asset, 0, None)
        });
        let mut state = runner_state(3, 5, 0);
        state.runner.resources.credits = Credits(5);
        state.corp.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("pennyshaver", 0)];
        let bank = state.allocate_install_id();
        state.corp.installed = vec![InstalledCard {
            install_id: bank,
            card: CardId("corp_bank".to_string()),
            rezzed: true,
            ..Default::default()
        }];
        (state, registry)
    }

    /// CR 9.5.2a: a paid ability whose trigger cost begins with [click] is an
    /// action — so it is followed by the post-action window any action is,
    /// and it counts as an action the turn has finished.
    #[test]
    fn a_click_ability_is_an_action_and_opens_the_post_action_window() {
        let (state, registry) = runner_turn_with_a_click_ability();
        let use_it = PlayerAction::ActivateAbility { target: install_of(&state, "pennyshaver"), ability_index: 0 };
        assert!(crate::rules::legal_actions(&state, &registry).contains(&use_it), "offered in the action window");

        let (next, _) = apply_action(&state, &registry, use_it).expect("the action window admits it");

        assert_eq!(next.runner.resources.clicks, Clicks(2));
        assert_eq!(next.this_turn.actions_finished(), 1, "an action, finished");
        let window = next.paid_ability_window.as_ref().expect("the Corp may respond to an action");
        assert_eq!(window.checkpoint, WindowCheckpoint::PostAction { side: Side::Runner });
    }

    /// CR 9.2.7b: "Players cannot trigger actions ... in a paid ability
    /// window." The Runner has clicks and holds priority, and still may not.
    #[test]
    fn a_click_ability_is_refused_inside_a_paid_ability_window() {
        let (state, registry) = runner_turn_with_a_click_ability();
        let use_it = PlayerAction::ActivateAbility { target: install_of(&state, "pennyshaver"), ability_index: 0 };
        let (state, _) = apply_action(&state, &registry, use_it.clone()).expect("first use");
        assert_eq!(state.paid_ability_window.as_ref().map(|w| w.active_priority), Some(Side::Runner));

        assert_eq!(
            apply_action(&state, &registry, use_it.clone()),
            Err(RulesError::BlockedByPaidAbilityWindow { priority: Side::Runner })
        );
        assert!(!crate::rules::legal_actions(&state, &registry).contains(&use_it));
    }

    /// CR 5.2.2a: a run is an action still resolving, and no other action
    /// begins inside it — a [click] ability no more than a basic action.
    #[test]
    fn a_click_ability_is_refused_during_a_run() {
        let (mut state, registry) = runner_turn_with_a_click_ability();
        state.active_run = Some(RunState { phase: RunPhase::Initiation, ..Default::default() });
        let use_it = PlayerAction::ActivateAbility { target: install_of(&state, "pennyshaver"), ability_index: 0 };

        assert_eq!(apply_action(&state, &registry, use_it.clone()), Err(RulesError::ActionBlockedByActiveRun));
        assert!(!crate::rules::legal_actions(&state, &registry).contains(&use_it));
    }

    /// A window opened for a player whose only paid ability is an action
    /// would offer them nothing but a pass, so none opens.
    #[test]
    fn a_click_ability_does_not_earn_its_holder_a_post_action_window() {
        let (mut state, registry) = runner_turn_with_a_click_ability();
        state.phase = GamePhase::Action(Side::Corp);
        state.corp.resources.clicks = Clicks(3);
        state.runner.resources.clicks = Clicks(0);

        let (next, _) = apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Corp }).expect("gain");
        assert!(next.paid_ability_window.is_none(), "the Runner's only ability is an action");
    }

    /// The cost guard, and the most important test here: with nothing for
    /// the opponent to do, no window opens and the action costs no extra
    /// `PassPriority`s. Without this, every basic action in every game
    /// would cost two.
    #[test]
    fn no_post_action_window_when_the_opponent_has_nothing_usable() {
        // Same board, but the Runner cannot afford the ability.
        let (state, registry) = corp_turn_with_runner_paid_ability(0);

        let (next, _events) =
            apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Corp })
                .expect("gain credit should succeed");

        assert!(next.paid_ability_window.is_none(), "an unaffordable ability is not a reason to stop play");
    }

    #[test]
    fn no_post_action_window_when_the_opponent_has_no_paid_abilities_at_all() {
        let state = corp_state(3, 5);

        let (next, _events) =
            apply_action(&state, &registry(), PlayerAction::GainCreditClick { side: Side::Corp })
                .expect("gain credit should succeed");

        assert!(next.paid_ability_window.is_none());
    }

    /// Closing is a `PassPriority`, which is not an action — so it cannot
    /// open another window. Were that wrong, the two sides would pass at
    /// each other forever.
    #[test]
    fn passing_out_of_a_post_action_window_returns_to_the_action_phase_without_reopening() {
        let (state, registry) = corp_turn_with_runner_paid_ability(5);

        let (state, _) = apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Corp }).unwrap();
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp }).unwrap();
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).unwrap();

        assert!(state.paid_ability_window.is_none(), "both passed, so the window closed and stayed closed");
        assert_eq!(state.phase, GamePhase::Action(Side::Corp));

        // And the Corp simply carries on with their turn.
        let (state, _) = apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Corp })
            .expect("the acting player continues after the window");
        assert_eq!(state.corp.resources.clicks, Clicks(1), "two of three clicks spent");
    }

    /// A run is an action already in progress, so no *basic* action may
    /// begin until it resolves — while everything the run itself is made of
    /// stays available. Pins both halves of that boundary.
    #[test]
    fn basic_click_actions_are_rejected_mid_run() {
        let (mut state, registry) = corp_turn_with_runner_paid_ability(5);
        state.phase = GamePhase::Action(Side::Runner);
        state.runner.resources.clicks = Clicks(3);
        state.runner.stack = vec![CardId("stack_card_0".to_string())];
        state.active_run = Some(RunState {
            phase: RunPhase::ApproachIce,
            ice: vec![test_ice("ice_wall", 1, true)],
            jack_out_permitted: true,
            ..Default::default()
        });

        for action in [PlayerAction::GainCreditClick { side: Side::Runner }, PlayerAction::DrawCardClick { side: Side::Runner }] {
            assert!(
                matches!(
                    apply_action(&state, &registry, action.clone()),
                    Err(RulesError::ActionBlockedByActiveRun)
                ),
                "{action:?} should be blocked while a run is in progress"
            );
        }

        // The run's own sub-actions are untouched — the guard suspends
        // actions, not the run.
        assert!(crate::rules::test_support::continue_run(&state, &registry).is_ok());
        assert!(apply_action(&state, &registry, PlayerAction::JackOut).is_ok());

        // And so is a paid ability, which is what a run's windows are for.
        let (next, _events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, "pennyshaver"), ability_index: 0 },
        )
        .expect("a paid ability stays usable mid-run");
        assert_eq!(next.runner.resources.credits, Credits(5), "spent 1 on the ability, gained 1 back");
        assert!(next.paid_ability_window.is_none(), "the run owns its own checkpoints");
    }

    /// The states the old bug actually lived in: `paid_ability::
    /// open_window_if_at_checkpoint` deliberately does not open a window at
    /// the jack-out decision, `RunPhase::Success` or any point of a breach,
    /// so `require_no_window` never covered them and basic clicks fell
    /// straight through. (The initiation now has its window, CR 6.9.1e.) Walked as a real run
    /// rather than hand-built, so the phases are ones the engine reaches.
    #[test]
    fn no_basic_action_is_legal_at_a_runs_non_checkpoint_phases() {
        let mut registry = CardRegistry::new();
        registry.insert(test_card("archived_a", Side::Corp, CardType::Asset, 0, None));
        registry.insert(test_card("archived_b", Side::Corp, CardType::Asset, 0, None));

        let mut state = runner_state(4, 2, 0);
        state.runner.resources.credits = Credits(5);
        state.corp.archives = vec![
            ArchivedCard { card: CardId("archived_a".to_string()), facedown: false },
            ArchivedCard { card: CardId("archived_b".to_string()), facedown: false },
        ];

        let basic_actions =
            [PlayerAction::GainCreditClick { side: Side::Runner }, PlayerAction::DrawCardClick { side: Side::Runner }];
        let assert_all_blocked = |state: &GameState, at: &str| {
            for action in &basic_actions {
                assert!(
                    matches!(
                        apply_action(state, &registry, action.clone()),
                        Err(RulesError::ActionBlockedByActiveRun)
                    ),
                    "{action:?} should be blocked at {at}"
                );
            }
        };

        // An ICE-less Archives run: Initiation, then Success, then
        // SelectNextCard with two agendas to choose between.
        let (state, _) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Archives })
            .expect("initiate run");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Initiation);
        assert!(state.paid_ability_window.is_some(), "the initiation's window (CR 6.9.1e)");
        assert_all_blocked(&state, "RunPhase::Initiation");

        let (state, _) = crate::rules::test_support::continue_run(&state, &registry).expect("into movement");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Movement);
        assert!(state.paid_ability_window.is_none(), "the jack-out decision is not a checkpoint");
        assert_all_blocked(&state, "RunPhase::Movement");

        let (state, _) = crate::rules::test_support::through_movement(&state, &registry).expect("to the server");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Success);
        assert!(state.paid_ability_window.is_none(), "Success is not a checkpoint");
        assert_all_blocked(&state, "RunPhase::Success");

        let (state, _) = apply_action(&state, &registry, PlayerAction::CompleteRun).expect("breach");
        assert!(matches!(
            state.active_run.as_ref().unwrap().access_state.as_ref().unwrap().phase,
            AccessPhase::SelectNextCard { .. }
        ));
        assert!(state.paid_ability_window.is_none(), "SelectNextCard is not a checkpoint");
        assert_all_blocked(&state, "AccessPhase::SelectNextCard");
    }

    #[test]
    fn corp_trash_resource_while_runner_tagged_moves_card_from_rig_to_heap() {
        let card_id = CardId("daily_casts".to_string());
        let mut state = corp_state(3, 5);
        state.runner.tags = 1;
        state.runner.rig = vec![installed_runner_card("daily_casts", 0)];
        let mut registry = CardRegistry::new();
        registry.insert(test_card("daily_casts", Side::Runner, CardType::Resource, 3, None));

        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::TrashResource { target: install_of(&state, &card_id.0) },
        )
        .expect("action should succeed");

        assert_eq!(next.corp.resources.clicks, Clicks(2));
        assert_eq!(next.corp.resources.credits, Credits(3));
        assert!(next.runner.rig.is_empty());
        assert_eq!(next.runner.heap, vec![card_id.clone()]);
        assert_eq!(
            events,
            vec![
                GameEvent::ClickSpent { side: Side::Corp },
                GameEvent::ClicksSpentOnAction { side: Side::Corp },
                GameEvent::CreditsSpent { side: Side::Corp, amount: 2 },
                GameEvent::CardTrashed { side: Side::Runner, card: card_id, from: crate::dsl::TrashedFrom::Installed, by: Some(Side::Corp), install: None, damage: None },
                GameEvent::ActionFinished { side: Side::Corp, action: crate::rules::turn_log::SameAction::TrashResource },
            ]
        );
    }

    #[test]
    fn corp_trash_resource_with_zero_tags_returns_runner_not_tagged() {
        let card_id = CardId("daily_casts".to_string());
        let mut state = corp_state(3, 5);
        state.runner.rig = vec![installed_runner_card("daily_casts", 0)];
        let mut registry = CardRegistry::new();
        registry.insert(test_card("daily_casts", Side::Runner, CardType::Resource, 3, None));

        let result = apply_action(&state, &registry, PlayerAction::TrashResource { target: install_of(&state, &card_id.0) });

        assert_eq!(result, Err(RulesError::RunnerNotTagged));
    }

    #[test]
    fn corp_trash_resource_on_non_resource_card_returns_card_not_resource() {
        let card_id = CardId("gordian_blade".to_string());
        let mut state = corp_state(3, 5);
        state.runner.tags = 1;
        state.runner.rig = vec![installed_runner_card("gordian_blade", 0)];
        let mut registry = CardRegistry::new();
        registry.insert(test_card("gordian_blade", Side::Runner, CardType::Program, 3, None));

        let result = apply_action(&state, &registry, PlayerAction::TrashResource { target: install_of(&state, &card_id.0) });

        assert_eq!(result, Err(RulesError::CardNotResource { card: card_id }));
    }

    #[test]
    fn corp_trash_resource_on_an_absent_install_returns_install_not_found() {
        let mut state = corp_state(3, 5);
        state.runner.tags = 1;
        let mut registry = CardRegistry::new();
        registry.insert(test_card("daily_casts", Side::Runner, CardType::Resource, 3, None));

        let result = apply_action(&state, &registry, PlayerAction::TrashResource { target: ABSENT_INSTALL });

        assert_eq!(result, Err(RulesError::InstallNotFound(ABSENT_INSTALL)));
        // Same "costs nothing" guarantee as `AdvanceCard` above.
        assert_eq!(state.corp.resources.clicks, Clicks(3));
        assert_eq!(state.corp.resources.credits, Credits(5));
    }

    #[test]
    fn runner_turn_trash_resource_returns_wrong_phase() {
        let mut state = runner_state(3, 0, 0);
        state.runner.tags = 1;

        let result = apply_action(&state, &registry(), PlayerAction::TrashResource { target: ABSENT_INSTALL });

        assert_eq!(
            result,
            Err(RulesError::WrongPhase {
                expected: GamePhase::Action(Side::Corp),
                actual: GamePhase::Action(Side::Runner),
            })
        );
    }

    #[test]
    fn initiate_run_seeds_bad_publicity_credits_from_corp_bad_publicity_counter() {
        let mut state = runner_state(3, 5, 3);
        state.corp.bad_publicity = 4;

        let (next, _events) = apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq })
            .expect("action should succeed");

        assert_eq!(next.active_run.unwrap().bad_publicity_credits, 4);
    }

    #[test]
    fn bad_publicity_credits_are_discarded_when_the_run_ends_via_jack_out() {
        let mut state = runner_state(3, 5, 3);
        state.corp.bad_publicity = 4;
        let (after_initiate, _) =
            apply_action(&state, &registry(), PlayerAction::InitiateRun { server: ServerId::Hq })
                .expect("initiate should succeed");
        assert_eq!(after_initiate.active_run.as_ref().unwrap().bad_publicity_credits, 4);

        let (after_continue, _) =
            crate::rules::test_support::continue_run(&after_initiate, &registry()).expect("continue should succeed");
        let (after_jack_out, _) =
            apply_action(&after_continue, &registry(), PlayerAction::JackOut).expect("jack out should succeed");

        assert!(after_jack_out.active_run.is_none());
    }

    #[test]
    fn runner_activate_ability_gated_by_is_tagged_requirement() {
        let card_id = CardId("wireless_net_pavilion".to_string());
        let mut card = test_card_with_ability(
            "wireless_net_pavilion",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::GainCredits(Side::Runner, 3),
        );
        card.abilities[0].requirement = Some(crate::dsl::EffectRequirement::IsTagged);
        let mut registry = CardRegistry::new();
        registry.insert(card);

        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("wireless_net_pavilion", 0)];

        // Untagged: the ability is blocked and no cost is paid.
        let result = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        );
        assert_eq!(result, Err(RulesError::RunnerNotTagged));

        // Tagged: the ability activates normally.
        state.runner.tags = 1;
        let (next, events) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("action should succeed while tagged");

        assert_eq!(next.runner.resources.credits, Credits(7)); // 5 - 1 (cost) + 3 (effect)
        assert_eq!(
            events,
            vec![
                GameEvent::CreditsSpent { side: Side::Runner, amount: 1 },
                GameEvent::AbilityTookCredits { side: Side::Runner, card: card_id.clone() },
                GameEvent::AbilityActivated { side: Side::Runner, card_id: card_id.clone(), ability_index: 0, install: Some(install_of(&state, &card_id.0)), action: false },
                GameEvent::CreditsGained { side: Side::Runner, amount: 3 },
                GameEvent::AbilityGainedCredits { side: Side::Runner, card: card_id },
            ]
        );
    }

    /// A `RunState` parked at `RunPhase::AccessingCard` awaiting `card_id`'s
    /// `PendingChoice`/`PendingInteractiveTrigger` decision — used by the
    /// breach tests below.
    fn run_accessing(server: ServerId, phase: run::AccessPhase) -> RunState {
        RunState {
            server,
            phase: RunPhase::AccessingCard,
            access_state: Some(run::AccessState { pending_install: None, pending_install_rezzed: false,
                server,
                phase,
                ..Default::default()
            }),
            jack_out_permitted: true,
            ..Default::default()
        }
    }

    fn pending_choice(card_id: &CardId) -> run::AccessPhase {
        run::AccessPhase::PendingChoice {
            card_id: card_id.clone(),
            trash_cost: None,
            mandatory_steal: false,
            steal_cost: None,
            trash_also: None,
        }
    }

    fn pending_interactive_trigger(card_id: &CardId) -> run::AccessPhase {
        run::AccessPhase::PendingInteractiveTrigger {
            card_id: card_id.clone(),
            cost: Cost::Credits(2),
            decider: Side::Runner,
            can_pay: true,
        }
    }

    /// A breach has no paid ability window (CR 7.2, 7.5): the Runner's
    /// standing permission to use paid abilities in their own action phase
    /// does not reach into one, at the decision about a card or before a
    /// card's own "when accessed" choice, and the Corp rezzes nothing.
    /// The engine used to open a window at each of these, both players
    /// used paid abilities in it, and the Corp rezzed upgrades in the root
    /// after the run had succeeded (Rules Conformance D2).
    #[test]
    fn nothing_but_the_access_is_done_during_a_breach() {
        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability("investment", Side::Runner, Trigger::Paid, None, Effect::GainCredits(Side::Runner, 3)));
        registry.insert(test_card("an_upgrade", Side::Corp, CardType::Upgrade, 0, None));
        for phase in [pending_choice(&CardId("hedge_fund".to_string())), pending_interactive_trigger(&CardId("fetal_ai".to_string()))] {
            let mut state = runner_state(3, 0, 0);
            state.runner.rig = vec![installed_runner_card("investment", 0)];
            state.corp.installed = vec![InstalledCard {
                install_id: InstallId(1064),
                card: CardId("an_upgrade".to_string()),
                server: ServerId::Hq,
                ..Default::default()
            }];
            state.active_run = Some(run_accessing(ServerId::Hq, phase));

            let used = apply_action(&state, &registry, PlayerAction::ActivateAbility { target: install_of(&state, "investment"), ability_index: 0 });
            assert_eq!(used, Err(RulesError::NotPermittedInThisWindow));
            assert!(apply_action(&state, &registry, PlayerAction::RezIce { ice: InstallId(1064) }).is_err(), "no rez in a breach");
        }
    }

    /// A breach of several cards is taken one card at a time with no
    /// window anywhere in it: not before the breach (CR 6.9.5), not at a
    /// presented card (7.2), and not between cards.
    #[test]
    fn a_breach_of_several_cards_opens_no_window() {
        let card_a = CardId("card_a".to_string());
        let card_b = CardId("card_b".to_string());
        let mut state = runner_state(3, 0, 0);
        state.corp.archives = vec![ArchivedCard::facedown(card_a.clone()), ArchivedCard::facedown(card_b.clone())];
        state.active_run = Some(RunState {
            server: ServerId::Archives,
            phase: RunPhase::Success,
            ..Default::default()
        });
        let mut registry = CardRegistry::new();
        registry.insert(test_card("card_a", Side::Corp, CardType::Asset, 0, None));
        registry.insert(test_card("card_b", Side::Corp, CardType::Asset, 0, None));

        let (state, events) = apply_action(&state, &registry, PlayerAction::CompleteRun).expect("action should succeed");
        assert_eq!(events, vec![GameEvent::RunSucceeded { server: ServerId::Archives }, GameEvent::BreachBegun { server: ServerId::Archives }, GameEvent::ArchivesTurnedFaceup { count: 2 }]);
        assert!(state.paid_ability_window.is_none());
        assert!(matches!(state.active_run.as_ref().unwrap().access_state.as_ref().unwrap().phase, run::AccessPhase::SelectNextCard { .. }));

        let (state, events) =
            apply_action(&state, &registry, PlayerAction::SelectCardToAccess { candidate: run::AccessCandidate::Archived(card_a.clone()) })
                .expect("selecting the first card should succeed");
        assert_eq!(events, vec![GameEvent::CardAccessed { card: card_a.clone(), server: ServerId::Archives, install: None }]);
        assert!(state.paid_ability_window.is_none());

        let (state, events) =
            apply_action(&state, &registry, PlayerAction::PassAccessedCard { card_id: card_a.clone() })
                .expect("passing the first card should succeed");
        assert_eq!(
            events,
            vec![
                GameEvent::AccessPassed { card: card_a, in_archives: true, in_rnd: false },
                GameEvent::CardAccessed { card: card_b.clone(), server: ServerId::Archives, install: None },
            ]
        );
        assert!(state.paid_ability_window.is_none());

        let (state, events) =
            apply_action(&state, &registry, PlayerAction::PassAccessedCard { card_id: card_b.clone() })
                .expect("passing the second card should succeed");
        assert_eq!(events, vec![GameEvent::AccessPassed { card: card_b, in_archives: true, in_rnd: false }, GameEvent::BreachEnded { server: ServerId::Archives, took: false }, GameEvent::RunCompleted { server: ServerId::Archives }]);
        assert_eq!(state.active_run, None);
        assert!(state.paid_ability_window.is_none());
    }

    #[test]
    fn boost_strength_persists_across_a_pass_for_a_later_break_subroutines_activation() {
        let card_id = CardId("corroder".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        // Deliberately too weak to break the ICE alone (1 < 2) — the second
        // activation below only succeeds because the first activation's
        // encounter-duration boost is still applied.
        state.runner.rig = vec![installed_runner_card("corroder", 1)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![test_ice_of_type("ice_wall", 1, true, IceType::Barrier)],
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Runner,
            consecutive_passes: 0,
            return_phase: Box::new(GamePhase::Action(Side::Runner)),
            checkpoint: WindowCheckpoint::Run,
        });

        let mut registry = CardRegistry::new();
        let mut card = test_card_with_ability(
            "corroder",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BoostStrength { amount: 1, duration: EffectDuration::Encounter },
        );
        card.abilities.push(AbilityDef {
            text: None,
            trigger: Trigger::Paid,
            cost: Some(Cost::Credits(1)),
            requirement: None,
            effect: Effect::BreakSubroutines {
                count: SubroutineBreakCount::Fixed(1),
                restrict_to: Some(IceType::Barrier),
            },
            cost_discount_if: None, used_by: None, access: false, from_hand: false, part_of: None });
        registry.insert(card);

        // Runner boosts; priority passes to Corp.
        let (state, _) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("boost should succeed");
        assert_eq!(crate::rules::lingering::rig_strength(&state, &state.runner.rig[0]), 2);
        assert_eq!(
            state.paid_ability_window.as_ref().unwrap().active_priority,
            Side::Corp,
            "priority toggles to the other side after a window-legal action"
        );

        // Corp declines to act; priority returns to the Runner.
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp })
            .expect("pass should succeed");
        assert_eq!(state.paid_ability_window.as_ref().unwrap().active_priority, Side::Runner);
        // The pass alone (no encounter exit) must not have reset the boost.
        assert_eq!(crate::rules::lingering::rig_strength(&state, &state.runner.rig[0]), 2);

        // Runner now breaks the subroutine — only possible because the
        // boost from the first activation persisted through the pass.
        let (next, _) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 1 },
        )
        .expect("break should succeed now that effective strength meets the ICE's");

        assert_eq!(next.active_run.unwrap().ice[0].subroutines[0].status, SubroutineStatus::Broken);
    }

    #[test]
    fn partial_break_leaves_only_the_unbroken_subroutine_to_auto_fire_on_priority_close() {
        let card_id = CardId("mimic".to_string());
        let mut state = runner_state(3, 0, 0);
        state.runner.resources.credits = Credits(5);
        state.runner.rig = vec![installed_runner_card("mimic", 2)];
        state.active_run = Some(RunState {
            phase: RunPhase::EncounterIce,
            ice: vec![RunIce {
                install_id: crate::rules::InstallId::PLACEHOLDER,
                card_id: CardId("ice_wall".to_string()),
                ice_type: IceType::Barrier,
                subroutines: vec![
                    EncounteredSubroutine {
                        id: 0,
                        definition: SubroutineDef { text: "sub 0".to_string(), effect: Effect::GiveTags(crate::dsl::Amount::Fixed(1)), only_breakable_by: None },
                        status: SubroutineStatus::Pending,
                        gained: false,
                    },
                    EncounteredSubroutine {
                        id: 1,
                        definition: SubroutineDef { text: "sub 1".to_string(), effect: Effect::GiveTags(crate::dsl::Amount::Fixed(2)), only_breakable_by: None },
                        status: SubroutineStatus::Pending,
                        gained: false,
                    },
                ],
                rezzed: true,
            }],
            ..Default::default()
        });
        crate::rules::test_support::install_the_runs_ice(&mut state);
        state.paid_ability_window = Some(PaidAbilityWindow {
            active_priority: Side::Runner,
            consecutive_passes: 0,
            return_phase: Box::new(GamePhase::Action(Side::Runner)),
            checkpoint: WindowCheckpoint::Run,
        });

        let mut registry = CardRegistry::new();
        registry.insert(test_card_with_ability(
            "mimic",
            Side::Runner,
            Trigger::Paid,
            Some(Cost::Credits(1)),
            Effect::BreakSubroutines { count: SubroutineBreakCount::Fixed(1), restrict_to: None },
        ));

        // Break the lowest-id pending subroutine (id 0); priority passes to Corp.
        let (state, _) = apply_action(
            &state,
            &registry,
            PlayerAction::ActivateAbility { target: install_of(&state, &card_id.0), ability_index: 0 },
        )
        .expect("break should succeed");
        assert_eq!(
            state.active_run.as_ref().unwrap().ice[0].subroutines[0].status,
            SubroutineStatus::Broken
        );
        assert_eq!(
            state.active_run.as_ref().unwrap().ice[0].subroutines[1].status,
            SubroutineStatus::Pending
        );

        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp })
            .expect("pass should succeed");
        let (next, events) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner })
            .expect("pass should succeed");

        // Only the unbroken subroutine (id 1, GiveTags(Amount::Fixed(2))) auto-fires; the
        // broken one (id 0, GiveTags(Amount::Fixed(1))) never does.
        assert_eq!(next.runner.tags, 2);
        let ice = &next.active_run.as_ref().unwrap().ice[0];
        assert_eq!(ice.subroutines[0].status, SubroutineStatus::Broken);
        assert_eq!(ice.subroutines[1].status, SubroutineStatus::Resolved);
        let fired: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, GameEvent::SubroutineFired { .. }))
            .collect();
        assert_eq!(
            fired,
            vec![&GameEvent::SubroutineFired {
                card_id: CardId("ice_wall".to_string()),
                index: 1,
                effect: Effect::GiveTags(crate::dsl::Amount::Fixed(2)),
            }]
        );
    }

    /// An upgrade in HQ's root, facedown, with 5 credits to rez it for 2 —
    /// the Corp's side of the D3 windows below.
    fn an_unrezzed_upgrade_in_hq(state: &mut GameState) -> (CardRegistry, InstallId) {
        let mut registry = CardRegistry::new();
        registry.insert(test_card("an_upgrade", Side::Corp, CardType::Upgrade, 2, None));
        registry.insert(test_card("a_wall", Side::Corp, CardType::Ice(IceType::Barrier), 0, None));
        let install = InstallId(1900);
        state.corp.installed.push(InstalledCard { install_id: install, card: CardId("an_upgrade".to_string()), server: ServerId::Hq, ..Default::default() });
        state.corp.resources.credits = Credits(5);
        (registry, install)
    }

    /// CR 6.9.1e: once the run has begun there is a (P)(R) window before
    /// anything is approached, so an upgrade behind no ice can be rezzed
    /// before the Runner decides whether to jack out.
    #[test]
    fn the_corp_may_rez_an_upgrade_in_the_initiations_window() {
        let mut state = runner_state(3, 5, 0);
        let (registry, upgrade) = an_unrezzed_upgrade_in_hq(&mut state);

        let (state, _) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq }).expect("run");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::Initiation);
        assert_eq!(state.paid_ability_window.as_ref().map(|w| (w.checkpoint, w.active_priority)), Some((WindowCheckpoint::Run, Side::Runner)));
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
        let (state, _) = apply_action(&state, &registry, PlayerAction::RezIce { ice: upgrade }).expect("the corp rezzes");
        assert!(state.find_corp_install(upgrade).unwrap().rezzed);
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp }).expect("corp passes");
        let run = state.active_run.as_ref().unwrap();
        assert_eq!((run.phase, run.jack_out_permitted), (RunPhase::Movement, true), "no ice: the jack-out decision (6.9.1f)");
    }

    /// CR 6.9.3b: the encounter's window is (P) only. A non-ice rez was
    /// allowed in every window, this one included.
    #[test]
    fn the_encounters_window_admits_no_rez_but_the_approachs_does() {
        let mut state = runner_state(3, 5, 0);
        let (registry, upgrade) = an_unrezzed_upgrade_in_hq(&mut state);
        let wall = InstallId(1901);
        state.corp.installed.push(InstalledCard {
            install_id: wall,
            card: CardId("a_wall".to_string()),
            server: ServerId::Hq,
            slot: InstallSlot::Ice,
            rezzed: true,
            ..Default::default()
        });

        let (state, _) = apply_action(&state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq }).expect("run");
        let (state, _) = crate::rules::test_support::continue_run(&state, &registry).expect("approach");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::ApproachIce);
        assert!(apply_action(&state, &registry, PlayerAction::RezIce { ice: upgrade }).is_ok(), "the approach's window is (P)(R)");

        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp }).expect("corp passes");
        assert_eq!(state.active_run.as_ref().unwrap().phase, RunPhase::EncounterIce);
        assert!(state.paid_ability_window.is_some());
        assert_eq!(apply_action(&state, &registry, PlayerAction::RezIce { ice: upgrade }), Err(RulesError::NotPermittedInThisWindow));
    }

    /// CR 5.7.1e: a (P)(R) window after each of the Runner's actions — a
    /// run included, once it ends. It was opened only for a Corp with a
    /// paid ability, so a Corp with an upgrade to rez waited for the end of
    /// the Runner's turn.
    #[test]
    fn the_corp_has_a_rez_window_after_each_runner_action_and_each_run() {
        let mut state = runner_state(3, 5, 0);
        let (registry, upgrade) = an_unrezzed_upgrade_in_hq(&mut state);

        let (after_click, _) = apply_action(&state, &registry, PlayerAction::GainCreditClick { side: Side::Runner }).expect("click");
        let window = after_click.paid_ability_window.as_ref().expect("the Corp could rez");
        assert_eq!(window.checkpoint, WindowCheckpoint::PostAction { side: Side::Runner });
        assert!(apply_action(&after_click, &registry, PlayerAction::RezIce { ice: upgrade }).is_ok());

        let mut broke = state.clone();
        broke.corp.resources.credits = Credits(1);
        let (after_click, _) = apply_action(&broke, &registry, PlayerAction::GainCreditClick { side: Side::Runner }).expect("click");
        assert!(after_click.paid_ability_window.is_none(), "nothing the Corp could pay for: no window");

        state.active_run = Some(RunState { server: ServerId::Archives, phase: RunPhase::Success, ..Default::default() });
        let (after_run, events) = apply_action(&state, &registry, PlayerAction::CompleteRun).expect("breach an empty Archives");
        assert!(after_run.active_run.is_none());
        assert!(events.contains(&GameEvent::RunCompleted { server: ServerId::Archives }));
        assert_eq!(after_run.paid_ability_window.as_ref().map(|w| w.checkpoint), Some(WindowCheckpoint::PostAction { side: Side::Runner }));
    }

    /// A "when successful" ability that parks a decision is answered before
    /// the breach (CR 6.9.5), and the breach follows the answer in the same
    /// action, with no window between.
    #[test]
    fn the_breach_waits_for_a_decision_the_success_parked() {
        let mut state = runner_state(3, 5, 0);
        state.corp.hq = vec![CardId("hedge_fund".to_string())];
        state.active_run = Some(RunState { phase: RunPhase::Success, ..Default::default() });
        let asks = crate::dsl::TriggeredEffect {
            subject: None, when: None, acts_on_subject: false, first_each_turn: false, first_each_encounter: false, granted: false, from_discard: false, from_runner_score_area: false, from_hand: false, while_unrezzed: false, text: None,
            trigger: Trigger::OnSuccessfulRun,
            effects: vec![Effect::PresentChoice {
                chooser: Side::Runner,
                options: vec![Effect::GainCredits(Side::Runner, 1), Effect::Sequence(Vec::new())],
                texts: vec!["gain 1[credit]".to_string(), String::new()],
            }],
            requirement: None,
        };
        let registry = CardRegistry::from_cards(vec![CardDefinition { triggers: vec![asks], ..test_card("asks", Side::Runner, CardType::Resource, 0, None) }]);
        state.runner.rig = vec![installed_runner_card("asks", 0)];

        let (state, events) = apply_action(&state, &registry, PlayerAction::CompleteRun).expect("success");
        assert!(state.pending_decision.is_some());
        assert!(!events.iter().any(|e| matches!(e, GameEvent::CardAccessed { .. })), "not yet");
        assert!(apply_action(&state, &registry, PlayerAction::CompleteRun).is_err(), "the success is not declared twice");

        let (state, events) = apply_action(&state, &registry, PlayerAction::ResolvePendingChoice { option_index: 0 }).expect("answer");
        assert!(events.iter().any(|e| matches!(e, GameEvent::CardAccessed { .. })), "{events:?}");
        assert!(state.paid_ability_window.is_none());
    }

    /// CR 6.9.4b: after the pass, a window in which "players may only use
    /// paid abilities", ahead of the jack-out decision. Opened only for a
    /// Corp with a paid ability to use; the Runner uses theirs there
    /// without one (Rules Conformance D4).
    #[test]
    fn the_corp_has_a_paid_ability_window_before_the_jack_out_decision() {
        let mut state = runner_state(3, 5, 0);
        let (mut registry, upgrade) = an_unrezzed_upgrade_in_hq(&mut state);
        registry.insert(test_card("an_unrezzed_wall", Side::Corp, CardType::Ice(IceType::Barrier), 9, None));
        registry.insert(CardDefinition { card_type: CardType::Asset, side: Side::Corp, ..test_card_with_ability("a_bank", Side::Corp, Trigger::Paid, None, Effect::GainCredits(Side::Corp, 1)) });
        state.corp.installed.push(InstalledCard {
            install_id: InstallId(1902),
            card: CardId("an_unrezzed_wall".to_string()),
            server: ServerId::Hq,
            slot: InstallSlot::Ice,
            ..Default::default()
        });
        let quiet = state.clone();
        state.corp.installed.push(InstalledCard { install_id: InstallId(1903), card: CardId("a_bank".to_string()), server: ServerId::Remote(0), rezzed: true, ..Default::default() });

        // The Corp does not rez the wall, so the Runner passes it into movement.
        let pass_the_wall = |state: &GameState| {
            let (state, _) = apply_action(state, &registry, PlayerAction::InitiateRun { server: ServerId::Hq }).expect("run");
            let (state, _) = crate::rules::test_support::continue_run(&state, &registry).expect("approach");
            let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
            apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp }).expect("corp passes").0
        };

        let state = pass_the_wall(&state);
        let run = state.active_run.as_ref().unwrap();
        assert_eq!((run.phase, run.jack_out_permitted), (RunPhase::Movement, true));
        assert!(state.paid_ability_window.is_some(), "the Corp has a paid ability to use");
        assert!(matches!(apply_action(&state, &registry, PlayerAction::JackOut), Err(RulesError::BlockedByPaidAbilityWindow { .. })), "the decision comes after");
        assert_eq!(apply_action(&state, &registry, PlayerAction::RezIce { ice: upgrade }), Err(RulesError::NotPermittedInThisWindow), "(P) only");
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
        let (state, _) = apply_action(&state, &registry, PlayerAction::ActivateAbility { target: InstallId(1903), ability_index: 0 }).expect("the Corp uses it");
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Runner }).expect("runner passes");
        let (state, _) = apply_action(&state, &registry, PlayerAction::PassPriority { side: Side::Corp }).expect("corp passes");
        assert!(state.paid_ability_window.is_none(), "closing it leaves the decision with the Runner");
        assert!(state.active_run.as_ref().unwrap().jack_out_permitted);
        assert!(apply_action(&state, &registry, PlayerAction::JackOut).is_ok());

        let state = pass_the_wall(&quiet);
        assert_eq!(state.active_run.as_ref().map(|r| r.phase), Some(RunPhase::Movement));
        assert!(state.paid_ability_window.is_none(), "nothing for the Corp to do: no window");
    }
}
