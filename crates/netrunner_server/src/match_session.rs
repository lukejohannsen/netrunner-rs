//! An authoritative single-match host: owns a `netrunner_session::Session`,
//! pumps it inside `tokio`, and pushes a fresh masked `ClientView` to every
//! channel-backed side after each applied action.
//!
//! **The decision loop itself no longer lives here.** `current_actor` →
//! action → `apply_action` → `GameOver`, and the `MAX_STEPS` budget, are all
//! `netrunner_session::Session`'s; this module is purely the *async pump*
//! around it — the part that knows about channels, rejection messages,
//! surrenders and dropped connections. That split is the point of the
//! shared driver: a bot seat and a channel seat differ in who supplies the
//! action, never in how the rules advance.
//!
//! **A channel seat outlives the channel that first backed it.** The pair
//! of `mpsc` halves behind a `PlayerSlot::Channel` is one WebSocket's
//! worth of connection; when it closes the seat is *detached*, not gone,
//! and a `ReattachHandle` can hand the same seat a fresh pair — after which
//! the session resends that seat its view, the full snapshot it would have
//! got anyway. The alternative, a relay task between socket and session
//! that swaps sockets underneath a fixed channel, was rejected because the
//! relay could not produce the resync: only the session holds the state.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use netrunner_bots::BotAgent;
use netrunner_core::cards::CardRegistry;
use netrunner_core::rules::{legal_actions_for, GameState, Side, Viewer};
use netrunner_core::view::build_client_view;
use netrunner_session::{MatchHistory, Rewind, Seat, Session, SessionStep, UNDO_DEPTH};

use crate::protocol::{ClientMessage, GameEndReason, ServerMessage};

/// How long the session waits on a detached seat whose action it needs
/// before ruling the match a forfeit. Measured from the moment the seat is
/// *needed*, not from the disconnect: a Corp that dropped during a slow
/// Runner turn has cost nobody anything yet, and refusing it back because
/// the *other* player took ten minutes would be a strange rule.
pub const DEFAULT_RECONNECT_GRACE: Duration = Duration::from_secs(30);

/// How many spectators a match takes unless the daemon says otherwise.
/// Every broadcast is cloned per spectator sink and a spectator view is
/// built per broadcast, so an uncapped match was the one place a stranger
/// could cost the host memory and time without holding a seat. Thirty-two
/// is a crowd at a table, not a stream (Phase 4 §3's "delayed omniscient
/// stream" is the thing for that, and is not built).
pub const DEFAULT_MAX_SPECTATORS: usize = 32;

/// A seat's cost of not answering: every awaited decision gets this long
/// before the match is awarded to the other side (`GameEndReason::
/// TimedOut`). `None` — the default — means no clock at all.
///
/// **Per decision, not per turn.** `await_seat` is entered once per
/// `SessionStep::Awaiting`, which is exactly "this player has been asked
/// something and has not answered"; a per-turn chess clock would need
/// accounting across steps and a rule for the paid-ability windows the
/// *opponent* opens during your turn. **A rejected action does not restart
/// it** — the deadline is kept on the session and cleared only when an
/// action is applied, or a client could submit garbage to buy time. **A
/// reattach does not restart it either** (only the reconnect grace is
/// reset then), or dropping the socket would. And when it runs out the
/// pump forfeits rather than playing something on the seat's behalf: there
/// is no universally legal action to play — `EndTurn` is illegal under a
/// pending decision — and choosing one would make the host a player.
pub type TurnTimeout = Option<Duration>;

/// How a caller describes one side when constructing a `MatchSession`.
///
/// Kept as this crate's own type rather than exposing
/// `netrunner_session::Seat` directly: a `Seat::External` says only "someone
/// else supplies the action", while `Channel` also carries the two channel
/// halves this pump needs. Construction splits one into the other.
pub enum PlayerSlot {
    Bot(Box<dyn BotAgent>),
    Channel { tx: mpsc::UnboundedSender<ServerMessage>, rx: mpsc::UnboundedReceiver<ClientMessage> },
}

/// The channel halves for a `PlayerSlot::Channel` seat. `None` for a bot
/// seat, which never goes through a channel at all.
struct ChannelSeat {
    tx: mpsc::UnboundedSender<ServerMessage>,
    rx: mpsc::UnboundedReceiver<ClientMessage>,
    /// Set the moment either half is seen closed — `rx` yielding `None`,
    /// or a send failing — and cleared only by a reattach. A closed `rx`
    /// returns `None` on every poll, so an attached-but-dead seat would
    /// spin; this flag is what parks it instead.
    detached: bool,
}

impl ChannelSeat {
    fn send(&mut self, message: ServerMessage) {
        if self.tx.send(message).is_err() {
            self.detached = true;
        }
    }
}

impl PlayerSlot {
    fn split(self) -> (Seat, Option<ChannelSeat>) {
        match self {
            PlayerSlot::Bot(agent) => (Seat::Agent(agent), None),
            PlayerSlot::Channel { tx, rx } => (Seat::External, Some(ChannelSeat { tx, rx, detached: false })),
        }
    }
}

/// What the transport can do to a running match from outside: hand a seat
/// a fresh pair of channel halves, or add a spectator's sink. One control
/// channel for both, because `await_seat`'s `select!` is the only place
/// the session listens between decisions and a second channel would be a
/// second arm doing the same thing.
enum SeatControl {
    Reattach { side: Side, tx: mpsc::UnboundedSender<ServerMessage>, rx: mpsc::UnboundedReceiver<ClientMessage> },
    /// `match_id` rides along so the session can say `Spectating` itself,
    /// first, ahead of the `StateUpdate` it answers with — or refuse the
    /// sink at the cap with nothing sent before the refusal.
    AddSpectator { tx: mpsc::UnboundedSender<ServerMessage>, match_id: uuid::Uuid },
}

/// Lets whoever holds the sockets — `serve` — give a seat a new channel
/// pair, or add a spectator, while the match runs. Cloneable, so one
/// handle per seat can sit in a token registry; a seat is addressed by
/// `Side` because that is all the session knows a seat by. Tokens, match
/// ids and who is allowed to present them are the transport's business,
/// not this pump's.
#[derive(Clone)]
pub struct ReattachHandle(mpsc::UnboundedSender<SeatControl>);

/// The session behind a `ReattachHandle` has finished — by result,
/// surrender, stall, or the grace period on this very seat running out —
/// and dropped its end of the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchOver;

impl std::fmt::Display for MatchOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the match is over")
    }
}

impl std::error::Error for MatchOver {}

impl ReattachHandle {
    /// Replaces `side`'s channel halves. **The newest connection wins**: if
    /// the seat is still attached (a second client presenting the same
    /// token, or a socket the host has not yet noticed is dead), the old
    /// halves are dropped, which closes the old bridge's channel ends and
    /// so its socket. The session answers on the new `tx` with a fresh
    /// `StateUpdate`; anything the caller wants delivered *before* that
    /// (the `MatchJoined` a resuming client is waiting for) it sends on
    /// `tx` before calling this — the channel preserves the order.
    pub fn reattach(
        &self,
        side: Side,
        tx: mpsc::UnboundedSender<ServerMessage>,
        rx: mpsc::UnboundedReceiver<ClientMessage>,
    ) -> Result<(), MatchOver> {
        self.0.send(SeatControl::Reattach { side, tx, rx }).map_err(|_| MatchOver)
    }

    /// Adds a sink that receives the spectator's copy of everything the
    /// seats get, starting with `Spectating { match_id }` and a
    /// `StateUpdate` of the current position — or, at the match's
    /// spectator cap, a `ConnectRejected` and nothing else. Spectators
    /// hold no seat and no token: nothing they send reaches the session,
    /// and a spectator that drops is simply pruned on the next send.
    pub fn add_spectator(&self, tx: mpsc::UnboundedSender<ServerMessage>, match_id: uuid::Uuid) -> Result<(), MatchOver> {
        self.0.send(SeatControl::AddSpectator { tx, match_id }).map_err(|_| MatchOver)
    }

    /// Whether the session is still running. A `false` is final; a `true`
    /// can be stale by the time `reattach` is called, which is why that
    /// returns `MatchOver` itself.
    pub fn is_live(&self) -> bool {
        !self.0.is_closed()
    }
}

/// How a match ended, as `MatchSession::run_with_outcome` hands it back.
pub struct Finished {
    pub state: GameState,
    /// Every applied action and its events, in order: with the setup's
    /// header, a record that replays the match bit for bit.
    pub history: MatchHistory,
    /// Who won and why; `None` for a stall. The winner is `None` for the
    /// one end that has none: time called on a tournament round with
    /// the agenda points even (`GameEndReason::TimeCalled`).
    pub outcome: Option<(Option<Side>, GameEndReason)>,
}

pub struct MatchSession {
    session: Session,
    corp: Option<ChannelSeat>,
    runner: Option<ChannelSeat>,
    reattach_tx: mpsc::UnboundedSender<SeatControl>,
    reattach_rx: mpsc::UnboundedReceiver<SeatControl>,
    /// Every spectator's sink. One spectator view is built per broadcast
    /// however many there are, and a closed sink is dropped at the send
    /// that finds it closed.
    spectators: Vec<mpsc::UnboundedSender<ServerMessage>>,
    /// How many of them the match takes; `None` is no limit.
    max_spectators: Option<usize>,
    reconnect_grace: Duration,
    turn_timeout: TurnTimeout,
    /// Who won and why, once a `GameEnded` has gone out — the result
    /// `run_with_outcome` hands back, so the host can rate a match ended
    /// by surrender, disconnect or clock, none of which the final
    /// `GameState` records.
    outcome: Option<(Option<Side>, GameEndReason)>,
    /// When the decision currently awaited runs out, if a clock is on.
    /// Lives here rather than in `await_seat` so that a rejected action —
    /// which re-enters `await_seat` for the same decision — finds the
    /// clock already running. Cleared by `run` when an action applies.
    decision_deadline: Option<Instant>,
    /// The reconnect grace clock: which detached seat the session is
    /// waiting on and when it forfeits. On the session for the same
    /// reason as `decision_deadline` — `await_seat` is re-entered
    /// whenever the *other* seat's action applies mid-decision, and a
    /// clock local to one call would restart then, so an opponent could
    /// keep a vanished player's seat alive by acting. Cleared when that
    /// seat reattaches.
    grace_deadline: Option<(Side, Instant)>,
    /// Whether a seat may take back a move past the free line
    /// (`netrunner_session::Rewind::Undo`): only where the game is
    /// unrated — a lobby that does not rate, or a bot in the other chair.
    /// In a rated game an undo would need the other seat's consent,
    /// which nothing yet asks for (`docs/identity-and-rating.md` §5), so
    /// it is refused there and the free kind is all that is offered.
    undo: bool,
    /// The last `ServerMessage::Back` each seat was sent (Corp, Runner),
    /// so one goes out only when the offer changes.
    back: [Option<Rewind>; 2],
    /// When the tournament round this game is played in has its time
    /// called (`with_round_end`); `None` for a game outside a round,
    /// which is every game but a table's.
    round_end: Option<Instant>,
    /// The turn time was called in, once it has been: the end-of-round
    /// rule (Organized Play Policies 1.1.5.3) lets that turn finish and
    /// the other side take one more, so the game ends on agenda points
    /// when the turn counter has moved twice past it. Checked after
    /// every applied action rather than on a turn event, because an
    /// idle seat's action and a bot's apply through different arms and
    /// the counter is one fact.
    time_called_in: Option<u32>,
}

/// What `await_seat` came back with.
enum SeatEvent {
    /// From the awaited seat.
    Message(ClientMessage),
    /// The awaited seat was detached for the whole grace period.
    Forfeited,
    /// The awaited seat was attached, or not, but silent for the whole
    /// `TurnTimeout`.
    TimedOut,
    /// The *other* seat conceded. A player may surrender at any moment,
    /// not only when asked something; before this arm existed, the
    /// non-acting seat's `Surrender` sat unread until its next decision.
    Surrendered { by: Side },
    /// The *other* seat submitted an action it was entitled to, and it
    /// applied. Its view can legitimately offer one — `RezIce` is the
    /// Corp's during the Runner's approach whatever the window's priority
    /// — so an out-of-turn action is not refused on sight. It *is*
    /// checked against that seat's own `legal_actions_for` slice first,
    /// unlike the awaited seat's (AGENTS.md's Session Rule): a
    /// `PlayerAction` carries no submitter, so a side-free action such as
    /// `KeepHand` sent by the idle Runner would otherwise be applied as
    /// the Corp's mulligan. That slice is exactly what the seat's view
    /// offered it, and the check costs one `legal_actions` per
    /// out-of-turn message, which is rare. Refusals are answered inside
    /// `await_seat` and never surface here.
    IdleActionApplied,
    /// The *other* seat asked for its last move back. Handled by the
    /// pump, not inside `await_seat`, because taking it back changes
    /// whose decision is awaited — and a refusal is answered the same
    /// way, since the pump holds what the offer was.
    IdleTakeBack,
    /// The round clock ran out while a seat was awaited.
    TimeCalled,
}

impl MatchSession {
    pub fn new(state: GameState, registry: CardRegistry, corp: PlayerSlot, runner: PlayerSlot) -> Self {
        let (corp_seat, corp_channel) = corp.split();
        let (runner_seat, runner_channel) = runner.split();
        let (reattach_tx, reattach_rx) = mpsc::unbounded_channel();
        MatchSession {
            // Every channel seat's last moves are kept, so a person at a
            // host can take one back as they can in a local game: the
            // free kind always, the undo past it where `with_undo` says.
            session: Session::new(state, registry, corp_seat, runner_seat).with_undo(UNDO_DEPTH),
            corp: corp_channel,
            runner: runner_channel,
            reattach_tx,
            reattach_rx,
            spectators: Vec::new(),
            reconnect_grace: DEFAULT_RECONNECT_GRACE,
            max_spectators: Some(DEFAULT_MAX_SPECTATORS),
            turn_timeout: None,
            outcome: None,
            decision_deadline: None,
            grace_deadline: None,
            undo: false,
            back: [None, None],
            round_end: None,
            time_called_in: None,
        }
    }

    /// Whether a seat may take back a move past the free line — see the
    /// field. Off by default: a host that says nothing rates nothing
    /// wrongly, and the free take-back is fair whatever the lobby says.
    pub fn with_undo(mut self, undo: bool) -> Self {
        self.undo = undo;
        self
    }

    /// Overrides `DEFAULT_MAX_SPECTATORS`; `None` takes every watcher.
    pub fn with_max_spectators(mut self, cap: Option<usize>) -> Self {
        self.max_spectators = cap;
        self
    }

    /// See `TurnTimeout`. `None` (the default) runs without a clock.
    pub fn with_turn_timeout(mut self, timeout: TurnTimeout) -> Self {
        self.turn_timeout = timeout;
        self
    }

    /// The round clock: when it runs out, time is called
    /// (`ServerMessage::TimeCalled`), the turn in progress is finished,
    /// the other side takes one more, and the game ends on agenda points
    /// — a tie when they are even (Organized Play Policies 1.1.5.3).
    /// `None` (the default) is a game with no round.
    pub fn with_round_end(mut self, round_end: Option<Instant>) -> Self {
        self.round_end = round_end;
        self
    }

    /// Overrides `DEFAULT_RECONNECT_GRACE`. Zero means a dropped seat
    /// forfeits the moment its action is needed.
    pub fn with_reconnect_grace(mut self, grace: Duration) -> Self {
        self.reconnect_grace = grace;
        self
    }

    /// A handle for reattaching seats while `run` is in progress. Take it
    /// before calling `run`, which consumes the session.
    pub fn reattach_handle(&self) -> ReattachHandle {
        ReattachHandle(self.reattach_tx.clone())
    }

    /// Runs the match to completion (or until a needed seat stays
    /// disconnected past the grace period / the step budget is exhausted)
    /// and returns the final `GameState` — callers check
    /// `matches!(final.phase, GamePhase::GameOver(_))` to tell a real
    /// conclusion from an early exit.
    pub async fn run(self) -> GameState {
        self.run_with_outcome().await.state
    }

    /// `run`, plus the verdict the seats were sent and the match's whole
    /// history. The verdict is `None` only for a stall, where nobody won:
    /// the final state alone cannot say who won a match ended by
    /// surrender, disconnect or clock — the engine never reached
    /// `GameOver` — and those are exactly the results a rating must still
    /// count. The history is the record the host keeps (Phase 4 §5 stage
    /// a); it used to be dropped here.
    pub async fn run_with_outcome(mut self) -> Finished {
        // Without this, a channel-backed side would have nothing to act on
        // for its very first decision: every subsequent `StateUpdate` is
        // only sent *after* an action is applied, but nothing has been
        // applied yet — the loop below would immediately block on that
        // side's `rx.recv().await` while the client blocks waiting for a
        // view to submit an action against. Deadlock without this.
        self.broadcast_state_updates();

        loop {
            match self.session.step() {
                // A bot seat resolved itself; tell the channel sides what
                // happened. Broadcasting on `Applied` rather than on the
                // next `Awaiting` is deliberate: a window or a decision can
                // hand several consecutive actions to one side, and the
                // *other* side's board must not freeze meanwhile.
                SessionStep::Applied { .. } => {
                    self.decision_deadline = None;
                    self.broadcast_applied();
                    if self.past_the_last_turn() {
                        self.end_on_time();
                        break;
                    }
                }
                SessionStep::Awaiting { side, .. } => {
                    let message = match self.await_seat(side).await {
                        SeatEvent::Message(message) => message,
                        SeatEvent::Forfeited => {
                            // Not a rules outcome — the engine never
                            // reaches `GameOver` here, so only this pump
                            // can report it. The seat that vanished gets
                            // the message too, uselessly; its `send` is
                            // already a no-op.
                            self.send_game_ended(Some(side.other()), GameEndReason::Disconnected);
                            break;
                        }
                        SeatEvent::TimedOut => {
                            self.send_game_ended(Some(side.other()), GameEndReason::TimedOut);
                            break;
                        }
                        SeatEvent::Surrendered { by } => {
                            self.send_game_ended(Some(by.other()), GameEndReason::Surrender);
                            break;
                        }
                        SeatEvent::TimeCalled => {
                            self.call_time();
                            continue;
                        }
                        // The board changed under the awaited decision, so
                        // re-step: the same seat is asked again, from a
                        // fresh view, on a fresh clock.
                        SeatEvent::IdleActionApplied => {
                            self.decision_deadline = None;
                            self.broadcast_applied();
                            if self.past_the_last_turn() {
                                self.end_on_time();
                                break;
                            }
                            continue;
                        }
                        SeatEvent::IdleTakeBack => {
                            self.take_back(side.other());
                            continue;
                        }
                    };
                    match message {
                        ClientMessage::SubmitAction(action) => match self.session.submit(action) {
                            Ok(()) => {
                                self.decision_deadline = None;
                                self.broadcast_applied();
                                if self.past_the_last_turn() {
                                    self.end_on_time();
                                    break;
                                }
                            }
                            // A bot slot only ever picks from
                            // `view.legal_actions`, so this is only
                            // reachable for a misbehaving channel client.
                            // The session leaves the state untouched and
                            // this same side still awaiting, so the next
                            // `step` re-offers the decision.
                            // `Display`, not `Debug`: `RulesError` carries
                            // 97 authored `#[error(...)]` messages written
                            // for a player to read, and this is one of the
                            // two places a player ever sees a rejection.
                            // `{error:?}` shipped the struct literal instead
                            // ("NotEnoughCredits { side: Runner, available:
                            // 2, requested: 5 }") and made every one of
                            // them unreachable.
                            Err(error) => {
                                self.send_to(side, ServerMessage::ActionRejected { reason: error.to_string() });
                            }
                        },
                        ClientMessage::Surrender => {
                            self.send_game_ended(Some(side.other()), GameEndReason::Surrender);
                            break;
                        }
                        ClientMessage::TakeBack => self.take_back(side),
                        // Handshake messages belong to the transport; one
                        // that reaches the session is a client repeating
                        // itself and is ignored.
                        // So is a lobby message: an attached connection
                        // keeps those for itself while it plays.
                        ClientMessage::Resume { .. }
                        | ClientMessage::ListMatches
                        | ClientMessage::Spectate { .. }
                        | ClientMessage::Attach { .. }
                        | ClientMessage::Identify { .. }
                        | ClientMessage::Prove { .. }
                        | ClientMessage::SeatSigned { .. }
                        | ClientMessage::MyProfile
                        | ClientMessage::SetProfile { .. }
                        | ClientMessage::Ladder { .. }
                        | ClientMessage::ListLobbies
                        | ClientMessage::CreateLobby { .. }
                        | ClientMessage::JoinLobby { .. }
                        | ClientMessage::LeaveLobby
                        | ClientMessage::Seek { .. }
                        | ClientMessage::CancelSeek
                        | ClientMessage::CreateTournament { .. }
                        | ClientMessage::ListTournaments
                        | ClientMessage::Register { .. }
                        | ClientMessage::Unregister { .. }
                        | ClientMessage::OfferDraw { .. }
                        | ClientMessage::BeginRound { .. }
                        | ClientMessage::BeginCut { .. }
                        | ClientMessage::PickSide { .. }
                        | ClientMessage::ReadLists { .. }
                        | ClientMessage::FinishTournament { .. }
                        | ClientMessage::Sit { .. }
                        | ClientMessage::RecordResult { .. }
                        | ClientMessage::ListEvents
                        | ClientMessage::HoldEvent { .. }
                        | ClientMessage::CloseEvent { .. }
                        | ClientMessage::EnterEvent { .. }
                        | ClientMessage::QuitEvent { .. }
                        | ClientMessage::CancelTournament { .. }
                        | ClientMessage::Admin(_) => continue,
                    }
                }
                SessionStep::Ended { winner, reason } => {
                    self.send_game_ended(Some(winner), reason);
                    break;
                }
                SessionStep::Stalled(_) => break,
            }
        }
        let outcome = self.outcome;
        let (state, history) = self.session.into_parts();
        Finished { state, history, outcome }
    }

    /// The awaiting seat's next message, servicing reattachments for
    /// *either* seat meanwhile — the non-acting side's client can come
    /// back at any time, and must get its view then, not when its turn
    /// comes round — and reading the *idle* seat too, for a surrender or
    /// an out-of-turn action (see `SeatEvent`). The grace clock starts
    /// when this seat is observed detached (on entry, or when its `rx`
    /// closes under us) and is reset by a reattach, so a client that
    /// keeps dropping and returning keeps the match alive — it is, after
    /// all, present.
    async fn await_seat(&mut self, side: Side) -> SeatEvent {
        if self.decision_deadline.is_none()
            && let Some(timeout) = self.turn_timeout
        {
            self.decision_deadline = Some(Instant::now() + timeout);
            self.broadcast(ServerMessage::DecisionClock { side, remaining: timeout });
        }
        let decision_deadline = self.decision_deadline;
        // A clock left over from waiting on the *other* seat does not
        // carry across: the seat it was for is no longer needed.
        if matches!(self.grace_deadline, Some((waiting_on, _)) if waiting_on != side) {
            self.grace_deadline = None;
        }
        loop {
            let MatchSession { session, corp, runner, reattach_rx, reconnect_grace, spectators, max_spectators, grace_deadline, undo, back, round_end, time_called_in, .. } = self;
            // The round clock fires once; after that the turns decide.
            let round_end = round_end.filter(|_| time_called_in.is_none());
            let (seat, idle) = match side {
                Side::Corp => (corp.as_mut(), runner.as_mut()),
                Side::Runner => (runner.as_mut(), corp.as_mut()),
            };
            // `Awaiting` only ever names a `Seat::External`, and every
            // External seat here came from a `PlayerSlot::Channel`.
            let seat = seat.expect("a bot seat never yields Awaiting");
            if seat.detached && grace_deadline.is_none() {
                *grace_deadline = Some((side, Instant::now() + *reconnect_grace));
            }
            let deadline = grace_deadline.map(|(_, at)| at);

            tokio::select! {
                // Reattachments first: a queued one must beat a deadline
                // that expired while the pump was busy elsewhere.
                biased;
                control = reattach_rx.recv() => match control.expect("the session holds a sender") {
                    SeatControl::Reattach { side: reattached, tx, rx } => {
                        let slot = match reattached {
                            Side::Corp => corp.as_mut(),
                            Side::Runner => runner.as_mut(),
                        };
                        // A bot seat has no channel to replace; the halves
                        // drop here and the presenting client's socket closes.
                        if let Some(slot) = slot {
                            *slot = ChannelSeat { tx, rx, detached: false };
                            let view = build_client_view(session.state(), session.registry(), reattached);
                            slot.send(ServerMessage::StateUpdate(Box::new(view)));
                            if let Some(decision_deadline) = decision_deadline {
                                let remaining = decision_deadline.saturating_duration_since(Instant::now());
                                slot.send(ServerMessage::DecisionClock { side, remaining });
                            }
                            // A fresh client holds no offer, so it is told
                            // the standing one when there is one.
                            let offer = Self::offer_for(session, *undo, reattached);
                            back[reattached as usize] = offer;
                            if offer.is_some() {
                                slot.send(ServerMessage::Back { rewind: offer });
                            }
                            if reattached == side {
                                *grace_deadline = None;
                            }
                        }
                    }
                    SeatControl::AddSpectator { tx, match_id } => {
                        // Sinks that have gone are pruned at the next
                        // send; counted here too, so a crowd that left
                        // does not keep the next watcher out.
                        spectators.retain(|tx| !tx.is_closed());
                        if max_spectators.is_some_and(|cap| spectators.len() >= cap) {
                            let _ = tx.send(ServerMessage::ConnectRejected { reason: "the match has as many watchers as it takes".into() });
                            continue;
                        }
                        let _ = tx.send(ServerMessage::Spectating { match_id });
                        let view = build_client_view(session.state(), session.registry(), Viewer::Spectator);
                        let _ = tx.send(ServerMessage::StateUpdate(Box::new(view)));
                        if let Some(decision_deadline) = decision_deadline {
                            let remaining = decision_deadline.saturating_duration_since(Instant::now());
                            let _ = tx.send(ServerMessage::DecisionClock { side, remaining });
                        }
                        spectators.push(tx);
                    }
                },
                message = Self::recv_attached(seat) => match message {
                    Some(message) => return SeatEvent::Message(message),
                    None => {
                        seat.detached = true;
                        *grace_deadline = Some((side, Instant::now() + *reconnect_grace));
                    }
                },
                message = Self::recv_idle(idle) => match message {
                    Some(ClientMessage::Surrender) => return SeatEvent::Surrendered { by: side.other() },
                    Some(ClientMessage::TakeBack) => return SeatEvent::IdleTakeBack,
                    Some(ClientMessage::SubmitAction(action)) => {
                        let offered = legal_actions_for(session.state(), session.registry(), side.other()).contains(&action);
                        let applied = offered && session.submit(action).is_ok();
                        if applied {
                            return SeatEvent::IdleActionApplied;
                        }
                        let idle = match side.other() {
                            Side::Corp => corp.as_mut(),
                            Side::Runner => runner.as_mut(),
                        };
                        if let Some(idle) = idle {
                            idle.send(ServerMessage::ActionRejected { reason: "not one of your legal actions right now".into() });
                        }
                    }
                    // Its socket closed: park it, with no clock — it is
                    // not needed, and the clock starts when it is.
                    None => {
                        let idle = match side.other() {
                            Side::Corp => corp.as_mut(),
                            Side::Runner => runner.as_mut(),
                        };
                        if let Some(idle) = idle {
                            idle.detached = true;
                        }
                    }
                    Some(_) => {}
                },
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    return SeatEvent::Forfeited;
                }
                // Both clocks can run at once for a detached seat;
                // whichever fires first names the reason.
                _ = tokio::time::sleep_until(decision_deadline.unwrap_or_else(Instant::now)), if decision_deadline.is_some() => {
                    return SeatEvent::TimedOut;
                }
                _ = tokio::time::sleep_until(round_end.unwrap_or_else(Instant::now)), if round_end.is_some() => {
                    return SeatEvent::TimeCalled;
                }
            }
        }
    }

    /// `rx.recv()` for an attached seat; never resolves for a detached one,
    /// so `await_seat`'s select waits on the reattach channel and the
    /// deadline alone.
    async fn recv_attached(seat: &mut ChannelSeat) -> Option<ClientMessage> {
        if seat.detached {
            std::future::pending().await
        } else {
            seat.rx.recv().await
        }
    }

    /// `recv_attached` for the seat that is *not* awaited: a bot seat has
    /// no channel and never resolves either.
    async fn recv_idle(seat: Option<&mut ChannelSeat>) -> Option<ClientMessage> {
        match seat {
            Some(seat) => Self::recv_attached(seat).await,
            None => std::future::pending().await,
        }
    }

    /// Everything a channel seat needs after an action resolves: the new
    /// board, then the log line describing how it got there — each seat's
    /// own copy of both. The log used to be one `broadcast` of the raw
    /// `HistoryEntry`, which handed the Runner the Corp's facedown install
    /// by name; it is masked here, right after the action, because
    /// `last_entry_for` reads concealment off the state this action left.
    fn broadcast_applied(&mut self) {
        self.broadcast_state_updates();
        for side in [Side::Corp, Side::Runner] {
            if let Some(entry) = self.session.last_entry_for(side) {
                self.send_to(side, ServerMessage::ActionLog(Box::new(entry)));
            }
        }
        if !self.spectators.is_empty()
            && let Some(entry) = self.session.last_entry_for(Viewer::Spectator)
        {
            self.send_to_spectators(ServerMessage::ActionLog(Box::new(entry)));
        }
        self.send_offers();
    }

    /// What `side`'s `TakeBack` would do now: its own last move, free or
    /// an undo — and an undo only where `undo` allows one.
    fn offer_for(session: &Session, undo: bool, side: Side) -> Option<Rewind> {
        session.can_rewind_by(side).filter(|kind| *kind == Rewind::Free || undo)
    }

    /// Each channel seat's `Back`, sent only when the offer changed since
    /// the last one — after every applied action and every take-back.
    fn send_offers(&mut self) {
        for side in [Side::Corp, Side::Runner] {
            let offer = Self::offer_for(&self.session, self.undo, side);
            if offer != self.back[side as usize] {
                self.back[side as usize] = offer;
                self.send_to(side, ServerMessage::Back { rewind: offer });
            }
        }
    }

    /// `side` asked for its last move back. Taken where the offer stands —
    /// the state goes back to the one the move was made from, every
    /// viewer gets that state and then the `TakenBack` that says how many
    /// log entries went with it — and refused to `side` alone otherwise,
    /// with the reason: nothing to take back, or an undo in a game whose
    /// lobby rates it.
    fn take_back(&mut self, side: Side) {
        match Self::offer_for(&self.session, self.undo, side) {
            Some(_) => {
                let rewound = self.session.rewind_by(side).expect("the offer was read off the same session");
                // The decision that was awaited is gone with the move; the
                // one re-offered gets a clock of its own, as after an action.
                self.decision_deadline = None;
                self.broadcast_state_updates();
                self.broadcast(ServerMessage::TakenBack { by: side, removed: rewound.removed, kind: rewound.kind });
                self.send_offers();
            }
            None => {
                let reason = match self.session.can_rewind_by(side) {
                    Some(Rewind::Undo) => "that move showed you something, and this lobby rates its games: it cannot be taken back without your opponent's consent, which nothing here asks for yet",
                    _ => "there is no move of yours to take back",
                };
                self.send_to(side, ServerMessage::ActionRejected { reason: reason.to_string() });
            }
        }
    }

    /// One message to every spectator, pruning the ones that have gone.
    /// Cloned per sink like `broadcast` — a spectator is rare enough that
    /// sharing one `Arc` would buy nothing measurable.
    fn send_to_spectators(&mut self, message: ServerMessage) {
        self.spectators.retain(|tx| tx.send(message.clone()).is_ok());
    }

    fn send_to(&mut self, side: Side, message: ServerMessage) {
        let seat = match side {
            Side::Corp => self.corp.as_mut(),
            Side::Runner => self.runner.as_mut(),
        };
        if let Some(seat) = seat {
            seat.send(message);
        }
    }

    /// Both seats and every spectator: `GameEnded` and `DecisionClock`
    /// carry nothing a spectator may not see.
    fn broadcast(&mut self, message: ServerMessage) {
        for side in [Side::Corp, Side::Runner] {
            self.send_to(side, message.clone());
        }
        self.send_to_spectators(message);
    }

    fn broadcast_state_updates(&mut self) {
        for side in [Side::Corp, Side::Runner] {
            let view = build_client_view(self.session.state(), self.session.registry(), side);
            self.send_to(side, ServerMessage::StateUpdate(Box::new(view)));
        }
        if !self.spectators.is_empty() {
            let view = build_client_view(self.session.state(), self.session.registry(), Viewer::Spectator);
            self.send_to_spectators(ServerMessage::StateUpdate(Box::new(view)));
        }
    }

    fn send_game_ended(&mut self, winner: Option<Side>, reason: GameEndReason) {
        self.outcome = Some((winner, reason));
        self.broadcast(ServerMessage::GameEnded { winner, reason });
    }

    /// Time is called (1.1.5.3): noted by the turn it fell in, and told
    /// to both seats and the stands.
    fn call_time(&mut self) {
        let turn = self.session.state().turn;
        self.time_called_in = Some(turn);
        self.broadcast(ServerMessage::TimeCalled { turn });
    }

    /// Whether the turn time was called in and the other side's one more
    /// are both over: the counter moves at each turn's start, so two
    /// past the called one is the start of the turn that is not played.
    fn past_the_last_turn(&self) -> bool {
        self.time_called_in.is_some_and(|called| self.session.state().turn >= called + 2)
    }

    /// The end-of-round rule's verdict: more agenda points wins, even is
    /// a tie (1.1.5.3) — the one end with no winner.
    fn end_on_time(&mut self) {
        let state = self.session.state();
        let (corp, runner) = (state.corp.resources.agenda_points.0, state.runner.resources.agenda_points.0);
        let winner = match corp.cmp(&runner) {
            std::cmp::Ordering::Greater => Some(Side::Corp),
            std::cmp::Ordering::Less => Some(Side::Runner),
            std::cmp::Ordering::Equal => None,
        };
        self.send_game_ended(winner, GameEndReason::TimeCalled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netrunner_bots::RandomAgent;
    use netrunner_core::rules::{Clicks, ConcealedAction, GameEvent, GamePhase, GameState as CoreGameState, PlayerAction, PublicAction};

    use crate::fixtures;

    fn bot_vs_bot() -> MatchSession {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 1).expect("legal decks set up cleanly");
        MatchSession::new(
            state,
            registry,
            PlayerSlot::Bot(Box::new(RandomAgent::new(1))),
            PlayerSlot::Bot(Box::new(RandomAgent::new(2))),
        )
    }

    #[tokio::test]
    async fn bot_vs_bot_reaches_game_over_within_the_step_budget() {
        let session = bot_vs_bot();
        let final_state = session.run().await;
        assert!(matches!(final_state.phase, GamePhase::GameOver(_)), "expected GameOver within the step budget");
    }

    #[tokio::test]
    async fn channel_side_receives_an_initial_view_before_submitting_anything() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 7).expect("legal decks set up cleanly");

        let (corp_tx, mut corp_rx) = mpsc::unbounded_channel();
        let (_corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let corp_slot = PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx };
        let runner_slot = PlayerSlot::Bot(Box::new(RandomAgent::new(8)));

        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let handle = tokio::spawn(session.run());

        let first = corp_rx.recv().await.expect("initial StateUpdate sent without waiting for a submitted action first");
        match first {
            ServerMessage::StateUpdate(view) => assert!(!view.legal_actions.is_empty()),
            other => panic!("expected an initial StateUpdate, got {other:?}"),
        }

        handle.abort();
    }

    #[tokio::test]
    async fn channel_side_rejects_a_bad_action_and_keeps_running() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 3).expect("legal decks set up cleanly");

        let (corp_tx, mut corp_rx) = mpsc::unbounded_channel();
        let (corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let corp_slot = PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx };
        let runner_slot = PlayerSlot::Bot(Box::new(RandomAgent::new(4)));

        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let handle = tokio::spawn(session.run());

        let initial = corp_rx.recv().await.unwrap();
        assert!(matches!(initial, ServerMessage::StateUpdate(_)));

        // Corp's Mulligan decision is a bad action (illegal in Mulligan
        // phase) — should get rejected, not panic or hang the session.
        corp_client_tx.send(ClientMessage::SubmitAction(PlayerAction::EndTurn)).unwrap();
        let rejection = corp_rx.recv().await.unwrap();
        let ServerMessage::ActionRejected { reason } = rejection else {
            panic!("expected a rejection, got {rejection:?}");
        };
        // The reason a player reads is `RulesError`'s authored `Display`
        // message, never its `Debug` struct literal. This used to be
        // `format!("{error:?}")` on both this path and the TUI's, which
        // made all 97 `#[error(...)]` strings in `rules::error`
        // unreachable by any user. Compared against the engine's own error
        // for the same action rather than a hardcoded sentence, so the
        // assertion follows `error.rs` if the wording is ever improved.
        let (fresh, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &fixtures::sample_registry(), 3).unwrap();
        let expected = netrunner_core::rules::apply_action(&fresh, &fixtures::sample_registry(), PlayerAction::EndTurn)
            .expect_err("EndTurn is illegal during the Mulligan phase");
        assert_eq!(reason, expected.to_string());
        assert!(!reason.contains('{'), "a Debug struct literal leaked into a player-facing reason: {reason}");

        // A legal follow-up still gets accepted and the session keeps going.
        corp_client_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        let accepted = corp_rx.recv().await.unwrap();
        assert!(matches!(accepted, ServerMessage::StateUpdate(_)));

        drop(corp_client_tx);
        handle.abort();
    }

    /// The network path's game log — the thing `MatchSession` could not
    /// offer at all while `MatchHistory` lived in `netrunner_single_player`
    /// and each action's events were dropped after classifying the ending.
    #[tokio::test]
    async fn channel_side_receives_a_log_entry_for_every_resolved_action() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 3).expect("legal decks set up cleanly");

        let (corp_tx, mut corp_rx) = mpsc::unbounded_channel();
        let (corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let corp_slot = PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx };
        let runner_slot = PlayerSlot::Bot(Box::new(RandomAgent::new(4)));

        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let handle = tokio::spawn(session.run());

        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        corp_client_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();

        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        match corp_rx.recv().await.unwrap() {
            ServerMessage::ActionLog(entry) => {
                assert_eq!(entry.side, Side::Corp);
                assert_eq!(entry.action, PublicAction::Visible(PlayerAction::KeepHand), "a seat sees its own action whole");
                assert_eq!(entry.turn_number, 0, "mulligan actions are turn 0");
            }
            other => panic!("expected an ActionLog after the StateUpdate, got {other:?}"),
        }

        drop(corp_client_tx);
        handle.abort();
    }

    /// The log is masked per seat at the engine boundary, like the view.
    /// Before this the same `HistoryEntry` went to both seats, so the
    /// Runner's log read "Install Palisade into Remote(0)" for a card its
    /// own `StateUpdate` had just rendered as `card: None`.
    /// The spectator's copy of a Corp install is the Runner's copy: the
    /// install's shape, no card, no `CardInstalled` — the intersection
    /// again, at the log.
    #[tokio::test]
    async fn a_spectators_log_entry_conceals_both_sides() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (mut state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 5).expect("legal decks set up cleanly");
        state.phase = GamePhase::Action(Side::Corp);
        state.corp.resources.clicks = Clicks(3);

        let (corp_tx, mut corp_rx) = mpsc::unbounded_channel();
        let (corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let (runner_tx, mut runner_rx) = mpsc::unbounded_channel();
        let (_runner_client_tx, runner_client_rx) = mpsc::unbounded_channel();
        let session = MatchSession::new(
            state,
            registry,
            PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx },
            PlayerSlot::Channel { tx: runner_tx, rx: runner_client_rx },
        );
        let reattach = session.reattach_handle();
        let handle = tokio::spawn(session.run());

        let install = match corp_rx.recv().await.unwrap() {
            ServerMessage::StateUpdate(view) => view
                .legal_actions
                .iter()
                .find(|action| matches!(action, PlayerAction::InstallCard { .. }))
                .cloned()
                .expect("a Corp with three clicks and an opening hand can install something"),
            other => panic!("expected the initial StateUpdate, got {other:?}"),
        };
        assert!(matches!(runner_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        let (spectator_tx, mut spectator_rx) = mpsc::unbounded_channel();
        reattach.add_spectator(spectator_tx, uuid::Uuid::new_v4()).unwrap();
        assert!(matches!(spectator_rx.recv().await.unwrap(), ServerMessage::Spectating { .. }));
        assert!(matches!(spectator_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));

        corp_client_tx.send(ClientMessage::SubmitAction(install.clone())).unwrap();
        assert!(matches!(runner_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        let runner_entry = match runner_rx.recv().await.unwrap() {
            ServerMessage::ActionLog(entry) => entry,
            other => panic!("expected the Runner's ActionLog, got {other:?}"),
        };
        assert!(matches!(spectator_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        match spectator_rx.recv().await.unwrap() {
            ServerMessage::ActionLog(entry) => {
                assert!(matches!(entry.action, PublicAction::Concealed(ConcealedAction::InstallCard { .. })));
                // The install event survives with its handle and loses only
                // its identity, so the log can say *which* install landed.
                assert!(entry.events.iter().any(|event| matches!(
                    event,
                    GameEvent::CardInstalled { card: None, .. }
                )));
                assert!(!entry.events.iter().any(|event| matches!(
                    event,
                    GameEvent::CardInstalled { card: Some(_), .. }
                )));
                assert_eq!(*entry, *runner_entry, "for a Corp install, the spectator's copy is the Runner's copy");
            }
            other => panic!("expected the spectator's ActionLog, got {other:?}"),
        }
        handle.abort();
    }

    #[tokio::test]
    async fn the_action_log_never_names_the_other_sides_hidden_cards() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (mut state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 5).expect("legal decks set up cleanly");
        state.phase = GamePhase::Action(Side::Corp);
        state.corp.resources.clicks = Clicks(3);

        let (corp_tx, mut corp_rx) = mpsc::unbounded_channel();
        let (corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let (runner_tx, mut runner_rx) = mpsc::unbounded_channel();
        let (_runner_client_tx, runner_client_rx) = mpsc::unbounded_channel();
        let session = MatchSession::new(
            state,
            registry,
            PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx },
            PlayerSlot::Channel { tx: runner_tx, rx: runner_client_rx },
        );
        let handle = tokio::spawn(session.run());

        let install = match corp_rx.recv().await.unwrap() {
            ServerMessage::StateUpdate(view) => view
                .legal_actions
                .iter()
                .find(|action| matches!(action, PlayerAction::InstallCard { .. }))
                .cloned()
                .expect("a Corp with three clicks and an opening hand can install something"),
            other => panic!("expected the initial StateUpdate, got {other:?}"),
        };
        assert!(matches!(runner_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        corp_client_tx.send(ClientMessage::SubmitAction(install.clone())).unwrap();

        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        match corp_rx.recv().await.unwrap() {
            ServerMessage::ActionLog(entry) => assert_eq!(entry.action, PublicAction::Visible(install.clone())),
            other => panic!("expected the Corp's ActionLog, got {other:?}"),
        }

        assert!(matches!(runner_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        match runner_rx.recv().await.unwrap() {
            ServerMessage::ActionLog(entry) => {
                assert!(
                    matches!(entry.action, PublicAction::Concealed(ConcealedAction::InstallCard { .. })),
                    "the Runner's copy names the install's shape, not its card: {:?}",
                    entry.action
                );
                // Present and struck, not absent: the handle is public.
                assert!(entry.events.iter().any(|event| matches!(
                    event,
                    GameEvent::CardInstalled { card: None, .. }
                )));
                let PlayerAction::InstallCard { card_id, .. } = &install else { unreachable!() };
                let rendered = format!("{entry:?}");
                assert!(!rendered.contains(&format!("\"{}\"", card_id.0)), "{rendered}");
            }
            other => panic!("expected the Runner's ActionLog, got {other:?}"),
        }

        drop(corp_client_tx);
        handle.abort();
    }

    #[tokio::test]
    async fn state_updates_never_leak_the_other_sides_hidden_cards() {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (mut state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 5).expect("legal decks set up cleanly");
        state.phase = GamePhase::Action(Side::Corp);

        let corp_view = build_client_view(&state, &registry, Side::Corp);
        let runner_view = build_client_view(&state, &registry, Side::Runner);

        assert!(runner_view.corp.hq_cards.is_none());
        assert!(corp_view.runner.grip_cards.is_none());
        assert_eq!(corp_view.corp.hq_cards, Some(state.corp.hq.clone()));
    }
}

/// The reconnection contract at the channel level, without sockets: a seat
/// survives its channel pair, gets its view back on reattach, and forfeits
/// only after the grace period runs out while the session needs it.
#[cfg(test)]
mod reattach_tests {
    use std::time::Duration;

    use super::*;
    use netrunner_bots::RandomAgent;
    use netrunner_core::rules::{GamePhase, GameState as CoreGameState, PlayerAction};

    use crate::fixtures;

    type Halves = (
        mpsc::UnboundedSender<ClientMessage>,
        mpsc::UnboundedReceiver<ServerMessage>,
        PlayerSlot,
    );

    fn channel_slot() -> Halves {
        let (server_tx, client_rx) = mpsc::unbounded_channel();
        let (client_tx, server_rx) = mpsc::unbounded_channel();
        (client_tx, client_rx, PlayerSlot::Channel { tx: server_tx, rx: server_rx })
    }

    fn state(seed: u64) -> (CoreGameState, CardRegistry) {
        let registry = fixtures::sample_registry();
        let (corp_deck, runner_deck) = fixtures::sample_decks();
        let (state, _events) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, seed).expect("legal decks set up cleanly");
        (state, registry)
    }

    async fn expect_state_update(rx: &mut mpsc::UnboundedReceiver<ServerMessage>) {
        match rx.recv().await {
            Some(ServerMessage::StateUpdate(_)) => {}
            other => panic!("expected a StateUpdate, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_detached_seat_gets_a_fresh_view_on_reattach_and_play_continues() {
        let (state, registry) = state(11);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, PlayerSlot::Bot(Box::new(RandomAgent::new(12))))
            .with_reconnect_grace(Duration::from_secs(60));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        // The socket "drops": both client halves go away.
        drop(corp_tx);
        drop(corp_rx);

        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let PlayerSlot::Channel { tx, rx } = corp_slot else { unreachable!() };
        handle.reattach(Side::Corp, tx, rx).expect("the match is still running");

        // The resync: a full snapshot, unprompted, on the new channel.
        expect_state_update(&mut corp_rx).await;
        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        assert!(matches!(corp_rx.recv().await, Some(ServerMessage::ActionLog(_))));

        run.abort();
    }

    #[tokio::test]
    async fn the_non_acting_seat_can_reattach_while_the_other_side_is_awaited() {
        let (state, registry) = state(13);
        let (_corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_reconnect_grace(Duration::from_secs(60));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        // The Corp's mulligan is awaited; the Runner drops meanwhile.
        drop(runner_tx);
        drop(runner_rx);

        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let PlayerSlot::Channel { tx, rx } = runner_slot else { unreachable!() };
        handle.reattach(Side::Runner, tx, rx).expect("the match is still running");
        // Without the Corp acting at all, the Runner has its board back.
        expect_state_update(&mut runner_rx).await;

        run.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_needed_seat_detached_past_the_grace_period_forfeits() {
        let (state, registry) = state(17);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_reconnect_grace(Duration::from_secs(30));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        drop(corp_tx);
        drop(corp_rx);

        // Paused time auto-advances to the deadline once every task is
        // idle, so this waits exactly the grace period in zero wall time.
        match runner_rx.recv().await {
            Some(ServerMessage::GameEnded { winner, reason }) => {
                assert_eq!(winner, Some(Side::Runner));
                assert_eq!(reason, GameEndReason::Disconnected);
            }
            other => panic!("expected the Runner to be awarded the game, got {other:?}"),
        }
        let final_state = run.await.unwrap();
        assert!(!matches!(final_state.phase, GamePhase::GameOver(_)), "a forfeit is not a rules outcome");
        let (tx, rx) = (mpsc::unbounded_channel().0, mpsc::unbounded_channel().1);
        assert_eq!(handle.reattach(Side::Corp, tx, rx), Err(MatchOver));
        assert!(!handle.is_live());
    }

    /// The clock is reset by a reattach, not merely paused: a client that
    /// keeps coming back is present, and a seat that reattached 29 seconds
    /// in and dropped again is not forfeited one second later.
    #[tokio::test(start_paused = true)]
    async fn a_reattach_restarts_the_grace_clock() {
        let (state, registry) = state(19);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_reconnect_grace(Duration::from_secs(30));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        drop(corp_tx);
        drop(corp_rx);
        tokio::time::sleep(Duration::from_secs(29)).await;

        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let PlayerSlot::Channel { tx, rx } = corp_slot else { unreachable!() };
        handle.reattach(Side::Corp, tx, rx).unwrap();
        expect_state_update(&mut corp_rx).await;
        drop(corp_tx);
        drop(corp_rx);
        tokio::time::sleep(Duration::from_secs(20)).await;

        // 49 seconds after the first drop, 20 after the second: alive.
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let PlayerSlot::Channel { tx, rx } = corp_slot else { unreachable!() };
        handle.reattach(Side::Corp, tx, rx).expect("the second drop's clock had 10 seconds left");
        expect_state_update(&mut corp_rx).await;
        assert!(runner_rx.try_recv().is_err(), "no GameEnded was sent");
        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;

        run.abort();
    }

    // ----- the per-decision clock (`TurnTimeout`) -----

    fn expect_clock(message: Option<ServerMessage>) -> (Side, Duration) {
        match message {
            Some(ServerMessage::DecisionClock { side, remaining }) => (side, remaining),
            other => panic!("expected a DecisionClock, got {other:?}"),
        }
    }

    fn expect_game_ended(message: Option<ServerMessage>) -> (Side, GameEndReason) {
        match message {
            Some(ServerMessage::GameEnded { winner, reason }) => (winner.expect("a winner"), reason),
            other => panic!("expected GameEnded, got {other:?}"),
        }
    }

    /// Both seats attached and both told the Corp is on the clock; the
    /// Corp says nothing, and the Runner is awarded the game.
    #[tokio::test(start_paused = true)]
    async fn a_connected_seat_that_never_moves_forfeits_at_the_turn_timeout() {
        let (state, registry) = state(23);
        let (_corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_turn_timeout(Some(Duration::from_secs(20)));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        assert_eq!(expect_clock(corp_rx.recv().await), (Side::Corp, Duration::from_secs(20)));
        assert_eq!(expect_clock(runner_rx.recv().await), (Side::Corp, Duration::from_secs(20)));

        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Runner, GameEndReason::TimedOut));
        let final_state = run.await.unwrap();
        assert!(!matches!(final_state.phase, GamePhase::GameOver(_)), "a timeout is not a rules outcome");
        assert!(!handle.is_live());
    }

    /// Dropping the socket buys no time: the seat comes back ten seconds
    /// before the clock runs out, is told exactly that, and still forfeits
    /// — by the clock, not by the (longer) reconnect grace.
    #[tokio::test(start_paused = true)]
    async fn the_turn_clock_is_not_reset_by_a_reattach() {
        let (state, registry) = state(29);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot)
            .with_reconnect_grace(Duration::from_secs(60))
            .with_turn_timeout(Some(Duration::from_secs(30)));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        expect_clock(corp_rx.recv().await);
        expect_clock(runner_rx.recv().await);

        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(corp_tx);
        drop(corp_rx);
        tokio::time::sleep(Duration::from_secs(10)).await;

        let (_corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let PlayerSlot::Channel { tx, rx } = corp_slot else { unreachable!() };
        handle.reattach(Side::Corp, tx, rx).unwrap();
        expect_state_update(&mut corp_rx).await;
        assert_eq!(expect_clock(corp_rx.recv().await), (Side::Corp, Duration::from_secs(10)), "what is left, not a fresh clock");

        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Runner, GameEndReason::TimedOut));
        run.await.unwrap();
    }

    /// The clock is per decision: an applied action ends it, and the next
    /// decision — the Runner's mulligan — starts its own.
    #[tokio::test(start_paused = true)]
    async fn a_submitted_action_starts_a_fresh_clock() {
        let (state, registry) = state(31);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_turn_timeout(Some(Duration::from_secs(30)));
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        expect_clock(corp_rx.recv().await);
        expect_clock(runner_rx.recv().await);

        tokio::time::sleep(Duration::from_secs(20)).await;
        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        assert!(matches!(corp_rx.recv().await, Some(ServerMessage::ActionLog(_))));
        expect_state_update(&mut runner_rx).await;
        assert!(matches!(runner_rx.recv().await, Some(ServerMessage::ActionLog(_))));
        assert_eq!(expect_clock(corp_rx.recv().await), (Side::Runner, Duration::from_secs(30)));
        assert_eq!(expect_clock(runner_rx.recv().await), (Side::Runner, Duration::from_secs(30)));

        // 40 seconds after the Corp's clock started, 20 into the Runner's.
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(runner_rx.try_recv().is_err(), "no GameEnded: the Runner has ten seconds left");
        assert!(corp_rx.try_recv().is_err());

        run.abort();
    }

    /// The design decision on `TurnTimeout`, pinned: an illegal submission
    /// is answered with `ActionRejected` and nothing else — no new clock,
    /// and the old one still fires on time.
    #[tokio::test(start_paused = true)]
    async fn a_rejected_action_does_not_restart_the_clock() {
        let started = Instant::now();
        let (state, registry) = state(37);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_turn_timeout(Some(Duration::from_secs(30)));
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        expect_clock(corp_rx.recv().await);
        expect_clock(runner_rx.recv().await);

        tokio::time::sleep(Duration::from_secs(20)).await;
        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::EndTurn)).unwrap();
        assert!(matches!(corp_rx.recv().await, Some(ServerMessage::ActionRejected { .. })));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(corp_rx.try_recv().is_err(), "no second DecisionClock");

        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Runner, GameEndReason::TimedOut));
        assert!(started.elapsed() >= Duration::from_secs(30), "the original clock ran its full length");
        run.await.unwrap();
    }

    /// The end-of-round rule (Organized Play Policies 1.1.5.3): when the
    /// round clock runs out both seats are told the turn it fell in, that
    /// turn is finished, the other side takes one more, and the game ends
    /// on agenda points, which here decide or do not as the random walk
    /// fell. Two random walkers in the chairs, each playing from the view
    /// it is sent; the clock is already out when the game starts, since
    /// under a paused clock the walk would reach the rules' own end
    /// before any virtual second passed.
    #[tokio::test(start_paused = true)]
    async fn time_called_ends_the_game_after_the_turn_in_play_and_one_more() {
        let (state, registry) = state(41);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry.clone(), corp_slot, runner_slot).with_round_end(Some(Instant::now()));
        let run = tokio::spawn(session.run());
        let mut agents = [RandomAgent::new(3), RandomAgent::new(4)];
        let (mut called, mut ended) = (None, None);
        let mut told = [None, None];
        let mut applied = 0usize;
        while ended.is_none() {
            let (side, message) = tokio::select! {
                message = corp_rx.recv() => (Side::Corp, message),
                message = runner_rx.recv() => (Side::Runner, message),
            };
            let Some(message) = message else { panic!("the {side:?}'s channel closed with no GameEnded: called {called:?}, {applied} actions applied") };
            if matches!(message, ServerMessage::ActionLog(_)) {
                applied += 1;
            }
            match message {
                ServerMessage::StateUpdate(view) if !view.legal_actions.is_empty() => {
                    let action = agents[side as usize].select_action(&view, &registry);
                    let tx = if side == Side::Corp { &corp_tx } else { &runner_tx };
                    // The game may have ended behind a view still queued here.
                    let _ = tx.send(ClientMessage::SubmitAction(action));
                }
                ServerMessage::TimeCalled { turn } => {
                    told[side as usize] = Some(turn);
                    called.get_or_insert(turn);
                }
                ServerMessage::GameEnded { winner, reason } => ended = Some((winner, reason)),
                _ => {}
            }
        }
        let called = called.expect("time was called");
        assert_eq!(told, [Some(called), Some(called)], "both seats are told, once, the same turn");
        let state = run.await.unwrap();
        assert_eq!(ended.map(|(_, reason)| reason), Some(GameEndReason::TimeCalled));
        assert_eq!(state.turn, called + 2, "the turn in play, one more, and the next never played");
        let (corp, runner) = (state.corp.resources.agenda_points.0, state.runner.resources.agenda_points.0);
        let expected = match corp.cmp(&runner) {
            std::cmp::Ordering::Greater => Some(Side::Corp),
            std::cmp::Ordering::Less => Some(Side::Runner),
            std::cmp::Ordering::Equal => None,
        };
        assert_eq!(ended.map(|(winner, _)| winner), Some(expected), "agenda points decide: {corp} to {runner}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_reconnect_grace_still_wins_when_it_is_shorter() {
        let (state, registry) = state(41);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot)
            .with_reconnect_grace(Duration::from_secs(5))
            .with_turn_timeout(Some(Duration::from_secs(30)));
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        expect_clock(runner_rx.recv().await);
        drop(corp_tx);
        drop(corp_rx);

        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Runner, GameEndReason::Disconnected));
        run.await.unwrap();
    }

    // ----- the idle seat -----

    #[tokio::test]
    async fn the_idle_seat_can_surrender_without_waiting_for_its_turn() {
        let (state, registry) = state(59);
        let (_corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let run = tokio::spawn(session.run_with_outcome());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;

        // The Corp's mulligan is awaited; the Runner concedes anyway.
        runner_tx.send(ClientMessage::Surrender).unwrap();
        assert_eq!(expect_game_ended(corp_rx.recv().await), (Side::Corp, GameEndReason::Surrender));
        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Corp, GameEndReason::Surrender));
        let Finished { outcome, .. } = run.await.unwrap();
        assert_eq!(outcome, Some((Some(Side::Corp), GameEndReason::Surrender)));
    }

    /// An out-of-turn action the engine refuses is answered at once and
    /// never applied later — before this, it queued until the seat's turn
    /// and was then applied if it happened to be legal.
    #[tokio::test]
    async fn an_out_of_turn_action_is_refused_at_once_and_not_replayed_later() {
        let (state, registry) = state(61);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let run = tokio::spawn(session.run());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;

        runner_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        assert!(matches!(runner_rx.recv().await, Some(ServerMessage::ActionRejected { .. })));

        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        let view = match runner_rx.recv().await {
            Some(ServerMessage::StateUpdate(view)) => *view,
            other => panic!("expected the Runner's StateUpdate, got {other:?}"),
        };
        assert!(matches!(view.phase, GamePhase::Mulligan(Side::Runner)), "the Runner's mulligan is still to be answered");
        assert!(view.legal_actions.contains(&PlayerAction::KeepHand));

        run.abort();
    }

    /// The grace clock lives on the session: the opponent acting out of
    /// turn (refused here, but the same holds for an applied action) does
    /// not restart it.
    #[tokio::test(start_paused = true)]
    async fn the_opponents_activity_does_not_restart_a_detached_seats_grace_clock() {
        let (state, registry) = state(67);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_reconnect_grace(Duration::from_secs(30));
        let run = tokio::spawn(session.run());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        drop(corp_tx);
        drop(corp_rx);

        tokio::time::sleep(Duration::from_secs(20)).await;
        runner_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        assert!(matches!(runner_rx.recv().await, Some(ServerMessage::ActionRejected { .. })));
        let started = Instant::now();
        assert_eq!(expect_game_ended(runner_rx.recv().await), (Side::Runner, GameEndReason::Disconnected));
        assert!(started.elapsed() <= Duration::from_secs(10), "forfeited at 30 s, not 50");
        run.await.unwrap();
    }

    // ----- spectators -----

    fn spectator_sink() -> (mpsc::UnboundedSender<ServerMessage>, mpsc::UnboundedReceiver<ServerMessage>) {
        mpsc::unbounded_channel()
    }

    #[tokio::test]
    async fn a_spectator_gets_the_current_view_on_join_and_every_update_after() {
        let (state, registry) = state(47);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;

        let (tx, mut spectator_rx) = spectator_sink();
        let match_id = uuid::Uuid::new_v4();
        handle.add_spectator(tx, match_id).expect("the match is running");
        assert!(matches!(spectator_rx.recv().await, Some(ServerMessage::Spectating { match_id: seen }) if seen == match_id), "the session says Spectating first");
        let view = match spectator_rx.recv().await {
            Some(ServerMessage::StateUpdate(view)) => *view,
            other => panic!("expected the spectator's first StateUpdate, got {other:?}"),
        };
        assert_eq!(view.viewer, Viewer::Spectator);
        assert_eq!(view.corp.hq_cards, None);
        assert_eq!(view.runner.grip_cards, None);
        assert!(view.legal_actions.is_empty());

        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut spectator_rx).await;
        assert!(matches!(spectator_rx.recv().await, Some(ServerMessage::ActionLog(_))));

        run.abort();
    }

    /// At the cap a watcher is refused with `ConnectRejected` and nothing
    /// before it, the watchers already in keep their stream, and a watcher
    /// who left makes room for the next.
    #[tokio::test]
    async fn a_match_takes_only_so_many_spectators_and_a_seat_freed_is_taken_again() {
        let (state, registry) = state(59);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot).with_max_spectators(Some(1));
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;

        let (first_tx, mut first) = spectator_sink();
        handle.add_spectator(first_tx, uuid::Uuid::new_v4()).unwrap();
        assert!(matches!(first.recv().await, Some(ServerMessage::Spectating { .. })));
        expect_state_update(&mut first).await;

        let (second_tx, mut second) = spectator_sink();
        handle.add_spectator(second_tx, uuid::Uuid::new_v4()).unwrap();
        assert!(matches!(second.recv().await, Some(ServerMessage::ConnectRejected { reason }) if reason.contains("watchers")), "the cap refuses, and says so first");
        assert!(second.recv().await.is_none(), "and sends nothing after: the session dropped the sink");

        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut first).await;

        // The first leaves; the next is taken.
        drop(first);
        let (third_tx, mut third) = spectator_sink();
        handle.add_spectator(third_tx, uuid::Uuid::new_v4()).unwrap();
        assert!(matches!(third.recv().await, Some(ServerMessage::Spectating { .. })), "a watcher who left made room");
        run.abort();
    }

    #[tokio::test]
    async fn a_spectator_that_drops_is_pruned_without_disturbing_play() {
        let (state, registry) = state(53);
        let (corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let handle = session.reattach_handle();
        let run = tokio::spawn(session.run());
        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;

        let (tx, mut spectator_rx) = spectator_sink();
        handle.add_spectator(tx, uuid::Uuid::new_v4()).unwrap();
        assert!(matches!(spectator_rx.recv().await, Some(ServerMessage::Spectating { .. })));
        expect_state_update(&mut spectator_rx).await;
        drop(spectator_rx);

        corp_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut corp_rx).await;
        assert!(matches!(corp_rx.recv().await, Some(ServerMessage::ActionLog(_))));
        expect_state_update(&mut runner_rx).await;
        assert!(matches!(runner_rx.recv().await, Some(ServerMessage::ActionLog(_))));
        runner_tx.send(ClientMessage::SubmitAction(PlayerAction::KeepHand)).unwrap();
        expect_state_update(&mut runner_rx).await;
        assert!(handle.is_live(), "the match carried on past the dropped spectator");

        run.abort();
    }

    /// Off by default, and silent when off: a clock-less match's message
    /// sequence is exactly what it was before the clock existed.
    #[tokio::test]
    async fn no_clock_message_is_sent_when_the_timeout_is_off() {
        let (state, registry) = state(43);
        let (_corp_tx, mut corp_rx, corp_slot) = channel_slot();
        let (_runner_tx, mut runner_rx, runner_slot) = channel_slot();
        let session = MatchSession::new(state, registry, corp_slot, runner_slot);
        let run = tokio::spawn(session.run());

        expect_state_update(&mut corp_rx).await;
        expect_state_update(&mut runner_rx).await;
        tokio::task::yield_now().await;
        assert!(corp_rx.try_recv().is_err());
        assert!(runner_rx.try_recv().is_err());

        run.abort();
    }

    /// The Runner's turn, four clicks, Red Team installed with Archives
    /// already run and Jailbreak in the grip — `netrunner_session`'s own
    /// take-back fixture: Red Team's click opens a server prompt on the
    /// Runner, which is the free kind of move to take back.
    fn red_team_turn() -> CoreGameState {
        use netrunner_core::dsl::CardId;
        use netrunner_core::rules::{InstallId, InstalledRunnerCard, ServerId};
        let card = |id: &str| CardId(id.to_string());
        let mut state = CoreGameState::new(1);
        state.phase = GamePhase::Action(Side::Runner);
        state.turn = 2;
        state.runner.resources.clicks.0 = 4;
        state.runner.resources.credits.0 = 5;
        state.runner.rig.push(InstalledRunnerCard { card: card("red_team"), install_id: InstallId(100), counters: 12, ..Default::default() });
        state.runner.servers_run_this_turn.push(ServerId::Archives);
        state.runner.grip = vec![card("jailbreak")];
        state.runner.stack = vec![card("sure_gamble"), card("sure_gamble"), card("sure_gamble")];
        state.corp.r_and_d = vec![card("hedge_fund"), card("hedge_fund"), card("hedge_fund")];
        state
    }

    /// Two people at a host, as channel pairs: `(session, [corp, runner])`,
    /// each seat its `(server messages in, client messages out)`.
    type Pair = (mpsc::UnboundedReceiver<ServerMessage>, mpsc::UnboundedSender<ClientMessage>);
    fn two_people(state: CoreGameState) -> (MatchSession, [Pair; 2]) {
        let registry = fixtures::sample_registry();
        let (corp_tx, corp_rx) = mpsc::unbounded_channel();
        let (corp_client_tx, corp_client_rx) = mpsc::unbounded_channel();
        let (runner_tx, runner_rx) = mpsc::unbounded_channel();
        let (runner_client_tx, runner_client_rx) = mpsc::unbounded_channel();
        let session = MatchSession::new(
            state,
            registry,
            PlayerSlot::Channel { tx: corp_tx, rx: corp_client_rx },
            PlayerSlot::Channel { tx: runner_tx, rx: runner_client_rx },
        );
        (session, [(corp_rx, corp_client_tx), (runner_rx, runner_client_tx)])
    }

    /// The next message on `rx` that `wanted` picks out, skipping the rest.
    async fn next_where<T>(rx: &mut mpsc::UnboundedReceiver<ServerMessage>, wanted: impl Fn(ServerMessage) -> Option<T>) -> T {
        loop {
            let message = rx.recv().await.expect("the session is running");
            if let Some(found) = wanted(message) {
                return found;
            }
        }
    }

    /// A move still on its own prompt goes back for free, at a host as in
    /// a local game (Phase 4 §5 stage e): the Runner is told it may, asks,
    /// and both seats get the board the move was made from and then the
    /// `TakenBack` that drops the entry — in a match whose lobby rates it,
    /// since the free kind is fair. The Corp, whose move it was not, is
    /// refused with a reason and nothing moves.
    #[tokio::test]
    async fn a_free_take_back_at_a_host_puts_both_boards_back() {
        let (session, [(mut corp_rx, corp_tx), (mut runner_rx, runner_tx)]) = two_people(red_team_turn());
        let run = tokio::spawn(session.run());
        let ServerMessage::StateUpdate(view) = runner_rx.recv().await.unwrap() else { panic!() };
        let ability = view.legal_actions.iter().find(|action| matches!(action, PlayerAction::ActivateAbility { .. })).cloned().expect("Red Team's ability is legal");
        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));

        runner_tx.send(ClientMessage::SubmitAction(ability)).unwrap();
        let offered = next_where(&mut runner_rx, |message| match message {
            ServerMessage::Back { rewind } => Some(rewind),
            _ => None,
        })
        .await;
        assert_eq!(offered, Some(Rewind::Free), "still on its own prompt, the move taught nothing");
        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::ActionLog(_)));
        assert!(corp_rx.try_recv().is_err(), "the Corp has no move of its own to be offered back");

        // Not the Corp's to take.
        corp_tx.send(ClientMessage::TakeBack).unwrap();
        let ServerMessage::ActionRejected { reason } = corp_rx.recv().await.unwrap() else { panic!("the Corp asked for a move that was not theirs") };
        assert!(reason.contains("no move of yours"), "{reason}");
        assert!(runner_rx.try_recv().is_err(), "a refusal reaches the seat that asked and nobody else");

        runner_tx.send(ClientMessage::TakeBack).unwrap();
        let ServerMessage::StateUpdate(restored) = runner_rx.recv().await.unwrap() else { panic!("the restored board comes first") };
        assert_eq!(restored.turn, 2);
        assert!(restored.pending_decision.is_none(), "the prompt the move opened is gone with it");
        let ServerMessage::TakenBack { by, removed, kind } = runner_rx.recv().await.unwrap() else { panic!("then the take-back") };
        assert_eq!((by, removed, kind), (Side::Runner, 1, Rewind::Free));
        let ServerMessage::Back { rewind } = runner_rx.recv().await.unwrap() else { panic!("the offer is gone: one move, one take-back") };
        assert_eq!(rewind, None);
        // The Corp's board goes back too, and its log with it.
        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
        assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::TakenBack { by: Side::Runner, removed: 1, kind: Rewind::Free }));
        run.abort();
    }

    /// Past the free line the move is an undo, which a rated lobby refuses
    /// — it would need the other seat's consent, which nothing asks for
    /// yet — and an unrated one takes at one press, as a game against a
    /// bot does. The offer says which: nothing in the rated match, `Undo`
    /// in the unrated one.
    #[tokio::test]
    async fn an_undo_is_offered_only_where_the_lobby_does_not_rate() {
        for undo in [false, true] {
            let registry = fixtures::sample_registry();
            let (corp_deck, runner_deck) = fixtures::sample_decks();
            let (mut state, _) = CoreGameState::setup(&corp_deck, &runner_deck, &registry, 5).unwrap();
            // Straight to the Corp's action phase: a mulligan decision is
            // not a move, and the turn's start is nobody's to take back.
            state.phase = GamePhase::Action(Side::Corp);
            state.corp.resources.clicks = netrunner_core::rules::Clicks(3);
            let (session, [(mut corp_rx, corp_tx), (mut runner_rx, _runner_tx)]) = two_people(state);
            let run = tokio::spawn(session.with_undo(undo).run());
            assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
            assert!(matches!(runner_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));

            // A click for a credit is over the moment it is taken: no
            // prompt is left on the Corp, so going back is an undo.
            corp_tx.send(ClientMessage::SubmitAction(PlayerAction::GainCreditClick { side: Side::Corp })).unwrap();
            assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::StateUpdate(_)));
            assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::ActionLog(_)));
            if undo {
                assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::Back { rewind: Some(Rewind::Undo) }));
            } else {
                assert!(corp_rx.try_recv().is_err(), "nothing offered, so nothing said");
            }

            corp_tx.send(ClientMessage::TakeBack).unwrap();
            if undo {
                let ServerMessage::StateUpdate(restored) = corp_rx.recv().await.unwrap() else { panic!() };
                assert_eq!(restored.corp.clicks, 3, "the click is back");
                assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::TakenBack { by: Side::Corp, removed: 1, kind: Rewind::Undo }));
                assert!(matches!(corp_rx.recv().await.unwrap(), ServerMessage::Back { rewind: None }));
            } else {
                let ServerMessage::ActionRejected { reason } = corp_rx.recv().await.unwrap() else { panic!("a rated lobby refuses an undo") };
                assert!(reason.contains("rates its games"), "{reason}");
                assert!(reason.contains("consent"), "{reason}");
            }
            run.abort();
        }
    }
}
