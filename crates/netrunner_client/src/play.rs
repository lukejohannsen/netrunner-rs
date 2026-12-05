//! The one match-driving interface every game screen consumes.
//!
//! **A local match runs on its own thread.** `Session::step` blocks while
//! a `Seat::Agent` searches — seconds at a high rung — and a resource
//! pumped from a render loop would freeze the frame for as long as the bot
//! thinks. So the session lives on a thread of its own, the client holds a
//! [`MatchHandle`], and the two speak over channels: the thread sends a
//! [`MatchMessage`] after every applied action and whenever the human must
//! act, and the client sends a [`PlayerAction`] back. A Bevy system only
//! ever `try_recv`s; a terminal could block. It also makes local, lesson
//! and remote look identical to the screen that draws them: a later phase
//! feeds the same messages off a socket, and the board cannot tell.
//!
//! **`submit` never filters by `legal_actions`** (AGENTS.md, the Session
//! Rule). `Session::submit` is the only authority, and a rejection comes
//! back as [`MatchMessage::Rejected`] with the engine's own words, the
//! same side still awaiting — exactly what the terminal shows in its
//! action list's title.
//!
//! **What runs on the thread is the loop the terminal runs** in
//! `netrunner_cli::tui::drive_local`: pump `step` one action at a time
//! (never `run`, which swallows the bot's `Applied` steps — each log entry
//! is the human's *masked* copy of that action, and `last_entry_for`
//! reads concealment off the state the action left, so it has to be taken
//! before the next one resolves); on `Awaiting` for the human, wait for
//! their action; on `Ended`, record the game; on a quit, record a loss
//! from `record::FORFEIT_FROM_TURN` on and nothing before it. Recorded the
//! same way, quitting the same way, so a game played here and a game
//! played in the terminal land in the same record by the same rule.
//!
//! **A lesson is the same handle over a different driver**
//! (`start_lesson`, Phase 7 §6): `netrunner_session::lesson::LessonSession`
//! pumps the session, and the thread sends the same messages plus two of
//! a lesson's own — [`MatchMessage::Coach`] ahead of each `Awaiting`, and
//! [`MatchMessage::LessonComplete`] in place of an `Ended` when the last
//! step advances. The coaching's `allowed` is the step's filter over that
//! `Awaiting`'s `legal_actions`; the lesson narrows what a client offers
//! and never what it may submit, so `submit` is as unfiltered here as
//! anywhere (Phase 1.75 §6). A lesson keeps no record and takes nothing
//! back: it is a scripted board, and a take-back would unteach the step.
//!
//! **A remote seat is the same handle over a socket** (`start_remote`,
//! Phase 7 §7): a thread reads the connection's channel
//! (`remote::Joined`) and sends the messages a local match sends, so the
//! board does not know where the game is. The wire says an action as two
//! messages — its view, then its log entry — where a local match says one
//! `Applied`, so the view is held until its entry arrives (`Feed`); a view
//! with no action behind it — the first at a place, the first after a
//! reconnect — is a [`MatchMessage::Snapshot`]. The host decides who may
//! act, not the thread: a seat is asked whenever its view lists an action,
//! as the terminal's remote client always did, because the server accepts
//! an action from the seat it is not waiting on (a rez in the Runner's
//! window). A take-back is the host's to take too (`ClientMessage::
//! TakeBack`, Phase 4 §5 stage e): what it would cost comes as the host's
//! `Back`, and the host's `TakenBack` follows the restored view as
//! `ActionLog` follows an applied one, so both arrive here as the
//! `Back` and `Rewound` a local match sends — for the other seat's move
//! as well as the person's own, since the host puts both boards back.
//! There is no record to keep: the host holds the game, and this end
//! holds only its view of it.
//!
//! **A local game is casual, so a take-back costs nothing.** The session
//! still says which kind each one is (`Rewind::Free`, `Rewind::Undo`) and
//! the messages still carry it, because that line is the one a rated game
//! between two people is held to: a host takes the free kind back in any
//! game and the undo past it only in an unrated lobby, and says which it
//! offers. Nothing here branches on it: nobody rates a game against a
//! bot (`crate::record`), and an undone game is recorded like any other.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use netrunner_bots::{Knowledge, Level, Style};
use netrunner_core::cards::CardRegistry;
use netrunner_core::decks::DeckFile;
use netrunner_core::format::NsgFormat;
use netrunner_core::rules::{DeckOrder, GameState, MatchRules, PlayerAction, Side, Viewer};
use netrunner_protocol::{ClientMessage, ServerMessage};
use netrunner_core::view::ClientView;
use netrunner_core::tutorial::Lesson;
use netrunner_session::lesson::{LessonSession, LessonStep};
use netrunner_session::{
    HistoryEntry, MatchHistory, MatchRecordHeader, RecordedBot, Seat, Session, SessionStep, StallReason, SubmitError,
    UNDO_DEPTH,
};

pub use netrunner_session::Rewind;

/// Re-exported so a client that only ever holds a `MatchHandle` need not
/// name the session crate for the one type its `Ended` carries.
pub use netrunner_session::GameEndReason;

/// Re-exported for the same reason: `Applied` carries one, and a client
/// that keeps its log (to recount `tally::Tally` after a take-back) names it.
pub use netrunner_session::PublicHistoryEntry;

use crate::connection::Link;
use crate::llm::{ApiKey, HttpTransport, LlmAgent, LlmProfile, ScriptedTransport, Transport, Usage};
use crate::record::{self, BotKind, RecordReport, SeatRecord, SeatRecordSpec};
use crate::remote::Joined;

/// The stack a thread that plays a match gets: the bot in a seat plans on
/// it. A thread's default is 2 MiB, and an unoptimised build's planner
/// frames are large (measured 7 October 2026: `Search::opponents_answer`
/// 290 KB, `settle` 170 KB, `best_line` 273 KB, the engine's
/// `replay_with` 227 KB), so a line that answered the opponent's paid
/// choice twice, inside a parked payment's replay, overflowed it: the
/// onward test's planner seat, once tranche 8 Stage 8c's decks moved its
/// games. An optimised build needs a fraction of this; a dev build of
/// either client runs its bots here too.
pub const MATCH_STACK: usize = 16 * 1024 * 1024;

/// Who sits in the bot's chair: a rung of the ladder, or a language
/// model the person configured (`crate::llm`), with the rung whose planner
/// plays every decision the model is not asked about or fails.
#[derive(Debug, Clone)]
pub enum Opponent {
    Ladder(Level),
    /// Boxed: a rung is a byte and a model's profile and link are a few
    /// hundred, and the spec is cloned by every screen that starts a game.
    Model(Box<ModelOpponent>),
}

/// A model in the chair: the profile and its key, how it is reached,
/// and the rung whose planner plays whatever the model does not.
#[derive(Debug, Clone)]
pub struct ModelOpponent {
    pub profile: LlmProfile,
    pub key: Option<ApiKey>,
    pub link: ModelLink,
    pub fallback: Level,
}

impl Opponent {
    pub fn model_opponent(profile: LlmProfile, key: Option<ApiKey>, link: ModelLink, fallback: Level) -> Self {
        Opponent::Model(Box::new(ModelOpponent { profile, key, link, fallback }))
    }

    /// The rung in the chair: the ladder's, or the model's fallback.
    pub fn level(&self) -> Level {
        match self {
            Opponent::Ladder(level) => *level,
            Opponent::Model(model) => model.fallback,
        }
    }

    /// The model's profile name, when there is one.
    pub fn model(&self) -> Option<&str> {
        match self {
            Opponent::Ladder(_) => None,
            Opponent::Model(model) => Some(&model.profile.name),
        }
    }
}

/// How a model is reached: over HTTP on the runtime the client hands
/// over, or from a script, which is how a test plays a whole game
/// against one without a server.
#[derive(Debug, Clone)]
pub enum ModelLink {
    Http(tokio::runtime::Handle),
    Scripted(ScriptedTransport),
}

/// Everything a local game needs: the two decks, which chair is the
/// person's, who sits in the other and at what style, the seed, and
/// where the result is recorded.
#[derive(Debug, Clone)]
pub struct LocalMatchSpec {
    pub registry: Arc<CardRegistry>,
    pub corp: DeckFile,
    pub runner: DeckFile,
    pub human: Side,
    pub opponent: Opponent,
    /// `None` is the deck's own style (`DeckFile::style`), the same as an
    /// unset `--corp-style`.
    pub style: Option<Style>,
    pub seed: u64,
    /// Standard for a game from the form. A starter game's are its decks'
    /// category's (`DeckCategory::match_rules`, 6 points for the starter
    /// lists), passed by whoever chose the decks rather than read off
    /// them here, because a saved deck carries no category and a rule
    /// guessed from a deck's name is the kind of client-side rule the
    /// crate map forbids (`netrunner_cli::tui::play_starter_game`).
    pub rules: MatchRules,
    /// The format the game is played in — what the bot draws the
    /// person's hidden cards from (`netrunner_bots::Knowledge`). The
    /// form's format, which the decks were checked against; a starter
    /// game's is Startup, the pool its lists come from.
    pub format: NsgFormat,
    /// `None` records nothing: a session with no data directory to keep
    /// a record in. Never a choice on a form — a game against a bot is
    /// always casual, so there is no unrecorded kind to ask for.
    pub record: Option<RecordFile>,
}

/// Where a game is recorded and under what name.
#[derive(Debug, Clone)]
pub struct RecordFile {
    pub path: PathBuf,
    pub player: String,
}

/// What the match thread tells the client. Every variant that carries a
/// view carries the *human's* masked view of the state it describes, so
/// a screen never holds anything it may not show.
#[derive(Debug)]
pub enum MatchMessage {
    /// An action was applied — either seat's — and this is the human's
    /// copy of the log entry and the board it left. One per action, in
    /// order, so the match log and the view-diff both see every step.
    Applied { entry: PublicHistoryEntry, view: Box<ClientView> },
    /// What taking the last move back would cost, as of the `Awaiting`
    /// that follows: `None` when there is nothing to take back, which is
    /// also how a match starts. Sent only when it changes, so a game in
    /// which nobody ever goes back hears it a few times a turn and a
    /// client that ignores it misses nothing. Its own message rather than a field on `Awaiting`
    /// because it is the match thread's to know and not the view's: a
    /// `ClientView` is what the engine shows a seat, and a take-back is
    /// the driver's (`netrunner_session::Session::rewind`).
    Back { rewind: Option<Rewind> },
    /// The human must choose from `view.legal_actions`.
    Awaiting { view: Box<ClientView> },
    /// The board as it stands, with no action behind it: a remote seat's
    /// first view, and its first after a reconnect, whose missed actions
    /// the host does not replay (Phase 4 §2). Nothing moved *to* here, so
    /// there is no transition and no log line; an `Awaiting` follows when
    /// the view lists an action. A local match never sends it.
    Snapshot { view: Box<ClientView> },
    /// `side` has `remaining` to answer the decision it was just offered,
    /// or forfeits: a host running a turn clock says so once per decision
    /// (`ServerMessage::DecisionClock`), and the client counts down
    /// itself. A local match has no clock.
    Clock { side: Side, remaining: Duration },
    /// `by`'s last move was taken back — the person's own in a local
    /// match, and at a host the other seat's as well, since the host puts
    /// every board back: `view` is the board it was made from and
    /// `removed` is how many `Applied` entries no longer happened, newest
    /// first — the log drops them and the board snaps back without a
    /// transition, since nothing moved *to* here.
    Rewound { view: Box<ClientView>, removed: usize, kind: Rewind, by: Side },
    /// The engine refused the last `submit`; the human is still awaiting
    /// on the same view. `reason` is `RulesError`'s own message.
    Rejected { reason: String },
    /// The server rated the game that just ended, after `Ended`: this
    /// seat's rating for the side it played, before and after
    /// (`netrunner_client::identity::rated_line` says it in words). Only
    /// a match on a server that keeps ratings sends it.
    Rated { before: netrunner_protocol::Rating, after: netrunner_protocol::Rating },
    /// Time was called on the tournament round a remote game is played
    /// in, during turn `turn` (`ServerMessage::TimeCalled`): that turn is
    /// finished, the other side takes one more, and the game ends on
    /// agenda points (Organized Play Policies 1.1.5.3). A local match has
    /// no round.
    TimeCalled { turn: u32 },
    /// The match ended. `winner` is `None` for the one end with none —
    /// time called with the agenda points even — which a local match
    /// never produces. `report` is where the game leaves the player's
    /// record, `None` when none is kept; `notice` is a record file that
    /// would not save, which must not hide the result.
    Ended { winner: Option<Side>, reason: GameEndReason, view: Box<ClientView>, report: Option<RecordReport>, notice: Option<String> },
    /// The session stopped without a `GameOver`: a stall, or a bot seat
    /// the session could not resolve. Nothing more will arrive.
    Stalled { reason: String },
    /// A line from the bot's chair about itself: a model opponent that
    /// failed a decision and which planner played it, or a token budget
    /// spent (`crate::llm::LlmAgent`). Sent as the match thread hears it,
    /// so it arrives beside the `Applied` of the decision it is about.
    /// Its own message rather than a field on `Applied` because most
    /// games never send one.
    Notice(String),
    /// A lesson's words for the decision the next `Awaiting` asks: sent
    /// only by a lesson (`MatchHandle::start_lesson`), always immediately
    /// before that `Awaiting`, so a client holds the coaching that belongs
    /// to the view it is showing and never one step behind.
    Coach(Coaching),
    /// Every step of the lesson has advanced. `view` is the board it
    /// ended on and `outro` the lesson's closing words; nothing more will
    /// arrive, and the opponent's next three clicks never happen — the
    /// outro follows the deed.
    LessonComplete { view: Box<ClientView>, outro: String },
}

/// What a lesson says beside one decision (Phase 1.75 §6): the step the
/// learner is on and what it asks of them.
///
/// `allowed` is the step's filter over the `Awaiting` view's
/// `legal_actions`, and **only ever narrows it**: a client shows these and
/// keeps every legal action behind an escape hatch. It may be empty — a
/// step whose filter matches nothing the engine offers at this moment —
/// and then the client shows every legal action and says so, because the
/// gate can narrow the list, never empty it.
#[derive(Debug, Clone, PartialEq)]
pub struct Coaching {
    pub title: String,
    /// One-based, for display.
    pub step: usize,
    pub total: usize,
    pub prose: String,
    pub hint: Option<String>,
    pub allowed: Vec<PlayerAction>,
}

enum Command {
    Submit(PlayerAction),
    Rewind,
    Quit,
}

/// Where the match is: a session on a thread of this process, or a seat
/// at a host, reached through the connection's channel.
enum Driver {
    Local(Sender<Command>),
    /// `tx` is `None` once the person has left: dropping the last sender
    /// is how the connection knows to close (`remote`'s module doc).
    Remote { tx: Option<tokio::sync::mpsc::UnboundedSender<ClientMessage>>, link: tokio::sync::watch::Receiver<Link> },
}

/// A running match, as the client holds it. Dropping it quits the game
/// the way Escape does in the terminal — a loss from turn 3 on.
///
/// The receiver sits behind a mutex only because a `Receiver` is not
/// `Sync` and a Bevy resource has to be; one uncontended lock per frame
/// is the whole cost, and it keeps `std::sync::mpsc` in place of a
/// crate for one channel.
pub struct MatchHandle {
    driver: Driver,
    messages: Mutex<Receiver<MatchMessage>>,
    human: Side,
    /// Who the views are for: the chair's side, or a spectator's.
    viewer: Viewer,
    registry: Arc<CardRegistry>,
    finished: bool,
    thread: Option<JoinHandle<()>>,
    /// What the match was set up from; `None` for a remote one, whose
    /// seed and decks are the host's.
    header: Option<MatchRecordHeader>,
    /// The match thread's history, mirrored after every applied action and
    /// every take-back, so `record` can be read on a frame without asking
    /// the thread anything. **A mirror, not a request**: the thread may be
    /// inside a search for seconds, and a bug report pressed while the bot
    /// thinks must not freeze the window until it answers.
    history: Arc<Mutex<Vec<HistoryEntry>>>,
    /// What the model opponent's requests have cost so far, mirrored the
    /// same way (`LlmAgent::usage`); `None` when the chair holds a rung.
    model_usage: Option<Arc<Mutex<Usage>>>,
    /// The model opponent's profile name, for "`<name>` is thinking…".
    model_name: Option<String>,
}

impl MatchHandle {
    /// Sets the game up and starts its thread. Everything that can fail
    /// fails *here* — an illegal deck, a record file that will not load —
    /// so a screen can show the reason as a notice rather than a game
    /// dying on its first frame (Phase 6's rule: a game that fails to
    /// start is a notice, not a drop to the shell).
    pub fn start_local(spec: LocalMatchSpec) -> Result<Self, String> {
        let LocalMatchSpec { registry, corp, runner, human, opponent, style, seed, rules, format, record } = spec;
        let bot_side = human.other();
        let bot_deck = if bot_side == Side::Corp { &corp } else { &runner };
        let style = style_for(style, bot_deck)?;
        let level = opponent.level();
        // The bot knows the format and the deck it was dealt, and nothing
        // of the person's deck but its identity.
        let knowledge = Knowledge::new(format, Some(bot_deck.to_deck()));
        let (state, _events) =
            GameState::setup_with(&corp.to_deck(), &runner.to_deck(), &registry, seed, rules, DeckOrder::Shuffled).map_err(|e| e.to_string())?;
        // A shuffled deck under `rules`, which is exactly what the
        // header's `setup` rebuilds from these fields.
        let header = MatchRecordHeader {
            seed,
            corp_deck: corp.to_deck(),
            runner_deck: runner.to_deck(),
            rules,
            bot: Some(RecordedBot { side: bot_side, level: Some(level), style, model: opponent.model().map(str::to_string) }),
            order: Default::default(),
        };
        // A rung is always a `Seat::Agent`: the ladder is built from the
        // view-based searches and deliberately excludes the one kind that
        // needs the index path (see `netrunner_cli::tui::build_bot_seat`).
        // A model wraps the rung's agent, which plays whatever the model
        // is not asked about or fails, and says so down `notices`.
        let planner = level.spec(bot_side).with_style(style).agent(seed.wrapping_add(1), knowledge);
        let (bot, notices, model_usage, model_name) = match opponent {
            Opponent::Ladder(_) => (Seat::Agent(planner), None, None, None),
            Opponent::Model(model) => {
                let ModelOpponent { profile, key, link, fallback } = *model;
                let transport: Box<dyn Transport> = match link {
                    ModelLink::Http(handle) => Box::new(HttpTransport::new(handle, profile.timeout())),
                    ModelLink::Scripted(scripted) => Box::new(scripted),
                };
                let (tx, rx) = mpsc::channel();
                let name = profile.name.clone();
                let agent = LlmAgent::new(profile, key, transport, planner, format!("{} planner", fallback.name()), bot_deck.to_deck(), tx);
                let usage = agent.usage();
                (Seat::Agent(Box::new(agent)), Some(rx), Some(usage), Some(name))
            }
        };
        // Opened before the game so a bad record file fails now, not
        // after an hour of play.
        let record = match record {
            Some(RecordFile { path, player }) => Some(SeatRecord::open(SeatRecordSpec {
                path,
                player,
                human,
                level: Some(level),
                kind: BotKind::Planner,
                style,
                model: model_name.clone(),
                seed,
                corp_deck: corp.id.clone(),
                runner_deck: runner.id.clone(),
            })?),
            None => None,
        };
        let (corp_seat, runner_seat) = match human {
            Side::Corp => (Seat::External, bot),
            Side::Runner => (bot, Seat::External),
        };
        let session = Session::new(state, (*registry).clone(), corp_seat, runner_seat).with_undo(UNDO_DEPTH);
        let (command_tx, command_rx) = mpsc::channel();
        let (message_tx, message_rx) = mpsc::channel();
        let history = Arc::new(Mutex::new(Vec::new()));
        let mirror = Arc::clone(&history);
        let thread = thread::Builder::new()
            .name("netrunner-match".to_string())
            .stack_size(MATCH_STACK)
            .spawn(move || drive(session, human, record, &mirror, command_rx, message_tx, notices))
            .map_err(|e| format!("could not start the match thread: {e}"))?;
        Ok(Self {
            driver: Driver::Local(command_tx),
            messages: Mutex::new(message_rx),
            human,
            viewer: Viewer::Player(human),
            registry,
            finished: false,
            thread: Some(thread),
            header: Some(header),
            history,
            model_usage,
            model_name,
        })
    }

    /// Starts `lesson` on its own thread: the learner in the lesson's
    /// chair, the opponent scripted, the decks stacked as the lesson
    /// stacks them. `seed` reaches only the engine's own randomness (a
    /// random access), so a lesson plays the same way twice.
    ///
    /// Everything that can fail fails here, as in `start_local`: a lesson
    /// that will not set up, or whose canned opening the engine refuses,
    /// is a notice on the screen that offered it, not a board that dies on
    /// its first frame. So the opening is played before the thread starts.
    /// The tokens the model opponent has used so far this game, where
    /// there is one: read on a frame, never asked of the match thread.
    pub fn model_usage(&self) -> Option<Usage> {
        self.model_usage.as_ref().map(|usage| *usage.lock().expect("the usage mirror is never poisoned"))
    }

    /// The model opponent's profile name, when a model holds the chair.
    pub fn model_name(&self) -> Option<&str> {
        self.model_name.as_deref()
    }

    pub fn start_lesson(registry: Arc<CardRegistry>, lesson: Lesson, seed: u64) -> Result<Self, String> {
        let human = lesson.side;
        let (corp, runner) = lesson.decks().map_err(|e| e.to_string())?;
        let header = MatchRecordHeader {
            seed,
            corp_deck: corp.to_deck(),
            runner_deck: runner.to_deck(),
            rules: lesson.match_rules().map_err(|e| e.to_string())?,
            // The opponent is a script, not a rung: no bot to name.
            bot: None,
            order: lesson.deck_order(&corp, &runner).map_err(|e| e.to_string())?,
        };
        let steps = lesson.steps.clone();
        let title = lesson.title.clone();
        let mut session = LessonSession::start(lesson, (*registry).clone(), seed).map_err(|e| e.to_string())?;
        let first = session.step().map_err(|e| e.to_string())?;
        let (command_tx, command_rx) = mpsc::channel();
        let (message_tx, message_rx) = mpsc::channel();
        let history = Arc::new(Mutex::new(Vec::new()));
        let mirror = Arc::clone(&history);
        let words = LessonWords { title, steps };
        let thread = thread::Builder::new()
            .name("netrunner-lesson".to_string())
            .stack_size(MATCH_STACK)
            .spawn(move || drive_lesson(session, first, &words, &mirror, command_rx, message_tx))
            .map_err(|e| format!("could not start the lesson thread: {e}"))?;
        Ok(Self {
            driver: Driver::Local(command_tx),
            messages: Mutex::new(message_rx),
            human,
            viewer: Viewer::Player(human),
            registry,
            finished: false,
            thread: Some(thread),
            header: Some(header),
            history,
            model_usage: None,
            model_name: None,
        })
    }

    /// A place at a host's match, played or watched through the channel
    /// pair the connection handed out (`remote::spawn`, the online
    /// screens). `chair` is where a spectator sits to watch; a player
    /// sits in their own seat's. The thread it starts reads the channel
    /// and ends when the connection does.
    ///
    /// **A spectator's view lists no action**, so nothing is ever asked of
    /// one, and its board is the intersection of what the two players see
    /// (`Viewer::Spectator`): the chair only decides which side of the
    /// table is drawn nearer.
    pub fn start_remote(registry: Arc<CardRegistry>, joined: Joined, chair: Side) -> Result<Self, String> {
        let Joined { viewer, tx, rx, link, .. } = joined;
        let human = match viewer {
            Viewer::Player(side) => side,
            Viewer::Spectator => chair,
        };
        let (message_tx, message_rx) = mpsc::channel();
        let closed = link.clone();
        let thread = thread::Builder::new()
            .name("netrunner-remote".to_string())
            .spawn(move || drive_remote(rx, &closed, message_tx))
            .map_err(|e| format!("could not start the match thread: {e}"))?;
        Ok(Self {
            driver: Driver::Remote { tx: Some(tx), link },
            messages: Mutex::new(message_rx),
            human,
            viewer,
            registry,
            finished: false,
            thread: Some(thread),
            header: None,
            history: Arc::new(Mutex::new(Vec::new())),
            model_usage: None,
            model_name: None,
        })
    }

    /// The chair the person sits in.
    pub fn side(&self) -> Side {
        self.human
    }

    /// Who the views are for: a player's seat, or a spectator.
    pub fn viewer(&self) -> Viewer {
        self.viewer
    }

    /// Whether the match is a host's, played over a connection.
    pub fn is_remote(&self) -> bool {
        matches!(self.driver, Driver::Remote { .. })
    }

    /// The connection's state, for a remote match; `None` for a local
    /// one. Read, not sent: a reconnect's line counts the seconds, so a
    /// screen asks every frame (`Link::status_line`).
    pub fn link(&self) -> Option<Link> {
        match &self.driver {
            Driver::Local(_) => None,
            Driver::Remote { link, .. } => Some(link.borrow().clone()),
        }
    }

    pub fn registry(&self) -> &CardRegistry {
        &self.registry
    }

    /// The next message, if one has arrived. Never blocks: a render loop
    /// calls this once a frame.
    pub fn poll(&mut self) -> Option<MatchMessage> {
        let received = self.messages.lock().map_or(Err(TryRecvError::Disconnected), |rx| rx.try_recv());
        match received {
            Ok(message) => {
                if matches!(message, MatchMessage::Ended { .. } | MatchMessage::Stalled { .. } | MatchMessage::LessonComplete { .. }) {
                    self.finished = true;
                }
                Some(message)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // The thread is gone without saying why — it panicked. Say
                // so once, then nothing.
                if self.finished {
                    None
                } else {
                    self.finished = true;
                    Some(MatchMessage::Stalled { reason: "the match thread stopped unexpectedly".to_string() })
                }
            }
        }
    }

    /// The next message, waiting for it. For a pump with nothing else to
    /// do — a test, or a terminal. `None` once the thread has gone.
    pub fn wait(&mut self) -> Option<MatchMessage> {
        let received = self.messages.lock().map_err(|_| ()).and_then(|rx| rx.recv().map_err(|_| ()));
        match received {
            Ok(message) => {
                if matches!(message, MatchMessage::Ended { .. } | MatchMessage::Stalled { .. } | MatchMessage::LessonComplete { .. }) {
                    self.finished = true;
                }
                Some(message)
            }
            Err(_) => None,
        }
    }

    /// Hands the engine an action. Not filtered, not checked: the answer
    /// is the next `Applied` or `Rejected`. `Err` only if the match is
    /// already over.
    pub fn submit(&self, action: PlayerAction) -> Result<(), String> {
        match &self.driver {
            Driver::Local(commands) => commands.send(Command::Submit(action)).map_err(|_| "the match has ended".to_string()),
            Driver::Remote { tx: Some(tx), .. } => tx.send(ClientMessage::SubmitAction(action)).map_err(|_| "the connection has closed".to_string()),
            Driver::Remote { tx: None, .. } => Err("you have left the match".to_string()),
        }
    }

    /// Asks for the last move back. Answered by `Rewound`, or by
    /// `Rejected` when there is none to take — what it would cost was in
    /// the `Back` before the last `Awaiting`.
    ///
    /// **Not a `PlayerAction`, and not a way round one**: the state
    /// restored is one the engine produced, the history loses the entries
    /// since so the record still replays, and `submit` still never
    /// filters. It costs nothing, whichever kind it is: a local game is
    /// casual (the module doc). At a host it is the host's to take, and
    /// the host's `Back` said what it offers.
    pub fn rewind(&self) -> Result<(), String> {
        match &self.driver {
            Driver::Local(commands) => commands.send(Command::Rewind).map_err(|_| "the match has ended".to_string()),
            Driver::Remote { tx: Some(tx), .. } => tx.send(ClientMessage::TakeBack).map_err(|_| "the connection has closed".to_string()),
            Driver::Remote { tx: None, .. } => Err("you have left the match".to_string()),
        }
    }

    /// The match so far as a record that replays: the header it was set
    /// up from and every action applied since, take-backs already taken
    /// out. What a bug report saves (`crate::bug_report`), and what
    /// `netrunner_cli replay` opens. Never blocks on the match thread.
    ///
    /// It may trail the board by the action whose `Applied` is in flight,
    /// never lead it, and it is always a prefix that replays.
    ///
    /// `None` for a remote match: the host has the seed, the decks and the
    /// actions, and this end has only its masked view of them, which does
    /// not replay.
    pub fn record(&self) -> Option<(MatchRecordHeader, MatchHistory)> {
        let header = self.header.clone()?;
        let entries = self.history.lock().map(|entries| entries.clone()).unwrap_or_default();
        Some((header, MatchHistory::from_entries(entries)))
    }

    /// `Ended` or `Stalled` has been received; nothing more will come.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Leaves the game. A forfeit is recorded from turn 3 on, as the
    /// terminal's `q` does. The thread is not waited for: it may be inside
    /// a search, and it will see the quit when that search returns.
    ///
    /// Online, leaving a match still being played concedes it — the
    /// opponent is told at once rather than after the host's grace for a
    /// dropped seat — and then the connection is closed. A spectator, or
    /// a match already over, just closes it.
    pub fn quit(&mut self) {
        let finished = self.finished;
        let viewer = self.viewer;
        match &mut self.driver {
            Driver::Local(commands) => {
                let _ = commands.send(Command::Quit);
            }
            Driver::Remote { tx, .. } => {
                if let Some(tx) = tx.take()
                    && !finished
                    && matches!(viewer, Viewer::Player(_))
                {
                    let _ = tx.send(ClientMessage::Surrender);
                }
            }
        }
    }

    /// `quit`, then wait for the thread — so a test can assert the record
    /// file was written. A screen never needs this.
    pub fn join(mut self) {
        self.quit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MatchHandle {
    fn drop(&mut self) {
        self.quit();
    }
}

/// The style a bot plays a deck in: the flag if one was given, else the
/// deck's own (`DeckFile::style`). One rule for the terminal's
/// `Config::style_for` and the desktop's form, so `--corp-level 4
/// --corp-style fast-advance` and the desktop's "Fast-advance" choice
/// seat the same bot.
pub fn style_for(flag: Option<Style>, deck: &DeckFile) -> Result<Style, String> {
    match flag {
        Some(style) => Ok(style),
        None => Style::for_deck(deck),
    }
}

/// The pass a client takes for the person, when passing priority is the
/// only thing `view` lists worth stopping for: `Some` exactly when
/// `legal_actions` is one `PassPriority` and, beside it, nothing but
/// rezzes of traps (`board::rez::is_idle_rez`).
///
/// **A client policy, not a rule.** Passing over and over is the whole of
/// a run from the other chair, and a click that has no alternative asks
/// nothing of the person (Phase 7 §3's list, item 2). The engine still
/// opens every window and still hears every pass; the client only stops
/// asking. Nothing wider than the lone pass is taken — a lone `EndTurn`
/// or a lone access decision is a moment the person may want to look at,
/// and a pass beside anything else (a rez, an ability) is a real choice.
/// **A trap's rez is the one exception:** Urtica Cipher does its work
/// face down and rezzing it only shows the Runner what it is, so it is no
/// choice at all — and an installed trap used to stop the Corp in every
/// window of the Runner's turn to offer it. It stays on the card's menu.
/// A lesson does not use it: a step that teaches passing must be pressed.
pub fn lone_pass(view: &ClientView, registry: &CardRegistry) -> Option<PlayerAction> {
    let mut passes = view.legal_actions.iter().filter(|action| matches!(action, PlayerAction::PassPriority { .. }));
    let pass = passes.next()?;
    let rest_idle = view.legal_actions.iter().filter(|action| !matches!(action, PlayerAction::PassPriority { .. })).all(|action| crate::board::rez::is_idle_rez(action, view, registry));
    (passes.next().is_none() && rest_idle).then(|| pass.clone())
}

/// A stall, in the words the terminal reports it with.
pub fn stall_message(reason: StallReason) -> String {
    match reason {
        StallReason::BudgetExhausted => "match ended without reaching GameOver (step budget exhausted)".to_string(),
        StallReason::NoCurrentActor => "match stalled: no side has a decision pending".to_string(),
        StallReason::NoLegalActions { side } => format!("match deadlocked: {side:?} has priority but no legal action"),
        StallReason::DecisionLivelock { side, source_card, actions } => format!(
            "match livelocked: {side:?} spent {actions} actions inside {}'s prompt without resolving it",
            source_card.as_ref().map_or("an unnamed card", |card| card.0.as_str())
        ),
    }
}

/// The match thread. Returns when the game ends, stalls, or the client
/// quits or goes away; the game is recorded on every one of those paths
/// that the terminal records it on.
fn drive(
    mut session: Session,
    human: Side,
    mut seat: Option<SeatRecord>,
    history: &Mutex<Vec<HistoryEntry>>,
    commands: Receiver<Command>,
    messages: Sender<MatchMessage>,
    notices: Option<Receiver<String>>,
) {
    // A send to a client that has dropped its handle is a quit.
    let forfeit = |session: &Session, seat: &mut Option<SeatRecord>| {
        if let Some(seat) = seat.take()
            && let Some(outcome) = record::quit_outcome(session.state().turn, human)
        {
            let _ = seat.finish(outcome);
        }
    };
    // What the model opponent said about itself while the step ran,
    // forwarded after the `Applied` of the decision it is about.
    let forward_notices = |messages: &Sender<MatchMessage>| -> Result<(), ()> {
        if let Some(notices) = &notices {
            while let Ok(text) = notices.try_recv() {
                messages.send(MatchMessage::Notice(text)).map_err(|_| ())?;
            }
        }
        Ok(())
    };
    let mut back = None;
    loop {
        let step = loop {
            match session.step() {
                SessionStep::Applied { .. } => {
                    mirror(&session, history);
                    if send_applied(&session, human, &messages).is_err() || forward_notices(&messages).is_err() {
                        return forfeit(&session, &mut seat);
                    }
                }
                other => break other,
            }
        };
        if forward_notices(&messages).is_err() {
            return forfeit(&session, &mut seat);
        }
        match step {
            SessionStep::Awaiting { side, view } if side == human => {
                let rewind = session.can_rewind();
                if rewind != back {
                    back = rewind;
                    if messages.send(MatchMessage::Back { rewind }).is_err() {
                        return forfeit(&session, &mut seat);
                    }
                }
                if messages.send(MatchMessage::Awaiting { view }).is_err() {
                    return forfeit(&session, &mut seat);
                }
                loop {
                    match commands.recv() {
                        Ok(Command::Submit(action)) => match session.submit(action) {
                            Ok(()) => {
                                mirror(&session, history);
                                if send_applied(&session, human, &messages).is_err() {
                                    return forfeit(&session, &mut seat);
                                }
                                break;
                            }
                            // `Display`, not `Debug` — the engine's authored
                            // message, as `MatchSession` and the TUI show it.
                            Err(SubmitError::Rules(error)) => {
                                if messages.send(MatchMessage::Rejected { reason: error.to_string() }).is_err() {
                                    return forfeit(&session, &mut seat);
                                }
                            }
                            Err(error) => {
                                let _ = messages.send(MatchMessage::Stalled { reason: error.to_string() });
                                return;
                            }
                        },
                        Ok(Command::Rewind) => match session.rewind() {
                            Some(rewound) => {
                                mirror(&session, history);
                                let view = Box::new(session.view_for(human));
                                if messages.send(MatchMessage::Rewound { view, removed: rewound.removed, kind: rewound.kind, by: human }).is_err() {
                                    return forfeit(&session, &mut seat);
                                }
                                break;
                            }
                            None => {
                                if messages.send(MatchMessage::Rejected { reason: "there is no move to take back".to_string() }).is_err() {
                                    return forfeit(&session, &mut seat);
                                }
                            }
                        },
                        Ok(Command::Quit) | Err(_) => return forfeit(&session, &mut seat),
                    }
                }
            }
            SessionStep::Awaiting { side, .. } => {
                // A rung is always a `Seat::Agent`, so this is a seating
                // bug, not a state the loop can drive out of.
                let _ = messages.send(MatchMessage::Stalled { reason: format!("the {side:?} bot seat could not be resolved in-process") });
                return;
            }
            SessionStep::Ended { winner, reason } => {
                let view = Box::new(session.view_for(human));
                let (report, notice) = match seat.take().map(|seat| seat.finish(record::outcome_of(winner))) {
                    Some(Ok(report)) => (Some(report), None),
                    Some(Err(error)) => (None, Some(format!("the result could not be recorded: {error}"))),
                    None => (None, None),
                };
                let _ = messages.send(MatchMessage::Ended { winner: Some(winner), reason, view, report, notice });
                return;
            }
            SessionStep::Stalled(reason) => {
                let _ = messages.send(MatchMessage::Stalled { reason: stall_message(reason) });
                return;
            }
            SessionStep::Applied { .. } => unreachable!("the inner loop only breaks once it can no longer apply"),
        }
    }
}

/// What the lesson thread needs of the lesson to coach: its title and
/// each step's words. The rest of the lesson is inside `LessonSession`.
struct LessonWords {
    title: String,
    steps: Vec<netrunner_core::tutorial::Step>,
}

/// The lesson thread: `drive`'s loop over `LessonSession::step`, which
/// already plays the opening, the scripted opponent and the passes a
/// lesson takes for the learner, and returns only when the learner has a
/// decision. `first` is the step `start_lesson` took to prove the opening
/// sound. Nothing is recorded and nothing is forfeited: a lesson is not a
/// game in anyone's record.
fn drive_lesson(
    mut lesson: LessonSession,
    first: LessonStep,
    words: &LessonWords,
    history: &Mutex<Vec<HistoryEntry>>,
    commands: Receiver<Command>,
    messages: Sender<MatchMessage>,
) {
    // Every action the step pumped, each with the board it left, so the
    // board animates the opponent's turn one action at a time.
    let flush = |lesson: &mut LessonSession| -> Result<(), ()> {
        mirror(lesson.session(), history);
        for (entry, view) in lesson.drain_applied() {
            messages.send(MatchMessage::Applied { entry, view: Box::new(view) }).map_err(|_| ())?;
        }
        Ok(())
    };
    let mut next = Some(first);
    loop {
        let step = match next.take().map_or_else(|| lesson.step(), Ok) {
            Ok(step) => step,
            Err(error) => {
                let _ = messages.send(MatchMessage::Stalled { reason: error.to_string() });
                return;
            }
        };
        if flush(&mut lesson).is_err() {
            return;
        }
        match step {
            LessonStep::Prompt { view, allowed, step, total } => {
                let live = &words.steps[step];
                let coaching = Coaching { title: words.title.clone(), step: step + 1, total, prose: live.prose.clone(), hint: live.hint.clone(), allowed };
                if messages.send(MatchMessage::Coach(coaching)).is_err() || messages.send(MatchMessage::Awaiting { view }).is_err() {
                    return;
                }
                loop {
                    match commands.recv() {
                        Ok(Command::Submit(action)) => match lesson.submit(action) {
                            Ok(()) => {
                                if flush(&mut lesson).is_err() {
                                    return;
                                }
                                break;
                            }
                            Err(SubmitError::Rules(error)) => {
                                if messages.send(MatchMessage::Rejected { reason: error.to_string() }).is_err() {
                                    return;
                                }
                            }
                            Err(error) => {
                                let _ = messages.send(MatchMessage::Stalled { reason: error.to_string() });
                                return;
                            }
                        },
                        // `Back` is never sent, so a client offers no
                        // take-back; this answers one asked for anyway.
                        Ok(Command::Rewind) => {
                            if messages.send(MatchMessage::Rejected { reason: "a lesson cannot take a move back".to_string() }).is_err() {
                                return;
                            }
                        }
                        Ok(Command::Quit) | Err(_) => return,
                    }
                }
            }
            LessonStep::Complete { view } => {
                let outro = lesson.progress().lesson().outro.clone();
                let _ = messages.send(MatchMessage::LessonComplete { view, outro });
                return;
            }
            LessonStep::Ended { winner, reason } => {
                let view = Box::new(lesson.session().view_for(lesson.learner()));
                let _ = messages.send(MatchMessage::Ended { winner: Some(winner), reason, view, report: None, notice: None });
                return;
            }
            LessonStep::Stalled(reason) => {
                let _ = messages.send(MatchMessage::Stalled { reason: stall_message(reason) });
                return;
            }
        }
    }
}

/// A remote seat's wire messages as the messages a local match sends, so
/// the board cannot tell the two apart. Pure: the thread that reads the
/// channel (`drive_remote`) hands it each message in order, and it is
/// tested without one.
///
/// **An action is two messages on the wire and one here.** The host sends
/// the view an action left and then the log entry that says what it was
/// (`MatchSession::broadcast_applied`), because the terminal renders the
/// entry against the view it arrives after; a local match sends them
/// together as `Applied`, and the board computes its transitions from the
/// pair. So a view is held until its entry comes.
///
/// **A view with no entry is a snapshot**, and the feed is told which ones
/// those are rather than guessing by waiting: the first after a place is
/// taken (the host's opening view), and the first after the connection
/// passes on a place taken back (`connection::Connection::seated`). One a
/// newer view overtakes is flushed as a snapshot too, and an entry with no
/// view held is put on the last one — neither happens with this host, and
/// both keep the board moving if a later one does.
#[derive(Default)]
struct Feed {
    held: Option<Box<ClientView>>,
    last: Option<Box<ClientView>>,
    /// The next view is a snapshot: true at the start, and after a place
    /// is passed on.
    fresh: bool,
    ended: bool,
}

impl Feed {
    fn new() -> Feed {
        Feed { fresh: true, ..Feed::default() }
    }

    fn message(&mut self, message: ServerMessage, out: &mut Vec<MatchMessage>) {
        match message {
            ServerMessage::StateUpdate(view) => {
                if let Some(stale) = self.held.take() {
                    out.push(MatchMessage::Snapshot { view: stale.clone() });
                    self.last = Some(stale);
                }
                if std::mem::take(&mut self.fresh) {
                    self.last = Some(view.clone());
                    out.push(MatchMessage::Snapshot { view: view.clone() });
                    Feed::ask(view, out);
                } else {
                    self.held = Some(view);
                }
            }
            ServerMessage::ActionLog(entry) => {
                let Some(view) = self.held.take().or_else(|| self.last.clone()) else { return };
                self.last = Some(view.clone());
                out.push(MatchMessage::Applied { entry: *entry, view: view.clone() });
                Feed::ask(view, out);
            }
            ServerMessage::ActionRejected { reason } => out.push(MatchMessage::Rejected { reason }),
            ServerMessage::Back { rewind } => out.push(MatchMessage::Back { rewind }),
            // A take-back is the restored view and then this, as an
            // action is its view and then its entry.
            ServerMessage::TakenBack { by, removed, kind } => {
                let Some(view) = self.held.take().or_else(|| self.last.clone()) else { return };
                self.last = Some(view.clone());
                out.push(MatchMessage::Rewound { view: view.clone(), removed, kind, by });
                Feed::ask(view, out);
            }
            ServerMessage::DecisionClock { side, remaining } => out.push(MatchMessage::Clock { side, remaining }),
            ServerMessage::TimeCalled { turn } => out.push(MatchMessage::TimeCalled { turn }),
            ServerMessage::GameEnded { winner, reason } => {
                self.ended = true;
                out.push(match self.held.take().or_else(|| self.last.take()) {
                    Some(view) => MatchMessage::Ended { winner, reason, view, report: None, notice: None },
                    None => MatchMessage::Stalled {
                        reason: match winner {
                            Some(winner) => format!("the {winner:?} won before this client was shown the board"),
                            None => "the game ended in a tie before this client was shown the board".to_string(),
                        },
                    },
                });
            }
            // A place taken back: the host's fresh view follows.
            ServerMessage::MatchJoined { .. } | ServerMessage::Spectating { .. } => self.fresh = true,
            // The handshake's, answered before the channel is handed out.
            ServerMessage::Queued { .. }
            | ServerMessage::ConnectRejected { .. }
            | ServerMessage::MatchList { .. }
            | ServerMessage::ResumeRejected { .. }
            | ServerMessage::Challenge { .. }
            | ServerMessage::Identified { .. }
            | ServerMessage::IdentifyRefused { .. }
            | ServerMessage::SignSeat { .. } => {}
            // The server's word on a rated game, after it ended.
            ServerMessage::Rated { before, after, .. } => out.push(MatchMessage::Rated { before, after }),
            ServerMessage::Profile { .. } | ServerMessage::ProfileRefused { .. } | ServerMessage::Ladder { .. } => {}
            // An attached connection's, which a game's feed never carries:
            // the connection answers them before and after the game.
            ServerMessage::Attached { .. }
            | ServerMessage::Lobbies { .. }
            | ServerMessage::LobbyJoined { .. }
            | ServerMessage::LobbyRefused { .. }
            | ServerMessage::LobbyLeft
            | ServerMessage::SeekRefused { .. }
            | ServerMessage::SeekCancelled
            | ServerMessage::BackInLobby { .. }
            | ServerMessage::Tournaments { .. }
            | ServerMessage::Tournament { .. }
            | ServerMessage::TournamentRefused { .. }
            | ServerMessage::Lists { .. }
            | ServerMessage::Events { .. }
            | ServerMessage::Event { .. }
            | ServerMessage::EventRefused { .. }
            | ServerMessage::Admin(_)
            | ServerMessage::AdminRefused { .. } => {}
        }
    }

    /// The seat is asked whenever its view lists an action: the host, not
    /// this end, decides who may act (the module doc).
    fn ask(view: Box<ClientView>, out: &mut Vec<MatchMessage>) {
        if !view.legal_actions.is_empty() {
            out.push(MatchMessage::Awaiting { view });
        }
    }

    /// The connection is gone for good. Nothing more to say after the end
    /// of the match; before it, the match has stopped, and `why` says why.
    fn closed(&self, why: String) -> Option<MatchMessage> {
        (!self.ended).then_some(MatchMessage::Stalled { reason: why })
    }
}

/// The remote match's thread: the connection's messages through the
/// feed, until the connection ends or the client drops its handle. A
/// thread and not a task, so the handle needs no runtime of its own: the
/// connection's receiver can be read blocking from outside one.
fn drive_remote(mut rx: tokio::sync::mpsc::UnboundedReceiver<ServerMessage>, link: &tokio::sync::watch::Receiver<Link>, messages: Sender<MatchMessage>) {
    let mut feed = Feed::new();
    let mut out = Vec::new();
    while let Some(message) = rx.blocking_recv() {
        feed.message(message, &mut out);
        for message in out.drain(..) {
            if messages.send(message).is_err() {
                return;
            }
        }
    }
    let why = match &*link.borrow() {
        Link::Down(error) => format!("the connection was lost: {error}"),
        _ => "the connection to the host closed".to_string(),
    };
    if let Some(message) = feed.closed(why) {
        let _ = messages.send(message);
    }
}

/// Brings the client's copy of the history level with the session's: cut
/// back to it after a take-back, then the entries since added. Called
/// after every change, so a take-back never leaves an entry behind that a
/// later action of the same length would hide.
fn mirror(session: &Session, history: &Mutex<Vec<HistoryEntry>>) {
    let Ok(mut copy) = history.lock() else { return };
    let entries = session.history().entries();
    copy.truncate(entries.len());
    let known = copy.len();
    copy.extend_from_slice(&entries[known..]);
}

/// The action just applied, as the human may see it, with the board it
/// left. Read immediately, before the next action resolves — see the
/// module doc for why.
fn send_applied(session: &Session, human: Side, messages: &Sender<MatchMessage>) -> Result<(), ()> {
    let Some(entry) = session.last_entry_for(human) else { return Ok(()) };
    let view = Box::new(session.view_for(human));
    messages.send(MatchMessage::Applied { entry, view }).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::LocalRecord;
    use std::path::Path;

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("netrunner_client_play_{name}_{}_{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(human: Side, seed: u64, record: Option<RecordFile>) -> LocalMatchSpec {
        let registry = Arc::new(crate::decks::sample_deck_registry());
        let corp = netrunner_core::decks::by_id("discretion_advised").expect("built-in deck").clone();
        let runner = netrunner_core::decks::by_id("stolen_goods").expect("built-in deck").clone();
        LocalMatchSpec { registry, corp, runner, human, opponent: Opponent::Ladder(Level::Novice), style: None, seed, rules: MatchRules::default(), format: NsgFormat::Unrestricted, record }
    }

    /// The pump a client is: wait for `Awaiting`, submit the first legal
    /// action, until the game ends. Every `Applied` in between is the
    /// human's masked copy, so the count of them is the count of actions
    /// the human was told about.
    fn play_out(handle: &mut MatchHandle, choose: impl Fn(&ClientView) -> PlayerAction) -> (MatchMessage, usize) {
        let mut applied = 0;
        loop {
            match handle.wait().expect("the thread is alive until it says Ended") {
                MatchMessage::Awaiting { view } => handle.submit(choose(&view)).unwrap(),
                MatchMessage::Applied { .. } => applied += 1,
                MatchMessage::Back { .. } => {}
                MatchMessage::Rewound { .. } => panic!("nothing asked for a move back"),
                MatchMessage::Rejected { reason } => panic!("a legal action was rejected: {reason}"),
                message @ (MatchMessage::Ended { .. } | MatchMessage::Stalled { .. }) => return (message, applied),
                MatchMessage::Coach(_) | MatchMessage::LessonComplete { .. } => unreachable!("a local match is not a lesson"),
                MatchMessage::Snapshot { .. } | MatchMessage::Clock { .. } | MatchMessage::Rated { .. } | MatchMessage::TimeCalled { .. } => unreachable!("a local match sends none of these"),
                MatchMessage::Notice(_) => unreachable!("a rung sends no notice"),
            }
        }
    }

    /// A whole game against a model that answers from a script — a few
    /// bad answers, then always the first option, then nothing at all —
    /// ends like any other, its failures reach the person as notices, and
    /// the record names the model, not the rung that played for it.
    #[test]
    fn a_scripted_model_plays_a_whole_game_and_its_failures_reach_the_person() {
        use crate::llm::{Preset, ScriptedTransport};
        let dir = temp_dir("model");
        let path = dir.join("record.json");
        let record = Some(RecordFile { path: path.clone(), player: "tester".to_string() });
        let mut spec = spec(Side::Runner, 5, record);
        let mut scripted = ScriptedTransport::answering(&["pass", "nope", "{\"action\": 1}", "1", "1", "1", "1", "1", "1", "1"]);
        scripted.exhausted = Some(Err(crate::llm::transport::TransportError::Timeout));
        spec.opponent = Opponent::model_opponent(Preset::Custom.profile("test"), None, ModelLink::Scripted(scripted), Level::Novice);
        let mut handle = MatchHandle::start_local(spec).unwrap();
        assert_eq!(handle.model_name(), Some("test"));
        // Kept from the start, but not necessarily empty by now: the match
        // runs on its own thread, and the model holds the Corp's chair,
        // which acts first.
        assert!(handle.model_usage().is_some(), "a model in the chair has its usage mirrored");
        let mut notices = Vec::new();
        let last = loop {
            match handle.wait().expect("the thread is alive until it says Ended") {
                MatchMessage::Awaiting { view } => handle.submit(view.legal_actions[0].clone()).unwrap(),
                MatchMessage::Notice(text) => notices.push(text),
                message @ (MatchMessage::Ended { .. } | MatchMessage::Stalled { .. }) => break message,
                _ => {}
            }
        };
        assert!(matches!(last, MatchMessage::Ended { .. }), "{last:?}");
        assert!(notices.iter().any(|n| n.starts_with("test: the reply named no action number") && n.contains("novice planner played this decision")), "{notices:?}");
        assert!(notices.iter().any(|n| n.contains("the request timed out")), "{notices:?}");
        let usage = handle.model_usage().unwrap();
        assert!(usage.input >= 10_000 && usage.output >= 100, "{usage:?}: every scripted reply counted");
        let (header, _) = handle.record().unwrap();
        assert_eq!(header.bot.as_ref().unwrap().model.as_deref(), Some("test"));
        let log = LocalRecord::load(&path).unwrap();
        let (won, drawn, lost) = log.record_against("tester", Side::Runner, "llm:test");
        assert_eq!(won + drawn + lost, 1, "recorded under the model's name");
        assert_eq!(log.suggest("tester", Side::Runner), Level::Operator, "a model moves no rung");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A whole game against the bottom rung, the human seat played by the
    /// test off `legal_actions`, ends with `Ended` and a report.
    #[test]
    fn a_local_match_plays_to_the_end_and_is_recorded() {
        let dir = temp_dir("recorded");
        let path = dir.join("record.json");
        let record = Some(RecordFile { path: path.clone(), player: "tester".to_string() });
        let mut handle = MatchHandle::start_local(spec(Side::Runner, 3, record)).unwrap();
        assert_eq!(handle.side(), Side::Runner);
        let (last, applied) = play_out(&mut handle, |view| view.legal_actions[0].clone());
        match last {
            MatchMessage::Ended { report, notice, view, .. } => {
                assert!(report.is_some(), "a recorded game reports where it leaves the record");
                assert_eq!(notice, None);
                assert_eq!(view.viewer.side(), Some(Side::Runner), "the final board is the human's own view");
            }
            other => panic!("{other:?}"),
        }
        assert!(applied > 10, "{applied} applied messages: one per action, both seats");
        assert!(handle.is_finished());
        let log = LocalRecord::load(&path).unwrap();
        let (won, drawn, lost) = log.record_against("tester", Side::Runner, &Level::Novice.record_id());
        assert_eq!(won + drawn + lost, 1, "one game in the record");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An undo past something newly seen goes back exactly and costs
    /// nothing: a game against a bot is casual, so it is recorded like any
    /// other and the end has nothing to say about it. This test once
    /// asserted the opposite — that the undo took the game's rating.
    #[test]
    fn an_undone_game_is_recorded_like_any_other() {
        let dir = temp_dir("undone");
        let path = dir.join("record.json");
        let record = Some(RecordFile { path: path.clone(), player: "tester".to_string() });
        let mut handle = MatchHandle::start_local(spec(Side::Runner, 3, record)).unwrap();
        let (mut offered, mut undone, mut before) = (None, false, None);
        let last = loop {
            match handle.wait().expect("the thread is alive until it says Ended") {
                MatchMessage::Back { rewind } => offered = rewind,
                MatchMessage::Awaiting { view } if offered == Some(Rewind::Undo) && !undone => {
                    undone = true;
                    handle.rewind().unwrap();
                    let MatchMessage::Rewound { view: restored, removed, kind, .. } = handle.wait().unwrap() else { panic!("a move was there to undo") };
                    assert_eq!(kind, Rewind::Undo);
                    assert!(removed >= 1);
                    assert_eq!(Some(&restored.runner.clicks), before.as_ref(), "the board the move was made from");
                    assert_ne!(restored.runner.clicks, view.runner.clicks);
                }
                MatchMessage::Awaiting { view } => {
                    before = Some(view.runner.clicks);
                    handle.submit(view.legal_actions[0].clone()).unwrap();
                }
                MatchMessage::Applied { .. } | MatchMessage::Rewound { .. } => {}
                MatchMessage::Rejected { reason } => panic!("{reason}"),
                message @ (MatchMessage::Ended { .. } | MatchMessage::Stalled { .. }) => break message,
                MatchMessage::Coach(_) | MatchMessage::LessonComplete { .. } => unreachable!("a local match is not a lesson"),
                MatchMessage::Snapshot { .. } | MatchMessage::Clock { .. } | MatchMessage::Rated { .. } | MatchMessage::TimeCalled { .. } => unreachable!("a local match sends none of these"),
                MatchMessage::Notice(_) => unreachable!("a rung sends no notice"),
            }
        };
        assert!(undone, "the first legal action is a click sooner or later");
        let MatchMessage::Ended { report, notice, .. } = last else { panic!("{last:?}") };
        assert!(report.is_some());
        assert_eq!(notice, None);
        let (won, drawn, lost) = LocalRecord::load(&path).unwrap().record_against("tester", Side::Runner, &Level::Novice.record_id());
        assert_eq!(won + drawn + lost, 1, "an undone game is in the record");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What a bug report saves replays to the board the person is looking
    /// at, take-backs and all: the header rebuilds the opening, the
    /// entries are both seats' actions, and the one a take-back removed is
    /// gone from the copy as it is from the session. Checked at every
    /// decision, so a mirror that fell behind or kept a taken-back entry
    /// fails at the first one.
    #[test]
    fn the_record_replays_to_the_board_the_person_sees() {
        let mut handle = MatchHandle::start_local(spec(Side::Runner, 11, None)).unwrap();
        let registry = handle.registry().clone();
        let (mut offered, mut taken_back, mut decisions) = (None, 0, 0);
        while decisions < 80 {
            match handle.wait().expect("the thread is alive") {
                MatchMessage::Back { rewind } => offered = rewind,
                MatchMessage::Awaiting { view } => {
                    decisions += 1;
                    let (header, history) = handle.record().expect("a local match keeps its record");
                    assert_eq!(header.bot, Some(RecordedBot::rung(Side::Corp, Level::Novice, header.bot.as_ref().unwrap().style)));
                    let (mut state, _) = header.setup(&registry).expect("the header sets up");
                    for entry in history.entries() {
                        state = netrunner_core::rules::apply_action(&state, &registry, entry.action.clone()).expect("replays").0;
                    }
                    assert_eq!(netrunner_core::view::build_client_view(&state, &registry, Side::Runner), *view, "decision {decisions}");
                    if offered.is_some() && decisions % 7 == 0 {
                        taken_back += 1;
                        handle.rewind().unwrap();
                    } else {
                        handle.submit(view.legal_actions[0].clone()).unwrap();
                    }
                }
                MatchMessage::Applied { .. } | MatchMessage::Rewound { .. } => {}
                MatchMessage::Rejected { reason } => panic!("{reason}"),
                MatchMessage::Ended { .. } | MatchMessage::Stalled { .. } => break,
                MatchMessage::Coach(_) | MatchMessage::LessonComplete { .. } => unreachable!("a local match is not a lesson"),
                MatchMessage::Snapshot { .. } | MatchMessage::Clock { .. } | MatchMessage::Rated { .. } | MatchMessage::TimeCalled { .. } => unreachable!("a local match sends none of these"),
                MatchMessage::Notice(_) => unreachable!("a rung sends no notice"),
            }
        }
        assert!(taken_back >= 2, "the test took {taken_back} moves back; it is about take-backs");
    }

    /// The rejection path: an action the engine refuses comes back as
    /// `Rejected` with the engine's words, and the same seat is still
    /// awaiting — the next legal submit is applied.
    #[test]
    fn a_refused_action_is_reported_and_the_seat_stays_awaiting() {
        let mut handle = MatchHandle::start_local(spec(Side::Corp, 5, None)).unwrap();
        let MatchMessage::Awaiting { view } = handle.wait().unwrap() else { panic!("the Corp mulligans first") };
        handle.submit(PlayerAction::EndTurn).unwrap();
        let MatchMessage::Rejected { reason } = handle.wait().unwrap() else { panic!("an end of turn during the mulligan is illegal") };
        assert!(!reason.is_empty() && !reason.starts_with("Rules("), "the engine's own message: {reason}");
        handle.submit(view.legal_actions[0].clone()).unwrap();
        let MatchMessage::Applied { entry, .. } = handle.wait().unwrap() else { panic!("the legal action was applied") };
        assert_eq!(entry.side, Side::Corp);
        handle.join();
    }

    /// Quitting before turn 3 records nothing; quitting from turn 3 on is
    /// a loss — the terminal's rule, through the same function.
    #[test]
    fn quitting_records_a_loss_only_from_turn_three() {
        let dir = temp_dir("quit");
        let path = dir.join("record.json");
        let record = || Some(RecordFile { path: path.clone(), player: "quitter".to_string() });

        let handle = MatchHandle::start_local(spec(Side::Corp, 7, record())).unwrap();
        handle.join();
        let games = |path: &Path| LocalRecord::load(path).map(|b| b.record_against("quitter", Side::Corp, &Level::Novice.record_id())).unwrap_or((0, 0, 0));
        assert_eq!(games(&path), (0, 0, 0), "nothing before turn 3");

        let mut handle = MatchHandle::start_local(spec(Side::Corp, 7, record())).unwrap();
        loop {
            match handle.wait().unwrap() {
                MatchMessage::Awaiting { view } if view.turn >= 3 => break,
                MatchMessage::Awaiting { view } => handle.submit(view.legal_actions[0].clone()).unwrap(),
                MatchMessage::Applied { .. } | MatchMessage::Back { .. } => {}
                other => panic!("{other:?}"),
            }
        }
        handle.join();
        assert_eq!(games(&path), (0, 0, 1), "a quit from turn 3 is a loss in the record");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Over a whole game from the Runner's chair — where the Corp's turn
    /// asks for pass after pass — the lone pass is found exactly when it
    /// is the only action, and taking it for the person finishes the game.
    #[test]
    fn a_lone_pass_is_taken_only_when_it_is_the_only_action() {
        let mut handle = MatchHandle::start_local(spec(Side::Runner, 3, None)).unwrap();
        let registry = crate::decks::sample_deck_registry();
        let mut lone = 0;
        loop {
            match handle.wait().expect("the thread is alive until it says Ended") {
                MatchMessage::Awaiting { view } => {
                    match lone_pass(&view, &registry) {
                        Some(pass) => {
                            assert_eq!(view.legal_actions, vec![pass.clone()]);
                            lone += 1;
                            handle.submit(pass).unwrap();
                        }
                        None => {
                            assert!(view.legal_actions.len() != 1 || !matches!(view.legal_actions[0], PlayerAction::PassPriority { .. }));
                            handle.submit(view.legal_actions[0].clone()).unwrap();
                        }
                    }
                }
                MatchMessage::Applied { .. } | MatchMessage::Back { .. } | MatchMessage::Rewound { .. } => {}
                MatchMessage::Rejected { reason } => panic!("the lone pass was rejected: {reason}"),
                MatchMessage::Ended { .. } => break,
                MatchMessage::Stalled { reason } => panic!("{reason}"),
                MatchMessage::Coach(_) | MatchMessage::LessonComplete { .. } => unreachable!("a local match is not a lesson"),
                MatchMessage::Snapshot { .. } | MatchMessage::Clock { .. } | MatchMessage::Rated { .. } | MatchMessage::TimeCalled { .. } => unreachable!("a local match sends none of these"),
                MatchMessage::Notice(_) => unreachable!("a rung sends no notice"),
            }
        }
        assert!(lone > 0, "the Runner is asked to pass alone during the Corp's turn");
    }

    /// Over a whole game from the Corp's chair, "no more this run" pressed
    /// at the first window of every run: each pass it takes is legal and
    /// in a run, it never answers a prompt, and it is off again once the
    /// run is — so the next run is pressed for afresh.
    #[test]
    fn the_rest_of_a_run_is_passed_and_the_next_run_asks_again() {
        let registry = crate::decks::sample_deck_registry();
        let (mut pressed, mut passed, mut beside_a_choice) = (0, 0, 0);
        for seed in 0..6 {
        let mut handle = MatchHandle::start_local(spec(Side::Corp, seed, None)).unwrap();
        let mut run_pass = crate::run_pass::RunPass::default();
        loop {
            match handle.wait().expect("the thread is alive until it says Ended") {
                MatchMessage::Awaiting { view } => {
                    run_pass.see(&view);
                    if let Some(pass) = run_pass.pass(&view) {
                        assert!(view.active_run.is_some() && view.pending_decision.is_none());
                        assert!(view.legal_actions.contains(&pass));
                        passed += 1;
                        if lone_pass(&view, &registry).is_none() {
                            beside_a_choice += 1;
                        }
                        handle.submit(pass).unwrap();
                        continue;
                    }
                    if view.active_run.is_none() {
                        assert!(!run_pass.is_on(), "a run pass outlived its run");
                    }
                    if let Some(pass) = run_pass.start(&view) {
                        pressed += 1;
                        handle.submit(pass).unwrap();
                        continue;
                    }
                    // An install before anything else and never a rez, so
                    // the Corp holds unrezzed ICE when the Runner runs and
                    // the pass sits beside a choice. A selection is
                    // confirmed as soon as it can be, or it toggles one
                    // card on and off for ever.
                    let first = &view.legal_actions[0];
                    let action = if view.pending_decision.is_some() {
                        view.legal_actions.iter().find(|action| matches!(action, PlayerAction::ConfirmCardSelection)).unwrap_or(first)
                    } else {
                        let mut actions = view.legal_actions.iter();
                        actions
                            .clone()
                            .find(|action| matches!(action, PlayerAction::InstallCard { .. }))
                            .or_else(|| actions.find(|action| !matches!(action, PlayerAction::RezIce { .. })))
                            .unwrap_or(first)
                    };
                    handle.submit(action.clone()).unwrap();
                }
                MatchMessage::Applied { view, .. } => run_pass.see(&view),
                MatchMessage::Back { .. } | MatchMessage::Rewound { .. } => {}
                MatchMessage::Rejected { reason } => panic!("a run pass was rejected: {reason}"),
                MatchMessage::Ended { .. } => break,
                MatchMessage::Stalled { reason } => panic!("{reason}"),
                MatchMessage::Coach(_) | MatchMessage::LessonComplete { .. } => unreachable!("a local match is not a lesson"),
                MatchMessage::Snapshot { .. } | MatchMessage::Clock { .. } | MatchMessage::Rated { .. } | MatchMessage::TimeCalled { .. } => unreachable!("a local match sends none of these"),
                MatchMessage::Notice(_) => unreachable!("a rung sends no notice"),
            }
        }
        }
        assert!(pressed > 1, "pressed in more than one run: {pressed}");
        assert!(passed > 0 && beside_a_choice > 0, "passed {passed}, {beside_a_choice} of them beside a choice");
    }

    /// The deck's own style is the default and a flag overrides it.
    #[test]
    fn the_style_is_the_flag_else_the_decks_own() {
        let deck = netrunner_core::decks::by_id("discretion_advised").unwrap();
        use netrunner_bots::Plan;
        let own = style_for(None, &deck).unwrap();
        assert_eq!(own, deck.style_label().parse::<Style>().unwrap());
        assert!(own.plans().count() > 1, "Discretion Advised stacks two plans: {own}");
        assert_eq!(style_for(Some(Style::of(Plan::Glacier)), &deck).unwrap(), Style::of(Plan::Glacier));
    }
}

#[cfg(test)]
mod lesson_tests {
    use super::*;
    use netrunner_core::cards::register_playable_cards;
    use netrunner_core::tutorial::embedded_lessons;

    /// Every lesson plays to its outro through the handle, choosing each
    /// step's solution from the coaching's `allowed` — the session crate's
    /// completability gate, driven through the channels a board uses. The
    /// coaching always arrives just ahead of the view it belongs to and
    /// only ever narrows it, and the record replays onto the stacked decks
    /// the lesson was played on: a record that set up shuffled would not
    /// reach the learner's board.
    #[test]
    fn every_lesson_plays_to_its_outro_through_the_handle_and_its_record_replays() {
        let mut registry = CardRegistry::new();
        register_playable_cards(&mut registry);
        let registry = Arc::new(registry);
        for lesson in embedded_lessons() {
            let id = lesson.id.clone();
            let steps = lesson.steps.clone();
            let side = lesson.side;
            let mut handle = MatchHandle::start_lesson(Arc::clone(&registry), lesson, 0).unwrap_or_else(|e| panic!("{id}: {e}"));
            let mut coaching: Option<Coaching> = None;
            let mut decisions = 0;
            let last = loop {
                match handle.wait().unwrap_or_else(|| panic!("{id}: the thread went silent")) {
                    MatchMessage::Coach(words) => {
                        assert!(coaching.is_none(), "{id}: two coachings without a decision between them");
                        coaching = Some(words);
                    }
                    MatchMessage::Awaiting { view } => {
                        decisions += 1;
                        assert!(decisions < 500, "{id}: no end in sight");
                        let words = coaching.take().unwrap_or_else(|| panic!("{id}: a decision with no coaching ahead of it"));
                        assert!(words.allowed.iter().all(|action| view.legal_actions.contains(action)), "{id}: the coaching widened the list");
                        let solution = &steps[words.step - 1].solution;
                        let action = solution.iter().find(|action| words.allowed.contains(action)).cloned().unwrap_or_else(|| panic!("{id} step {}: no solution allowed", words.step));
                        handle.submit(action).unwrap();
                    }
                    MatchMessage::Applied { .. } => {}
                    message @ (MatchMessage::LessonComplete { .. } | MatchMessage::Ended { .. } | MatchMessage::Stalled { .. }) => break message,
                    other => panic!("{id}: a lesson sent {other:?}"),
                }
            };
            let MatchMessage::LessonComplete { view, outro } = last else { panic!("{id}: ended with {last:?}") };
            assert!(!outro.is_empty(), "{id}: no outro");
            assert!(handle.is_finished());
            let (header, history) = handle.record().expect("a local match keeps its record");
            assert!(matches!(header.order, netrunner_core::rules::DeckOrder::Fixed { .. }), "{id}: the record forgot the stacked decks");
            let (mut state, _) = header.setup(&registry).unwrap();
            for entry in history.entries() {
                state = netrunner_core::rules::apply_action(&state, &registry, entry.action.clone()).unwrap_or_else(|e| panic!("{id}: the record does not replay: {e}")).0;
            }
            assert_eq!(netrunner_core::view::build_client_view(&state, &registry, side), *view, "{id}: the record replays to another board");
        }
    }

    /// A lesson takes nothing back: it never offers one, and a take-back
    /// asked for anyway is refused with the learner still on the step.
    #[test]
    fn a_lesson_refuses_a_take_back() {
        let mut registry = CardRegistry::new();
        register_playable_cards(&mut registry);
        let lesson = embedded_lessons().into_iter().next().unwrap();
        let mut handle = MatchHandle::start_lesson(Arc::new(registry), lesson, 0).unwrap();
        loop {
            match handle.wait().unwrap() {
                MatchMessage::Awaiting { .. } => break,
                MatchMessage::Back { .. } => panic!("a lesson offered a take-back"),
                _ => {}
            }
        }
        handle.rewind().unwrap();
        assert!(matches!(handle.wait(), Some(MatchMessage::Rejected { .. })));
    }

    /// A view of a fresh game from `side`'s chair, for the feed.
    fn view_for(side: Side) -> Box<ClientView> {
        let registry = crate::decks::sample_deck_registry();
        let corp = netrunner_core::decks::by_id("discretion_advised").unwrap().to_deck();
        let runner = netrunner_core::decks::by_id("stolen_goods").unwrap().to_deck();
        let (state, _) = GameState::setup(&corp, &runner, &registry, 1).unwrap();
        Box::new(netrunner_core::view::build_client_view(&state, &registry, side))
    }

    fn entry() -> Box<PublicHistoryEntry> {
        Box::new(PublicHistoryEntry {
            turn_number: 1,
            side: Side::Corp,
            action: netrunner_core::rules::PublicAction::Visible(PlayerAction::KeepHand),
            events: Vec::new(),
        })
    }

    fn fed(feed: &mut Feed, message: ServerMessage) -> Vec<MatchMessage> {
        let mut out = Vec::new();
        feed.message(message, &mut out);
        out
    }

    /// The host's opening view has no action behind it and is shown as it
    /// stands; after it, a view waits for its log entry, and the two are
    /// one `Applied` — then an `Awaiting`, when the view lists an action.
    #[test]
    fn a_view_waits_for_its_entry_and_the_first_is_a_snapshot() {
        let mut feed = Feed::new();
        let corp = view_for(Side::Corp);
        assert!(!corp.legal_actions.is_empty(), "the Corp decides on its hand first");
        let out = fed(&mut feed, ServerMessage::StateUpdate(corp.clone()));
        assert!(matches!(&out[..], [MatchMessage::Snapshot { .. }, MatchMessage::Awaiting { .. }]), "{out:?}");

        assert!(fed(&mut feed, ServerMessage::StateUpdate(corp.clone())).is_empty(), "held until its entry");
        let out = fed(&mut feed, ServerMessage::ActionLog(entry()));
        assert!(matches!(&out[..], [MatchMessage::Applied { .. }, MatchMessage::Awaiting { .. }]), "{out:?}");

        // The Runner is asked nothing while the Corp decides.
        let mut runner = Feed::new();
        let out = fed(&mut runner, ServerMessage::StateUpdate(view_for(Side::Runner)));
        assert!(matches!(&out[..], [MatchMessage::Snapshot { .. }]), "{out:?}");
    }

    /// A place taken back is passed on ahead of the host's fresh view, so
    /// that view is shown at once rather than held for an entry that
    /// never comes — the seat would otherwise wait on a board nobody was
    /// asked about.
    #[test]
    fn the_view_after_a_reconnect_is_a_snapshot() {
        let mut feed = Feed::new();
        let view = view_for(Side::Corp);
        fed(&mut feed, ServerMessage::StateUpdate(view.clone()));
        let token = uuid::Uuid::new_v4();
        let rejoined = ServerMessage::MatchJoined { match_id: token, assigned_side: Side::Corp, session_token: token, corp_deck: String::new(), runner_deck: String::new() };
        assert!(fed(&mut feed, rejoined).is_empty());
        let out = fed(&mut feed, ServerMessage::StateUpdate(view));
        assert!(matches!(&out[..], [MatchMessage::Snapshot { .. }, MatchMessage::Awaiting { .. }]), "{out:?}");
    }

    /// The end names the last board, and a connection that closes after it
    /// says nothing more; one that closes before it stops the match with
    /// the reason.
    #[test]
    fn the_end_carries_the_last_view_and_a_close_before_it_is_a_stall() {
        let mut feed = Feed::new();
        assert!(matches!(feed.closed("gone".into()), Some(MatchMessage::Stalled { reason }) if reason == "gone"));
        fed(&mut feed, ServerMessage::StateUpdate(view_for(Side::Corp)));
        fed(&mut feed, ServerMessage::StateUpdate(view_for(Side::Corp)));
        let out = fed(&mut feed, ServerMessage::GameEnded { winner: Some(Side::Runner), reason: GameEndReason::Surrender });
        assert!(matches!(&out[..], [MatchMessage::Ended { winner: Some(Side::Runner), report: None, .. }]), "{out:?}");
        assert!(feed.closed("gone".into()).is_none(), "the match is over; the socket closing is not news");
        let out = fed(&mut Feed::new(), ServerMessage::DecisionClock { side: Side::Corp, remaining: Duration::from_secs(9) });
        assert!(matches!(&out[..], [MatchMessage::Clock { side: Side::Corp, .. }]));
    }

    /// The host's offer is passed on as it stands, and a take-back is the
    /// restored view and then the host's word — one `Rewound`, as an
    /// action is one `Applied` — followed by an `Awaiting` when the
    /// restored view lists an action, whichever seat's move it was.
    #[test]
    fn a_take_back_at_a_host_is_the_restored_view_and_then_the_word() {
        let mut feed = Feed::new();
        fed(&mut feed, ServerMessage::StateUpdate(view_for(Side::Corp)));
        let out = fed(&mut feed, ServerMessage::Back { rewind: Some(Rewind::Free) });
        assert!(matches!(&out[..], [MatchMessage::Back { rewind: Some(Rewind::Free) }]), "{out:?}");
        assert!(fed(&mut feed, ServerMessage::StateUpdate(view_for(Side::Corp))).is_empty(), "the restored view waits for the word");
        let out = fed(&mut feed, ServerMessage::TakenBack { by: Side::Runner, removed: 2, kind: Rewind::Undo });
        assert!(matches!(&out[..], [MatchMessage::Rewound { removed: 2, kind: Rewind::Undo, by: Side::Runner, .. }, MatchMessage::Awaiting { .. }]), "{out:?}");
        let out = fed(&mut feed, ServerMessage::Back { rewind: None });
        assert!(matches!(&out[..], [MatchMessage::Back { rewind: None }]), "{out:?}");
    }

    /// The server's rating arrives after the end and is passed on after it,
    /// for the end panel to add.
    #[test]
    fn a_rating_after_the_end_is_passed_on() {
        let mut feed = Feed::new();
        fed(&mut feed, ServerMessage::StateUpdate(view_for(Side::Corp)));
        fed(&mut feed, ServerMessage::GameEnded { winner: Some(Side::Corp), reason: GameEndReason::Surrender });
        let rating = |rating| netrunner_protocol::Rating { rating, deviation: 300.0, volatility: 0.06 };
        let receipt = netrunner_identity::Identity::from_secret([1; 32]).sign(b"t", String::new());
        let out = fed(&mut feed, ServerMessage::Rated { receipt: Box::new(receipt), before: rating(1500.0), after: rating(1600.0) });
        assert!(matches!(&out[..], [MatchMessage::Rated { after, .. }] if after.rating == 1600.0), "{out:?}");
    }

    /// A seat at a real host, through the handle a board holds: the host's
    /// opening view, then an `Applied` per action with an `Awaiting`
    /// whenever the seat has something to do — the local match's messages
    /// — with no record to keep and no move to take back. Leaving concedes,
    /// and the host lets the match go.
    #[test]
    fn a_seat_at_a_host_plays_through_the_same_messages() {
        use netrunner_server::serve::{ServeOptions, Server};
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().unwrap();
        let url = runtime.block_on(async {
            let options = ServeOptions { seed: Some(1), ..ServeOptions::default() };
            let server = Server::bind("127.0.0.1:0", options).await.unwrap();
            let url = format!("ws://{}", server.local_addr().unwrap());
            tokio::spawn(server.run());
            url
        });
        // A bot sits only in a friend lobby that lets bots in: one is
        // made by a connection kept attached for the game.
        let (_maker, lobby) = runtime.block_on(async {
            use crate::connection::{Goal, Who};
            use crate::remote::AttachedEvent;
            let mut maker = crate::remote::spawn(url.clone(), Goal::Attach(Who { player_name: "maker".into(), credentials: None }));
            while !matches!(maker.next().await, Some(AttachedEvent::Attached(_))) {}
            maker.create_lobby("bots".into(), netrunner_core::format::NsgFormat::Startup, None, true);
            loop {
                if let Some(AttachedEvent::LobbyJoined(lobby)) = maker.next().await {
                    break (maker, lobby.id);
                }
            }
        });
        let hello = crate::remote::seat("tester", lobby, None, netrunner_core::decks::by_id("brick_stack").expect("a built-in deck"))
            .against(netrunner_protocol::Opponent::Bot { level: netrunner_bots::Level::Elite, style: None });
        let joined = runtime.block_on(async { crate::remote::connect(crate::remote::seek(url.clone(), hello), |_| {}).await }).unwrap();
        let registry = Arc::new(crate::decks::sample_deck_registry());
        let mut handle = MatchHandle::start_remote(registry, joined, Side::Runner).unwrap();
        assert_eq!((handle.side(), handle.viewer(), handle.is_remote()), (Side::Corp, Viewer::Player(Side::Corp), true), "a player sits in their seat's chair");
        assert!(handle.record().is_none(), "the host keeps the record");
        assert_eq!(handle.link(), Some(Link::Up));
        assert!(matches!(handle.wait(), Some(MatchMessage::Snapshot { .. })), "the host's opening view");

        // Forty actions, and one of the Corp's own taken back once the
        // host offers it: a bot's lobby is unrated, so the undo past the
        // free line is offered too, and the host's `Back` says so.
        let (mut applied, mut offered, mut asked, mut rewound) = (0, None, false, false);
        while applied < 40 || !rewound {
            assert!(applied < 400, "the host never offered a move of the Corp's own back");
            match handle.wait().expect("the match runs on") {
                MatchMessage::Back { rewind } => offered = rewind,
                MatchMessage::Awaiting { .. } if offered.is_some() && !rewound && !asked => {
                    asked = true;
                    handle.rewind().unwrap();
                }
                MatchMessage::Awaiting { view } => handle.submit(view.legal_actions[0].clone()).unwrap(),
                MatchMessage::Applied { entry, view } => {
                    applied += 1;
                    assert_eq!(view.viewer, Viewer::Player(Side::Corp));
                    assert!(entry.turn_number <= view.turn.max(1), "an entry travels with the view it left");
                }
                MatchMessage::Rewound { view, removed, by, .. } => {
                    assert!(asked && !rewound, "a take-back nobody asked for");
                    assert_eq!((by, view.viewer), (Side::Corp, Viewer::Player(Side::Corp)));
                    assert!(removed >= 1, "the move taken back was in the log");
                    rewound = true;
                }
                MatchMessage::Rejected { reason } if asked && !rewound => panic!("the host offered a take-back and refused it: {reason}"),
                // The first action is an idle seat's at times, and the
                // host may have moved on before it arrived.
                MatchMessage::Rejected { .. } | MatchMessage::Clock { .. } | MatchMessage::Snapshot { .. } => {}
                other => panic!("not a message of a game in progress: {other:?}"),
            }
        }
        drop(handle);
        let dropped = std::time::Instant::now();
        let running = || runtime.block_on(crate::remote::list_matches(&url)).unwrap().0;
        while !running().is_empty() {
            if dropped.elapsed() > Duration::from_secs(10) {
                // It failed once on a macOS runner and never here, so the
                // failure says which of two things happened: the match
                // ends at the reconnect grace — the host never read the
                // concession and let the seat go as a disconnect — or it
                // outlives that too, and the host is stuck.
                let still = running();
                let grace = netrunner_server::DEFAULT_RECONNECT_GRACE + Duration::from_secs(10);
                while !running().is_empty() && dropped.elapsed() < grace {
                    std::thread::sleep(Duration::from_millis(200));
                }
                match running().is_empty() {
                    true => panic!("the conceded match ran past 10s and ended {:?} after the drop, at the reconnect grace: the host never read the concession ({still:?})", dropped.elapsed()),
                    false => panic!("the conceded match outlived the reconnect grace: the host is stuck ({still:?})"),
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
