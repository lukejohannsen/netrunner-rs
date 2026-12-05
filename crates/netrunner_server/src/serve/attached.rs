//! An attached connection (`ClientMessage::Attach`): one task per socket
//! that stays for as long as the socket does, carrying the player between
//! lobbies, into a game and back (Phase 4 §7, decided 26 September 2026).
//!
//! **No deck until a game is looked for.** Attaching, listing, making and
//! joining lobbies take a name and nothing else; a deck — one for a chair
//! chosen, one for each side for a random chair — rides on `Seek`, and a
//! player chooses afresh for every game from whatever decks their client
//! holds, without reconnecting.
//!
//! **A match never holds the socket.** Seeking hands the lobby a
//! `PlayerSlot` of this task's own channels, so the match talks to the
//! task and the task to the socket. That is what lets the connection
//! outlive the game: when the match lets go of the seat its channel
//! closes, and the task — still holding the socket — sends `BackInLobby`.
//!
//! **What a dropped socket costs.** A seek is withdrawn with the socket,
//! and the lobby's count forgets it; a seat in a game is kept for the
//! reconnect grace, as any seat is, and `Resume` with its token attaches
//! a new socket to it (`serve::handle_connection`), which goes back to
//! the lobby when the game ends.

use super::*;

/// Organized Play Policies 2.5.8: an intentional draw is agreed within five
/// minutes of the round starting.
const DRAW_WINDOW: u64 = 5 * 60;

/// A seek or a seat: the channels the lobby's slot, and then the match,
/// talks through.
pub(super) struct Playing {
    /// The seat's token, off `Queued` or `MatchJoined` as they pass;
    /// what a cancel takes off the queue.
    pub(super) token: Uuid,
    /// What the lobby and the match send this player.
    pub(super) out: mpsc::UnboundedReceiver<ServerMessage>,
    /// What this player sends the match.
    pub(super) into: mpsc::UnboundedSender<ClientMessage>,
    /// The lobby the game was found in, returned to after it.
    pub(super) lobby: String,
}

/// Where a connection is.
struct Attached {
    shared: Shared,
    /// This connection in `Registry::attached`, for what is pushed to it
    /// unasked and for leaving its own answer out of a push.
    link: Uuid,
    player_name: String,
    /// The key this socket proved before attaching, if it did.
    key: Option<PublicKey>,
    tx: mpsc::UnboundedSender<ServerMessage>,
    /// The lobby this connection is in, by id.
    lobby: Option<String>,
    /// Seated in a match: set when its `MatchJoined` passes.
    in_match: bool,
}

/// What woke the task.
enum Woke {
    Client(Option<ClientMessage>),
    Match(Option<ServerMessage>),
}

/// The next message from the lobby or the match, or never when there is
/// neither.
async fn from_play(playing: &mut Option<Playing>) -> Option<ServerMessage> {
    match playing {
        Some(playing) => playing.out.recv().await,
        None => std::future::pending().await,
    }
}

/// Runs an attached connection until its socket goes. `resumed` is a seat
/// taken back by `Resume`, already reattached to its match.
pub(super) async fn run(
    shared: Shared,
    player_name: String,
    key: Option<PublicKey>,
    tx: mpsc::UnboundedSender<ServerMessage>,
    mut rx: mpsc::UnboundedReceiver<ClientMessage>,
    resumed: Option<Playing>,
) {
    let link = Uuid::new_v4();
    shared.lock().attached.insert(link, AttachedLink { key, tx: tx.clone() });
    let mut conn = Attached { shared, link, player_name, key, tx, lobby: None, in_match: resumed.is_some() };
    let mut playing = resumed;
    match &playing {
        Some(seat) => {
            let lobby = seat.lobby.clone();
            conn.enter(lobby);
        }
        None => {
            let lobbies = conn.shared.lock().open_lobbies(&conn.shared.options);
            conn.send(ServerMessage::Attached { lobbies });
        }
    }
    loop {
        let woke = tokio::select! {
            message = rx.recv() => Woke::Client(message),
            message = from_play(&mut playing) => Woke::Match(message),
        };
        match woke {
            Woke::Client(None) => break,
            Woke::Client(Some(message)) => conn.on_client(message, &mut playing).await,
            Woke::Match(Some(message)) => conn.on_match(message, &mut playing),
            Woke::Match(None) => {
                if !conn.play_ended(&mut playing) {
                    break;
                }
            }
        }
    }
    // The socket is gone. A seek goes with it; a seat stays with its
    // match for the grace, which starts when `playing` drops here.
    if let Some(seek) = playing.take().filter(|_| !conn.in_match) {
        conn.withdraw(seek.token);
    }
    conn.leave_lobby();
    conn.shared.lock().attached.remove(&conn.link);
}

impl Attached {
    fn send(&self, message: ServerMessage) {
        let _ = self.tx.send(message);
    }

    /// Async for the profile and the ladder, which read the store; the
    /// registry lock is never held across one of their awaits.
    async fn on_client(&mut self, message: ClientMessage, playing: &mut Option<Playing>) {
        match message {
            // In a game, the game's messages go to the game and nothing
            // else is answered: the lobby is where the player returns.
            ClientMessage::SubmitAction(_) | ClientMessage::Surrender | ClientMessage::TakeBack => {
                if let Some(seat) = playing.as_ref().filter(|_| self.in_match) {
                    let _ = seat.into.send(message);
                }
            }
            ClientMessage::ListLobbies => {
                let lobbies = self.shared.lock().open_lobbies(&self.shared.options);
                self.send(ServerMessage::Lobbies { lobbies });
            }
            ClientMessage::ListMatches => {
                let list = self.shared.match_list();
                self.send(list);
            }
            ClientMessage::CreateLobby { name, format, password, bots } => {
                if playing.is_some() {
                    return self.send(ServerMessage::LobbyRefused { reason: BUSY.into() });
                }
                match self.create(name, format, password, bots) {
                    Ok(id) => self.move_to(id),
                    Err(reason) => self.send(ServerMessage::LobbyRefused { reason }),
                }
            }
            ClientMessage::JoinLobby { lobby, password } => {
                let lobby = lobby_id_as_typed(&lobby);
                if playing.is_some() {
                    return self.send(ServerMessage::LobbyRefused { reason: BUSY.into() });
                }
                match self.admits(&lobby, password.as_deref()) {
                    Ok(()) => self.move_to(lobby),
                    Err(reason) => self.send(ServerMessage::LobbyRefused { reason }),
                }
            }
            ClientMessage::LeaveLobby => {
                if playing.is_some() {
                    return self.send(ServerMessage::LobbyRefused { reason: BUSY.into() });
                }
                self.leave_lobby();
                self.send(ServerMessage::LobbyLeft);
            }
            ClientMessage::Seek { chair, opponent } => {
                if playing.is_some() {
                    return self.send(ServerMessage::SeekRefused { reason: "already looking for a game, or playing one: cancel first".into() });
                }
                match self.seek(chair, opponent) {
                    Ok(seek) => *playing = Some(seek),
                    Err(reason) => self.send(ServerMessage::SeekRefused { reason }),
                }
            }
            ClientMessage::CancelSeek => {
                if let Some(seek) = playing.take_if(|_| !self.in_match) {
                    self.withdraw(seek.token);
                    self.send(ServerMessage::SeekCancelled);
                }
            }
            // Asked when the client attaches and after every game, for
            // the Server page's line (Phase 4 §7 stage 5, §10).
            ClientMessage::MyProfile => {
                let profile = self.shared.profile_of(self.key).await;
                self.send(profile);
            }
            ClientMessage::SetProfile { title, badge } => {
                let answer = self.shared.set_worn(self.key, title, badge).await;
                self.send(answer);
            }
            ClientMessage::Ladder { format } => {
                let ladder = self.shared.ladder_of(format).await;
                self.send(ladder);
            }
            ClientMessage::SeatSigned { signature } => {
                if let Some(seat) = playing.as_ref().filter(|_| self.in_match) {
                    self.shared.accept_commitment(seat.token, signature);
                }
            }
            // Tournaments (Phase 4 §7 stage 6a): held by a daemon that
            // keeps things, made and entered by proved keys.
            ClientMessage::CreateTournament { name, format } => match self.create_tournament(name, format) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::ListTournaments => {
                let tournaments = self.shared.lock().tournaments.list();
                self.send(ServerMessage::Tournaments { tournaments });
            }
            ClientMessage::Register { tournament, corp, runner, salt, statement } => match self.register(&tournament, *corp, *runner, salt, statement) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::Unregister { tournament } => match self.unregister(&tournament) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            // The rounds (Phase 4 §7 stage 6b): the organizer's to begin,
            // record and end; a table's seat anyone paired may take.
            ClientMessage::BeginRound { tournament } => match self.begin_round(&tournament) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::FinishTournament { tournament } => match self.finish_tournament(&tournament) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::CancelTournament { tournament } => match self.cancel_tournament(&tournament) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::OfferDraw { tournament } => match self.offer_draw(&tournament) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::RecordResult { tournament, table, outcome } => match self.record_result(&tournament, table, outcome) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            // The cut (Phase 4 §7 stage 6d): the organizer's to begin, the
            // higher seed's side to pick, the opponent's lists to read.
            ClientMessage::BeginCut { tournament, size, elimination } => match self.begin_cut(&tournament, size as usize, elimination) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::PickSide { tournament, game, role } => match self.pick_side(&tournament, game, role) {
                Ok(tournament) => self.send(ServerMessage::Tournament { tournament }),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::ReadLists { tournament } => match self.read_lists(&tournament) {
                Ok(lists) => self.send(lists),
                Err(reason) => self.send(ServerMessage::TournamentRefused { reason }),
            },
            ClientMessage::Sit { tournament, seed_commitment, nonce } => {
                if playing.is_some() {
                    return self.send(ServerMessage::SeekRefused { reason: "already looking for a game, or playing one: cancel first".into() });
                }
                match self.sit(&tournament, &seed_commitment, nonce) {
                    Ok(seat) => *playing = Some(seat),
                    Err(reason) => self.send(ServerMessage::SeekRefused { reason }),
                }
            }
            // Events (Phase 4 §11): held and closed by an operator's key,
            // entered and left by any proved key.
            ClientMessage::ListEvents => {
                let events = self.list_events();
                self.send(events);
            }
            ClientMessage::HoldEvent { event } => match self.hold_event(event) {
                Ok(event) => self.send(ServerMessage::Event { event }),
                Err(reason) => self.send(ServerMessage::EventRefused { reason }),
            },
            ClientMessage::CloseEvent { event } => match self.close_event(&event) {
                Ok(event) => self.send(ServerMessage::Event { event }),
                Err(reason) => self.send(ServerMessage::EventRefused { reason }),
            },
            ClientMessage::EnterEvent { event } => match self.enter_event(&event) {
                Ok(event) => self.send(ServerMessage::Event { event }),
                Err(reason) => self.send(ServerMessage::EventRefused { reason }),
            },
            ClientMessage::QuitEvent { event } => match self.quit_event(&event) {
                Ok(event) => self.send(ServerMessage::Event { event }),
                Err(reason) => self.send(ServerMessage::EventRefused { reason }),
            },
            // An operator's tools (Phase 4 §12).
            ClientMessage::Admin(request) => {
                let answer = match self.admin(request).await {
                    Ok(answer) => ServerMessage::Admin(answer),
                    Err(reason) => ServerMessage::AdminRefused { reason },
                };
                self.send(answer);
            }
            // A key is proved before attaching, never after.
            ClientMessage::Attach { .. } | ClientMessage::Resume { .. } | ClientMessage::Spectate { .. } | ClientMessage::Identify { .. } | ClientMessage::Prove { .. } => {}
        }
    }

    /// A message from the lobby or the match, on its way to the socket.
    fn on_match(&mut self, message: ServerMessage, playing: &mut Option<Playing>) {
        match &message {
            ServerMessage::Queued { session_token, .. } | ServerMessage::MatchJoined { session_token, .. } => {
                if let Some(seat) = playing.as_mut() {
                    seat.token = *session_token;
                }
                self.in_match |= matches!(message, ServerMessage::MatchJoined { .. });
            }
            // Refused before it was paired (the server at its match cap):
            // a refused seek, not a refused connection.
            ServerMessage::ConnectRejected { reason } if !self.in_match => {
                return self.send(ServerMessage::SeekRefused { reason: reason.clone() });
            }
            _ => {}
        }
        self.send(message);
    }

    /// The lobby or the match let go. Returns whether the connection goes
    /// on: not when the seat was taken over by a newer socket (`Resume`),
    /// which is the one that plays on.
    fn play_ended(&mut self, playing: &mut Option<Playing>) -> bool {
        let Some(seat) = playing.take() else { return true };
        if !self.in_match {
            // Withdrawn by the server — refused, or swept — rather than by
            // this connection, which clears `playing` before it withdraws.
            return true;
        }
        let taken_over = self.shared.lock().seats.get(&seat.token).is_some_and(|ticket| ticket.handle.is_live());
        if taken_over {
            return false;
        }
        self.in_match = false;
        let lobby = self.lobby.as_ref().and_then(|id| self.shared.lock().lobby_info(id, &self.shared.options));
        self.send(ServerMessage::BackInLobby { lobby });
        true
    }

    /// Checks `chair`'s decks against the lobby's format and `opponent`
    /// against what the lobby offers, and puts this player in its queue —
    /// or, for a bot, straight into a game.
    fn seek(&mut self, chair: Chair, opponent: Opponent) -> Result<Playing, String> {
        let Some(lobby) = self.lobby.clone() else { return Err("join a lobby first".into()) };
        let info = self.shared.lock().lobby_info(&lobby, &self.shared.options).ok_or("that lobby has gone")?;
        let format = info.format;
        // An event's pool takes an entrant's seek alone, and holds the
        // decks to its rule beyond the format (Phase 4 §11).
        let rule = match event_code(&lobby) {
            Some(code) => self.event_terms(code)?,
            None => None,
        };
        let check = |deck: &DeckFile, side: Side| -> Result<(), String> {
            if deck.side != side {
                return Err(format!("{:?} is a {:?} deck, not a {side:?} one", deck.name, deck.side));
            }
            deck.validate(&self.shared.cards, format).map(drop).map_err(|error| format!("your deck {:?} is not legal in {format:?}: {error}", deck.name))?;
            match rule.as_ref().and_then(|rule| deck.rule_problem(&self.shared.cards, rule)) {
                Some(problem) => Err(format!("your {side:?} deck: {problem}")),
                None => Ok(()),
            }
        };
        let (deck, random, prefer) = match chair {
            Chair::Corp(deck) => {
                check(&deck, Side::Corp)?;
                (Some(deck), None, None)
            }
            Chair::Runner(deck) => {
                check(&deck, Side::Runner)?;
                (Some(deck), None, None)
            }
            Chair::Either { corp, runner, prefer } => {
                check(&corp, Side::Corp)?;
                check(&runner, Side::Runner)?;
                (None, Some((corp, runner)), prefer)
            }
        };
        if let Opponent::Bot { level, .. } = opponent
            && !info.bots.contains(&level)
        {
            return Err(match info.mode {
                QueueMode::Ranked | QueueMode::Casual => "a bot sits only in a friend lobby that allows one: make one, or look for a person here".to_string(),
                QueueMode::Event => "an event is between people: no bot sits in its pool".to_string(),
                QueueMode::Friends if info.bots.is_empty() && self.shared.options.bots.is_empty() => "this server offers no bot".to_string(),
                QueueMode::Friends if info.bots.is_empty() && !self.shared.lock().bots_in(format) => format!("this server offers no bot in {format:?}"),
                QueueMode::Friends if info.bots.is_empty() => "this lobby's maker kept bots out of it".to_string(),
                QueueMode::Friends => format!("this server offers no {level} bot"),
            });
        }
        let (out_tx, out) = mpsc::unbounded_channel::<ServerMessage>();
        let (into, into_rx) = mpsc::unbounded_channel::<ClientMessage>();
        let slot = PlayerSlot::Channel { tx: out_tx.clone(), rx: into_rx };
        let token = Uuid::new_v4();
        match opponent {
            Opponent::Person => {
                let newcomer = PendingHuman { token, link: self.link, player_name: self.player_name.clone(), key: self.key, lobby: lobby.clone(), format, deck, random, prefer, since: unix_now(), tx: out_tx, slot };
                enqueue_or_pair(&self.shared, newcomer);
            }
            // A bot sits opposite whatever chair was chosen: for either,
            // the one preferred, or a coin, since there is no second
            // player to balance against.
            Opponent::Bot { level, style } => {
                let deck = match (deck, random) {
                    (Some(deck), _) => deck,
                    (None, Some((corp, runner))) => match prefer {
                        Some(Side::Corp) => corp,
                        Some(Side::Runner) => runner,
                        None if rand::random::<bool>() => corp,
                        None => runner,
                    },
                    (None, None) => unreachable!("every chair brings a deck"),
                };
                seat_vs_bot(&self.shared, level, style, self.player_name.clone(), format, deck, lobby.clone(), out_tx, slot);
            }
        }
        Ok(Playing { token, out, into, lobby })
    }

    /// Takes this connection's seek off its lobby's queue — or its seat
    /// off the tournament table it was waiting at.
    fn withdraw(&self, token: Uuid) {
        let mut registry = self.shared.lock();
        registry.waiting.retain(|waiter| waiter.token != token);
        registry.tables.retain(|_, state| !matches!(state, TableState::Waiting(seated) if seated.token == token));
        if let Some(id) = &self.lobby {
            registry.forget_if_empty(id);
        }
    }

    /// Whether lobby `id` lets this connection in.
    fn admits(&self, id: &str, password: Option<&str>) -> Result<(), String> {
        let registry = self.shared.lock();
        if let Some(lobby) = registry.player_lobbies.get(id) {
            return match (&lobby.password, password) {
                (None, _) => Ok(()),
                (Some(wanted), Some(given)) if wanted == given => Ok(()),
                (Some(_), None) => Err(format!("lobby {id} asks for a password")),
                (Some(_), Some(_)) => Err(format!("that is not lobby {id}'s password")),
            };
        }
        match registry.lobby_info(id, &self.shared.options) {
            Some(_) => Ok(()),
            None => Err(format!("there is no lobby {id} on this server")),
        }
    }

    /// Makes a friend queue, returning its code.
    fn create(&self, name: String, format: NsgFormat, password: Option<String>, bots: bool) -> Result<String, String> {
        let name: String = name.trim().chars().take(MAX_LOBBY_NAME).collect();
        if name.is_empty() {
            return Err("a lobby needs a name".into());
        }
        if !self.shared.options.formats.contains(&format) {
            return Err(format!("this server has no {format:?} lobby to offer"));
        }
        let password = password.map(|password| password.trim().to_string()).filter(|password| !password.is_empty());
        let mut registry = self.shared.lock();
        let id = loop {
            let id = lobby_code();
            if !registry.player_lobbies.contains_key(&id) {
                break id;
            }
        };
        registry.player_lobbies.insert(id.clone(), PlayerLobby { name, format, password, bots });
        Ok(id)
    }

    /// Leaves the lobby this connection is in for `id`, and says so.
    fn move_to(&mut self, id: String) {
        self.leave_lobby();
        self.enter(id.clone());
        let info = self.shared.lock().lobby_info(&id, &self.shared.options);
        if let Some(lobby) = info {
            self.send(ServerMessage::LobbyJoined { lobby });
        }
    }

    fn enter(&mut self, id: String) {
        self.shared.lock().members.entry(id.clone()).or_default().push(super::Member { link: self.link, name: self.player_name.clone() });
        self.lobby = Some(id);
    }

    fn leave_lobby(&mut self) {
        let Some(id) = self.lobby.take() else { return };
        let mut registry = self.shared.lock();
        if let Some(members) = registry.members.get_mut(&id) {
            members.retain(|member| member.link != self.link);
        }
        registry.forget_if_empty(&id);
    }
}

/// Why a lobby cannot be changed right now.
const BUSY: &str = "cancel the game you are looking for, or finish the one you are playing, first";

/// The longest name a player's lobby may have.
const MAX_LOBBY_NAME: usize = 40;

/// A lobby id as a person typed it: a server's queue in any case
/// (`Casual-Startup`, `casual-startup`), a friend queue's code in any case
/// (`k7m2qx`), with the spaces around it gone.
impl Attached {
    /// A tournament of this key's, on a daemon that keeps things.
    fn create_tournament(&self, name: String, format: NsgFormat) -> Result<TournamentInfo, String> {
        let organizer = self.key.ok_or("a tournament is run by a key: prove one before attaching")?;
        if self.shared.options.data_dir.is_none() {
            return Err("this server keeps nothing between runs, so it cannot hold a tournament".into());
        }
        let name: String = name.trim().chars().take(MAX_LOBBY_NAME).collect();
        if name.is_empty() {
            return Err("a tournament needs a name".into());
        }
        if !self.shared.options.formats.contains(&format) {
            return Err(format!("this server does not play {format:?}"));
        }
        let mut registry = self.shared.lock();
        let id = loop {
            let id = lobby_code();
            if !registry.tournaments.0.contains_key(&id) {
                break id;
            }
        };
        let tournament = Tournament { name, format, organizer, created_at: unix_now(), state: TournamentState::Registering, entrants: Vec::new(), seeding: Vec::new(), rounds: Vec::new(), dropped: Vec::new(), draw_offers: Vec::new(), clock: None, seeds: Vec::new(), prizes: Vec::new(), cut: None, lists_read: Vec::new() };
        let info = tournament.info(&id);
        registry.tournaments.0.insert(id.clone(), tournament);
        self.shared.save_tournament(&registry, &id);
        Ok(info)
    }

    /// This key's entry in a tournament: the statement checked against
    /// the key, the server, the tournament and the decks sent, and the
    /// decks against the tournament's format, before any of it is kept.
    fn register(&self, id: &str, corp: DeckFile, runner: DeckFile, salt: String, statement: Signed) -> Result<TournamentInfo, String> {
        let key = self.key.ok_or("registering needs a key: prove one before attaching")?;
        if statement.key != key {
            return Err("the statement is signed by another key".into());
        }
        let payload = statement.verify(REGISTRATION_TAG).map_err(|error| format!("the statement does not hold: {error}"))?;
        let said: RegistrationStatement = serde_json::from_str(payload).map_err(|error| format!("not a registration statement: {error}"))?;
        // A code is read out and typed back in any case: the id and the
        // one the statement names are both taken as the code they spell.
        let id = id.trim().to_uppercase();
        if said.tournament.trim().to_uppercase() != id || said.key != key || said.server_key != self.shared.identity.public_key() {
            return Err("the statement names another tournament, key or server".into());
        }
        if salt.trim().is_empty() || salt.len() > 64 {
            return Err("a salt is 1 to 64 characters".into());
        }
        let (format, open) = {
            let registry = self.shared.lock();
            let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
            (tournament.format, tournament.state == TournamentState::Registering)
        };
        if !open {
            return Err("registration has closed".into());
        }
        for (deck, side) in [(&corp, Side::Corp), (&runner, Side::Runner)] {
            if deck.side != side {
                return Err(format!("{:?} is a {:?} deck, not a {side:?} one", deck.name, deck.side));
            }
            deck.validate(&self.shared.cards, format).map_err(|error| format!("{:?} is not legal in {format:?}: {error}", deck.name))?;
        }
        if said.corp_hash != statements::deck_hash(&salt, &corp.to_deck()) || said.runner_hash != statements::deck_hash(&salt, &runner.to_deck()) {
            return Err("the commitment does not name the decks sent".into());
        }
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        let entry = Entry { name: self.player_name.clone(), key, corp, runner, salt, commitment: statement };
        match tournament.entrants.iter_mut().find(|entry| entry.key == key) {
            Some(existing) => *existing = entry,
            None => tournament.entrants.push(entry),
        }
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// Withdraw while registration is open, or drop mid-event. A drop is
    /// the policies' player who leaves, not an erasure: the entry and
    /// every result stay in the standings — their opponents' Strength of
    /// Schedule still counts the games against them — and `swiss::pair`
    /// leaves them out of every later table and bye. A table of the
    /// current round they have not played is forfeit: the opponent takes
    /// the win, and whoever is waiting at it is stood up and told which.
    /// A drop with a game under way is refused rather than ended here —
    /// the board's Surrender is the way out of a game, and it writes the
    /// loss through the table — so no game outlives its player's entry.
    fn unregister(&self, id: &str) -> Result<TournamentInfo, String> {
        let key = self.key.ok_or("withdrawing needs a key: prove one before attaching")?;
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
        if tournament.entry(&key).is_none() {
            return Err("you are not registered there".into());
        }
        let registering = tournament.state == TournamentState::Registering;
        let forfeit = match tournament.state {
            TournamentState::Registering => None,
            TournamentState::Finished | TournamentState::Cancelled => return Err("the tournament is over".into()),
            TournamentState::Playing { .. } => {
                if tournament.dropped.contains(&key) {
                    return Err("you have dropped already".into());
                }
                let (round, current) = tournament.current().ok_or("the round being played is missing")?;
                current.table_of(&key).filter(|(_, slot)| slot.result.is_none()).map(|(table, slot)| {
                    let outcome = match slot.role_of(&key) {
                        Some(TableRole::Corp) => TableOutcome::RunnerWon,
                        _ => TableOutcome::CorpWon,
                    };
                    (TableRef { tournament: id.clone(), round, table }, Some(outcome))
                })
            }
            // A drop in the cut forfeits what is not played: the bracket
            // reads the drop and the opponent advances, so no result is
            // written. Someone the cut left behind has nothing to drop
            // from: their standing is final.
            TournamentState::Cut => {
                if tournament.dropped.contains(&key) {
                    return Err("you have dropped already".into());
                }
                if !tournament.cut.as_ref().is_some_and(|cut| cut.seeds.contains(&key)) {
                    return Err("the Swiss is over and you are not in the cut: your standing is final".into());
                }
                tournament.open_cut_game(&key).map(|game| (TableRef { tournament: id.clone(), round: tournament.cut_round(), table: game.index }, None))
            }
        };
        if let Some((table_ref, _)) = &forfeit {
            match registry.tables.get(table_ref) {
                Some(TableState::Playing(_)) => return Err("your game is under way: concede it on the board, which records the loss, then drop".into()),
                Some(TableState::Waiting(seated)) => {
                    refuse(&seated.tx, if seated.key == key { "you dropped from the tournament" } else { "your opponent dropped: the table is yours" });
                    registry.tables.remove(table_ref);
                }
                None => {}
            }
        }
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        if registering {
            tournament.entrants.retain(|entry| entry.key != key);
        } else {
            tournament.dropped.push(key);
            if let Some((table_ref, Some(outcome))) = forfeit {
                tournament.rounds[table_ref.round].tables[table_ref.table].result = Some(outcome);
                tournament.draw_offers.retain(|offer| offer.table != table_ref.table);
            }
        }
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The tournament `id`, for this key as its organizer, under the
    /// registry lock the caller holds.
    fn held<'a>(&self, registry: &'a mut Registry, id: &str) -> Result<&'a mut Tournament, String> {
        let key = self.key.ok_or("a tournament is run by a key: prove one before attaching")?;
        let tournament = registry.tournaments.0.get_mut(id).ok_or("no such tournament")?;
        if tournament.organizer != key {
            return Err("only the organizer may do that".into());
        }
        Ok(tournament)
    }

    /// The organizer begins the next round. The first closes
    /// registration — two entrants at least, or there is nobody to pair
    /// — and fixes the seeding, a shuffle of the entrants off the
    /// daemon's seed and the tournament's age, so a `--seed` daemon seeds
    /// the same way every run and any other at random; each round after
    /// needs the one before complete, since a table with no result has
    /// no points to pair by, and two players who have not dropped.
    fn begin_round(&self, id: &str) -> Result<TournamentInfo, String> {
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let seed = self.shared.base_seed;
        let tournament = self.held(&mut registry, &id)?;
        match tournament.state {
            TournamentState::Registering => {
                if tournament.entrants.len() < 2 {
                    return Err("a round needs two entrants at least".into());
                }
                use rand::seq::SliceRandom;
                use rand::SeedableRng;
                let mut seeding: Vec<PublicKey> = tournament.entrants.iter().map(|entry| entry.key).collect();
                seeding.shuffle(&mut rand::rngs::StdRng::seed_from_u64(seed.wrapping_add(tournament.created_at)));
                tournament.seeding = seeding;
            }
            TournamentState::Playing { .. } => {
                let (_, current) = tournament.current().ok_or("the round being played is missing")?;
                if !current.complete() {
                    return Err("a table of this round has no result yet".into());
                }
                if tournament.entrants.len() - tournament.dropped.len() < 2 {
                    return Err("fewer than two players remain: end the tournament".into());
                }
            }
            TournamentState::Cut => return Err("the cut has begun: the Swiss is over".into()),
            TournamentState::Finished | TournamentState::Cancelled => return Err("the tournament is over".into()),
        }
        let next = swiss::pair(&tournament.seeding, &tournament.rounds, &tournament.dropped);
        // Each table's secret, made now and committed to in the info the
        // pairing is published with: before any player has a nonce to
        // bring (Phase 4 §7 stage 6c).
        let round = tournament.rounds.len();
        for table in 0..next.tables.len() {
            let secret = netrunner_identity::sha256_hex(&rand::random::<[u8; 32]>());
            tournament.seeds.push(TableSecret { round, table, secret, nonces: None });
        }
        tournament.rounds.push(next);
        tournament.draw_offers.clear();
        tournament.clock = Some(RoundClock { began_at: unix_now(), seconds: self.shared.options.round_length.as_secs() });
        tournament.state = TournamentState::Playing { round: tournament.rounds.len() as u32 };
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The organizer ends the tournament, once the round being played is
    /// complete: the standings are final.
    fn finish_tournament(&self, id: &str) -> Result<TournamentInfo, String> {
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = self.held(&mut registry, &id)?;
        match tournament.state {
            TournamentState::Registering => return Err("nothing has been played yet: begin a round, or leave it".into()),
            TournamentState::Finished | TournamentState::Cancelled => return Err("the tournament is over".into()),
            TournamentState::Playing { .. } => {
                let (_, current) = tournament.current().ok_or("the round being played is missing")?;
                if !current.complete() {
                    return Err("a table of this round has no result yet".into());
                }
            }
            TournamentState::Cut => {
                if !tournament.cut.as_ref().is_some_and(|cut| cut.complete(&tournament.dropped)) {
                    return Err("a game of the cut is still to be played".into());
                }
            }
        }
        tournament.state = TournamentState::Finished;
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.grant_prizes(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The organizer, or an operator, calls the tournament off before it
    /// finishes (Phase 4 §12). Every seat waiting at one of its tables is
    /// stood up, told why; a game under way plays on, and `table_ended`
    /// records its result nowhere, since the standings are final as they
    /// stood. Ending such a game here was rejected: the two players are
    /// mid-game with each other, and the operator's quarrel is with the
    /// tournament, not with them.
    fn cancel_tournament(&self, id: &str) -> Result<TournamentInfo, String> {
        let key = self.key.ok_or("a tournament is run by a key: prove one before attaching")?;
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
        if tournament.organizer != key && !self.shared.is_operator(Some(key)) {
            return Err("only the organizer or this server's operator may call a tournament off".into());
        }
        match tournament.state {
            TournamentState::Finished => return Err("the tournament is over".into()),
            TournamentState::Cancelled => return Err("the tournament was called off already".into()),
            TournamentState::Registering | TournamentState::Playing { .. } | TournamentState::Cut => {}
        }
        let waiting: Vec<TableRef> = registry.tables.iter().filter(|(table, state)| table.tournament == id && matches!(state, TableState::Waiting(_))).map(|(table, _)| table.clone()).collect();
        for table in waiting {
            if let Some(TableState::Waiting(seated)) = registry.tables.remove(&table) {
                refuse(&seated.tx, "the tournament was called off");
            }
        }
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        tournament.state = TournamentState::Cancelled;
        tournament.draw_offers.clear();
        tournament.clock = None;
        tracing::info!(tournament = %id, by = %key.fingerprint(), "a tournament was called off");
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The organizer records a result for a table of the round being
    /// played that has none — a no-show, or what the players agreed —
    /// and not for one whose game is under way, which decides itself. A
    /// player waiting at it is stood up, told why.
    fn record_result(&self, id: &str, table: usize, outcome: TableOutcome) -> Result<TournamentInfo, String> {
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let round = {
            let tournament = self.held(&mut registry, &id)?;
            if tournament.state == TournamentState::Cut {
                // A cut game, by its index: one both players have reached
                // and whose sides are settled, since a result is by chair.
                let bracket = tournament.cut.as_ref().map_or_else(Vec::new, |cut| cut.bracket(&tournament.dropped));
                let game = bracket.get(table).ok_or("no such game in the cut")?;
                match game.status {
                    CutStatus::Played => return Err("that game has its result".into()),
                    CutStatus::Skipped => return Err("that game is not played: its winner advanced without one".into()),
                    CutStatus::Waiting => return Err("that game's players are not both known yet".into()),
                    CutStatus::Pick => return Err("the higher seed has not picked a side there: pick one for them first".into()),
                    CutStatus::Ready => {}
                }
                tournament.cut_round()
            } else {
                let (round, current) = tournament.current().ok_or("no round is being played")?;
                let slot = current.tables.get(table).ok_or("no such table this round")?;
                if slot.result.is_some() {
                    return Err("that table has its result".into());
                }
                round
            }
        };
        let table_ref = TableRef { tournament: id.clone(), round, table };
        match registry.tables.remove(&table_ref) {
            Some(TableState::Playing(match_id)) => {
                registry.tables.insert(table_ref, TableState::Playing(match_id));
                return Err("that table's game is being played: it decides itself".into());
            }
            Some(TableState::Waiting(seated)) => refuse(&seated.tx, "the organizer recorded this table's result"),
            None => {}
        }
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        match tournament.rounds.get_mut(round) {
            Some(swiss) => swiss.tables[table].result = Some(outcome),
            None => tournament.cut.as_mut().ok_or("the cut is missing")?.games[table].result = Some(outcome),
        }
        tournament.draw_offers.retain(|offer| offer.table != table);
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// This key offers the opponent at its table an intentional draw
    /// (2.5.8). The first offer is published to the table and waits; the
    /// second — the opponent's — is the agreement, and the table's result
    /// is a tie, with whoever was seated and waiting stood up and told.
    /// Not while the game is under way: a game that has started decides
    /// itself, and an offer made before it lapsed when it started. And
    /// only within the policies' five minutes of the round starting
    /// (`DRAW_WINDOW`, or the whole of a shorter round): a draw agreed
    /// late is agreed knowing the other tables.
    fn offer_draw(&self, id: &str) -> Result<TournamentInfo, String> {
        let key = self.key.ok_or("a draw is offered by a key: prove one before attaching")?;
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let (round, table, opponent) = {
            let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
            if tournament.state == TournamentState::Cut {
                return Err("an elimination game is not drawn: a tie there is the higher seed's (1.1.12)".into());
            }
            let (round, current) = tournament.current().ok_or("no round is being played")?;
            let (table, slot) = current.table_of(&key).ok_or("you have no table this round")?;
            if slot.result.is_some() {
                return Err("that table has its result".into());
            }
            if tournament.draw_offers.iter().any(|offer| offer.table == table && offer.by == key) {
                return Err("you have offered a draw already; it stands until your opponent answers or the game starts".into());
            }
            if tournament.clock.is_some_and(|clock| clock.remaining(unix_now()).is_none_or(|left| left + DRAW_WINDOW.min(clock.seconds) <= clock.seconds)) {
                return Err("an intentional draw is agreed within five minutes of the round starting (2.5.8)".into());
            }
            let opponent = *slot.opponent_of(&key).expect("a table has two seats");
            (round, table, opponent)
        };
        let table_ref = TableRef { tournament: id.clone(), round, table };
        if matches!(registry.tables.get(&table_ref), Some(TableState::Playing(_))) {
            return Err("your game is under way: it decides itself".into());
        }
        let agreed = registry.tournaments.0.get(&id).is_some_and(|tournament| tournament.draw_offers.iter().any(|offer| offer.table == table && offer.by == opponent));
        if let Some(TableState::Waiting(seated)) = agreed.then(|| registry.tables.remove(&table_ref)).flatten() {
            refuse(&seated.tx, "you agreed a draw: the table's result is a tie");
        }
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        if agreed {
            tournament.rounds[round].tables[table].result = Some(TableOutcome::Tie);
            tournament.draw_offers.retain(|offer| offer.table != table);
        } else {
            tournament.draw_offers.push(DrawOffer { table, by: key });
        }
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The organizer ends the Swiss and begins the cut: the top `size`
    /// of the standings among those who have not dropped, seeded as they
    /// stand (1.1.6). The round being played must be complete, as for
    /// the next round. Every game's seed secret is made now and its
    /// commitment published with the bracket, before any player has a
    /// nonce to bring, as a round's are when it is paired; and the
    /// tosses single elimination's sides are read off (1.1.11) come off
    /// the daemon's seed and the tournament's age, as the seeding did.
    fn begin_cut(&self, id: &str, size: usize, elimination: swiss::cut::Elimination) -> Result<TournamentInfo, String> {
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let seed = self.shared.base_seed;
        let tournament = self.held(&mut registry, &id)?;
        match tournament.state {
            TournamentState::Registering => return Err("a cut is made from the standings: play the Swiss first".into()),
            TournamentState::Cut => return Err("the cut has begun already".into()),
            TournamentState::Finished | TournamentState::Cancelled => return Err("the tournament is over".into()),
            TournamentState::Playing { .. } => {
                let (_, current) = tournament.current().ok_or("the round being played is missing")?;
                if !current.complete() {
                    return Err("a table of this round has no result yet".into());
                }
            }
        }
        let order: Vec<PublicKey> = swiss::standings(&tournament.seeding, &tournament.rounds).into_iter().map(|row| row.key).filter(|key| !tournament.dropped.contains(key)).collect();
        if let Some(problem) = swiss::cut::problem(size, elimination, order.len()) {
            return Err(problem);
        }
        use rand::Rng;
        use rand::SeedableRng;
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed.wrapping_add(tournament.created_at).wrapping_add(1));
        let toss: Vec<bool> = (0..swiss::cut::games_in(size, elimination)).map(|_| rng.random()).collect();
        let cut = swiss::cut::Cut::begin(&order, size, elimination, &toss);
        let round = tournament.cut_round();
        for table in 0..cut.games.len() {
            let secret = netrunner_identity::sha256_hex(&rand::random::<[u8; 32]>());
            tournament.seeds.push(TableSecret { round, table, secret, nonces: None });
        }
        tournament.cut = Some(cut);
        tournament.draw_offers.clear();
        tournament.clock = None;
        tournament.state = TournamentState::Cut;
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// The side the higher seed plays in a cut game where the choice is
    /// theirs (1.1.11): the higher seed's own, or the organizer's, who
    /// has the final say (3.2.1) and is the one to ask when the higher
    /// seed is not there to choose. Not once the side is settled: a
    /// pick is made once, reading the lists, and a game is sat at on it.
    fn pick_side(&self, id: &str, game: usize, role: TableRole) -> Result<TournamentInfo, String> {
        let key = self.key.ok_or("a side is picked by a key: prove one before attaching")?;
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        if tournament.state != TournamentState::Cut {
            return Err("no cut is being played".into());
        }
        let cut = tournament.cut.as_mut().ok_or("the cut is missing")?;
        let bracket = cut.bracket(&tournament.dropped);
        let slot = bracket.get(game).ok_or("no such game in the cut")?;
        if slot.status != CutStatus::Pick {
            return Err("that game has no side to pick".into());
        }
        if slot.higher.player() != Some(&key) && tournament.organizer != key {
            return Err("the side is the higher seed's to pick".into());
        }
        cut.games[game].pick = Some(role);
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }

    /// This key reads its opponent's two lists before their cut game, as
    /// lists are handed across the table there (1.1.8): both decks,
    /// since the higher seed chooses a side reading them (1.1.11), and
    /// the salt, so the reader can hold them to the commitment published
    /// at registration. Not once the game is under way — the lists are
    /// taken back when it begins — and never in the Swiss. The reading
    /// is kept and published (`TournamentInfo::lists_read`), once per
    /// game and reader: the server's record that it showed them.
    fn read_lists(&self, id: &str) -> Result<ServerMessage, String> {
        let key = self.key.ok_or("lists are shown to a key: prove one before attaching")?;
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
        if tournament.state != TournamentState::Cut {
            return Err("lists are private outside the cut (1.1.8)".into());
        }
        let game = tournament.open_cut_game(&key).ok_or("you have no game to play in the cut")?;
        let opponent = *game.opponent_of(&key).expect("an open game has two players");
        let table_ref = TableRef { tournament: id.clone(), round: tournament.cut_round(), table: game.index };
        if matches!(registry.tables.get(&table_ref), Some(TableState::Playing(_))) {
            return Err("your game is under way: the lists were for before it".into());
        }
        let entry = tournament.entry(&opponent).ok_or("your opponent is not entered")?;
        let lists = ServerMessage::Lists { tournament: id.clone(), game: game.index, of: opponent, corp: Box::new(entry.corp.clone()), runner: Box::new(entry.runner.clone()), salt: entry.salt.clone() };
        let read = ListRead { game: game.index, by: key };
        if !tournament.lists_read.contains(&read) {
            let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
            tournament.lists_read.push(read);
            self.shared.save_tournament(&registry, &id);
            self.shared.announce(&registry, &id, None);
        }
        Ok(lists)
    }

    /// This key takes its seat at this round's table. The first to sit
    /// waits, as a seek does; the second starts the game, dealt from the
    /// two registered lists on the sides the pairing gave — nothing is
    /// brought, because everything was locked at registration — and
    /// seeded from the table's secret and both seats' nonces (Phase 4 §7
    /// stage 6c). The seat names the commitment it read, so a player
    /// never sits at a table whose secret is not the one published.
    fn sit(&mut self, id: &str, seed_commitment: &str, nonce: String) -> Result<Playing, String> {
        let key = self.key.ok_or("a seat is a key's: prove one before attaching")?;
        if !statements::nonce_is_valid(&nonce) {
            return Err(format!("a seat's nonce is 1 to {} letters and digits", statements::MAX_NONCE));
        }
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        // Not even to wait: a seat waiting is a game promised.
        if registry.draining {
            return Err(DRAINING.into());
        }
        let (round, table, format, mine, theirs, round_end, secret, salts) = {
            let tournament = registry.tournaments.0.get(&id).ok_or("no such tournament")?;
            // Where this key sits: a table of the Swiss round being
            // played, or its game of the cut once both players have
            // reached it and the sides are settled. A cut game's clock
            // is its own, a round's length from the moment it starts:
            // the bracket has no round every game begins in.
            let (round, table, role, opponent, round_end) = if tournament.state == TournamentState::Cut {
                let game = tournament.open_cut_game(&key).ok_or("you have no game to play in the cut")?;
                let role = match game.role_of(&key) {
                    Some(role) => role,
                    None if game.higher.player() == Some(&key) => return Err("pick your side first: the choice is the higher seed's".into()),
                    None => return Err("the higher seed has not picked a side yet".into()),
                };
                let opponent = *game.opponent_of(&key).expect("an open game has two players");
                (tournament.cut_round(), game.index, role, opponent, Some(tokio::time::Instant::now() + self.shared.options.round_length))
            } else {
                let (round, current) = tournament.current().ok_or("no round is being played")?;
                let (table, slot) = current.table_of(&key).ok_or("you have no table this round")?;
                if slot.result.is_some() {
                    return Err("that table has its result".into());
                }
                if tournament.time_called() {
                    return Err("time is called for this round: the organizer records the table".into());
                }
                (round, table, slot.role_of(&key).expect("table_of found this key"), *slot.opponent_of(&key).expect("a table has two seats"), tournament.round_end())
            };
            let deck_for = |entry: &Entry, role: TableRole| match role {
                TableRole::Corp => Box::new(entry.corp.clone()),
                TableRole::Runner => Box::new(entry.runner.clone()),
            };
            let mine = deck_for(tournament.entry(&key).ok_or("you are not entered")?, role);
            let other_role = match role {
                TableRole::Corp => TableRole::Runner,
                TableRole::Runner => TableRole::Corp,
            };
            let theirs = deck_for(tournament.entry(&opponent).ok_or("your opponent is not entered")?, other_role);
            let secret = tournament.seeds.iter().find(|seed| seed.round == round && seed.table == table).ok_or("this table has no seed")?;
            if statements::seed_commitment(&secret.secret) != seed_commitment {
                return Err("that is not this table's seed commitment: read the tournament again".into());
            }
            let salt_of = |key: &PublicKey| tournament.entry(key).map(|entry| entry.salt.clone()).unwrap_or_default();
            let salts = match role {
                TableRole::Corp => [salt_of(&key), salt_of(&opponent)],
                TableRole::Runner => [salt_of(&opponent), salt_of(&key)],
            };
            (round, table, tournament.format, (role, mine), theirs, round_end, secret.secret.clone(), salts)
        };
        let table_ref = TableRef { tournament: id.clone(), round, table };
        let (out_tx, out) = mpsc::unbounded_channel::<ServerMessage>();
        let (into, into_rx) = mpsc::unbounded_channel::<ClientMessage>();
        let slot = PlayerSlot::Channel { tx: out_tx.clone(), rx: into_rx };
        let token = Uuid::new_v4();
        let lobby = self.lobby.clone().unwrap_or_default();
        let (role, deck) = mine;
        match registry.tables.remove(&table_ref) {
            Some(TableState::Playing(match_id)) => {
                registry.tables.insert(table_ref, TableState::Playing(match_id));
                Err("that table's game is being played".into())
            }
            Some(TableState::Waiting(seated)) if seated.key == key => {
                // The same key twice — a second client, or a reconnect that
                // sat again: the newer seat replaces the older, which is
                // told so.
                refuse(&seated.tx, "you sat at this table again from another connection");
                registry.tables.insert(table_ref, TableState::Waiting(Seated { token, key, nonce, player_name: self.player_name.clone(), lobby: lobby.clone(), tx: out_tx.clone(), slot }));
                let _ = out_tx.send(ServerMessage::Queued { session_token: token, position: 1 });
                Ok(Playing { token, out, into, lobby })
            }
            Some(TableState::Waiting(seated)) => {
                if let Some(reason) = registry.refuses_games(&self.shared.options) {
                    registry.tables.insert(table_ref, TableState::Waiting(seated));
                    return Err(reason.into());
                }
                // The daemon's own seed is not this game's: the table's is
                // the three parties' (`statements::table_seed`).
                let (match_id, _) = registry.allocate(self.shared.base_seed);
                let nonces = match role {
                    TableRole::Corp => [nonce, seated.nonce.clone()],
                    TableRole::Runner => [seated.nonce.clone(), nonce],
                };
                let seed = statements::table_seed(&secret, &nonces[0], &nonces[1]);
                let me = SeatedPlayer { name: self.player_name.clone(), key: Some(key), token, slot, deck: Some(deck), lobby: Some(lobby.clone()), bot: None };
                let them = SeatedPlayer { name: seated.player_name, key: Some(seated.key), token: seated.token, slot: seated.slot, deck: Some(theirs), lobby: Some(seated.lobby), bot: None };
                let (corp, runner) = match role {
                    TableRole::Corp => (me, them),
                    TableRole::Runner => (them, me),
                };
                // A game under way is the table's answer: an offer made
                // before it lapses, as it would at a table in person.
                // The nonces are kept with the secret, for the reveal.
                if let Some(tournament) = registry.tournaments.0.get_mut(&id) {
                    tournament.draw_offers.retain(|offer| offer.table != table);
                    if let Some(kept) = tournament.seeds.iter_mut().find(|seed| seed.round == round && seed.table == table) {
                        kept.nonces = Some(nonces.clone());
                    }
                }
                self.shared.save_tournament(&registry, &id);
                let game = TableGame { table: table_ref, round_end, secret, nonces, salts };
                start_match(&self.shared, &mut registry, match_id, seed, format, corp, runner, false, Some(game));
                Ok(Playing { token, out, into, lobby })
            }
            None => {
                registry.tables.insert(table_ref, TableState::Waiting(Seated { token, key, nonce, player_name: self.player_name.clone(), lobby: lobby.clone(), tx: out_tx.clone(), slot }));
                let _ = out_tx.send(ServerMessage::Queued { session_token: token, position: 1 });
                Ok(Playing { token, out, into, lobby })
            }
        }
    }
}

impl Attached {
    /// Every event, open first, as this key sees them, and whether this
    /// key may hold one. Sweeps the events whose page is no longer kept.
    fn list_events(&self) -> ServerMessage {
        let mut registry = self.shared.lock();
        self.shared.sweep_events(&mut registry);
        let key = self.key.map(|key| key.rating_id());
        let events = registry.events.list(key.as_deref(), unix_now(), |code| registry.seeking(&event_lobby_id(code)));
        ServerMessage::Events { events, operator: self.shared.is_operator(self.key) }
    }

    /// The operator's own check for an event: a proved operator's key
    /// (`ServeOptions::operators`), on a daemon that keeps things.
    fn operating(&self) -> Result<PublicKey, String> {
        let key = self.key.ok_or("an event is held by a key: prove one before attaching")?;
        if self.shared.options.data_dir.is_none() {
            return Err("this server keeps nothing between runs, so it cannot hold an event".into());
        }
        if !self.shared.is_operator(Some(key)) {
            return Err("only this server's operator holds an event".into());
        }
        Ok(key)
    }

    /// An operator holds an event: open from now, under a code of its
    /// own.
    fn hold_event(&self, mut spec: EventSpec) -> Result<EventInfo, String> {
        let key = self.operating()?;
        spec.name = spec.name.trim().chars().take(MAX_LOBBY_NAME).collect();
        for milestone in &mut spec.milestones {
            milestone.award.name = milestone.award.name.trim().chars().take(MAX_LOBBY_NAME).collect();
        }
        if let Some(problem) = spec.problem() {
            return Err(problem);
        }
        if !self.shared.options.formats.contains(&spec.format) {
            return Err(format!("this server does not play {:?}", spec.format));
        }
        if let Some(rule) = &mut spec.rule {
            rule.corp.sort_by_key(|faction| faction.name());
            rule.corp.dedup();
            rule.runner.sort_by_key(|faction| faction.name());
            rule.runner.dedup();
            if rule.is_open() {
                spec.rule = None;
            }
        }
        let mut registry = self.shared.lock();
        let code = loop {
            let code = lobby_code();
            if !registry.events.0.contains_key(&code) {
                break code;
            }
        };
        registry.events.0.insert(code.clone(), Event::new(spec, key, unix_now()));
        self.shared.save_event(&registry, &code);
        self.shared.event_info(&registry, &code, self.key).ok_or("the event was not held".into())
    }

    /// The operator closes an event: no entry and no seek from now, the
    /// page kept a while, and every attached entrant told.
    fn close_event(&self, code: &str) -> Result<EventInfo, String> {
        self.operating()?;
        let code = code.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let event = registry.events.0.get_mut(&code).ok_or("no such event")?;
        event.close(unix_now())?;
        // Nobody waits in a pool that takes no seek.
        let pool = event_lobby_id(&code);
        registry.waiting.retain(|waiter| waiter.lobby != pool);
        self.shared.save_event(&registry, &code);
        self.shared.push_event(&registry, &code, None, Some(self.link));
        self.shared.event_info(&registry, &code, self.key).ok_or("no such event".into())
    }

    /// This key enters event `code`.
    fn enter_event(&self, code: &str) -> Result<EventInfo, String> {
        let key = self.key.ok_or("an event is entered by a key: prove one before attaching")?;
        let code = code.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let event = registry.events.0.get_mut(&code).ok_or("no such event")?;
        event.enter(&key.rating_id(), &self.player_name, unix_now())?;
        self.shared.save_event(&registry, &code);
        self.shared.event_info(&registry, &code, self.key).ok_or("no such event".into())
    }

    /// This key withdraws from event `code`; a seek of its in the pool
    /// is withdrawn with it.
    fn quit_event(&self, code: &str) -> Result<EventInfo, String> {
        let key = self.key.ok_or("you have not entered this event")?;
        let code = code.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let event = registry.events.0.get_mut(&code).ok_or("no such event")?;
        event.quit(&key.rating_id())?;
        let pool = event_lobby_id(&code);
        registry.waiting.retain(|waiter| !(waiter.lobby == pool && waiter.link == self.link));
        self.shared.save_event(&registry, &code);
        self.shared.event_info(&registry, &code, self.key).ok_or("no such event".into())
    }

    /// Whether this key may seek in event `code`'s pool — a proved key
    /// that has entered an open event — and the rule its decks are held
    /// to.
    fn event_terms(&self, code: &str) -> Result<Option<FactionRule>, String> {
        let key = self.key.ok_or("an event is between keys: prove one before attaching")?;
        let registry = self.shared.lock();
        let event = registry.events.0.get(code).ok_or("that event has gone")?;
        if !event.is_open() {
            return Err("this event is closed".into());
        }
        if event.entry(&key.rating_id()).is_none() {
            return Err("enter the event first".into());
        }
        Ok(event.spec.rule.clone())
    }
}

impl Attached {
    /// An operator's request (`ClientMessage::Admin`): a proved key the
    /// configuration names, or nothing is answered but the refusal.
    async fn admin(&self, request: AdminRequest) -> Result<AdminAnswer, String> {
        let operator = self.key.ok_or("an operator is a key: prove one before attaching")?;
        if !self.shared.is_operator(Some(operator)) {
            return Err("your key does not operate this server".into());
        }
        match request {
            AdminRequest::Status => Ok(AdminAnswer::Status(self.shared.status())),
            AdminRequest::Grant { key, award } => self.shared.change_award(operator, key, award, true).await,
            AdminRequest::Revoke { key, award } => self.shared.change_award(operator, key, award, false).await,
            AdminRequest::SetPrizes { tournament, prizes } => self.set_prizes(&tournament, prizes).map(|info| AdminAnswer::Tournament(Box::new(info))),
            AdminRequest::Results { key } => self.shared.results_of(key).await,
            AdminRequest::Void { match_id, reason } => self.shared.void(operator, match_id, reason),
            AdminRequest::Drain => {
                tracing::info!(operator = %operator.fingerprint(), "an operator drained the server");
                self.shared.drain();
                Ok(AdminAnswer::Status(self.shared.status()))
            }
            AdminRequest::Undrain => {
                self.shared.undrain();
                Ok(AdminAnswer::Status(self.shared.status()))
            }
        }
    }

    /// An operator sets what a tournament's final standings win: each
    /// award's name trimmed and capped as a milestone's is, by place.
    fn set_prizes(&self, id: &str, mut prizes: Vec<Prize>) -> Result<TournamentInfo, String> {
        for prize in &mut prizes {
            prize.award.name = prize.award.name.trim().chars().take(MAX_LOBBY_NAME).collect();
        }
        if let Some(problem) = Prize::problem(&prizes) {
            return Err(problem);
        }
        prizes.sort_by_key(|prize| prize.place);
        let id = id.trim().to_uppercase();
        let mut registry = self.shared.lock();
        let tournament = registry.tournaments.0.get_mut(&id).ok_or("no such tournament")?;
        if matches!(tournament.state, TournamentState::Finished | TournamentState::Cancelled) {
            return Err("the tournament is over".into());
        }
        tournament.prizes = prizes;
        let info = tournament.info(&id);
        self.shared.save_tournament(&registry, &id);
        self.shared.announce(&registry, &id, Some(self.link));
        Ok(info)
    }
}

fn lobby_id_as_typed(typed: &str) -> String {
    let typed = typed.trim();
    let lower = typed.to_lowercase();
    if let Some(code) = event_code(&lower) {
        return event_lobby_id(&code.to_uppercase());
    }
    let queues = NsgFormat::ALL.iter().flat_map(|&format| [QueueMode::Ranked, QueueMode::Casual].map(|mode| queue_id(mode, format)));
    if queues.into_iter().any(|id| id == lower) { lower } else { typed.to_uppercase() }
}

/// A friend queue's code — and a tournament's: six characters from an
/// alphabet with no look-alikes (no 0/O, 1/I/L), short enough to read out
/// and never a server queue's id.
fn lobby_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    (0..6).map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char).collect()
}
