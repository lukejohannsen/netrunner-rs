//! The cut: the elimination rounds the top of the Swiss standings play
//! for the event, as Null Signal Games' Organized Play Policies run them
//! (v1.6.2, section numbers theirs). The top 3, 4, 8 or 16 advance,
//! seeded by their final placement (1.1.6); every game is single-sided
//! (1.1.7); the bracket is double elimination — out after two losses,
//! and in the finals the undefeated player must be beaten twice — or,
//! at a casual event and for a top 3 or 4 only, single elimination
//! (1.1.9–1.1.10); a game that would end in a tie is the higher seed's
//! (1.1.12).
//!
//! **A fold, as the Swiss is.** What is kept is the seeds, the kind of
//! bracket, a toss per game made when the cut began, and for each game
//! of the bracket two facts: the side the higher seed picked, where the
//! pick was theirs, and how the game ended (`Cut`). Who plays whom, on
//! which side, who has advanced and who is out are all `bracket`, a pure
//! function of those — so a client recomputes the bracket the server
//! shows, and a disputed one is a recomputation.
//!
//! **The bracket is the standard one, generated, not a table per size.**
//! The upper bracket seeds the usual way (1 v 4 and 2 v 3; 1 v 8, 4 v 5,
//! 2 v 7, 3 v 6), a loser drops to the lower bracket, and the losers of
//! each later upper round meet its survivors in reverse order on the
//! first drop so that a rematch waits as long as it can. A top 3 is the
//! top 4's bracket with the fourth seat empty: the first seed sits the
//! first round out. Rejected: re-seeding the survivors every round
//! (simpler, and no bracket a player could draw before the cut began).
//!
//! **Sides (1.1.11).** In double elimination each player takes the side
//! they have played less in the cut, and where that does not decide —
//! the first round, and two players who lean the same way — the higher
//! seed chooses, as the policy gives them the first round's choice.
//! Finalists in a second game switch sides. In single elimination what
//! does not decide is random: the game's `toss`, made once when the cut
//! began and published, as the seeding is every random of the Swiss.
//!
//! **A drop forfeits.** A player who has left loses every game of theirs
//! with no result: the opponent advances without one being played, and
//! the games that were played stand.

use serde::{Deserialize, Serialize};

use crate::{Outcome, Role};

/// The cut sizes the policies allow (1.1.6).
pub const SIZES: [usize; 4] = [3, 4, 8, 16];

/// How a player leaves the cut (1.1.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Elimination {
    /// Out after one loss. Casual events, a top 3 or 4 only (1.1.10).
    Single,
    /// Out after two; the undefeated finalist must be beaten twice.
    Double,
}

/// What is known about one game of the bracket beyond who plays it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Played {
    /// The side the higher seed chose, where the choice was theirs
    /// (`Status::Pick`). Read only then.
    pub pick: Option<Role>,
    /// How the game ended, by chair. A tie is the higher seed's win.
    pub result: Option<Outcome>,
}

/// A cut as it is kept and published: everything `bracket` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut<K> {
    /// Who advanced, first seed first: the top of the final Swiss
    /// standings among those who had not dropped.
    pub seeds: Vec<K>,
    pub elimination: Elimination,
    /// One per game: whether the higher seed takes the Corp where single
    /// elimination's sides are random (1.1.11). Made when the cut began.
    pub toss: Vec<bool>,
    /// One per game of the bracket, in `bracket`'s order.
    pub games: Vec<Played>,
}

/// Where in the bracket a game is, for its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// The bracket of those with no loss, by round from 1. All of a
    /// single elimination but its last game.
    Upper { round: u32 },
    /// The bracket of those with one loss, by round from 1.
    Lower { round: u32 },
    Final,
    /// Played only when the player from the lower bracket won the final,
    /// so that the undefeated one has now lost once.
    SecondFinal,
}

/// Who sits in one seat of a game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seat<K> {
    /// A game that feeds this seat has not been decided.
    Pending,
    /// Nobody will: a top 3's empty fourth seat, or a player who dropped.
    Nobody,
    Player(K),
}

impl<K> Seat<K> {
    pub fn player(&self) -> Option<&K> {
        match self {
            Seat::Player(key) => Some(key),
            Seat::Pending | Seat::Nobody => None,
        }
    }
}

/// Where a game stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// A seat is still pending.
    Waiting,
    /// Never played: a seat is empty, a player dropped, or it is a second
    /// final the first made unnecessary. Its winner advanced regardless.
    Skipped,
    /// Both players are known and the higher seed has a side to choose.
    Pick,
    /// Both players and their sides are known; the game is to be played.
    Ready,
    Played,
}

/// One game of the bracket as it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game<K> {
    /// Into `Cut::games`.
    pub index: usize,
    pub stage: Stage,
    /// The better-seeded of the two, once both are known.
    pub higher: Seat<K>,
    pub lower: Seat<K>,
    /// The higher seed's side, once it is decided.
    pub higher_role: Option<Role>,
    pub status: Status,
    pub result: Option<Outcome>,
    pub winner: Seat<K>,
    pub loser: Seat<K>,
}

impl<K: PartialEq> Game<K> {
    /// Whether `key` is one of the two players here.
    pub fn seats(&self, key: &K) -> bool {
        self.higher.player() == Some(key) || self.lower.player() == Some(key)
    }

    pub fn opponent_of(&self, key: &K) -> Option<&K> {
        if self.higher.player() == Some(key) {
            self.lower.player()
        } else if self.lower.player() == Some(key) {
            self.higher.player()
        } else {
            None
        }
    }

    /// The side `key` plays here, once sides are decided.
    pub fn role_of(&self, key: &K) -> Option<Role> {
        let higher = self.higher_role?;
        if self.higher.player() == Some(key) {
            Some(higher)
        } else if self.lower.player() == Some(key) {
            Some(other(higher))
        } else {
            None
        }
    }

    /// The Corp and the Runner here, once sides are decided.
    pub fn chairs(&self) -> Option<(&K, &K)> {
        let (higher, lower) = (self.higher.player()?, self.lower.player()?);
        Some(match self.higher_role? {
            Role::Corp => (higher, lower),
            Role::Runner => (lower, higher),
        })
    }

    /// Whether the game is still to be played: both players known and no
    /// result, the side picked or not.
    pub fn open(&self) -> bool {
        matches!(self.status, Status::Pick | Status::Ready)
    }
}

fn other(role: Role) -> Role {
    match role {
        Role::Corp => Role::Runner,
        Role::Runner => Role::Corp,
    }
}

#[derive(Debug, Clone, Copy)]
enum Source {
    Seed(usize),
    Winner(usize),
    Loser(usize),
}

struct Slot {
    stage: Stage,
    /// Games generated together share a step: the order players who
    /// went out are placed by.
    step: u32,
    a: Source,
    b: Source,
}

/// The seed numbers (from 0) in bracket order for a bracket of `size`
/// seats, a power of two: neighbours meet in round 1.
fn seed_order(size: usize) -> Vec<usize> {
    let mut order = vec![0];
    while order.len() < size {
        let width = order.len() * 2;
        order = order.iter().flat_map(|&seed| [seed, width - 1 - seed]).collect();
    }
    order
}

/// Every game of a bracket for `size` players, each fed only by games
/// before it.
fn template(size: usize, elimination: Elimination) -> Vec<Slot> {
    let seats = size.next_power_of_two().max(2);
    let mut slots: Vec<Slot> = Vec::new();
    let mut step = 0;
    let order = seed_order(seats);
    let mut upper: Vec<usize> = Vec::new();
    for pair in order.chunks(2) {
        upper.push(slots.len());
        slots.push(Slot { stage: Stage::Upper { round: 1 }, step, a: Source::Seed(pair[0]), b: Source::Seed(pair[1]) });
    }
    // The lower bracket's survivors, as the games they come out of.
    let mut lower: Vec<Source> = Vec::new();
    let mut lower_round = 0;
    let double = elimination == Elimination::Double;
    if double && upper.len() > 1 {
        step += 1;
        lower_round += 1;
        let losers: Vec<usize> = upper.clone();
        for pair in losers.chunks(2) {
            lower.push(Source::Winner(slots.len()));
            slots.push(Slot { stage: Stage::Lower { round: lower_round }, step, a: Source::Loser(pair[0]), b: Source::Loser(pair[1]) });
        }
    } else if double {
        lower = upper.iter().map(|&game| Source::Loser(game)).collect();
    }
    let mut upper_round = 1;
    let mut drops = 0;
    while upper.len() > 1 {
        step += 1;
        upper_round += 1;
        let before = upper.clone();
        upper.clear();
        for pair in before.chunks(2) {
            upper.push(slots.len());
            slots.push(Slot { stage: Stage::Upper { round: upper_round }, step, a: Source::Winner(pair[0]), b: Source::Winner(pair[1]) });
        }
        if !double {
            continue;
        }
        // This upper round's losers drop in against the survivors,
        // reversed on every other drop so a rematch waits.
        step += 1;
        lower_round += 1;
        let mut dropping: Vec<usize> = upper.clone();
        if drops % 2 == 0 {
            dropping.reverse();
        }
        drops += 1;
        let survivors = std::mem::take(&mut lower);
        for (survivor, dropped) in survivors.into_iter().zip(dropping) {
            lower.push(Source::Winner(slots.len()));
            slots.push(Slot { stage: Stage::Lower { round: lower_round }, step, a: Source::Loser(dropped), b: survivor });
        }
        if lower.len() > 1 {
            step += 1;
            lower_round += 1;
            let survivors = std::mem::take(&mut lower);
            for pair in survivors.chunks(2) {
                lower.push(Source::Winner(slots.len()));
                slots.push(Slot { stage: Stage::Lower { round: lower_round }, step, a: pair[0], b: pair[1] });
            }
        }
    }
    if double {
        let finalist = lower.first().copied().unwrap_or(Source::Loser(upper[0]));
        let last = slots.len();
        slots.push(Slot { stage: Stage::Final, step: step + 1, a: Source::Winner(upper[0]), b: finalist });
        slots.push(Slot { stage: Stage::SecondFinal, step: step + 2, a: Source::Winner(last), b: Source::Loser(last) });
    } else if let Some(last) = slots.last_mut() {
        last.stage = Stage::Final;
    }
    slots
}

/// How many games a cut of `size` has, a second final counted.
pub fn games_in(size: usize, elimination: Elimination) -> usize {
    template(size, elimination).len()
}

/// Why a cut of `size` cannot be made from `remaining` players, if it
/// cannot: a size the policies do not allow (1.1.6), a single
/// elimination past the top 4 (1.1.10), or too few players left.
pub fn problem(size: usize, elimination: Elimination, remaining: usize) -> Option<String> {
    if !SIZES.contains(&size) {
        return Some("a cut is the top 3, 4, 8 or 16 (1.1.6)".to_string());
    }
    if elimination == Elimination::Single && size > 4 {
        return Some("a single elimination cut is a top 3 or 4 (1.1.10)".to_string());
    }
    if remaining < size {
        return Some(format!("a top {size} needs {size} players who have not dropped; {remaining} remain"));
    }
    None
}

impl<K: Clone + PartialEq> Cut<K> {
    /// A cut to the first `size` of `order` — the standings, best first,
    /// those who dropped left out by the caller — with `toss` giving
    /// each game its coin (`games_in` of them; a short list tosses
    /// false). Check `problem` first.
    pub fn begin(order: &[K], size: usize, elimination: Elimination, toss: &[bool]) -> Cut<K> {
        let games = games_in(size, elimination);
        Cut {
            seeds: order.iter().take(size).cloned().collect(),
            elimination,
            toss: (0..games).map(|game| toss.get(game).copied().unwrap_or(false)).collect(),
            games: vec![Played::default(); games],
        }
    }

    fn seed_of(&self, key: &K) -> usize {
        self.seeds.iter().position(|seed| seed == key).unwrap_or(usize::MAX)
    }

    /// Every game of the bracket as it stands, in an order where a game
    /// is fed only by games before it. `dropped` forfeit what they have
    /// not played.
    pub fn bracket(&self, dropped: &[K]) -> Vec<Game<K>> {
        let slots = template(self.seeds.len(), self.elimination);
        let mut out: Vec<Game<K>> = Vec::with_capacity(slots.len());
        for (index, slot) in slots.iter().enumerate() {
            let resolve = |source: Source, out: &[Game<K>]| match source {
                Source::Seed(seed) => self.seeds.get(seed).cloned().map_or(Seat::Nobody, Seat::Player),
                Source::Winner(game) => out[game].winner.clone(),
                Source::Loser(game) => out[game].loser.clone(),
            };
            let (mut a, mut b) = (resolve(slot.a, &out), resolve(slot.b, &out));
            let record = self.games.get(index).copied().unwrap_or_default();
            let mut game = Game { index, stage: slot.stage, higher: Seat::Pending, lower: Seat::Pending, higher_role: None, status: Status::Waiting, result: None, winner: Seat::Pending, loser: Seat::Pending };
            if slot.stage == Stage::SecondFinal && matches!(a, Seat::Player(_) | Seat::Nobody) {
                // Needed only when the final was played and the player
                // who came up from the lower bracket won it.
                let last = &out[index - 1];
                let from_lower = resolve(slots[index - 1].b, &out);
                if !(last.status == Status::Played && from_lower == last.winner) {
                    game.status = Status::Skipped;
                    game.winner = a;
                    game.loser = b;
                    out.push(game);
                    continue;
                }
            }
            if let (Seat::Player(first), Seat::Player(second)) = (&a, &b) {
                if self.seed_of(second) < self.seed_of(first) {
                    std::mem::swap(&mut a, &mut b);
                }
            } else if !matches!(a, Seat::Player(_)) && matches!(b, Seat::Player(_)) {
                // A lone player, or the known one of two, reads first.
                std::mem::swap(&mut a, &mut b);
            }
            game.higher = a.clone();
            game.lower = b.clone();
            match (a, b) {
                (Seat::Pending, _) | (_, Seat::Pending) => {}
                (Seat::Player(higher), Seat::Player(lower)) => {
                    game.higher_role = self.role_of_higher(index, slot.stage, &higher, &lower, &out, record);
                    match record.result {
                        Some(outcome) => {
                            let higher_won = match (outcome, game.higher_role.unwrap_or(Role::Corp)) {
                                // A tied elimination game is the higher seed's (1.1.12).
                                (Outcome::Tie, _) | (Outcome::CorpWon, Role::Corp) | (Outcome::RunnerWon, Role::Runner) => true,
                                (Outcome::CorpWon, Role::Runner) | (Outcome::RunnerWon, Role::Corp) => false,
                            };
                            game.status = Status::Played;
                            game.result = Some(outcome);
                            (game.winner, game.loser) = if higher_won { (Seat::Player(higher), Seat::Player(lower)) } else { (Seat::Player(lower), Seat::Player(higher)) };
                        }
                        None => match (dropped.contains(&higher), dropped.contains(&lower)) {
                            (false, false) => game.status = if game.higher_role.is_some() { Status::Ready } else { Status::Pick },
                            (higher_gone, lower_gone) => {
                                game.status = Status::Skipped;
                                game.higher_role = None;
                                game.loser = Seat::Nobody;
                                game.winner = match (higher_gone, lower_gone) {
                                    (true, true) => Seat::Nobody,
                                    (true, false) => Seat::Player(lower),
                                    _ => Seat::Player(higher),
                                };
                            }
                        },
                    }
                }
                (seat, _) => {
                    // One player or none: nothing to play.
                    game.status = Status::Skipped;
                    game.winner = seat;
                    game.loser = Seat::Nobody;
                }
            }
            out.push(game);
        }
        out
    }

    /// The higher seed's side in game `index`, where it is decided.
    fn role_of_higher(&self, index: usize, stage: Stage, higher: &K, lower: &K, before: &[Game<K>], record: Played) -> Option<Role> {
        if stage == Stage::SecondFinal {
            // Finalists in a second game switch sides (1.1.11).
            return before[index - 1].role_of(higher).map(other);
        }
        // Corp games less Runner games, in the cut's games played so far.
        let lean = |key: &K| -> i32 {
            before
                .iter()
                .filter(|game| game.status == Status::Played)
                .filter_map(|game| game.role_of(key))
                .map(|role| if role == Role::Corp { 1 } else { -1 })
                .sum()
        };
        match lean(higher).cmp(&lean(lower)) {
            std::cmp::Ordering::Less => Some(Role::Corp),
            std::cmp::Ordering::Greater => Some(Role::Runner),
            std::cmp::Ordering::Equal => match self.elimination {
                Elimination::Double => record.pick,
                Elimination::Single => Some(if self.toss.get(index).copied().unwrap_or(false) { Role::Corp } else { Role::Runner }),
            },
        }
    }

    /// Whether nothing is left to play.
    pub fn complete(&self, dropped: &[K]) -> bool {
        self.bracket(dropped).iter().all(|game| matches!(game.status, Status::Played | Status::Skipped))
    }

    /// Who won the cut, once it is complete.
    pub fn champion(&self, dropped: &[K]) -> Option<K> {
        let bracket = self.bracket(dropped);
        if !bracket.iter().all(|game| matches!(game.status, Status::Played | Status::Skipped)) {
            return None;
        }
        bracket.last().and_then(|game| game.winner.player().cloned())
    }

    /// The cut's players by how far they went, best first: the champion,
    /// then by the last game each played or was to play, later first,
    /// the better seed first among those who went out together. What
    /// the final places are read off, ahead of everyone the cut left
    /// behind.
    pub fn placings(&self, dropped: &[K]) -> Vec<K> {
        let slots = template(self.seeds.len(), self.elimination);
        let bracket = self.bracket(dropped);
        let champion = bracket.last().and_then(|game| game.winner.player().cloned());
        let reached = |key: &K| bracket.iter().filter(|game| game.status != Status::Skipped || game.stage != Stage::SecondFinal).filter(|game| game.seats(key)).map(|game| slots[game.index].step + 1).max().unwrap_or(0);
        let mut order: Vec<(usize, &K)> = self.seeds.iter().enumerate().collect();
        order.sort_by(|(a_seed, a), (b_seed, b)| (champion.as_ref() == Some(*b)).cmp(&(champion.as_ref() == Some(*a))).then(reached(b).cmp(&reached(a))).then(a_seed.cmp(b_seed)));
        order.into_iter().map(|(_, key)| key.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(size: usize, elimination: Elimination) -> Cut<char> {
        let order: Vec<char> = "abcdefghijklmnopqrst".chars().collect();
        Cut::begin(&order, size, elimination, &[])
    }

    /// Plays game `index`: the higher seed picks `pick` if the pick is
    /// theirs, and `winner` wins.
    fn play(cut: &mut Cut<char>, index: usize, winner: char) {
        if cut.bracket(&[])[index].status == Status::Pick {
            cut.games[index].pick = Some(Role::Corp);
        }
        let game = cut.bracket(&[])[index].clone();
        assert_eq!(game.status, Status::Ready, "game {index} is to be played: {game:?}");
        let (corp, _) = game.chairs().unwrap();
        cut.games[index].result = Some(if *corp == winner { Outcome::CorpWon } else { Outcome::RunnerWon });
    }

    fn pairing(game: &Game<char>) -> (Option<char>, Option<char>) {
        (game.higher.player().copied(), game.lower.player().copied())
    }

    #[test]
    fn a_top_four_is_the_bracket_everyone_draws() {
        let mut cut = cut(4, Elimination::Double);
        assert_eq!(cut.games.len(), 7);
        let bracket = cut.bracket(&[]);
        assert_eq!(bracket.iter().map(|game| game.stage).collect::<Vec<_>>(), vec![
            Stage::Upper { round: 1 },
            Stage::Upper { round: 1 },
            Stage::Lower { round: 1 },
            Stage::Upper { round: 2 },
            Stage::Lower { round: 2 },
            Stage::Final,
            Stage::SecondFinal
        ]);
        assert_eq!(pairing(&bracket[0]), (Some('a'), Some('d')));
        assert_eq!(pairing(&bracket[1]), (Some('b'), Some('c')));
        assert!(bracket[..2].iter().all(|game| game.status == Status::Pick), "the first round's higher seed picks");
        assert!(bracket[2..].iter().all(|game| game.status == Status::Waiting));
        play(&mut cut, 0, 'a');
        play(&mut cut, 1, 'c');
        let bracket = cut.bracket(&[]);
        assert_eq!(pairing(&bracket[2]), (Some('b'), Some('d')), "the losers meet");
        assert_eq!(pairing(&bracket[3]), (Some('a'), Some('c')));
        // a played the Corp, c the Runner (b picked the Corp): each takes
        // the side they have played less, with nothing to pick.
        assert_eq!((bracket[3].status, bracket[3].role_of(&'a'), bracket[3].role_of(&'c')), (Status::Ready, Some(Role::Runner), Some(Role::Corp)));
        // b played the Corp and d the Runner: likewise.
        assert_eq!(bracket[2].role_of(&'b'), Some(Role::Runner));
        play(&mut cut, 2, 'd');
        play(&mut cut, 3, 'a');
        assert_eq!(pairing(&cut.bracket(&[])[4]), (Some('c'), Some('d')), "the upper final's loser meets the lower bracket's survivor");
        play(&mut cut, 4, 'c');
        assert!(!cut.complete(&[]));
        assert_eq!(pairing(&cut.bracket(&[])[5]), (Some('a'), Some('c')));
        play(&mut cut, 5, 'a');
        let bracket = cut.bracket(&[]);
        assert_eq!(bracket[6].status, Status::Skipped, "the undefeated player won the final: no second");
        assert!(cut.complete(&[]));
        assert_eq!(cut.champion(&[]), Some('a'));
        assert_eq!(cut.placings(&[]), vec!['a', 'c', 'd', 'b']);
    }

    #[test]
    fn the_undefeated_finalist_must_be_beaten_twice_and_the_finalists_switch_sides() {
        let mut cut = cut(4, Elimination::Double);
        for (index, winner) in [(0, 'a'), (1, 'b'), (2, 'c'), (3, 'a'), (4, 'b'), (5, 'b')] {
            play(&mut cut, index, winner);
        }
        assert_eq!(cut.champion(&[]), None, "a has lost once");
        let bracket = cut.bracket(&[]);
        let (first, second) = (&bracket[5], &bracket[6]);
        assert_eq!(second.status, Status::Ready);
        assert_eq!(pairing(second), (Some('a'), Some('b')));
        assert_eq!(second.role_of(&'a'), first.role_of(&'b'), "sides switch");
        play(&mut cut, 6, 'b');
        assert_eq!(cut.champion(&[]), Some('b'));
        assert_eq!(cut.placings(&[])[..2], ['b', 'a']);
    }

    #[test]
    fn a_top_three_gives_the_first_seed_the_first_round_off() {
        let mut cut = cut(3, Elimination::Double);
        let bracket = cut.bracket(&[]);
        assert_eq!((bracket[0].status, bracket[0].winner.player()), (Status::Skipped, Some(&'a')));
        assert_eq!(pairing(&bracket[1]), (Some('b'), Some('c')));
        play(&mut cut, 1, 'b');
        let bracket = cut.bracket(&[]);
        assert_eq!((bracket[2].status, bracket[2].winner.player()), (Status::Skipped, Some(&'c')), "nobody for c to meet in the lower bracket yet");
        assert_eq!(pairing(&bracket[3]), (Some('a'), Some('b')));
        // a has played nothing and b the Corp: b takes the Runner.
        assert_eq!((bracket[3].status, bracket[3].role_of(&'b')), (Status::Ready, Some(Role::Runner)));
        play(&mut cut, 3, 'b');
        play(&mut cut, 4, 'a');
        play(&mut cut, 5, 'b');
        assert_eq!(cut.placings(&[]), vec!['b', 'a', 'c']);
    }

    #[test]
    fn a_top_eight_and_a_top_sixteen_have_every_game_and_delay_the_rematch() {
        let mut eight = cut(8, Elimination::Double);
        assert_eq!(eight.games.len(), 15);
        assert_eq!(games_in(16, Elimination::Double), 31);
        let first: Vec<_> = eight.bracket(&[])[..4].iter().map(pairing).collect();
        assert_eq!(first, vec![(Some('a'), Some('h')), (Some('d'), Some('e')), (Some('b'), Some('g')), (Some('c'), Some('f'))]);
        // The higher seed wins every game it can: the whole bracket plays out.
        loop {
            let bracket = eight.bracket(&[]);
            let Some(game) = bracket.iter().find(|game| game.open()) else { break };
            let winner = *game.higher.player().unwrap();
            play(&mut eight, game.index, winner);
        }
        assert!(eight.complete(&[]));
        assert_eq!(eight.champion(&[]), Some('a'));
        assert_eq!(eight.placings(&[])[..4], ['a', 'b', 'c', 'd']);
        // Nobody met the same opponent twice through the first drop: the
        // upper final's loser may well meet whoever they sent down.
        let bracket = eight.bracket(&[]);
        let mut met = Vec::new();
        for game in bracket.iter().filter(|game| game.status == Status::Played && !matches!(game.stage, Stage::Final | Stage::Lower { round: 3.. })) {
            let pair = pairing(game);
            assert!(!met.contains(&pair), "{pair:?} met twice");
            met.push(pair);
        }
    }

    #[test]
    fn a_tie_is_the_higher_seeds_and_a_drop_forfeits_what_is_not_played() {
        let mut cut = cut(4, Elimination::Double);
        cut.games[0] = Played { pick: Some(Role::Runner), result: Some(Outcome::Tie) };
        let bracket = cut.bracket(&[]);
        assert_eq!((bracket[0].winner.player(), bracket[0].role_of(&'a')), (Some(&'a'), Some(Role::Runner)));
        // c drops before playing b: b advances, and c is nobody's opponent after.
        let bracket = cut.bracket(&['c']);
        assert_eq!((bracket[1].status, bracket[1].winner.player()), (Status::Skipped, Some(&'b')));
        assert_eq!((bracket[2].status, bracket[2].winner.player()), (Status::Skipped, Some(&'d')));
        assert_eq!(pairing(&bracket[3]), (Some('a'), Some('b')));
        // A game played stands when its player drops afterwards.
        play(&mut cut, 1, 'c');
        let bracket = cut.bracket(&['c']);
        assert_eq!((bracket[1].status, bracket[1].winner.player()), (Status::Played, Some(&'c')));
        assert_eq!((bracket[3].status, bracket[3].winner.player()), (Status::Skipped, Some(&'a')));
    }

    #[test]
    fn single_elimination_tosses_for_sides_and_ends_at_its_final() {
        let order = ['a', 'b', 'c', 'd'];
        let mut cut = Cut::begin(&order, 4, Elimination::Single, &[true, false, true]);
        assert_eq!(cut.games.len(), 3);
        let bracket = cut.bracket(&[]);
        assert_eq!(bracket[2].stage, Stage::Final);
        assert_eq!((bracket[0].status, bracket[0].role_of(&'a')), (Status::Ready, Some(Role::Corp)));
        assert_eq!(bracket[1].role_of(&'b'), Some(Role::Runner));
        play(&mut cut, 0, 'd');
        play(&mut cut, 1, 'b');
        // d played the Runner, b the Runner: the toss decides.
        assert_eq!(cut.bracket(&[])[2].role_of(&'b'), Some(Role::Corp));
        play(&mut cut, 2, 'd');
        assert_eq!(cut.champion(&[]), Some('d'));
        assert_eq!(cut.placings(&[]), vec!['d', 'b', 'a', 'c']);
    }

    #[test]
    fn only_the_sizes_the_policies_allow() {
        assert!(problem(5, Elimination::Double, 20).is_some());
        assert!(problem(8, Elimination::Single, 20).is_some());
        assert!(problem(8, Elimination::Double, 7).is_some());
        assert_eq!(problem(8, Elimination::Double, 8), None);
        assert_eq!(problem(3, Elimination::Single, 3), None);
    }

    #[test]
    fn a_cut_crosses_the_wire() {
        let mut cut = cut(4, Elimination::Double);
        play(&mut cut, 0, 'a');
        let text = serde_json::to_string(&cut).unwrap();
        assert_eq!(serde_json::from_str::<Cut<char>>(&text).unwrap(), cut);
    }
}
