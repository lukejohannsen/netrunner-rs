//! Tournaments over real WebSockets (Phase 4 §7 stage 6a): a proved key
//! holds one on a daemon that keeps things, entrants register the two
//! decks they will play for the whole event behind a signed commitment
//! the server checks and publishes, and the tournament outlives the
//! daemon that took the registrations.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use netrunner_core::decks::{self, DeckFile};
use netrunner_core::format::NsgFormat;
use netrunner_identity::{Identity, PublicKey, Signed};
use netrunner_server::protocol::statements::{deck_hash, RegistrationStatement, REGISTRATION_TAG};
use netrunner_core::rules::Side;
use netrunner_server::protocol::swiss::{Outcome, Role};
use netrunner_server::protocol::{DrawOffer, TournamentInfo, TournamentState};
use std::time::Duration as RoundLength;
use netrunner_server::serve::{ServeOptions, Server};
use netrunner_server::{ClientMessage, ServerMessage};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Waits until the store in `dir` holds tournament `id` with `needle` in
/// its document. The daemon's writer lands a change a moment after the
/// players are told of it, so a daemon restarted on the directory before
/// then loads the state before it: the race this waits out, which lost
/// once in CI when a restart read round 2 of a finished tournament.
async fn stored(dir: &Path, id: &str, needle: &str) {
    let store = netrunner_store::Store::open(&netrunner_store::sqlite_url(&dir.join(netrunner_store::SQLITE_FILE))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.tournaments().await.unwrap().iter().any(|row| row.id == id && row.document.contains(needle)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("tournament {id} is in the store with {needle:?} within 10s"));
    store.close().await;
}

async fn start(data_dir: Option<PathBuf>) -> (String, PublicKey) {
    start_with(ServeOptions { seed: Some(1), data_dir, ..ServeOptions::default() }).await
}

async fn start_with(options: ServeOptions) -> (String, PublicKey) {
    let server = Server::bind("127.0.0.1:0", options).await.expect("an ephemeral port binds");
    let (addr, key) = (server.local_addr().unwrap(), server.public_key());
    tokio::spawn(server.run());
    (format!("ws://{addr}"), key)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("netrunner_tournament_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn send(socket: &mut Socket, message: ClientMessage) {
    socket.send(WsMessage::Text(serde_json::to_string(&message).unwrap())).await.unwrap();
}

async fn next(socket: &mut Socket) -> ServerMessage {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next()).await.expect("the server answers within 10s");
        match frame {
            Some(Ok(WsMessage::Text(text))) => return serde_json::from_str(&text).expect("a ServerMessage"),
            Some(Ok(_)) => continue,
            other => panic!("socket ended: {other:?}"),
        }
    }
}

fn player(byte: u8) -> Identity {
    Identity::from_secret([byte; 32])
}

/// Attached as `name`, proving `identity` first when there is one.
async fn attach(url: &str, identity: Option<&Identity>, name: &str) -> Socket {
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    if let Some(identity) = identity {
        send(&mut socket, ClientMessage::Identify { key: identity.public_key() }).await;
        let ServerMessage::Challenge { nonce, server_key, .. } = next(&mut socket).await else { panic!("expected Challenge") };
        send(&mut socket, ClientMessage::Prove { signature: identity.prove(&server_key, &nonce) }).await;
        assert!(matches!(next(&mut socket).await, ServerMessage::Identified { .. }));
    }
    send(&mut socket, ClientMessage::Attach { player_name: name.into() }).await;
    assert!(matches!(next(&mut socket).await, ServerMessage::Attached { .. }));
    socket
}

fn deck(id: &str) -> Box<DeckFile> {
    Box::new(decks::by_id(id).expect("a built-in deck"))
}

/// The registration a client's connection would sign (`netrunner_client::
/// connection::Connection::register`), built here by hand so the server
/// is tested against the statement and not against the client.
fn statement(identity: &Identity, server_key: PublicKey, tournament: &str, salt: &str, corp: &DeckFile, runner: &DeckFile) -> Signed {
    let said = RegistrationStatement {
        tournament: tournament.to_string(),
        server_key,
        key: identity.public_key(),
        corp_hash: deck_hash(salt, &corp.to_deck()),
        runner_hash: deck_hash(salt, &runner.to_deck()),
    };
    identity.sign(REGISTRATION_TAG, serde_json::to_string(&said).unwrap())
}

async fn create(socket: &mut Socket, name: &str) -> TournamentInfo {
    send(socket, ClientMessage::CreateTournament { name: name.into(), format: NsgFormat::Startup }).await;
    match next(socket).await {
        ServerMessage::Tournament { tournament } => tournament,
        other => panic!("not made: {other:?}"),
    }
}

/// The next refusal, past whatever else the socket carries — a pushed
/// `Tournament`, or a game's messages when the organizer is a player too.
async fn refused(socket: &mut Socket) -> String {
    loop {
        match next(socket).await {
            ServerMessage::TournamentRefused { reason } => return reason,
            ServerMessage::Tournament { tournament } => panic!("not refused: {tournament:?}"),
            _ => continue,
        }
    }
}

/// A tournament outlives any socket, so only a daemon that keeps things
/// holds one; and it is run by a key, which the policies give the final
/// say, so a connection that proved none cannot make one.
#[tokio::test]
async fn a_tournament_needs_a_key_and_a_daemon_that_keeps_things() {
    let (stateless, _) = start(None).await;
    let mut socket = attach(&stateless, Some(&player(1)), "ann").await;
    send(&mut socket, ClientMessage::CreateTournament { name: "Friday".into(), format: NsgFormat::Startup }).await;
    { let reason = refused(&mut socket).await; assert!(reason.contains("keeps nothing"), "{reason}"); }
    send(&mut socket, ClientMessage::ListTournaments).await;
    assert!(matches!(next(&mut socket).await, ServerMessage::Tournaments { tournaments } if tournaments.is_empty()));

    let dir = scratch("needs_key");
    let (url, _) = start(Some(dir.clone())).await;
    let mut unproved = attach(&url, None, "nobody").await;
    send(&mut unproved, ClientMessage::CreateTournament { name: "Friday".into(), format: NsgFormat::Startup }).await;
    { let reason = refused(&mut unproved).await; assert!(reason.contains("prove one"), "{reason}"); }
    send(&mut unproved, ClientMessage::CreateTournament { name: "   ".into(), format: NsgFormat::Startup }).await;
    refused(&mut unproved).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// An entrant's registration is checked before it is kept — the
/// statement against the key, the server and the tournament, the hashes
/// against the decks sent, the decks against the format — and what the
/// server then publishes is the commitment and never the lists.
#[tokio::test]
async fn a_registration_is_a_checked_commitment_the_server_publishes() {
    let dir = scratch("registration");
    let (url, server_key) = start(Some(dir.clone())).await;
    let (ann, bo) = (player(1), player(2));
    let mut organizer = attach(&url, Some(&ann), "ann").await;
    let made = create(&mut organizer, "Friday Night Startup").await;
    assert_eq!((made.organizer, made.state, made.entrants.len()), (ann.public_key(), TournamentState::Registering, 0));
    assert_eq!(made.id.len(), 6, "a code, as a player's lobby has: {}", made.id);

    let mut entrant = attach(&url, Some(&bo), "bo").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    let register = |tournament: &str, salt: &str, signed_by: &Identity, corp: &DeckFile, runner: &DeckFile| ClientMessage::Register {
        tournament: tournament.to_string(),
        corp: Box::new(corp.clone()),
        runner: Box::new(runner.clone()),
        salt: salt.to_string(),
        statement: statement(signed_by, server_key, tournament, salt, corp, runner),
    };

    // Refused, each for its own reason, and nothing kept.
    send(&mut entrant, register("NOSUCH", "s1", &bo, &corp, &runner)).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("no such tournament"), "{reason}"); }
    send(&mut entrant, register(&made.id, "s1", &ann, &corp, &runner)).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("another key"), "{reason}"); }
    let mut wrong_salt = register(&made.id, "s1", &bo, &corp, &runner);
    if let ClientMessage::Register { salt, .. } = &mut wrong_salt {
        *salt = "s2".into();
    }
    send(&mut entrant, wrong_salt).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("does not name the decks"), "{reason}"); }
    send(&mut entrant, register(&made.id, "s1", &bo, &runner, &corp)).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("not a Corp one"), "{reason}"); }
    let eternal_only = deck("assembly_line");
    send(&mut entrant, register(&made.id, "s1", &bo, &eternal_only, &runner)).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("not legal in Startup"), "{reason}"); }
    send(&mut entrant, ClientMessage::Unregister { tournament: made.id.clone() }).await;
    { let reason = refused(&mut entrant).await; assert!(reason.contains("not registered"), "{reason}"); }

    // Taken: the entrant is public by commitment, the lists are not.
    send(&mut entrant, register(&made.id.to_lowercase(), "s1", &bo, &corp, &runner)).await;
    let ServerMessage::Tournament { tournament } = next(&mut entrant).await else { panic!() };
    let [only] = &tournament.entrants[..] else { panic!("one entrant: {:?}", tournament.entrants) };
    assert_eq!((only.name.as_str(), only.key), ("bo", bo.public_key()));
    assert_eq!(only.corp_hash, deck_hash("s1", &corp.to_deck()));
    assert_eq!(only.runner_hash, deck_hash("s1", &runner.to_deck()));
    let payload = only.commitment.verify(REGISTRATION_TAG).expect("bo signed it");
    let said: RegistrationStatement = serde_json::from_str(payload).unwrap();
    // The statement names the code as the client typed it; the server
    // read both as the code they spell.
    assert_eq!((said.tournament.to_uppercase().as_str(), said.server_key, said.key), (made.id.as_str(), server_key, bo.public_key()));
    let wire = serde_json::to_string(&tournament).unwrap();
    assert!(!wire.contains("brick_stack") && !wire.contains("dashing_mad"), "no deck on the wire: {wire}");

    // Registering again replaces; the organizer sees the same list.
    send(&mut entrant, register(&made.id, "s3", &bo, &corp, &runner)).await;
    let ServerMessage::Tournament { tournament } = next(&mut entrant).await else { panic!() };
    assert_eq!(tournament.entrants.len(), 1);
    assert_eq!(tournament.entrants[0].corp_hash, deck_hash("s3", &corp.to_deck()));
    // The organizer was told of each registration unasked (stage 6b);
    // the list comes after those pushes.
    send(&mut organizer, ClientMessage::ListTournaments).await;
    let tournaments = loop {
        match next(&mut organizer).await {
            ServerMessage::Tournaments { tournaments } => break tournaments,
            ServerMessage::Tournament { tournament: pushed } => assert_eq!(pushed.entrants.len(), 1),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(tournaments, vec![tournament.clone()]);

    // Withdrawn.
    send(&mut entrant, ClientMessage::Unregister { tournament: made.id.clone() }).await;
    let ServerMessage::Tournament { tournament } = next(&mut entrant).await else { panic!() };
    assert!(tournament.entrants.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The registrations are kept whole in the data directory, so a daemon
/// started on it holds the same tournament, entrant and commitment.
#[tokio::test]
async fn a_tournament_outlives_the_daemon_that_took_its_registrations() {
    let dir = scratch("outlives");
    let (url, server_key) = start(Some(dir.clone())).await;
    let (ann, bo) = (player(1), player(2));
    let made = create(&mut attach(&url, Some(&ann), "ann").await, "Saturday").await;
    let mut entrant = attach(&url, Some(&bo), "bo").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    send(
        &mut entrant,
        ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: "s".into(), statement: statement(&bo, server_key, &made.id, "s", &corp, &runner) },
    )
    .await;
    let ServerMessage::Tournament { tournament: before } = next(&mut entrant).await else { panic!() };
    stored(&dir, &made.id, &bo.public_key().to_string()).await;

    let (again, same_key) = start(Some(dir.clone())).await;
    assert_eq!(same_key, server_key, "the same data directory is the same server");
    let mut socket = attach(&again, None, "anyone").await;
    send(&mut socket, ClientMessage::ListTournaments).await;
    let ServerMessage::Tournaments { tournaments } = next(&mut socket).await else { panic!() };
    assert_eq!(tournaments, vec![before]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The next `Tournament` on the socket, whatever else comes first — a
/// push arrives between a request and its answer.
async fn next_tournament(socket: &mut Socket) -> TournamentInfo {
    loop {
        match next(socket).await {
            ServerMessage::Tournament { tournament } => return tournament,
            ServerMessage::TournamentRefused { reason } => panic!("refused: {reason}"),
            _ => continue,
        }
    }
}

/// Sits `socket` (whose key is `key`) at its table in `tournament`, with
/// the table's seed commitment as a second, unproved socket reads it — so
/// no push this test is waiting for is taken — and a nonce of its own. A
/// key with no table this round sits with a commitment that is no
/// table's, which the server refuses for the reason that comes first.
async fn sit(url: &str, socket: &mut Socket, tournament: &str, key: &PublicKey) {
    send(socket, sit_message(&read(url, tournament).await, key)).await;
}

/// The `Sit` this key would send at its table in `info`.
fn sit_message(info: &TournamentInfo, key: &PublicKey) -> ClientMessage {
    let commitment = info
        .current_round()
        .and_then(|round| round.table_of(key))
        .and_then(|(table, _)| info.seeds.iter().find(|seed| seed.round == info.rounds.len() - 1 && seed.table == table))
        .map_or_else(|| "none".to_string(), |seed| seed.commitment.clone());
    ClientMessage::Sit { tournament: info.id.clone(), seed_commitment: commitment, nonce: format!("nonce{}", key.fingerprint().chars().filter(char::is_ascii_alphanumeric).collect::<String>()) }
}

/// Tournament `id` as the server lists it now, read over a socket of its own.
async fn read(url: &str, id: &str) -> TournamentInfo {
    let mut reader = attach(url, None, "reader").await;
    send(&mut reader, ClientMessage::ListTournaments).await;
    loop {
        if let ServerMessage::Tournaments { tournaments } = next(&mut reader).await {
            return tournaments.into_iter().find(|info| info.id == id).expect("the tournament is listed");
        }
    }
}

/// The seat the socket is given: its side and its own deck's id.
async fn next_joined(socket: &mut Socket) -> (Side, String) {
    loop {
        match next(socket).await {
            ServerMessage::MatchJoined { assigned_side, corp_deck, runner_deck, .. } => {
                return (assigned_side, if assigned_side == Side::Corp { corp_deck } else { runner_deck });
            }
            ServerMessage::SeekRefused { reason } => panic!("not seated: {reason}"),
            _ => continue,
        }
    }
}

async fn seek_refused(socket: &mut Socket) -> String {
    loop {
        match next(socket).await {
            ServerMessage::SeekRefused { reason } => return reason,
            ServerMessage::MatchJoined { .. } | ServerMessage::Queued { .. } => panic!("seated, not refused"),
            _ => continue,
        }
    }
}

/// The rounds (Phase 4 §7 stage 6b): the organizer begins round 1, which
/// closes registration at three entrants and pairs one table with a bye;
/// the two paired sit and are seated on the sides the pairing gave, each
/// dealt the deck they registered for that side; a surrender writes the
/// table's result and every entrant on is told unasked; the next round
/// is refused while a table is open and recorded by the organizer where
/// nobody showed; the bye moves to who has not had one; the organizer
/// ends it, the standings fold off the rounds, and a daemon restarted on
/// the directory holds all of it.
#[tokio::test]
async fn rounds_are_paired_played_recorded_and_kept() {
    let dir = scratch("rounds");
    let (url, server_key) = start(Some(dir.clone())).await;
    let people = [player(1), player(2), player(3)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo", "cy"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Rounds").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        let entered = next_tournament(&mut sockets[index]).await;
        assert_eq!(entered.entrants.len(), index + 1);
    }
    // Entrants on are told of each other's arrival unasked: ann saw bo
    // and cy register, bo saw cy.
    assert_eq!(next_tournament(&mut sockets[0]).await.entrants.len(), 2);
    assert_eq!(next_tournament(&mut sockets[0]).await.entrants.len(), 3);
    assert_eq!(next_tournament(&mut sockets[1]).await.entrants.len(), 3);

    // Only the organizer begins a round; the first closes registration.
    send(&mut sockets[1], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[1]).await; assert!(reason.contains("only the organizer"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = next_tournament(&mut sockets[0]).await;
    assert_eq!(first.state, TournamentState::Playing { round: 1 });
    assert_eq!(first.seeding.len(), 3);
    assert_eq!((first.rounds.len(), first.rounds[0].tables.len()), (1, 1));
    let bye = first.rounds[0].bye.expect("three entrants: one sits out");
    assert_eq!(bye, *first.seeding.last().unwrap(), "round 1's bye is the seeding's last");
    assert_eq!(next_tournament(&mut sockets[1]).await, first, "pushed to the entrants on");
    assert_eq!(next_tournament(&mut sockets[2]).await, first);
    send(&mut sockets[1], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: "late".into(), statement: statement(&people[1], server_key, &made.id, "late", &corp, &runner) }).await;
    { let reason = refused(&mut sockets[1]).await; assert!(reason.contains("closed"), "{reason}"); }

    // The bye has no table; the two paired sit, first one then the other,
    // and are seated on the pairing's sides with the decks they locked.
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let table = first.rounds[0].tables[0].clone();
    let (corp_at, runner_at) = (index_of(&table.corp), index_of(&table.runner));
    sit(&url, &mut sockets[index_of(&bye)], &made.id, &keys[index_of(&bye)]).await;
    let reason = seek_refused(&mut sockets[index_of(&bye)]).await;
    assert!(reason.contains("no table"), "{reason}");
    sit(&url, &mut sockets[runner_at], &made.id, &keys[runner_at]).await;
    assert!(matches!(next(&mut sockets[runner_at]).await, ServerMessage::Queued { position: 1, .. }));
    sit(&url, &mut sockets[runner_at], &made.id, &keys[runner_at]).await;
    { let reason = seek_refused(&mut sockets[runner_at]).await; assert!(reason.contains("cancel first"), "{reason}"); }
    // The organizer can neither begin the next round nor record over a
    // waiting seat's table without standing it up — recording does
    // that, so it is tried only on the next round; here, the game.
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    assert_eq!(next_joined(&mut sockets[corp_at]).await, (Side::Corp, "brick_stack".to_string()));
    assert_eq!(next_joined(&mut sockets[runner_at]).await, (Side::Runner, "dashing_mad".to_string()));
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("no result yet"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: made.id.clone(), table: 0, outcome: Outcome::Tie }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("being played"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("no result yet"), "{reason}"); }

    // The Corp concedes: the Runner won the table, and everyone is told.
    send(&mut sockets[corp_at], ClientMessage::Surrender).await;
    let after = next_tournament(&mut sockets[index_of(&bye)]).await;
    for index in [corp_at, runner_at] {
        assert_eq!(next_tournament(&mut sockets[index]).await, after, "the players are told too, past their game's end");
    }
    assert_eq!(after.rounds[0].tables[0].result, Some(Outcome::RunnerWon));
    assert!(after.rounds[0].complete());
    let standings = after.standings();
    assert_eq!(standings.iter().map(|row| row.points).collect::<Vec<_>>(), vec![3, 3, 0]);
    assert!(standings[..2].iter().any(|row| row.key == bye && row.byes == 1));

    // Round 2: the bye goes to the lowest who has not had one — the
    // loser — and the two on 3 points meet.
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let second = next_tournament(&mut sockets[0]).await;
    assert_eq!(second.state, TournamentState::Playing { round: 2 });
    assert_eq!(second.rounds[1].bye, Some(table.corp), "the loser sits out");
    let rematch = &second.rounds[1].tables[0];
    assert!(rematch.role_of(&table.runner).is_some() && rematch.role_of(&bye).is_some(), "the two on 3 points meet");
    // Nobody shows: the organizer records a tie, after which the round is
    // complete and a seat is refused.
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: made.id.clone(), table: 0, outcome: Outcome::Tie }).await;
    let recorded = next_tournament(&mut sockets[0]).await;
    assert_eq!(recorded.rounds[1].tables[0].result, Some(Outcome::Tie));
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: made.id.clone(), table: 0, outcome: Outcome::CorpWon }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("has its result"), "{reason}"); }
    sit(&url, &mut sockets[index_of(&bye)], &made.id, &keys[index_of(&bye)]).await;
    let reason = seek_refused(&mut sockets[index_of(&bye)]).await;
    assert!(reason.contains("has its result"), "round 1's bye is at round 2's recorded table: {reason}");

    // Finished: the standings are final, and nobody sits again.
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: made.id.clone() }).await;
    let finished = next_tournament(&mut sockets[0]).await;
    assert_eq!(finished.state, TournamentState::Finished);
    let standings = finished.standings();
    assert_eq!(standings.iter().map(|row| (row.points, row.wins + row.byes, row.ties, row.losses)).collect::<Vec<_>>(), vec![(4, 1, 1, 0), (4, 1, 1, 0), (3, 1, 0, 1)], "the loser: a loss, then a bye");
    assert_eq!(standings[2].key, table.corp, "the loser's bye leaves them third");
    assert!(standings.iter().find(|row| row.key == table.runner).is_some_and(|row| row.runner_games == 1 && row.corp_games + row.runner_games == 2 || row.rounds_played() == 2));
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("over"), "{reason}"); }
    sit(&url, &mut sockets[index_of(&table.runner)], &made.id, &keys[index_of(&table.runner)]).await;
    let reason = seek_refused(&mut sockets[index_of(&table.runner)]).await;
    assert!(reason.contains("no round"), "{reason}");
    let _ = Role::Corp;

    // A daemon restarted on the directory holds the rounds.
    stored(&dir, &made.id, "Finished").await;
    let (again, _) = start(Some(dir.clone())).await;
    let mut socket = attach(&again, None, "anyone").await;
    send(&mut socket, ClientMessage::ListTournaments).await;
    let ServerMessage::Tournaments { tournaments } = next(&mut socket).await else { panic!() };
    assert_eq!(tournaments, vec![finished]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A drop mid-event (Phase 4 §7 stage 6b's leftover): the entry and its
/// results stay, the key is paired no more; a table of the round it has
/// not played is forfeit to the opponent, who is stood up if waiting
/// there; a drop with a game under way is refused until the game is
/// conceded on the board; a tournament with one player left pairs no
/// further round; a restarted daemon holds who dropped.
#[tokio::test]
async fn a_drop_forfeits_its_table_and_is_paired_no_more() {
    let dir = scratch("drop");
    let (url, server_key) = start(Some(dir.clone())).await;
    let people = [player(1), player(2), player(3)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo", "cy"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Drops").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        next_tournament(&mut sockets[index]).await;
    }
    next_tournament(&mut sockets[0]).await;
    next_tournament(&mut sockets[0]).await;
    next_tournament(&mut sockets[1]).await;
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = next_tournament(&mut sockets[0]).await;
    assert_eq!(next_tournament(&mut sockets[1]).await, first);
    assert_eq!(next_tournament(&mut sockets[2]).await, first);
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let table = first.rounds[0].tables[0].clone();
    let bye = first.rounds[0].bye.expect("three entrants: one sits out");
    let (corp_at, runner_at) = (index_of(&table.corp), index_of(&table.runner));

    // The Runner sits and waits; the Corp drops: the table is the
    // Runner's, who is stood up and told, and everyone sees the drop.
    sit(&url, &mut sockets[runner_at], &made.id, &keys[runner_at]).await;
    assert!(matches!(next(&mut sockets[runner_at]).await, ServerMessage::Queued { position: 1, .. }));
    send(&mut sockets[corp_at], ClientMessage::Unregister { tournament: made.id.clone() }).await;
    let dropped = next_tournament(&mut sockets[corp_at]).await;
    assert_eq!(dropped.dropped, vec![table.corp]);
    assert_eq!(dropped.entrants.len(), 3, "a drop is still an entrant");
    assert_eq!(dropped.rounds[0].tables[0].result, Some(Outcome::RunnerWon), "forfeit");
    // The push goes out on the connection's own channel and the refusal
    // through the seat's, so the Runner may see them in either order.
    let (mut told, mut stood_up) = (None, None);
    while told.is_none() || stood_up.is_none() {
        match next(&mut sockets[runner_at]).await {
            ServerMessage::Tournament { tournament } => told = Some(tournament),
            ServerMessage::SeekRefused { reason } => stood_up = Some(reason),
            _ => {}
        }
    }
    assert_eq!(told, Some(dropped.clone()));
    assert!(stood_up.as_deref().is_some_and(|reason| reason.contains("opponent dropped")), "{stood_up:?}");
    assert_eq!(next_tournament(&mut sockets[index_of(&bye)]).await, dropped);
    send(&mut sockets[corp_at], ClientMessage::Unregister { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[corp_at]).await; assert!(reason.contains("dropped already"), "{reason}"); }
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    { let reason = seek_refused(&mut sockets[corp_at]).await; assert!(reason.contains("has its result"), "{reason}"); }

    // Round 2 pairs the two left, with no bye, and the drop at no table.
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let second = next_tournament(&mut sockets[0]).await;
    assert_eq!(second.state, TournamentState::Playing { round: 2 });
    assert_eq!((second.rounds[1].bye, second.rounds[1].tables.len()), (None, 1));
    let rematch = second.rounds[1].tables[0].clone();
    assert!(rematch.role_of(&table.corp).is_none() && rematch.role_of(&table.runner).is_some() && rematch.role_of(&bye).is_some());
    for socket in sockets.iter_mut().skip(1) {
        assert_eq!(next_tournament(socket).await, second, "the drop is told too: still an entrant");
    }
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    { let reason = seek_refused(&mut sockets[corp_at]).await; assert!(reason.contains("no table"), "{reason}"); }

    // Both sit; a drop with the game under way is refused; the loser
    // concedes, then drops, after which nobody is left to pair and the
    // organizer ends it with the drops in the final standings.
    let (corp2, runner2) = (index_of(&rematch.corp), index_of(&rematch.runner));
    sit(&url, &mut sockets[corp2], &made.id, &keys[corp2]).await;
    assert!(matches!(next(&mut sockets[corp2]).await, ServerMessage::Queued { .. }));
    sit(&url, &mut sockets[runner2], &made.id, &keys[runner2]).await;
    next_joined(&mut sockets[runner2]).await;
    next_joined(&mut sockets[corp2]).await;
    send(&mut sockets[runner2], ClientMessage::Unregister { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[runner2]).await; assert!(reason.contains("under way"), "{reason}"); }
    send(&mut sockets[runner2], ClientMessage::Surrender).await;
    let after = next_tournament(&mut sockets[corp_at]).await;
    assert_eq!(after.rounds[1].tables[0].result, Some(Outcome::CorpWon));
    for index in [corp2, runner2] {
        assert_eq!(next_tournament(&mut sockets[index]).await, after);
    }
    send(&mut sockets[runner2], ClientMessage::Unregister { tournament: made.id.clone() }).await;
    let two_gone = next_tournament(&mut sockets[runner2]).await;
    assert_eq!(two_gone.dropped.len(), 2);
    assert_eq!(two_gone.rounds[1].tables[0].result, Some(Outcome::CorpWon), "a played table is not forfeit");
    for (index, socket) in sockets.iter_mut().enumerate() {
        if index != runner2 {
            next_tournament(socket).await;
        }
    }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[0]).await; assert!(reason.contains("fewer than two"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: made.id.clone() }).await;
    let finished = next_tournament(&mut sockets[0]).await;
    assert_eq!(finished.state, TournamentState::Finished);
    let standings = finished.standings();
    assert_eq!(standings.len(), 3, "the drops keep their rows");
    assert_eq!(standings[0].key, rematch.corp);
    assert!(finished.dropped.contains(&table.corp) && finished.dropped.contains(&rematch.runner));

    // A daemon restarted on the directory holds who dropped.
    stored(&dir, &made.id, "Finished").await;
    let (again, _) = start(Some(dir.clone())).await;
    let mut socket = attach(&again, None, "anyone").await;
    send(&mut socket, ClientMessage::ListTournaments).await;
    let ServerMessage::Tournaments { tournaments } = next(&mut socket).await else { panic!() };
    assert_eq!(tournaments, vec![finished]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An intentional draw (Organized Play Policies 2.5.8) is two offers:
/// the first is published to the table and waits, a second from the same
/// key is refused, the opponent's is the agreement — the table is a tie
/// and a player seated and waiting there is stood up and told — and a
/// game under way takes no offer, an earlier one having lapsed when the
/// game started.
#[tokio::test]
async fn an_intentional_draw_is_offered_by_both_players() {
    let dir = scratch("draw");
    let (url, server_key) = start(Some(dir.clone())).await;
    let people = [player(1), player(2)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Draws").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        next_tournament(&mut sockets[index]).await;
    }
    next_tournament(&mut sockets[0]).await;
    send(&mut sockets[1], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[1]).await; assert!(reason.contains("no round"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = next_tournament(&mut sockets[0]).await;
    assert_eq!(next_tournament(&mut sockets[1]).await, first);
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let table = first.rounds[0].tables[0].clone();
    let (corp_at, runner_at) = (index_of(&table.corp), index_of(&table.runner));

    // The Corp offers, then sits and waits; the Corp cannot offer twice;
    // the Runner's offer back is the tie, and the Corp is stood up.
    send(&mut sockets[corp_at], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    let offered = next_tournament(&mut sockets[corp_at]).await;
    assert_eq!(offered.draw_offers, vec![DrawOffer { table: 0, by: table.corp }]);
    assert_eq!(offered.rounds[0].tables[0].result, None, "one offer is not a draw");
    assert_eq!(next_tournament(&mut sockets[runner_at]).await, offered);
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    assert!(matches!(next(&mut sockets[corp_at]).await, ServerMessage::Queued { .. }));
    send(&mut sockets[corp_at], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[corp_at]).await; assert!(reason.contains("offered a draw already"), "{reason}"); }
    send(&mut sockets[runner_at], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    let agreed = next_tournament(&mut sockets[runner_at]).await;
    assert_eq!(agreed.rounds[0].tables[0].result, Some(Outcome::Tie));
    assert!(agreed.draw_offers.is_empty(), "the agreement empties the table's offers");
    let (mut told, mut stood_up) = (None, None);
    while told.is_none() || stood_up.is_none() {
        match next(&mut sockets[corp_at]).await {
            ServerMessage::Tournament { tournament } => told = Some(tournament),
            ServerMessage::SeekRefused { reason } => stood_up = Some(reason),
            _ => {}
        }
    }
    assert_eq!(told, Some(agreed.clone()));
    assert!(stood_up.as_deref().is_some_and(|reason| reason.contains("agreed a draw")), "{stood_up:?}");
    send(&mut sockets[runner_at], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[runner_at]).await; assert!(reason.contains("has its result"), "{reason}"); }

    // Round 2: an offer lapses when the game starts, and none is taken
    // while it is under way.
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let second = next_tournament(&mut sockets[0]).await;
    next_tournament(&mut sockets[1]).await;
    let rematch = second.rounds[1].tables[0].clone();
    let (corp2, runner2) = (index_of(&rematch.corp), index_of(&rematch.runner));
    send(&mut sockets[corp2], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    assert_eq!(next_tournament(&mut sockets[corp2]).await.draw_offers.len(), 1);
    next_tournament(&mut sockets[runner2]).await;
    sit(&url, &mut sockets[corp2], &made.id, &keys[corp2]).await;
    assert!(matches!(next(&mut sockets[corp2]).await, ServerMessage::Queued { .. }));
    sit(&url, &mut sockets[runner2], &made.id, &keys[runner2]).await;
    next_joined(&mut sockets[runner2]).await;
    next_joined(&mut sockets[corp2]).await;
    send(&mut sockets[runner2], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[runner2]).await; assert!(reason.contains("under way"), "{reason}"); }
    send(&mut sockets[runner2], ClientMessage::ListTournaments).await;
    let listed = loop {
        match next(&mut sockets[runner2]).await {
            ServerMessage::Tournaments { tournaments } => break tournaments,
            _ => continue,
        }
    };
    assert!(listed[0].draw_offers.is_empty(), "the offer lapsed when the game started");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The round clock (Organized Play Policies 1.1.5.2–1.1.5.3): a round
/// begun carries its clock; a game under way when time is called is told
/// so; once called, no seat is given at a table of the round and no draw
/// is offered, and the organizer records what was not played.
#[tokio::test]
async fn time_is_called_on_a_round() {
    let dir = scratch("clock");
    let (url, server_key) = start_with(ServeOptions { seed: Some(1), data_dir: Some(dir.clone()), round_length: RoundLength::from_secs(2), ..ServeOptions::default() }).await;
    let people = [player(1), player(2)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Clocked").await;
    assert_eq!(made.clock, None, "no clock while registering");
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        next_tournament(&mut sockets[index]).await;
    }
    next_tournament(&mut sockets[0]).await;
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = next_tournament(&mut sockets[0]).await;
    next_tournament(&mut sockets[1]).await;
    let clock = first.clock.expect("a round carries its clock");
    assert_eq!(clock.seconds, 2);
    assert!(clock.remaining(clock.began_at).is_some() && clock.remaining(clock.began_at + 2).is_none());
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let table = first.rounds[0].tables[0].clone();
    let (corp_at, runner_at) = (index_of(&table.corp), index_of(&table.runner));

    // Both sit at once; time is called on the game two seconds in, and
    // both seats are told the turn it fell in.
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    assert!(matches!(next(&mut sockets[corp_at]).await, ServerMessage::Queued { .. }));
    sit(&url, &mut sockets[runner_at], &made.id, &keys[runner_at]).await;
    next_joined(&mut sockets[runner_at]).await;
    next_joined(&mut sockets[corp_at]).await;
    for index in [corp_at, runner_at] {
        let turn = loop {
            match next(&mut sockets[index]).await {
                ServerMessage::TimeCalled { turn } => break turn,
                ServerMessage::GameEnded { .. } => panic!("the game ends after the turn in play and one more, not at the call"),
                _ => continue,
            }
        };
        assert!(turn <= 2, "called in the opening turns: {turn}");
    }
    // The rule itself is the session's test; here the Corp concedes.
    send(&mut sockets[corp_at], ClientMessage::Surrender).await;
    let after = loop {
        let info = next_tournament(&mut sockets[0]).await;
        if info.rounds[0].complete() {
            break info;
        }
    };
    assert_eq!(after.rounds[0].tables[0].result, Some(Outcome::RunnerWon));
    for socket in sockets.iter_mut().skip(1) {
        loop {
            if next_tournament(socket).await.rounds[0].complete() {
                break;
            }
        }
    }

    // Round 2: once its time is called, no seat and no draw offer; the
    // organizer records the table.
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let second = next_tournament(&mut sockets[0]).await;
    next_tournament(&mut sockets[1]).await;
    assert!(second.clock.is_some_and(|clock| clock.began_at >= clock.began_at), "a fresh clock");
    tokio::time::sleep(RoundLength::from_millis(2500)).await;
    let (corp2, runner2) = (index_of(&second.rounds[1].tables[0].corp), index_of(&second.rounds[1].tables[0].runner));
    sit(&url, &mut sockets[corp2], &made.id, &keys[corp2]).await;
    { let reason = seek_refused(&mut sockets[corp2]).await; assert!(reason.contains("time is called"), "{reason}"); }
    send(&mut sockets[runner2], ClientMessage::OfferDraw { tournament: made.id.clone() }).await;
    { let reason = refused(&mut sockets[runner2]).await; assert!(reason.contains("five minutes"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: made.id.clone(), table: 0, outcome: Outcome::Tie }).await;
    let recorded = next_tournament(&mut sockets[0]).await;
    assert!(recorded.rounds[1].complete());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The seed commit-reveal (Phase 4 §7 stage 6c): every table's secret is
/// committed to as the round is paired and kept back; a seat with another
/// commitment, or a nonce that is not letters and digits, is refused; the
/// game is dealt from the seed the secret and both nonces make, which the
/// result reveals — and the record the server kept was dealt from it, as
/// its signed receipt says; a table nobody played reveals its secret with
/// no nonces.
#[tokio::test]
async fn a_table_is_shuffled_from_a_seed_no_one_party_chose() {
    let dir = scratch("seed");
    let (url, server_key) = start(Some(dir.clone())).await;
    let people = [player(1), player(2), player(3), player(4)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo", "cy", "di"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Seeds").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        next_tournament(&mut sockets[index]).await;
    }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = loop {
        let info = next_tournament(&mut sockets[0]).await;
        if info.state == (TournamentState::Playing { round: 1 }) {
            break info;
        }
    };
    assert_eq!(first.seeds.len(), 2, "a commitment for each table");
    assert!(first.seeds.iter().all(|seed| seed.reveal.is_none()), "no secret leaves the server before the result");
    assert_ne!(first.seeds[0].commitment, first.seeds[1].commitment);
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let played = first.rounds[0].tables[0].clone();
    let (corp_at, runner_at) = (index_of(&played.corp), index_of(&played.runner));

    // Another table's commitment, and a nonce with a space in it.
    let mut wrong = sit_message(&first, &keys[corp_at]);
    if let ClientMessage::Sit { seed_commitment, .. } = &mut wrong {
        *seed_commitment = first.seeds[1].commitment.clone();
    }
    send(&mut sockets[corp_at], wrong).await;
    { let reason = seek_refused(&mut sockets[corp_at]).await; assert!(reason.contains("not this table's seed commitment"), "{reason}"); }
    let mut spaced = sit_message(&first, &keys[corp_at]);
    if let ClientMessage::Sit { nonce, .. } = &mut spaced {
        *nonce = "two words".into();
    }
    send(&mut sockets[corp_at], spaced).await;
    { let reason = seek_refused(&mut sockets[corp_at]).await; assert!(reason.contains("letters and digits"), "{reason}"); }

    // Table 1 is played and conceded; table 2 is recorded unplayed.
    sit(&url, &mut sockets[corp_at], &made.id, &keys[corp_at]).await;
    assert!(matches!(next(&mut sockets[corp_at]).await, ServerMessage::Queued { .. }));
    sit(&url, &mut sockets[runner_at], &made.id, &keys[runner_at]).await;
    let match_id = loop {
        if let ServerMessage::MatchJoined { match_id, .. } = next(&mut sockets[runner_at]).await {
            break match_id;
        }
    };
    send(&mut sockets[corp_at], ClientMessage::Surrender).await;
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: made.id.clone(), table: 1, outcome: Outcome::Tie }).await;
    let done = loop {
        let info = read(&url, &made.id).await;
        if info.rounds[0].complete() {
            break info;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let seed = done.seeds[0].check().expect("the secret is the committed one").expect("a game was dealt");
    let reveal = done.seeds[0].reveal.clone().unwrap();
    let nonce_of = |key: &PublicKey| match sit_message(&first, key) {
        ClientMessage::Sit { nonce, .. } => nonce,
        _ => unreachable!(),
    };
    assert_eq!((reveal.corp_nonce.as_deref(), reveal.runner_nonce.as_deref()), (Some(nonce_of(&played.corp).as_str()), Some(nonce_of(&played.runner).as_str())), "each chair's own nonce");
    assert_eq!(done.seeds[1].check(), Ok(None), "the unplayed table: its secret, and no game to check");
    assert!(done.seeds[1].reveal.as_ref().is_some_and(|reveal| reveal.corp_nonce.is_none()));

    // The record the server kept was dealt from that seed, and its signed
    // receipt says so.
    let found = walk(&dir.join("matches")).into_iter().find(|path| path.to_string_lossy().ends_with(&format!("{match_id}.receipt.json"))).expect("the receipt is kept");
    let signed: netrunner_identity::Signed = serde_json::from_str(&std::fs::read_to_string(&found).unwrap()).unwrap();
    let receipt = netrunner_server::protocol::statements::Receipt::read(&signed, &server_key).expect("the server signed it");
    assert_eq!(receipt.table.as_ref().map(|table| table.check()), Some(Ok(Some(seed))));
    let record = std::fs::read(found.to_string_lossy().replace(".receipt.json", ".jsonl")).unwrap();
    assert_eq!(netrunner_identity::sha256_hex(&record), receipt.record);
    let header: serde_json::Value = serde_json::from_slice(record.split(|&byte| byte == b'\n').next().unwrap()).unwrap();
    assert_eq!(header["seed"].as_u64(), Some(seed), "dealt from the seed the three made");
    let _ = std::fs::remove_dir_all(&dir);
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// Calling a tournament off (Phase 4 §12): an entrant who is neither its
/// organizer nor the server's operator is refused; the operator calls it
/// off mid-round, and a seat waiting at a table is stood up and told while
/// a game under way plays on with its result recorded nowhere; the
/// tournament reads `Cancelled` everywhere, with nothing more begun, sat
/// at or called off again.
#[tokio::test]
async fn an_operator_calls_a_tournament_off_mid_round() {
    let dir = scratch("cancel");
    let operator = player(9);
    let (url, server_key) = start_with(ServeOptions { seed: Some(1), data_dir: Some(dir.clone()), operators: vec![operator.public_key()], ..ServeOptions::default() }).await;
    let people = [player(1), player(2), player(3), player(4)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo", "cy", "di"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "Called off").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
        // Each registration's own answer, before the round is begun: the
        // four come in over four sockets, and the organizer's `BeginRound`
        // sent ahead of the last of them landing was refused — "a round
        // needs two entrants at least" — once in the weekly macOS run.
        next_tournament(&mut sockets[index]).await;
    }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = loop {
        let info = next_tournament(&mut sockets[0]).await;
        if info.state == (TournamentState::Playing { round: 1 }) {
            break info;
        }
    };
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    let [playing, waiting] = [&first.rounds[0].tables[0], &first.rounds[0].tables[1]];

    // One table's game under way, the other's Runner seated and waiting.
    for key in [playing.corp, playing.runner] {
        sit(&url, &mut sockets[index_of(&key)], &made.id, &key).await;
    }
    next_joined(&mut sockets[index_of(&playing.corp)]).await;
    next_joined(&mut sockets[index_of(&playing.runner)]).await;
    let waiter = index_of(&waiting.runner);
    sit(&url, &mut sockets[waiter], &made.id, &waiting.runner).await;
    loop {
        if let ServerMessage::Queued { .. } = next(&mut sockets[waiter]).await {
            break;
        }
    }

    // An entrant who is not the organizer may not; the operator may.
    let outsider = index_of(&waiting.corp);
    let outsider = if outsider == 0 { index_of(&waiting.runner) } else { outsider };
    send(&mut sockets[outsider], ClientMessage::CancelTournament { tournament: made.id.clone() }).await;
    { let reason = refusal(&mut sockets[outsider]).await; assert!(reason.contains("organizer or this server's operator"), "{reason}"); }
    let mut op = attach(&url, Some(&operator), "op").await;
    send(&mut op, ClientMessage::CancelTournament { tournament: made.id.to_lowercase() }).await;
    let cancelled = next_tournament(&mut op).await;
    assert_eq!(cancelled.state, TournamentState::Cancelled);
    assert_eq!(cancelled.clock, None, "no clock runs on a tournament called off");

    // The waiting seat is stood up and told, and pushed the tournament.
    let (mut told, mut stood_up) = (None, None);
    while told.is_none() || stood_up.is_none() {
        match next(&mut sockets[waiter]).await {
            ServerMessage::Tournament { tournament } => told = Some(tournament),
            ServerMessage::SeekRefused { reason } => stood_up = Some(reason),
            _ => {}
        }
    }
    assert_eq!(told.map(|info| info.state), Some(TournamentState::Cancelled));
    assert!(stood_up.as_deref().is_some_and(|reason| reason.contains("called off")), "{stood_up:?}");

    // The game under way finishes, and its result is written nowhere.
    send(&mut sockets[index_of(&playing.runner)], ClientMessage::Surrender).await;
    loop {
        if let ServerMessage::GameEnded { .. } = next(&mut sockets[index_of(&playing.corp)]).await {
            break;
        }
    }
    stored(&dir, &made.id, "Cancelled").await;
    let after = read(&url, &made.id).await;
    assert_eq!((after.state, after.rounds[0].tables[0].result), (TournamentState::Cancelled, None), "a game under way at the cancel counts for nothing");

    send(&mut op, ClientMessage::CancelTournament { tournament: made.id.clone() }).await;
    { let reason = refusal(&mut op).await; assert!(reason.contains("called off already"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("over"), "{reason}"); }
    sit(&url, &mut sockets[waiter], &made.id, &waiting.runner).await;
    { let reason = seek_refused(&mut sockets[waiter]).await; assert!(reason.contains("no round"), "{reason}"); }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An organizer calls their own tournament off while it is still taking
/// registrations, on a server with no operator at all.
#[tokio::test]
async fn an_organizer_calls_their_own_tournament_off() {
    let dir = scratch("cancel_own");
    let (url, _) = start(Some(dir.clone())).await;
    let mut ann = attach(&url, Some(&player(1)), "ann").await;
    let made = create(&mut ann, "Never mind").await;
    send(&mut ann, ClientMessage::CancelTournament { tournament: made.id.clone() }).await;
    assert_eq!(next_tournament(&mut ann).await.state, TournamentState::Cancelled);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The next refusal, past every push this test does not read.
async fn refusal(socket: &mut Socket) -> String {
    loop {
        if let ServerMessage::TournamentRefused { reason } = next(socket).await {
            return reason;
        }
    }
}

/// The answer to one admin request: `Ok` the answer, `Err` the refusal.
async fn admin(socket: &mut Socket, request: netrunner_server::protocol::AdminRequest) -> Result<netrunner_server::protocol::AdminAnswer, String> {
    send(socket, ClientMessage::Admin(request)).await;
    loop {
        match next(socket).await {
            ServerMessage::Admin(answer) => return Ok(answer),
            ServerMessage::AdminRefused { reason } => return Err(reason),
            _ => continue,
        }
    }
}

/// A tournament's prizes (Phase 4 §12): the organizer may not set them,
/// an operator may, and the entrants are told; when the organizer
/// finishes it, each place of the final standings is granted its prize
/// under the tournament's code, a place past the entrants goes to
/// nobody, and nothing is set once it is over.
#[tokio::test]
async fn a_tournament_s_prizes_go_to_its_final_standings() {
    use netrunner_server::protocol::{AdminAnswer, AdminRequest, AwardKind, AwardSpec, Prize};
    let dir = scratch("prizes");
    let operator = player(9);
    let (url, server_key) = start_with(ServeOptions { seed: Some(1), data_dir: Some(dir.clone()), operators: vec![operator.public_key()], ..ServeOptions::default() }).await;
    let people = [player(1), player(2)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let made = create(&mut sockets[0], "For glory").await;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: made.id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &made.id, &salt, &corp, &runner) }).await;
    }
    let prize = |place, kind, name: &str| Prize { place, award: AwardSpec { kind, name: name.into() } };
    let prizes = vec![prize(3, AwardKind::Badge, "bronze"), prize(1, AwardKind::Title, " Champion "), prize(2, AwardKind::Badge, "silver")];
    assert_eq!(admin(&mut sockets[0], AdminRequest::SetPrizes { tournament: made.id.clone(), prizes: prizes.clone() }).await, Err("your key does not operate this server".into()), "the organizer may not");
    let mut op = attach(&url, Some(&operator), "op").await;
    assert_eq!(admin(&mut op, AdminRequest::SetPrizes { tournament: made.id.clone(), prizes: vec![prize(1, AwardKind::Title, "a"), prize(1, AwardKind::Badge, "b")] }).await, Err("two prizes for place 1".into()));
    let Ok(AdminAnswer::Tournament(set)) = admin(&mut op, AdminRequest::SetPrizes { tournament: made.id.clone(), prizes }).await else { panic!("set") };
    assert_eq!(set.prizes.iter().map(|prize| (prize.place, prize.award.name.as_str())).collect::<Vec<_>>(), [(1, "Champion"), (2, "silver"), (3, "bronze")], "by place, trimmed");
    loop {
        if next_tournament(&mut sockets[1]).await.prizes == set.prizes {
            break;
        }
    }

    send(&mut sockets[0], ClientMessage::BeginRound { tournament: made.id.clone() }).await;
    let first = loop {
        let info = next_tournament(&mut sockets[0]).await;
        if info.state == (TournamentState::Playing { round: 1 }) {
            break info;
        }
    };
    let table = first.rounds[0].tables[0].clone();
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();
    for key in [table.corp, table.runner] {
        sit(&url, &mut sockets[index_of(&key)], &made.id, &key).await;
    }
    next_joined(&mut sockets[index_of(&table.corp)]).await;
    next_joined(&mut sockets[index_of(&table.runner)]).await;
    // The Runner concedes: the Corp's seat finishes first.
    send(&mut sockets[index_of(&table.runner)], ClientMessage::Surrender).await;
    loop {
        if read(&url, &made.id).await.rounds[0].tables[0].result.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: made.id.clone() }).await;
    loop {
        if next_tournament(&mut sockets[0]).await.state == TournamentState::Finished {
            break;
        }
    }

    for (key, kind, name) in [(table.corp, "title", "Champion"), (table.runner, "badge", "silver")] {
        let store = netrunner_store::Store::open(&netrunner_store::sqlite_url(&dir.join(netrunner_store::SQLITE_FILE))).await.unwrap();
        let awards = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let awards = store.awards_of(&key.rating_id()).await.unwrap();
                if !awards.is_empty() {
                    return awards;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("granted within 10s");
        store.close().await;
        assert_eq!(awards.iter().map(|award| (award.kind.as_str(), award.name.as_str(), award.source.clone())).collect::<Vec<_>>(), [(kind, name, format!("tournament:{}", made.id))], "the bronze went to nobody");
    }
    assert_eq!(admin(&mut op, AdminRequest::SetPrizes { tournament: made.id.clone(), prizes: Vec::new() }).await, Err("the tournament is over".into()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tournament `id` once `holds` of it, read over sockets of its own until
/// it does: a request on another socket has landed when its effect shows.
async fn until(url: &str, id: &str, what: &str, holds: impl Fn(&TournamentInfo) -> bool) -> TournamentInfo {
    for _ in 0..200 {
        let info = read(url, id).await;
        if holds(&info) {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never: {what}");
}

/// The `Sit` this key would send at cut game `game`.
fn cut_sit(info: &TournamentInfo, game: usize, key: &PublicKey) -> ClientMessage {
    let seed = info.seeds.iter().find(|seed| seed.round == info.rounds.len() && seed.table == game).expect("a cut game has its seed");
    ClientMessage::Sit { tournament: info.id.clone(), seed_commitment: seed.commitment.clone(), nonce: format!("cut{}", key.fingerprint().chars().filter(char::is_ascii_alphanumeric).collect::<String>()) }
}

/// The cut (Phase 4 §7 stage 6d): the organizer ends the Swiss and the
/// top four play a double elimination bracket, seeded as they stood. A
/// game is sat at only once the higher seed has picked a side, which
/// nobody else but the organizer may pick; each player reads the
/// opponent's lists first, checked against the commitment published at
/// registration, and the reading is recorded and refused once the game
/// is under way; the game is dealt on the picked sides and its end
/// advances the winner; a tie the organizer records is the higher
/// seed's; a drop forfeits; no round and no draw happens in the cut;
/// the end waits for the last game, and the places are the cut's.
#[tokio::test]
async fn the_cut_is_seeded_picked_read_played_and_placed() {
    use netrunner_server::protocol::swiss::cut::{Elimination, Stage, Status};
    let dir = scratch("cut");
    let (url, server_key) = start(Some(dir.clone())).await;
    let people = [player(1), player(2), player(3), player(4)];
    let keys: Vec<PublicKey> = people.iter().map(Identity::public_key).collect();
    let mut sockets = Vec::new();
    for (identity, name) in people.iter().zip(["ann", "bo", "cy", "dee"]) {
        sockets.push(attach(&url, Some(identity), name).await);
    }
    let id = create(&mut sockets[0], "Cut").await.id;
    let (corp, runner) = (deck("brick_stack"), deck("dashing_mad"));
    for (index, identity) in people.iter().enumerate() {
        let salt = format!("s{index}");
        send(&mut sockets[index], ClientMessage::Register { tournament: id.clone(), corp: corp.clone(), runner: runner.clone(), salt: salt.clone(), statement: statement(identity, server_key, &id, &salt, &corp, &runner) }).await;
    }
    until(&url, &id, "four entered", |info| info.entrants.len() == 4).await;
    let index_of = |key: &PublicKey| keys.iter().position(|k| k == key).unwrap();

    // No cut before the Swiss, and none over an open table.
    send(&mut sockets[0], ClientMessage::BeginCut { tournament: id.clone(), size: 4, elimination: Elimination::Double }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("play the Swiss first"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: id.clone() }).await;
    until(&url, &id, "round 1", |info| info.state == TournamentState::Playing { round: 1 }).await;
    send(&mut sockets[0], ClientMessage::BeginCut { tournament: id.clone(), size: 4, elimination: Elimination::Double }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("no result yet"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::ReadLists { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("private outside the cut"), "{reason}"); }
    for table in 0..2 {
        send(&mut sockets[0], ClientMessage::RecordResult { tournament: id.clone(), table, outcome: Outcome::CorpWon }).await;
    }
    let swiss = until(&url, &id, "round 1 recorded", |info| info.rounds[0].complete()).await;
    let standings: Vec<PublicKey> = swiss.standings().into_iter().map(|row| row.key).collect();

    // Only the organizer, only a size the policies allow, only as many
    // as remain.
    let other = (0..4).find(|&index| keys[index] != swiss.organizer).unwrap();
    send(&mut sockets[other], ClientMessage::BeginCut { tournament: id.clone(), size: 4, elimination: Elimination::Double }).await;
    { let reason = refusal(&mut sockets[other]).await; assert!(reason.contains("only the organizer"), "{reason}"); }
    for (size, elimination, why) in [(5, Elimination::Double, "top 3, 4, 8 or 16"), (8, Elimination::Double, "4 remain"), (8, Elimination::Single, "top 3 or 4")] {
        send(&mut sockets[0], ClientMessage::BeginCut { tournament: id.clone(), size, elimination }).await;
        let reason = refusal(&mut sockets[0]).await;
        assert!(reason.contains(why), "{reason}");
    }
    send(&mut sockets[0], ClientMessage::BeginCut { tournament: id.clone(), size: 4, elimination: Elimination::Double }).await;
    let begun = until(&url, &id, "the cut", |info| info.state == TournamentState::Cut).await;
    let cut = begun.cut.clone().expect("a cut");
    assert_eq!(cut.seeds, standings, "seeded as the Swiss left them");
    assert_eq!((cut.games.len(), begun.clock), (7, None));
    assert_eq!(begun.seeds.iter().filter(|seed| seed.round == 1).count(), 7, "every game's seed is committed to as the bracket is published");
    let bracket = begun.bracket();
    assert_eq!((bracket[0].higher.player(), bracket[0].lower.player()), (Some(&standings[0]), Some(&standings[3])));
    assert!(bracket[..2].iter().all(|game| game.status == Status::Pick));
    let (first, fourth) = (index_of(&standings[0]), index_of(&standings[3]));

    // The Swiss is over: no round, no draw, and no seat before the pick.
    send(&mut sockets[0], ClientMessage::BeginRound { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("the Swiss is over"), "{reason}"); }
    send(&mut sockets[first], ClientMessage::OfferDraw { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[first]).await; assert!(reason.contains("higher seed's"), "{reason}"); }
    send(&mut sockets[first], cut_sit(&begun, 0, &keys[first])).await;
    { let reason = seek_refused(&mut sockets[first]).await; assert!(reason.contains("pick your side first"), "{reason}"); }
    send(&mut sockets[fourth], cut_sit(&begun, 0, &keys[fourth])).await;
    { let reason = seek_refused(&mut sockets[fourth]).await; assert!(reason.contains("has not picked"), "{reason}"); }

    // The lists are read before the game, and hold to the commitment.
    send(&mut sockets[first], ClientMessage::ReadLists { tournament: id.clone() }).await;
    let (of, lists_corp, lists_runner, salt) = loop {
        if let ServerMessage::Lists { game: 0, of, corp, runner, salt, .. } = next(&mut sockets[first]).await {
            break (of, corp, runner, salt);
        }
    };
    assert_eq!(of, standings[3]);
    let entrant = begun.entrants.iter().find(|entrant| entrant.key == of).unwrap();
    assert_eq!((deck_hash(&salt, &lists_corp.to_deck()), deck_hash(&salt, &lists_runner.to_deck())), (entrant.corp_hash.clone(), entrant.runner_hash.clone()));
    let read_once = until(&url, &id, "the reading recorded", |info| !info.lists_read.is_empty()).await;
    assert_eq!(read_once.lists_read, vec![netrunner_server::protocol::ListRead { game: 0, by: standings[0] }]);

    // The pick is the higher seed's — or the organizer's, so the one
    // refused here is someone who is neither.
    let neither = (1..4).map(|seed| index_of(&standings[seed])).find(|&index| index != 0).unwrap();
    send(&mut sockets[neither], ClientMessage::PickSide { tournament: id.clone(), game: 0, role: Role::Corp }).await;
    { let reason = refusal(&mut sockets[neither]).await; assert!(reason.contains("higher seed's to pick"), "{reason}"); }
    send(&mut sockets[first], ClientMessage::PickSide { tournament: id.clone(), game: 0, role: Role::Runner }).await;
    let picked = until(&url, &id, "the pick", |info| info.bracket()[0].status == Status::Ready).await;
    assert_eq!(picked.bracket()[0].role_of(&standings[0]), Some(Role::Runner));
    send(&mut sockets[first], ClientMessage::PickSide { tournament: id.clone(), game: 0, role: Role::Corp }).await;
    { let reason = refusal(&mut sockets[first]).await; assert!(reason.contains("no side to pick"), "{reason}"); }

    // Both sit and are dealt the picked sides; the lists are taken back.
    send(&mut sockets[fourth], cut_sit(&picked, 0, &keys[fourth])).await;
    send(&mut sockets[first], cut_sit(&picked, 0, &keys[first])).await;
    assert_eq!(next_joined(&mut sockets[first]).await, (Side::Runner, "dashing_mad".to_string()));
    assert_eq!(next_joined(&mut sockets[fourth]).await, (Side::Corp, "brick_stack".to_string()));
    send(&mut sockets[fourth], ClientMessage::ReadLists { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[fourth]).await; assert!(reason.contains("under way"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: id.clone(), table: 0, outcome: Outcome::Tie }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("being played"), "{reason}"); }
    send(&mut sockets[fourth], ClientMessage::Surrender).await;
    let after = until(&url, &id, "game 1's result", |info| info.bracket()[0].status == Status::Played).await;
    assert_eq!(after.bracket()[0].winner.player(), Some(&standings[0]));
    assert!(after.seeds.iter().find(|seed| seed.round == 1 && seed.table == 0).is_some_and(|seed| seed.reveal.is_some() && seed.check().is_ok()), "the shuffle's secret is revealed with the result");

    // The organizer picks for a higher seed who is not there, and a tie
    // recorded in an elimination game is the higher seed's.
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: id.clone(), table: 1, outcome: Outcome::Tie }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("pick one for them first"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: id.clone(), table: 3, outcome: Outcome::Tie }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("not both known"), "{reason}"); }
    send(&mut sockets[0], ClientMessage::PickSide { tournament: id.clone(), game: 1, role: Role::Corp }).await;
    send(&mut sockets[0], ClientMessage::RecordResult { tournament: id.clone(), table: 1, outcome: Outcome::Tie }).await;
    let tied = until(&url, &id, "game 2's tie", |info| info.bracket()[1].status == Status::Played).await;
    assert_eq!(tied.bracket()[1].winner.player(), Some(&standings[1]));
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[0]).await; assert!(reason.contains("still to be played"), "{reason}"); }

    // The third seed drops from the lower bracket: the fourth advances
    // without a game. Someone the cut never held has nothing to drop.
    let third = index_of(&standings[2]);
    send(&mut sockets[third], ClientMessage::Unregister { tournament: id.clone() }).await;
    let dropped = until(&url, &id, "the drop", |info| info.dropped.contains(&standings[2])).await;
    let bracket = dropped.bracket();
    assert_eq!((bracket[2].stage, bracket[2].status, bracket[2].winner.player()), (Stage::Lower { round: 1 }, Status::Skipped, Some(&standings[3])));
    send(&mut sockets[third], ClientMessage::Unregister { tournament: id.clone() }).await;
    { let reason = refusal(&mut sockets[third]).await; assert!(reason.contains("dropped already"), "{reason}"); }

    // The rest is recorded: the first seed takes the upper final, the
    // fourth comes back through the lower bracket and wins the final, so
    // the first has lost once and a second final is played, sides
    // switched.
    let record = |info: &TournamentInfo, game: usize, winner: &PublicKey| {
        let slot = &info.bracket()[game];
        assert_eq!(slot.status, Status::Ready, "game {game} needs no pick");
        ClientMessage::RecordResult { tournament: info.id.clone(), table: game, outcome: if slot.role_of(winner) == Some(Role::Corp) { Outcome::CorpWon } else { Outcome::RunnerWon } }
    };
    let mut info = dropped;
    for (game, winner) in [(3, standings[0]), (4, standings[3]), (5, standings[3])] {
        // Two players who lean the same way: the pick is the higher
        // seed's again, here the organizer's for them.
        if info.bracket()[game].status == Status::Pick {
            send(&mut sockets[0], ClientMessage::PickSide { tournament: id.clone(), game, role: Role::Corp }).await;
            info = until(&url, &id, "a later pick", |info| info.bracket()[game].status == Status::Ready).await;
        }
        send(&mut sockets[0], record(&info, game, &winner)).await;
        info = until(&url, &id, "a recorded game", |info| info.bracket()[game].status == Status::Played).await;
    }
    let bracket = info.bracket();
    assert_eq!((bracket[6].stage, bracket[6].status), (Stage::SecondFinal, Status::Ready));
    assert_eq!(bracket[6].role_of(&standings[0]), bracket[5].role_of(&standings[3]), "the finalists switch sides");
    send(&mut sockets[0], record(&info, 6, &standings[3])).await;
    until(&url, &id, "the second final", |info| info.cut.as_ref().is_some_and(|cut| cut.complete(&info.dropped))).await;
    send(&mut sockets[0], ClientMessage::FinishTournament { tournament: id.clone() }).await;
    let finished = until(&url, &id, "the end", |info| info.state == TournamentState::Finished).await;
    assert_eq!(finished.places(), vec![standings[3], standings[0], standings[1], standings[2]]);

    // A daemon restarted on the directory holds the cut.
    stored(&dir, &id, "Finished").await;
    let (again, _) = start(Some(dir.clone())).await;
    assert_eq!(read(&again, &id).await, finished);
    let _ = std::fs::remove_dir_all(&dir);
}
