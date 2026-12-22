//! Non-rendered bot-vs-bot play that *reports what the rules did*.
//!
//! Runs `--games` matches through `netrunner_session::Session` on the real
//! sample decks and prints a `netrunner_session::Coverage` table: every
//! `PlayerAction` variant with its applied count (never-applied first),
//! how runs ended per server, and which sample-deck cards were ever
//! installed, played, rezzed, accessed or trashed. `--report` writes the
//! same numbers as sorted JSON so two runs can be `diff`ed.
//!
//! This mode used to assert only "every game reached `GameOver`" and print
//! one line — over a synthetic Kate-vs-HB filler matchup, ignoring
//! `--corp-deck`. That is the shape of harness under which no program could
//! be installed for months without anyone noticing: reachability says
//! nothing about *which* rules ran. See ROADMAP's "Rules Audit".
//!
//! A stalled game is counted under `end_reasons`, not treated as an error:
//! the sweeps are the assertion that games finish; this is the report.
//! Random-vs-random in particular can exhaust `MAX_STEPS` on some seeds, and
//! that count is itself worth tracking before and after an engine change.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use netrunner_core::cards::CardRegistry;
use netrunner_core::decks::DeckFile;
use netrunner_bots::Style;
use netrunner_core::rules::{GameState, MatchRules, Side};
use netrunner_session::coverage::sample_pool_card_ids;
use netrunner_session::{Coverage, MatchHistory, MatchRecordHeader, Seat, Session, SessionStep};
use netrunner_single_player::SinglePlayerSession;

use crate::bots;
use crate::config::{BotKind, Config};
use netrunner_client::decks;

/// A `Human` agent can't drive a headless game forward on its own, so it
/// falls back to `Random` here — see `config::Config::corp`'s doc comment.
fn headless_kind(kind: BotKind) -> BotKind {
    if matches!(kind, BotKind::Human) {
        BotKind::Random
    } else {
        kind
    }
}

/// The decks game `index` plays: either the fixed `--corp-deck` /
/// `--runner-deck` pair, or — under `--all-matchups` — the sample matchup
/// at `index % matchups.len()`, the cross-product rotation self-play and
/// `bench` use (the sweeps play the deck-covering schedule instead).
fn deck_pair(config: &Config, registry: &CardRegistry, index: u32) -> Result<(String, DeckFile, DeckFile), String> {
    if config.all_matchups {
        let matchups = config.matchups(registry)?;
        let (corp, runner) = &matchups[index as usize % matchups.len()];
        return Ok((format!("{}_vs_{}", corp.id, runner.id), corp.clone(), runner.clone()));
    }
    let decks_dir = netrunner_client::deck_store::resolve_decks_dir(config.decks_dir.as_deref())?;
    let (corp, runner) =
        decks::decks_for_match(&decks_dir, &config.corp_deck, &config.runner_deck, registry, config.format.into())?;
    Ok((format!("{}_vs_{}", config.corp_deck, config.runner_deck), corp, runner))
}

/// One game of `run`'s pass, as either path plays it. The two paths are
/// methods of their own rather than `run`'s branches so each session,
/// with the `GameState`s it carries, is a frame of its own: inline they
/// brought `run`'s unoptimised frame to 528,229 bytes, past clippy's
/// `large_unopt_stack_frames` threshold of 512,000 (rustc 1.102.0-beta.1).
struct Game<'a> {
    config: &'a Config,
    registry: &'a CardRegistry,
    state: GameState,
    seed: u64,
    corp_kind: BotKind,
    runner_kind: BotKind,
    corp_style: Style,
    runner_style: Style,
    corp_deck: &'a DeckFile,
    runner_deck: &'a DeckFile,
}

impl Game<'_> {
    fn play_index_path(self) -> Result<(MatchHistory, SessionStep, usize), Box<dyn std::error::Error>> {
        let Game { config, registry, state, seed, corp_kind, runner_kind, corp_style, runner_style, corp_deck, runner_deck } = self;
        // A rung is a `BotAgent`, and this path drives the index-based
        // `Agent` shape; silently ignoring the flag would hand back a
        // measurement of a bot nobody asked for.
        if config.level_for(Side::Corp).is_some() || config.level_for(Side::Runner).is_some() {
            return Err("--corp-level/--runner-level cannot be seated on the index path (drop --index-path)".into());
        }
        let corp = bots::make_driver(
            corp_kind,
            Side::Corp,
            seed,
            config.simulations,
            &config.model,
            corp_style,
            config.knowledge(corp_deck),
        )?;
        let runner = bots::make_driver(
            runner_kind,
            Side::Runner,
            seed.wrapping_add(1),
            config.simulations,
            &config.model,
            runner_style,
            config.knowledge(runner_deck),
        )?;
        let (_state, history, outcome) = SinglePlayerSession::new(state, registry.clone(), corp, runner).run_with_outcome();
        let steps = history.len();
        Ok((history, outcome, steps))
    }

    fn play_by_view(self) -> Result<(MatchHistory, SessionStep, usize), Box<dyn std::error::Error>> {
        let Game { config, registry, state, seed, corp_kind, runner_kind, corp_style, runner_style, corp_deck, runner_deck } = self;
        let setup = bots::AgentSetup::new(config.simulations);
        let corp = bots::make_seat_agent(
            config.level_for(Side::Corp),
            corp_kind,
            Side::Corp,
            seed,
            setup.clone().with_style(corp_style).with_knowledge(config.knowledge(corp_deck)),
            &config.model,
        )?
        .expect("headless_kind never resolves to a kind without a BotAgent form");
        let runner = bots::make_seat_agent(
            config.level_for(Side::Runner),
            runner_kind,
            Side::Runner,
            seed.wrapping_add(1),
            setup.with_style(runner_style).with_knowledge(config.knowledge(runner_deck)),
            &config.model,
        )?
        .expect("headless_kind never resolves to a kind without a BotAgent form");
        let mut session = Session::new(state, registry.clone(), Seat::Agent(corp), Seat::Agent(runner));
        let outcome = session.run();
        let steps = session.steps() as usize;
        let (_state, history) = session.into_parts();
        Ok((history, outcome, steps))
    }
}

pub fn run(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    // `OnnxPolicyEvaluator` has no `BotAgent` form and the index path here
    // is for the scripted kinds; reject it explicitly rather than let
    // `make_agent`'s `None` become a panic below. `puct-onnx` is fine: it
    // is a `PuctAgent`, searching over the network instead of the uniform
    // evaluator, and seats like `puct`.
    for (side, kind) in [("--corp", config.corp), ("--runner", config.runner)] {
        if matches!(kind, BotKind::Onnx) {
            return Err(format!(
                "{side} onnx is not supported in --headless mode; it is available in local \
                 interactive play (drop --headless)"
            )
            .into());
        }
    }
    // A model opponent is a person's own key spent per decision; a
    // headless pass plays many games with nobody watching the bill.
    for (flag, model) in [("--corp-model", &config.corp_model), ("--runner-model", &config.runner_model)] {
        if model.is_some() {
            return Err(format!("{flag} is not supported in --headless mode; a model opponent plays interactive games only").into());
        }
    }

    let registry = decks::sample_deck_registry();
    let base_seed = config.seed.unwrap_or_else(rand::random);
    let corp_kind = headless_kind(config.corp);
    let runner_kind = headless_kind(config.runner);
    let mut coverage = Coverage::default();
    if let Some(dir) = &config.record {
        fs::create_dir_all(dir)?;
    }

    for game_index in 0..config.games {
        let seed = base_seed.wrapping_add(u64::from(game_index));
        let (matchup, corp_deck, runner_deck) = deck_pair(config, &registry, game_index)?;
        let (state, _events) = GameState::setup(&corp_deck.to_deck(), &runner_deck.to_deck(), &registry, seed)?;
        // The flag if given, else the deck's own style: a coverage run over
        // `--all-matchups` plays every sample deck the way it is written
        // unless a measurement pins both seats with `balanced`.
        let corp_style = config.style_for(Side::Corp, &corp_deck)?;
        let runner_style = config.style_for(Side::Runner, &runner_deck)?;

        let game = Game { config, registry: &registry, state, seed, corp_kind, runner_kind, corp_style, runner_style, corp_deck: &corp_deck, runner_deck: &runner_deck };
        let (history, outcome, steps) = if config.index_path { game.play_index_path()? } else { game.play_by_view()? };

        if config.verbose {
            println!("game {game_index:>5} seed {seed:<20} {matchup:<40} {steps:>6} steps  {}", describe(&outcome));
        }
        if let Some(dir) = &config.record {
            // `GameState::setup` above is Standard rules and a shuffled
            // order, so the header says so.
            let header = MatchRecordHeader { seed, corp_deck: corp_deck.to_deck(), runner_deck: runner_deck.to_deck(), rules: MatchRules::default(), bot: None, order: Default::default() };
            record_match(dir, game_index, &header, &history)?;
        }
        coverage.absorb_match(&history, &registry, &outcome);
    }

    let universe = sample_pool_card_ids(&registry);
    print!("{}", coverage.render_table(&universe));
    if let Some(path) = &config.report {
        fs::write(path, coverage.to_json())?;
        println!("\nreport written to {}", path.display());
    }
    Ok(())
}

/// One game's record, `game_NNNNN.jsonl` — the index rather than the seed
/// in the name so the files sort in play order and the same numbering
/// `--verbose` prints.
fn record_match(dir: &Path, game_index: u32, header: &MatchRecordHeader, history: &MatchHistory) -> io::Result<()> {
    let mut file = io::BufWriter::new(fs::File::create(dir.join(format!("game_{game_index:05}.jsonl")))?);
    history.write_jsonl(header, &mut file)?;
    file.flush()
}

fn describe(outcome: &SessionStep) -> String {
    match outcome {
        SessionStep::Ended { winner, reason } => format!("{winner:?} wins by {reason:?}"),
        SessionStep::Stalled(reason) => format!("stalled: {reason:?}"),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// A model opponent plays interactive games only: a headless pass
    /// would spend a person's key on games nobody watches.
    #[test]
    fn a_model_opponent_is_refused_headless() {
        let config = Config::parse_from(["netrunner_cli", "--headless", "--corp-model", "claude"]);
        let error = run(&config).unwrap_err().to_string();
        assert!(error.contains("--corp-model") && error.contains("--headless"), "{error}");
        let config = Config::parse_from(["netrunner_cli", "--headless", "--runner-model", "local"]);
        assert!(run(&config).unwrap_err().to_string().contains("--runner-model"));
    }

    /// `--record` writes one file per game, in play order, each headed by
    /// the seed that game was played with.
    #[test]
    fn record_writes_one_replayable_file_per_game() {
        let dir = std::env::temp_dir().join(format!("netrunner_record_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let config = Config::parse_from([
            "netrunner_cli",
            "--headless",
            "--all-matchups",
            "--games",
            "2",
            "--seed",
            "11",
            "--corp",
            "random",
            "--runner",
            "random",
            "--record",
            dir.to_str().unwrap(),
        ]);
        run(&config).expect("two random-vs-random games play to a result");

        let registry = decks::sample_deck_registry();
        for (index, expected_seed) in [(0u32, 11u64), (1, 12)] {
            let path = dir.join(format!("game_{index:05}.jsonl"));
            let file = io::BufReader::new(fs::File::open(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())));
            let (header, history) = MatchHistory::read_jsonl(file).expect("the record reads back");
            assert_eq!(header.seed, expected_seed);
            assert!(!history.is_empty());
            let (mut state, _events) = header.setup(&registry).expect("the header's decks set up");
            for entry in history.entries() {
                state = netrunner_core::rules::apply_action(&state, &registry, entry.action.clone())
                    .expect("a recorded action replays cleanly")
                    .0;
            }
            assert!(matches!(state.phase, netrunner_core::rules::GamePhase::GameOver(_)) || history.len() >= netrunner_session::MAX_STEPS as usize);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
