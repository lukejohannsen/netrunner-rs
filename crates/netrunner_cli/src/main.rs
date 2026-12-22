mod app;
mod bench;
mod bots;
mod cards;
// clippy's `large_unopt_stack_frames` (rustc 1.102.0-beta.1) counts the
// function that `#[derive(Subcommand)]` on `config::DiagAction` generates past
// 512,000 bytes unoptimised. Generated code is nothing to split, and
// an allow on the item does not reach what a macro puts beside it, so
// the allow is on the module. `unknown_lints` keeps stable clippy,
// which does not know the lint yet, quiet about its name.
#[allow(unknown_lints, clippy::large_unopt_stack_frames)]
mod config;
mod deck;
mod diag;
mod headless;
mod learn;
use netrunner_client::prose;
mod record;
mod remote;
mod replay;
mod settings;
mod tui;

use clap::{CommandFactory, FromArgMatches};
use netrunner_client::decks;

use config::{Command, Config, DiagAction};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let matches = Config::command().get_matches();
    let mut config = Config::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // What the player set in the menu's Settings, under any flag they typed.
    // A settings file that will not parse is reported and ignored rather
    // than fatal: it holds defaults, and every flag still works without it.
    if settings::applies_to(&config) {
        match settings::resolve_settings_file().and_then(|path| settings::Settings::load(&path)) {
            Ok(saved) => settings::apply(&saved, settings::start_server().as_deref(), &mut config, |id| settings::was_flagged(&matches, id)),
            Err(error) => eprintln!("warning: settings ignored: {error}"),
        }
    }
    // Taken out of `config` rather than matched in place, so the subcommand
    // arms can still borrow the global flags (`--decks-dir`, `--format`)
    // alongside their own action.
    match config.command.take() {
        Some(Command::Bench { bots, games, seed, simulations, determinizations, shared_sample, mcts_depth, pairings, threads, report, ratings, label, deck_styles }) => {
            let args =
                bench::BenchArgs { bots, games, seed, simulations, determinizations, shared_sample, mcts_depth, pairings, threads, report, ratings, label, deck_styles };
            bench::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::LeafSensitivity { games, positions, seed, determinizations, rollouts, depths, source, threads, report },
        }) => {
            let args = diag::leaf_sensitivity::LeafSensitivityArgs {
                games,
                positions,
                seed,
                determinizations,
                rollouts,
                depths,
                source,
                threads,
                report,
            };
            diag::leaf_sensitivity::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::RezRate { games, seed, corp, runner, simulations, determinizations, threads, report },
        }) => {
            let args =
                diag::rez_rate::RezRateArgs { corp, runner, games, seed, simulations, determinizations, threads, report };
            diag::rez_rate::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::Fort { games, seed, corp, runner, simulations, determinizations, matchup, threads, report },
        }) => {
            let args =
                diag::fort::FortArgs { corp, runner, games, seed, simulations, determinizations, threads, matchup, report };
            diag::fort::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::Trap { games, seed, corp, runner, simulations, determinizations, matchup, threads, deck_styles, report },
        }) => {
            let args =
                diag::trap::TrapArgs { corp, runner, games, seed, simulations, determinizations, threads, matchup, deck_styles, report };
            diag::trap::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::Precepts { games, seed, corp, runner, simulations, determinizations, deck_styles, sweep_decks, only_decks, threads, report },
        }) => {
            let args =
                diag::precepts::PreceptsArgs { corp, runner, games, seed, simulations, determinizations, threads, deck_styles, sweep_decks, only_decks, report };
            diag::precepts::run(&args, &config)
        }
        Some(Command::Diag {
            action: DiagAction::Tempo { games, seed, corp, runner, simulations, determinizations, turns, threads, report },
        }) => {
            let args = diag::tempo::TempoArgs { corp, runner, games, seed, simulations, determinizations, turns, threads, report };
            diag::tempo::run(&args, &config)
        }
        Some(Command::Matches) => remote::print_matches(&config.server).await,
        Some(Command::Record) => record::print(&config),
        Some(Command::Profile) => remote::print_profile(&config.server).await,
        Some(Command::Ladder) => remote::print_ladder(&config.server, config.format.into()).await,
        Some(Command::Admin { action: config::AdminAction::Event { action } }) => remote::admin_event(&config, action).await,
        Some(Command::Admin { action }) => remote::admin(&config, action).await,
        Some(Command::Cards { action }) => cards::run(action).await,
        Some(Command::Deck { action }) => deck::run(action, &config),
        Some(Command::Learn { action }) => learn::run(action, &config),
        Some(Command::Replay { file, side, at }) => {
            let replay = replay::Replay::open(&file, decks::sample_deck_registry(), side.map(Into::into), at).map_err(|error| -> Box<dyn std::error::Error> { error })?;
            tui::run_replay(replay)
        }
        None => {
            if config.headless {
                headless::run(&config)
            } else {
                tui::run(&mut config).await
            }
        }
    }
}
