//! The words both clients put on a tournament (Phase 4 §7 stage 6b): how
//! a tournament is named in a list, what its state is called, and which
//! of its entrants is this player — so the terminal's rows and the
//! desktop's buttons say the same thing and neither spells it twice.
//!
//! **No I/O and no rules.** Everything here reads a `TournamentInfo` the
//! server sent; the server decides who may register, whose key an entry
//! is under and what a state means. A client only shows it.

use netrunner_identity::PublicKey;
use netrunner_core::decks::DeckFile;
use netrunner_protocol::statements::deck_hash;
use netrunner_protocol::swiss::cut::{self, Elimination, Game, Seat, Stage, Status};
use netrunner_protocol::swiss::{Outcome, Role, Round, Standing, Table};
use netrunner_protocol::{DrawOffer, Entrant, TournamentInfo, TournamentState};

use crate::deck_builder::{export_text, CardBook};

use crate::settings::format_label;

/// A tournament's state in a phrase, for its row and its page.
/// Exhaustive, so a later stage (the cut) adds its words here.
pub fn state_label(state: TournamentState) -> String {
    match state {
        TournamentState::Registering => "taking registrations".to_string(),
        TournamentState::Playing { round } => format!("round {round}"),
        TournamentState::Cut => "the cut".to_string(),
        TournamentState::Finished => "finished".to_string(),
        TournamentState::Cancelled => "called off".to_string(),
    }
}

/// What each place wins, a line each — "1st: the title "Champion"" —
/// best first; none when the tournament plays for its standings alone.
pub fn prize_lines(info: &TournamentInfo) -> Vec<String> {
    info.prizes.iter().map(|prize| format!("{}: the {} {:?}", ordinal(prize.place), prize.award.kind.name().to_lowercase(), prize.award.name)).collect()
}

/// 1st, 2nd, 3rd, 4th … 11th, 12th, 13th … 21st.
pub fn ordinal(place: u32) -> String {
    let suffix = match (place % 10, place % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{place}{suffix}")
}

/// The heading over a tournament's standings: final once it is over,
/// and "as they stood" when it was called off, since nobody finished it.
/// With a cut they are the Swiss's, whatever came after: the cut's own
/// places are told with its bracket (`cut_result_lines`).
pub fn standings_heading(info: &TournamentInfo) -> &'static str {
    if info.cut.is_some() {
        return "Standings after the Swiss";
    }
    match info.state {
        TournamentState::Registering | TournamentState::Playing { .. } => "Standings",
        TournamentState::Cut => "Standings after the Swiss",
        TournamentState::Finished => "Final standings",
        TournamentState::Cancelled => "Standings when it was called off",
    }
}

/// An entrant's name by their key — the label they attached with — or the
/// key's fingerprint for a key the tournament does not list.
pub fn name_of(info: &TournamentInfo, key: &PublicKey) -> String {
    info.entrants.iter().find(|entrant| entrant.key == *key).map_or_else(|| key.fingerprint(), |entrant| entrant.name.clone())
}

/// One table of a round as a line names it: who sits where, how it
/// ended — "Table 1 · ann (Corp) vs bo (Runner) · ann won" — and, while
/// it has not, who has offered a draw there.
pub fn table_line(info: &TournamentInfo, index: usize, table: &Table<PublicKey>) -> String {
    let (corp, runner) = (name_of(info, &table.corp), name_of(info, &table.runner));
    let result = match table.result {
        None => {
            let offers: Vec<String> = draw_offers_at(info, index).map(|key| name_of(info, key)).collect();
            if offers.is_empty() { "not played yet".to_string() } else { format!("not played yet · {} offers a draw", offers.join(" and ")) }
        }
        Some(Outcome::CorpWon) => format!("{corp} won"),
        Some(Outcome::RunnerWon) => format!("{runner} won"),
        Some(Outcome::Tie) => "a tie".to_string(),
    };
    format!("Table {} · {corp} (Corp) vs {runner} (Runner) · {result}", index + 1)
}

/// Who has offered an intentional draw at table `index` of the current
/// round and not been answered (Organized Play Policies 2.5.8).
pub fn draw_offers_at(info: &TournamentInfo, index: usize) -> impl Iterator<Item = &PublicKey> {
    info.draw_offers.iter().filter(move |offer| offer.table == index).map(|offer: &DrawOffer| &offer.by)
}

/// Whether this key has a draw offer standing at its table this round.
pub fn has_offered_draw(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    key.is_some_and(|key| my_table(info, Some(key)).is_some_and(|(index, _, _)| draw_offers_at(info, index).any(|by| by == key)))
}

/// Whether this key may offer a draw: a table this round with no result,
/// and no offer of theirs standing there. The server refuses one while
/// the game is under way; the page shows the button and lets it say so.
pub fn may_offer_draw(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    my_table(info, key).is_some_and(|(_, _, table)| table.result.is_none()) && !has_offered_draw(info, key)
}

/// The bye's line, when the round has one.
pub fn bye_line(info: &TournamentInfo, round: &Round<PublicKey>) -> Option<String> {
    round.bye.as_ref().map(|key| format!("{} sits this round out with a bye", name_of(info, key)))
}

/// One row of the standings: rank, name, points, the record as
/// wins–ties–losses with byes noted, the two tiebreakers to two places,
/// and "dropped" for a player who left — "1. ann · 6 pts · 2–0–0 · SoS
/// 1.50 · ESoS 1.25".
pub fn standing_row(info: &TournamentInfo, rank: usize, standing: &Standing<PublicKey>) -> String {
    let byes = match standing.byes {
        0 => String::new(),
        1 => " (a bye)".to_string(),
        n => format!(" ({n} byes)"),
    };
    let dropped = if info.dropped.contains(&standing.key) { " · dropped" } else { "" };
    format!(
        "{rank}. {} · {} pts · {}–{}–{}{byes} · SoS {:.2} · ESoS {:.2}{dropped}",
        name_of(info, &standing.key),
        standing.points,
        standing.wins + standing.byes,
        standing.ties,
        standing.losses,
        standing.sos,
        standing.esos
    )
}

/// This key's place in the round being played: the table's index, the
/// chair, and the opponent — or `None` for the bye and for a key not in
/// the tournament.
pub fn my_table<'a>(info: &'a TournamentInfo, key: Option<&PublicKey>) -> Option<(usize, Role, &'a Table<PublicKey>)> {
    let key = key?;
    let (index, table) = info.current_round()?.table_of(key)?;
    Some((index, table.role_of(key)?, table))
}

/// What the page says about the round for this key: their table and
/// chair, their bye, or that the round is being played without them.
pub fn round_line(info: &TournamentInfo, key: Option<&PublicKey>) -> Option<String> {
    if info.state == TournamentState::Cut {
        return Some(cut_line(info, key));
    }
    let round = info.current_round()?;
    let number = match info.state {
        TournamentState::Playing { round } => round,
        _ => return None,
    };
    Some(match (my_table(info, key), key) {
        (Some((index, role, table)), Some(my_key)) => {
            let opponent = table.opponent_of(my_key).map_or_else(String::new, |opponent| name_of(info, opponent));
            match table.result {
                None => {
                    let mut line = format!("Round {number}: you play {role:?} against {opponent} at table {}.", index + 1);
                    if has_offered_draw(info, key) {
                        line.push_str(" You have offered a draw; the table is a tie if they offer one too.");
                    } else if draw_offers_at(info, index).next().is_some() {
                        line.push_str(&format!(" {opponent} offers a draw: offer one back to agree."));
                    }
                    line
                }
                Some(_) => format!("Round {number}: your game against {opponent} at table {} is over.", index + 1),
            }
        }
        (None, Some(my_key)) if round.bye.as_ref() == Some(my_key) => format!("Round {number}: you sit this one out with a bye, which counts as a win."),
        (None, Some(_)) if is_dropped(info, key) => format!("Round {number} is being played; you have dropped."),
        _ => format!("Round {number} is being played."),
    })
}

/// The seed commitment of this key's table this round, as the server
/// published it when the round was paired: what a seat is taken with
/// (`remote::Attached::sit`, Phase 4 §7 stage 6c). `None` for the bye,
/// a key with no table, and outside a round.
pub fn my_seed_commitment(info: &TournamentInfo, key: Option<&PublicKey>) -> Option<String> {
    // A cut game is a table of the round after the last Swiss round.
    if info.state == TournamentState::Cut {
        let game = my_game(info, key)?;
        return info.seeds.iter().find(|seed| seed.round == info.rounds.len() && seed.table == game.index).map(|seed| seed.commitment.clone());
    }
    let TournamentState::Playing { round } = info.state else { return None };
    let (table, _, _) = my_table(info, key)?;
    let round = round as usize - 1;
    info.seeds.iter().find(|seed| seed.round == round && seed.table == table).map(|seed| seed.commitment.clone())
}

/// What the revealed seeds say, for the page under the standings: how
/// many games' shuffles can be checked, and whether every secret the
/// server revealed is the one it committed to when it paired the round —
/// or which tables' are not. `None` until something is revealed.
pub fn seeds_line(info: &TournamentInfo) -> Option<String> {
    let revealed: Vec<_> = info.seeds.iter().filter(|seed| seed.reveal.is_some()).collect();
    if revealed.is_empty() {
        return None;
    }
    let broken: Vec<String> = revealed.iter().filter(|seed| seed.check().is_err()).map(|seed| format!("round {} table {}", seed.round + 1, seed.table + 1)).collect();
    if !broken.is_empty() {
        return Some(format!("Shuffles: the secret the server revealed is not the one it committed to at {}.", broken.join(", ")));
    }
    let played = revealed.iter().filter(|seed| matches!(seed.check(), Ok(Some(_)))).count();
    Some(match played {
        0 => "Shuffles: every secret the server revealed is the one it committed to; no game has been dealt yet.".to_string(),
        1 => "Shuffles: every secret the server revealed is the one it committed to, and 1 game's seed can be checked.".to_string(),
        n => format!("Shuffles: every secret the server revealed is the one it committed to, and {n} games' seeds can be checked."),
    })
}

/// The round's clock at `now` (seconds since the Unix epoch, the
/// client's own): what is left, to the minute, or that time is called
/// and what that means (Organized Play Policies 1.1.5.3). `None` outside
/// a round. The server's clock and the client's may differ by a little,
/// which a minute swallows; the server is what refuses a seat.
pub fn clock_line(info: &TournamentInfo, now: u64) -> Option<String> {
    let TournamentState::Playing { round } = info.state else { return None };
    let clock = info.clock?;
    Some(match clock.remaining(now) {
        Some(left) if left >= 60 => match left.div_ceil(60) {
            1 => format!("Round {round}: 1 minute left."),
            minutes => format!("Round {round}: {minutes} minutes left."),
        },
        Some(_) => format!("Round {round}: under a minute left."),
        None => format!("Round {round}: time is called. A game under way finishes the turn in play and one more, then agenda points decide; a table not yet played is the organizer's to record."),
    })
}

/// A tournament as a list names it: its name, its format, how many have
/// entered and where it stands — "Friday Night · Startup · 4 entered ·
/// taking registrations". The code is not here: it is the page's heading,
/// because it is what a person reads out to a friend, not what they scan
/// a list by.
pub fn line(info: &TournamentInfo) -> String {
    let entered = match info.entrants.len() {
        1 => "1 entered".to_string(),
        n => format!("{n} entered"),
    };
    format!("{} · {} · {entered} · {}", info.name, format_label(info.format), state_label(info.state))
}

/// This key's entry in the tournament, if it has one.
pub fn entry_of<'a>(info: &'a TournamentInfo, key: Option<&PublicKey>) -> Option<&'a Entrant> {
    let key = key?;
    info.entrants.iter().find(|entrant| entrant.key == *key)
}

/// Whether this key holds the tournament — the one the policies give the
/// final say (Organized Play Policies 3.2.1).
pub fn is_organizer(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    key.is_some_and(|key| info.organizer == *key)
}

/// Whether this key dropped mid-event: still an entrant, still in the
/// standings, paired no more.
pub fn is_dropped(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    key.is_some_and(|key| info.dropped.contains(key))
}

/// Whether this key may drop: entered in a tournament in its rounds and
/// not dropped already. The server refuses a drop with a game under way;
/// a client shows the button and lets the server say so.
pub fn may_drop(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    let playing = match info.state {
        TournamentState::Playing { .. } => true,
        // In the cut, only its players, while they have a game ahead.
        TournamentState::Cut => key.is_some_and(|key| info.bracket().iter().any(|game| game.seats(key) && matches!(game.status, Status::Waiting | Status::Pick | Status::Ready))),
        TournamentState::Registering | TournamentState::Finished | TournamentState::Cancelled => false,
    };
    playing && entry_of(info, key).is_some() && !is_dropped(info, key)
}

/// The cuts the organizer may begin now (Phase 4 §7 stage 6d): once the
/// round being played is complete, each size the policies allow that
/// the players remaining fill (1.1.6), double elimination first and
/// single for a top 3 or 4 (1.1.10). Empty at any other time.
pub fn cuts_on_offer(info: &TournamentInfo) -> Vec<(u32, Elimination)> {
    if !info.current_round().is_some_and(Round::complete) {
        return Vec::new();
    }
    let remaining = info.entrants.len() - info.dropped.len();
    let mut offers = Vec::new();
    for elimination in [Elimination::Double, Elimination::Single] {
        offers.extend(cut::SIZES.iter().filter(|&&size| cut::problem(size, elimination, remaining).is_none()).map(|&size| (size as u32, elimination)));
    }
    offers
}

/// A cut as a button names it: "Cut to the top 4 · double elimination".
pub fn cut_offer_label(size: u32, elimination: Elimination) -> String {
    format!("Cut to the top {size} · {}", elimination_label(elimination))
}

fn elimination_label(elimination: Elimination) -> &'static str {
    match elimination {
        Elimination::Single => "single elimination",
        Elimination::Double => "double elimination",
    }
}

/// The heading over the bracket: "The cut · top 4 · double elimination".
pub fn cut_heading(info: &TournamentInfo) -> Option<String> {
    info.cut.as_ref().map(|cut| format!("The cut · top {} · {}", cut.seeds.len(), elimination_label(cut.elimination)))
}

/// A cut player by name and seed: "ann (1)".
fn seeded(info: &TournamentInfo, key: &PublicKey) -> String {
    let seed = info.cut.as_ref().and_then(|cut| cut.seeds.iter().position(|seed| seed == key));
    seed.map_or_else(|| name_of(info, key), |seed| format!("{} ({})", name_of(info, key), seed + 1))
}

fn stage_label(stage: Stage) -> String {
    match stage {
        Stage::Upper { round } => format!("Upper bracket, round {round}"),
        Stage::Lower { round } => format!("Lower bracket, round {round}"),
        Stage::Final => "Final".to_string(),
        Stage::SecondFinal => "Second final".to_string(),
    }
}

/// One game of the cut as a line names it — "Game 1 · Upper bracket,
/// round 1 · ann (1) (Corp) vs dee (4) (Runner) · ann won" — or `None`
/// for a game that is never played and tells nothing: a second final
/// the first made unnecessary, a seat nobody will fill.
pub fn game_line(info: &TournamentInfo, game: &Game<PublicKey>) -> Option<String> {
    let head = format!("Game {} · {}", game.index + 1, stage_label(game.stage));
    let seat = |seat: &Seat<PublicKey>, role: Option<Role>| match seat {
        Seat::Player(key) => match role {
            Some(role) => format!("{} ({role:?})", seeded(info, key)),
            None => seeded(info, key),
        },
        Seat::Pending | Seat::Nobody => "to be decided".to_string(),
    };
    let higher_role = game.higher_role;
    let lower_role = higher_role.map(|role| if role == Role::Corp { Role::Runner } else { Role::Corp });
    let pairing = format!("{} vs {}", seat(&game.higher, higher_role), seat(&game.lower, lower_role));
    let read: Vec<String> = info.lists_read.iter().filter(|read| read.game == game.index).map(|read| name_of(info, &read.by)).collect();
    let read = if read.is_empty() { String::new() } else { format!(" · lists read by {}", read.join(" and ")) };
    Some(match game.status {
        // A second final is told only once it is needed.
        Status::Waiting if game.stage == Stage::SecondFinal => return None,
        Status::Waiting => format!("{head} · {pairing}"),
        Status::Pick => format!("{head} · {pairing} · {} picks a side{read}", game.higher.player().map_or_else(String::new, |key| name_of(info, key))),
        Status::Ready => format!("{head} · {pairing} · not played yet{read}"),
        Status::Played => {
            let winner = game.winner.player().map_or_else(String::new, |key| name_of(info, key));
            match game.result {
                Some(Outcome::Tie) => format!("{head} · {pairing} · a tie, so {winner} advances as the higher seed"),
                _ => format!("{head} · {pairing} · {winner} won"),
            }
        }
        Status::Skipped => match (game.stage, game.winner.player(), game.lower.player()) {
            (Stage::SecondFinal, _, _) | (_, None, _) => return None,
            (_, Some(winner), Some(_)) => format!("{head} · {pairing} · {} advances: the opponent dropped", name_of(info, winner)),
            (_, Some(winner), None) => format!("{head} · {} advances with nobody to play", seeded(info, winner)),
        },
    })
}

/// Every line of the bracket worth showing, in the bracket's order, and
/// the champion's once there is one.
pub fn cut_lines(info: &TournamentInfo) -> Vec<String> {
    let mut lines: Vec<String> = info.bracket().iter().filter_map(|game| game_line(info, game)).collect();
    lines.extend(cut_result_lines(info));
    lines
}

/// What a played-out cut came to: who won it, and its players by place
/// — "1st ann · 2nd cy · 3rd dee · 4th bo" — which is what a prize's
/// place is read off (`TournamentInfo::places`). Empty until the last
/// game has a winner.
pub fn cut_result_lines(info: &TournamentInfo) -> Vec<String> {
    let Some((cut, champion)) = info.cut.as_ref().and_then(|cut| Some((cut, cut.champion(&info.dropped)?))) else { return Vec::new() };
    let places: Vec<String> = cut.placings(&info.dropped).iter().enumerate().map(|(index, key)| format!("{} {}", ordinal(index as u32 + 1), name_of(info, key))).collect();
    vec![format!("{} won the cut.", name_of(info, &champion)), format!("Places: {}", places.join(" · "))]
}

/// The cut game this key has still to play: both players known, no
/// result. `None` outside the cut.
pub fn my_game(info: &TournamentInfo, key: Option<&PublicKey>) -> Option<Game<PublicKey>> {
    let key = key?;
    if info.state != TournamentState::Cut {
        return None;
    }
    info.bracket().into_iter().find(|game| game.open() && game.seats(key))
}

/// Whether this key may take its seat in the cut: a game to play with
/// its sides settled.
pub fn may_sit_in_cut(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    my_game(info, key).is_some_and(|game| game.status == Status::Ready)
}

/// The game whose side is this key's to pick: the higher seed's, where
/// neither player's games so far decide it (1.1.11).
pub fn my_pick(info: &TournamentInfo, key: Option<&PublicKey>) -> Option<usize> {
    my_game(info, key).filter(|game| game.status == Status::Pick && game.higher.player() == key).map(|game| game.index)
}

/// Whether this key may read its opponent's lists: a cut game still to
/// play (1.1.8). The server refuses once the game is under way.
pub fn may_read_lists(info: &TournamentInfo, key: Option<&PublicKey>) -> bool {
    my_game(info, key).is_some()
}

/// The cut's games the organizer may act on, each with what is owed:
/// a side picked for a higher seed who is not there to pick, or a
/// result recorded where no game decided one (3.2.1).
pub fn organizer_games(info: &TournamentInfo) -> Vec<(usize, Status)> {
    if info.state != TournamentState::Cut {
        return Vec::new();
    }
    info.bracket().iter().filter(|game| game.open()).map(|game| (game.index, game.status)).collect()
}

/// Whether the cut has nothing left to play, so the organizer may end
/// the tournament.
pub fn cut_is_complete(info: &TournamentInfo) -> bool {
    info.state == TournamentState::Cut && info.cut.as_ref().is_some_and(|cut| cut.complete(&info.dropped))
}

/// What the page says about the cut for this key.
fn cut_line(info: &TournamentInfo, key: Option<&PublicKey>) -> String {
    let in_cut = key.is_some_and(|key| info.cut.as_ref().is_some_and(|cut| cut.seeds.contains(key)));
    let Some(my_key) = key.filter(|_| in_cut) else { return "The cut is being played.".to_string() };
    if let Some(game) = my_game(info, key) {
        let opponent = game.opponent_of(my_key).map_or_else(String::new, |opponent| name_of(info, opponent));
        let number = game.index + 1;
        return match (game.role_of(my_key), game.higher.player() == key) {
            (Some(role), _) => format!("The cut: you play {role:?} against {opponent} in game {number}. Read their lists, then sit."),
            (None, true) => format!("The cut: you play {opponent} in game {number}, and the side is yours to pick as the higher seed. Read their lists, then choose."),
            (None, false) => format!("The cut: you play {opponent} in game {number}. {opponent} picks the side, as the higher seed."),
        };
    }
    let bracket = info.bracket();
    if is_dropped(info, key) {
        "The cut is being played; you have dropped.".to_string()
    } else if info.cut.as_ref().and_then(|cut| cut.champion(&info.dropped)).as_ref() == key {
        "You won the cut.".to_string()
    } else if bracket.iter().any(|game| game.status == Status::Waiting && game.seats(my_key)) {
        "The cut: you wait for your next opponent.".to_string()
    } else {
        "The cut: you are out.".to_string()
    }
}

/// The opponent's two lists as the server showed them before a cut game
/// (`ServerMessage::Lists`, Organized Play Policies 1.1.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpponentLists {
    pub tournament: String,
    /// Into the cut's games.
    pub game: usize,
    pub of: PublicKey,
    pub corp: DeckFile,
    pub runner: DeckFile,
    /// What both lists were committed under at registration.
    pub salt: String,
}

impl OpponentLists {
    /// Whether both lists are the ones the opponent committed to when
    /// they registered: each deck's hash under the salt against the
    /// hashes the tournament has published since. `None` when `info` is
    /// another tournament or does not list them.
    pub fn hold(&self, info: &TournamentInfo) -> Option<bool> {
        let entrant = info.entrants.iter().find(|entrant| entrant.key == self.of).filter(|_| info.id == self.tournament)?;
        Some(deck_hash(&self.salt, &self.corp.to_deck()) == entrant.corp_hash && deck_hash(&self.salt, &self.runner.to_deck()) == entrant.runner_hash)
    }

    /// The lists as a page shows them: whose they are, whether they hold
    /// to the commitment, then each deck as a decklist reads.
    pub fn lines(&self, info: &TournamentInfo, book: CardBook) -> Vec<String> {
        let name = name_of(info, &self.of);
        let mut lines = vec![format!("{name}'s lists, as registered — yours to read until the game begins.")];
        lines.push(match self.hold(info) {
            Some(true) => format!("Both are the lists {name} committed to at registration."),
            Some(false) => format!("These are NOT the lists {name} committed to at registration: tell the organizer."),
            None => "The commitment they were registered under is not at hand to check them against.".to_string(),
        });
        for deck in [&self.corp, &self.runner] {
            lines.push(String::new());
            lines.extend(export_text(deck, book).lines().map(str::to_string));
        }
        lines
    }
}

/// One entrant as a list names them: the name they attached with and the
/// fingerprint of their key, since a name is a label anyone may wear and
/// the key is who they are (Phase 4 §5).
pub fn entrant_line(entrant: &Entrant) -> String {
    format!("{} · {}", entrant.name, entrant.key.fingerprint())
}

/// What the page says over its buttons about this player's standing in
/// the tournament: entered with which decks (by the hashes the server
/// published — the lists are private through Swiss), organizing it, or
/// neither.
pub fn standing_line(info: &TournamentInfo, key: Option<&PublicKey>) -> String {
    let mut parts = Vec::new();
    if is_organizer(info, key) {
        parts.push("You hold this tournament.".to_string());
    }
    match (key, entry_of(info, key)) {
        (None, _) => parts.push("This client has no key, so it cannot enter.".to_string()),
        (Some(_), Some(_)) if is_dropped(info, key) => parts.push("You dropped from this tournament; your results stand.".to_string()),
        (Some(_), Some(_)) => parts.push("You are entered, with the two decks you committed to.".to_string()),
        (Some(_), None) if info.state == TournamentState::Registering => parts.push("Not entered yet.".to_string()),
        (Some(_), None) => parts.push("Not entered.".to_string()),
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use netrunner_core::format::NsgFormat;
    use netrunner_identity::Identity;

    fn info(entrants: Vec<Entrant>) -> TournamentInfo {
        TournamentInfo { id: "K7M2QX".into(), name: "Friday Night".into(), format: NsgFormat::Startup, organizer: Identity::from_secret([1; 32]).public_key(), state: TournamentState::Registering, entrants, seeding: Vec::new(), rounds: Vec::new(), dropped: Vec::new(), draw_offers: Vec::new(), clock: None, seeds: Vec::new(), prizes: Vec::new(), cut: None, lists_read: Vec::new() }
    }

    fn entrant(byte: u8, name: &str) -> Entrant {
        let identity = Identity::from_secret([byte; 32]);
        Entrant { name: name.into(), key: identity.public_key(), corp_hash: "c".into(), runner_hash: "r".into(), commitment: identity.sign(b"test", "{}".into()) }
    }

    #[test]
    fn a_tournament_is_named_by_what_a_person_scans_a_list_for() {
        assert_eq!(line(&info(vec![])), "Friday Night · Startup · 0 entered · taking registrations");
        assert_eq!(line(&info(vec![entrant(2, "bo")])), "Friday Night · Startup · 1 entered · taking registrations");
    }

    /// The organizer is told so; an entrant is told so; a client with no
    /// key is told why it cannot enter.
    #[test]
    fn the_standing_line_says_who_this_key_is_to_the_tournament() {
        let (ann, bo, cy) = (Identity::from_secret([1; 32]).public_key(), Identity::from_secret([2; 32]).public_key(), Identity::from_secret([3; 32]).public_key());
        let info = info(vec![entrant(2, "bo")]);
        assert_eq!(standing_line(&info, Some(&ann)), "You hold this tournament. Not entered yet.");
        assert_eq!(standing_line(&info, Some(&bo)), "You are entered, with the two decks you committed to.");
        assert_eq!(standing_line(&info, Some(&cy)), "Not entered yet.");
        assert_eq!(standing_line(&info, None), "This client has no key, so it cannot enter.");
        assert!(entry_of(&info, Some(&bo)).is_some() && entry_of(&info, Some(&cy)).is_none() && entry_of(&info, None).is_none());
        assert!(is_organizer(&info, Some(&ann)) && !is_organizer(&info, Some(&bo)));
        assert!(entrant_line(&entrant(2, "bo")).starts_with("bo · "));
    }

    /// The round's words: each table by its names and result, the bye,
    /// a standing's row, and what this key is told about its own table.
    #[test]
    fn a_prize_reads_by_its_place() {
        use netrunner_protocol::{AwardKind, AwardSpec, Prize};
        let mut with = info(Vec::new());
        with.prizes = vec![Prize { place: 1, award: AwardSpec { kind: AwardKind::Title, name: "Champion".into() } }, Prize { place: 2, award: AwardSpec { kind: AwardKind::Badge, name: "silver".into() } }];
        assert_eq!(prize_lines(&with), ["1st: the title \"Champion\"", "2nd: the badge \"silver\""]);
        assert_eq!([3, 4, 11, 12, 13, 21, 22, 103, 111].map(ordinal), ["3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "103rd", "111th"]);
    }

    #[test]
    fn a_round_is_told_by_names_and_this_key_by_its_table() {
        let (ann, bo, cy) = (Identity::from_secret([2; 32]).public_key(), Identity::from_secret([3; 32]).public_key(), Identity::from_secret([4; 32]).public_key());
        let mut info = info(vec![entrant(2, "ann"), entrant(3, "bo"), entrant(4, "cy")]);
        info.seeding = vec![ann, bo, cy];
        info.rounds = vec![Round { tables: vec![Table { corp: bo, runner: ann, result: None }], bye: Some(cy) }];
        info.state = TournamentState::Playing { round: 1 };
        assert_eq!(state_label(info.state), "round 1");
        assert_eq!(line(&info), "Friday Night · Startup · 3 entered · round 1");
        assert_eq!(table_line(&info, 0, &info.rounds[0].tables[0]), "Table 1 · bo (Corp) vs ann (Runner) · not played yet");
        assert_eq!(bye_line(&info, &info.rounds[0]).as_deref(), Some("cy sits this round out with a bye"));
        assert_eq!(round_line(&info, Some(&ann)).as_deref(), Some("Round 1: you play Runner against bo at table 1."));
        assert_eq!(round_line(&info, Some(&cy)).as_deref(), Some("Round 1: you sit this one out with a bye, which counts as a win."));
        assert_eq!(round_line(&info, None).as_deref(), Some("Round 1 is being played."));
        assert_eq!(my_table(&info, Some(&bo)).map(|(index, role, _)| (index, role)), Some((0, Role::Corp)));
        // bo offers a draw: the table and ann's line say so, bo's own
        // line says it stands, and only ann may offer one now.
        info.draw_offers = vec![DrawOffer { table: 0, by: bo }];
        assert_eq!(table_line(&info, 0, &info.rounds[0].tables[0]), "Table 1 · bo (Corp) vs ann (Runner) · not played yet · bo offers a draw");
        assert_eq!(round_line(&info, Some(&ann)).as_deref(), Some("Round 1: you play Runner against bo at table 1. bo offers a draw: offer one back to agree."));
        assert_eq!(round_line(&info, Some(&bo)).as_deref(), Some("Round 1: you play Corp against ann at table 1. You have offered a draw; the table is a tie if they offer one too."));
        assert!(may_offer_draw(&info, Some(&ann)) && !may_offer_draw(&info, Some(&bo)) && !may_offer_draw(&info, Some(&cy)) && !may_offer_draw(&info, None));
        assert!(has_offered_draw(&info, Some(&bo)) && !has_offered_draw(&info, Some(&ann)));
        info.draw_offers.clear();
        info.rounds[0].tables[0].result = Some(Outcome::RunnerWon);
        assert!(!may_offer_draw(&info, Some(&ann)), "a played table takes no offer");
        assert_eq!(table_line(&info, 0, &info.rounds[0].tables[0]), "Table 1 · bo (Corp) vs ann (Runner) · ann won");
        assert_eq!(round_line(&info, Some(&bo)).as_deref(), Some("Round 1: your game against ann at table 1 is over."));
        let rows = info.standings();
        // ann's one opponent, bo, has 0 points; bo's one opponent is ann at
        // 3 per round, so bo's Strength of Schedule is 3 and ann's
        // Extended one is too.
        assert_eq!(standing_row(&info, 1, &rows[0]), "1. ann · 3 pts · 1–0–0 · SoS 0.00 · ESoS 3.00");
        assert_eq!(standing_row(&info, 2, &rows[1]), "2. cy · 3 pts · 1–0–0 (a bye) · SoS 0.00 · ESoS 0.00");
        // cy drops: still a row, paired no more, told so.
        info.dropped = vec![cy];
        assert!(is_dropped(&info, Some(&cy)) && !is_dropped(&info, Some(&ann)) && !may_drop(&info, Some(&cy)) && may_drop(&info, Some(&ann)));
        assert_eq!(standing_line(&info, Some(&cy)), "You dropped from this tournament; your results stand.");
        assert_eq!(standing_row(&info, 2, &info.standings()[1]), "2. cy · 3 pts · 1–0–0 (a bye) · SoS 0.00 · ESoS 0.00 · dropped");
        info.rounds.push(Round { tables: vec![Table { corp: ann, runner: bo, result: None }], bye: None });
        info.state = TournamentState::Playing { round: 2 };
        assert_eq!(round_line(&info, Some(&cy)).as_deref(), Some("Round 2 is being played; you have dropped."));
        info.rounds.pop();
        info.dropped.clear();
        info.state = TournamentState::Playing { round: 1 };
        // The seeds: ann's table's commitment is what ann sits with; the
        // bye has none; a reveal is checked against its commitment.
        use netrunner_protocol::statements::{seed_commitment, SeedReveal, TableSeed};
        info.seeds = vec![TableSeed { round: 0, table: 0, commitment: seed_commitment("s"), reveal: None }];
        assert_eq!(my_seed_commitment(&info, Some(&ann)), Some(seed_commitment("s")));
        assert_eq!(my_seed_commitment(&info, Some(&cy)), None, "the bye has no table");
        assert_eq!(seeds_line(&info), None, "nothing revealed");
        info.seeds[0].reveal = Some(SeedReveal { secret: "s".into(), corp_nonce: Some("a".into()), runner_nonce: Some("b".into()) });
        assert_eq!(seeds_line(&info).as_deref(), Some("Shuffles: every secret the server revealed is the one it committed to, and 1 game's seed can be checked."));
        info.seeds[0].reveal = Some(SeedReveal { secret: "t".into(), corp_nonce: None, runner_nonce: None });
        assert_eq!(seeds_line(&info).as_deref(), Some("Shuffles: the secret the server revealed is not the one it committed to at round 1 table 1."));
        info.seeds.clear();
        // The clock, read by the client's own time.
        assert_eq!(clock_line(&info, 0), None, "no clock, no line");
        info.clock = Some(netrunner_protocol::RoundClock { began_at: 1_000, seconds: 40 * 60 });
        assert_eq!(clock_line(&info, 1_000).as_deref(), Some("Round 1: 40 minutes left."));
        assert_eq!(clock_line(&info, 1_000 + 38 * 60 + 30).as_deref(), Some("Round 1: 2 minutes left."), "ninety seconds round up");
        assert_eq!(clock_line(&info, 1_000 + 39 * 60).as_deref(), Some("Round 1: 1 minute left."));
        assert_eq!(clock_line(&info, 1_000 + 40 * 60 - 30).as_deref(), Some("Round 1: under a minute left."));
        assert!(clock_line(&info, 1_000 + 40 * 60).is_some_and(|line| line.starts_with("Round 1: time is called.")));
        info.state = TournamentState::Finished;
        assert_eq!(clock_line(&info, 1_000), None, "no round, no line");
        assert!(!may_drop(&info, Some(&ann)), "nothing to drop from once it is over");
        assert_eq!(round_line(&info, Some(&ann)), None);
        assert_eq!(standing_line(&info, Some(&ann)), "You are entered, with the two decks you committed to.");
        assert_eq!(standing_line(&info, Some(&Identity::from_secret([9; 32]).public_key())), "Not entered.");
    }
    /// The cut's words: what the organizer may cut to, the bracket a
    /// game a line, what each player is told about their own game, whose
    /// pick a side is, and the opponent's lists held to the commitment.
    #[test]
    fn the_cut_is_told_by_its_bracket_and_each_player_by_their_game() {
        use netrunner_protocol::statements::{seed_commitment, TableSeed};
        use netrunner_protocol::ListRead;
        let keys: Vec<PublicKey> = (2..6).map(|byte| Identity::from_secret([byte; 32]).public_key()).collect();
        let (ann, bo, cy, dee) = (keys[0], keys[1], keys[2], keys[3]);
        let organizer = Identity::from_secret([1; 32]).public_key();
        let mut info = info(vec![entrant(2, "ann"), entrant(3, "bo"), entrant(4, "cy"), entrant(5, "dee")]);
        info.seeding = keys.clone();
        info.rounds = vec![Round { tables: vec![Table { corp: ann, runner: bo, result: None }, Table { corp: cy, runner: dee, result: Some(Outcome::CorpWon) }], bye: None }];
        info.state = TournamentState::Playing { round: 1 };
        assert!(cuts_on_offer(&info).is_empty(), "a table is still open");
        info.rounds[0].tables[0].result = Some(Outcome::CorpWon);
        assert_eq!(cuts_on_offer(&info), vec![(3, Elimination::Double), (4, Elimination::Double), (3, Elimination::Single), (4, Elimination::Single)]);
        assert_eq!(cut_offer_label(4, Elimination::Double), "Cut to the top 4 · double elimination");
        assert_eq!(cut_heading(&info), None);

        // Seeded ann, cy, bo, dee: ann plays dee and cy plays bo.
        let order: Vec<PublicKey> = info.standings().into_iter().map(|row| row.key).collect();
        assert_eq!(order, vec![ann, cy, bo, dee]);
        info.cut = Some(Box::new(cut::Cut::begin(&order, 4, Elimination::Double, &[])));
        info.state = TournamentState::Cut;
        info.seeds = vec![TableSeed { round: 1, table: 0, commitment: seed_commitment("g0"), reveal: None }];
        assert_eq!(state_label(info.state), "the cut");
        assert_eq!(cut_heading(&info).as_deref(), Some("The cut · top 4 · double elimination"));
        assert!(cuts_on_offer(&info).is_empty() && round_line(&info, Some(&organizer)).as_deref() == Some("The cut is being played."));
        let lines = cut_lines(&info);
        assert_eq!(lines[0], "Game 1 · Upper bracket, round 1 · ann (1) vs dee (4) · ann picks a side");
        assert_eq!(lines[2], "Game 3 · Lower bracket, round 1 · to be decided vs to be decided");
        assert_eq!(lines.len(), 6, "the second final is not told until it is needed");
        assert_eq!(round_line(&info, Some(&ann)).as_deref(), Some("The cut: you play dee in game 1, and the side is yours to pick as the higher seed. Read their lists, then choose."));
        assert_eq!(round_line(&info, Some(&dee)).as_deref(), Some("The cut: you play ann in game 1. ann picks the side, as the higher seed."));
        assert_eq!((my_pick(&info, Some(&ann)), my_pick(&info, Some(&dee)), my_pick(&info, Some(&organizer))), (Some(0), None, None));
        assert!(may_read_lists(&info, Some(&dee)) && !may_sit_in_cut(&info, Some(&dee)) && !may_read_lists(&info, Some(&organizer)));
        assert_eq!(organizer_games(&info), vec![(0, Status::Pick), (1, Status::Pick)]);
        assert!(may_drop(&info, Some(&ann)) && !may_drop(&info, Some(&organizer)));

        // ann picks the Runner: both may sit, with game 1's commitment.
        info.cut.as_mut().unwrap().games[0].pick = Some(Role::Runner);
        info.lists_read = vec![ListRead { game: 0, by: ann }];
        assert_eq!(cut_lines(&info)[0], "Game 1 · Upper bracket, round 1 · ann (1) (Runner) vs dee (4) (Corp) · not played yet · lists read by ann");
        assert_eq!(round_line(&info, Some(&dee)).as_deref(), Some("The cut: you play Corp against ann in game 1. Read their lists, then sit."));
        assert!(may_sit_in_cut(&info, Some(&ann)) && may_sit_in_cut(&info, Some(&dee)));
        assert_eq!(my_seed_commitment(&info, Some(&dee)), Some(seed_commitment("g0")));
        assert_eq!(my_seed_commitment(&info, Some(&cy)), None, "cy's game has no seat yet");

        // A tie is the higher seed's; bo drops, so cy advances unplayed
        // and dee has nobody to meet in the lower bracket.
        info.cut.as_mut().unwrap().games[0].result = Some(Outcome::Tie);
        info.dropped = vec![bo];
        let lines = cut_lines(&info);
        assert_eq!(lines[0], "Game 1 · Upper bracket, round 1 · ann (1) (Runner) vs dee (4) (Corp) · a tie, so ann advances as the higher seed");
        assert_eq!(lines[1], "Game 2 · Upper bracket, round 1 · cy (2) vs bo (3) · cy advances: the opponent dropped");
        assert_eq!(lines[2], "Game 3 · Lower bracket, round 1 · dee (4) advances with nobody to play");
        assert_eq!(round_line(&info, Some(&bo)).as_deref(), Some("The cut is being played; you have dropped."));
        assert_eq!(round_line(&info, Some(&dee)).as_deref(), Some("The cut: you wait for your next opponent."));
        assert!(!cut_is_complete(&info) && cut_result_lines(&info).is_empty());
        assert_eq!(standings_heading(&info), "Standings after the Swiss");
        // cy and dee drop too: nothing is left to play, and ann has won.
        info.dropped = vec![bo, cy, dee];
        assert!(cut_is_complete(&info));
        assert_eq!(cut_result_lines(&info), ["ann won the cut.", "Places: 1st ann · 2nd dee · 3rd cy · 4th bo"]);
        assert_eq!(round_line(&info, Some(&ann)).as_deref(), Some("You won the cut."));
        info.dropped = vec![bo];

        // The lists hold to the commitment they were registered under,
        // and say so; a list that is not the one committed to says that.
        let book_registry = crate::decks::sample_deck_registry();
        let book = CardBook::new(&book_registry, &[]);
        let (corp, runner) = (netrunner_core::decks::by_id("brick_stack").unwrap(), netrunner_core::decks::by_id("dashing_mad").unwrap());
        let lists = OpponentLists { tournament: info.id.clone(), game: 3, of: cy, corp: corp.clone(), runner: runner.clone(), salt: "salt".into() };
        let entry = info.entrants.iter_mut().find(|entrant| entrant.key == cy).unwrap();
        (entry.corp_hash, entry.runner_hash) = (deck_hash("salt", &corp.to_deck()), deck_hash("salt", &runner.to_deck()));
        assert_eq!(lists.hold(&info), Some(true));
        let lines = lists.lines(&info, book);
        assert_eq!(lines[1], "Both are the lists cy committed to at registration.");
        assert!(lines.contains(&corp.name) && lines.contains(&runner.name) && lines.iter().any(|line| line.starts_with("3x ")));
        let swapped = OpponentLists { corp: runner.clone(), ..lists.clone() };
        assert_eq!(swapped.hold(&info), Some(false));
        assert!(swapped.lines(&info, book)[1].contains("NOT the lists"));
        assert_eq!(OpponentLists { tournament: "OTHER".into(), ..lists }.hold(&info), None);
    }
}
