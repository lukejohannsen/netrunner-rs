//! Which cards are active — one answer, for everything that asks.
//!
//! A card's abilities work while it is active (CR 9.1): an identity, a scored
//! agenda, a rezzed install that is not an agenda, everything in the rig, and
//! the event whose run is under way (CR 8.6.5).
//! That sentence was written out twice — in `listeners`, for who hears an
//! event, and again in `checkpoint`, for which copies of a unique card count —
//! with a comment in each pointing at the other, and the continuous-effect
//! layer would have been the third. It is here once; the three read it.
//!
//! **Faceup is not active for an agenda**, unless its own text installs it
//! faceup (CR 3.2.3a: Sacrifice Zone Expansion's "Install only faceup").
//! BANGUN installs agendas faceup, and an agenda's abilities are live in a
//! score area, not on the table. The old per-event audiences asked every
//! `rezzed` install, so a faceup Off the Books spent its counters from a
//! remote.
//!
//! **A card added to a score area "as an agenda" is not active**: it has lost
//! everything it printed (CR 10.1.3), so there is nothing to hear or apply.
//! Word on the Street in the Corp's score area is a −1, not a resource.

use crate::cards::CardRegistry;
use crate::dsl::{card_matches_filter, CardFilter, CardId, CardType, ContinuousKind, Scope};
use crate::rules::run::ServerId;
use crate::rules::state::{GameState, InstallId, Side};

/// Where an active card is. `checkpoint` wants only what is installed; a
/// scored agenda keeps the install handle it was scored with, so the handle
/// alone does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Identity,
    ScoreArea,
    Installed,
    /// The event that started the active run, active in the play area for
    /// as long as the run lasts (CR 8.6.5, `run::run_event`): Eye for an
    /// Eye's "If successful" and its "Access →" are its own text, heard and
    /// used during that run and never after. And an operation that is not
    /// trashed after it resolves (CR 8.6.6c: a lockdown,
    /// `CorpState::play_area`), active there until it is.
    PlayArea,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveCard<'a> {
    pub side: Side,
    pub card: &'a CardId,
    pub install: Option<InstallId>,
    /// The server a Corp install is in or protecting, and the one a
    /// Trojan's host ice protects — Stowaway's "whenever you make a
    /// successful run on **this server**". A rig card that is not hosted
    /// on ice is in no server.
    pub server: Option<ServerId>,
    pub place: Place,
}

/// Every active card, the Corp's and then the Runner's, each side's in the
/// order `listeners` always asked them: the identity, the score area, then
/// the table. An iterator rather than a `Vec`, because `memory::refresh`
/// asks after every action and a search applies millions of them.
pub(crate) fn active_cards<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = ActiveCard<'a>> + 'a {
    corp(state, registry).chain(runner(state, registry))
}

pub(crate) fn corp<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = ActiveCard<'a>> + 'a {
    // An installed agenda is active only faceup by its own text.
    let inactive_when_rezzed =
        move |card: &CardId| registry.get(card).is_some_and(|definition| definition.card_type == CardType::Agenda && !definition.installs_faceup);
    // An identity that has lost its abilities (Direct Access's) has
    // nothing an active card is asked for — no trigger, no standing effect,
    // no paid ability — so it is not asked at all. Its handle is the one
    // `ActivateAbility` names it by.
    let identity = state
        .corp
        .identity
        .iter()
        .filter(|_| identity_has_abilities(state, registry, Side::Corp))
        .map(|card| ActiveCard { side: Side::Corp, card, install: None, server: None, place: Place::Identity });
    let scored = state.corp.scored_agendas.iter().filter(|scored| scored.as_agenda.is_none()).map(|scored| ActiveCard {
        side: Side::Corp,
        card: &scored.card,
        install: Some(scored.install_id),
        server: None,
        place: Place::ScoreArea,
    });
    let installed = state.corp.installed.iter().filter(move |installed| installed.rezzed && !inactive_when_rezzed(&installed.card)).map(|installed| ActiveCard {
        side: Side::Corp,
        card: &installed.card,
        install: Some(installed.install_id),
        server: Some(installed.server),
        place: Place::Installed,
    });
    // A condition counter is active while it is hosted (CR 1.9.5j), in its
    // host's server, after the table it is on — or in no server, hosted on
    // a Runner's card (MCA Informant's connection resource).
    let conditions = state.corp.conditions.iter().filter_map(|condition| {
        let server = match state.find_corp_install(condition.host) {
            Some(host) => Some(host.server),
            None => {
                state.find_rig_install(condition.host)?;
                None
            }
        };
        Some(ActiveCard { side: Side::Corp, card: &condition.card, install: Some(condition.handle), server, place: Place::Installed })
    });
    // A lockdown in the play area (CR 1.8.3a), after the table: it was
    // played after anything installed there.
    // And the text it gained, as that copy (Media Blitz's agenda,
    // `PlayedOperation::text_of`): heard, and applying, as the current.
    let in_play = state.corp.play_area.iter().flat_map(|played| {
        std::iter::once(&played.card).chain(played.text_of.iter()).map(move |card| ActiveCard {
            side: Side::Corp,
            card,
            install: Some(played.handle),
            server: None,
            place: Place::PlayArea,
        })
    });
    identity.chain(scored).chain(installed).chain(conditions).chain(in_play)
}

/// Whether `side`'s identity has its abilities: there is one, and no
/// lingering effect (Direct Access) or current (Employee Strike, Cerebral
/// Static) takes them. The question this module's `corp` and `runner` put
/// before an identity is asked for anything, public for the bots, which read
/// what an identity prints at moments the planned line does not reach
/// (`netrunner_bots::eval::identities`) and had read a blanked one as if it
/// still spoke. The two are crate-private, so they are named, not linked: a
/// link from a public doc to them fails `cargo doc` (see #803).
pub fn identity_has_abilities(state: &GameState, registry: &CardRegistry, side: Side) -> bool {
    match side {
        Side::Corp => {
            state.corp.identity.is_some()
                && !crate::rules::lingering::loses_abilities(state, crate::rules::state::InstallId::CORP_IDENTITY)
                && !current_takes(state, registry, crate::rules::state::InstallId::CORP_IDENTITY)
        }
        Side::Runner => {
            state.runner.identity.is_some()
                && !crate::rules::lingering::loses_abilities(state, crate::rules::state::InstallId::RUNNER_IDENTITY)
                && !current_takes_runner_identity(state, registry)
        }
    }
}

pub(crate) fn runner<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = ActiveCard<'a>> + 'a {
    let identity = state
        .runner
        .identity
        .iter()
        .filter(|_| identity_has_abilities(state, registry, Side::Runner))
        .map(|card| ActiveCard { side: Side::Runner, card, install: None, server: None, place: Place::Identity });
    let rig = state.runner.rig.iter().map(|installed| ActiveCard {
        side: Side::Runner,
        card: &installed.card,
        install: Some(installed.install_id),
        server: installed.hosted_on_ice.and_then(|host| state.corp.installed.iter().find(|ice| ice.install_id == host)).map(|ice| ice.server),
        place: Place::Installed,
    });
    // An identity a rig card hosts and gains the text of (DJ Fenris's),
    // active as that install for as long as the host is in the rig: its
    // triggers are heard, and its standing effects apply, as the host's.
    let hosted_identities = state.runner.hosted_identities.iter().filter_map(|hosted| {
        let host = state.find_rig_install(hosted.host)?;
        Some(ActiveCard { side: Side::Runner, card: &hosted.card, install: Some(host.install_id), server: None, place: Place::Installed })
    });
    let run_event = crate::rules::run::run_event(state, registry).into_iter().map(|card| ActiveCard {
        side: Side::Runner,
        card,
        install: None,
        server: None,
        place: Place::PlayArea,
    });
    // A current in the play area (CR 1.8.3a, `RunnerState::in_play`).
    let in_play = state.runner.in_play.iter().flat_map(|played| {
        std::iter::once(&played.card).chain(played.text_of.iter()).map(move |card| ActiveCard {
            side: Side::Runner,
            card,
            install: Some(played.handle),
            server: None,
            place: Place::PlayArea,
        })
    });
    // A condition counter the Runner's event became (CR 1.9.5j), active
    // while it is hosted: on a rig card (On the Lam), on a Corp install
    // in its server, or on an agenda in the Corp's score area (Political
    // Graffiti).
    let conditions = state.runner.conditions.iter().filter_map(|condition| {
        let server = match state.find_corp_install(condition.host) {
            Some(host) => Some(host.server),
            None => {
                let hosted = state.find_rig_install(condition.host).is_some() || state.corp.find_scored(condition.host).is_some();
                hosted.then_some(())?;
                None
            }
        };
        Some(ActiveCard { side: Side::Runner, card: &condition.card, install: Some(condition.handle), server, place: Place::Installed })
    });
    identity.chain(rig).chain(hosted_identities).chain(run_event).chain(in_play).chain(conditions)
}

/// Whether the install `install` has lost all its abilities (CR 9.1.9a):
/// a card hosted on it says so for as long as it stays there (Hush's
/// `ContinuousKind::LosesAbilities`, about its `Host`), the ice it is
/// hosted on says so of what it hosts (Magnet's, `Scope::Hosted`), a
/// current in play says so of the Corp installs it names (Rumor Mill's,
/// `Scope::CorpInstalled`, [`current_takes`]), or a lingering
/// effect does (Klevetnik's, `lingering::loses_abilities`). **The one
/// question**, put by everything that reads what a card can do: who hears
/// an event (`listeners`), whose standing effects apply (`continuous`), who
/// may use a paid ability or an interrupt, and whose hosted credits pay.
/// A lost ability "is completely ignored", so each of them skips the card
/// rather than ask what it says.
///
/// A printed subroutine is not among what is lost — the one card in the
/// pool that takes a piece of ice's abilities keeps them — so a run's ice
/// is never asked this about its subroutines.
///
/// Read off the rig and the lingering list directly, never through the
/// continuous scan, which asks this of every source: a hosted card's effect
/// does not depend on its host's (CR 9.12.1e), so nothing here can loop.
pub(crate) fn lost_abilities(state: &GameState, registry: &CardRegistry, install: InstallId) -> bool {
    crate::rules::lingering::loses_abilities(state, install)
        || hosted_says(state, registry, install, ContinuousKind::LosesAbilities)
        || host_takes(state, registry, install, ContinuousKind::LosesAbilities)
        || current_takes(state, registry, install)
}

/// Whether the install `install` may have an ability another card gives it
/// (`TriggeredEffect::granted`, ZATO City Grid's): not if a card hosted on
/// it says it cannot gain abilities (Hush's `CannotGainAbilities`), and not
/// if it has lost them — a granted ability is lost with the rest.
pub(crate) fn may_have_granted(state: &GameState, registry: &CardRegistry, install: InstallId) -> bool {
    !hosted_says(state, registry, install, ContinuousKind::CannotGainAbilities)
        && !host_takes(state, registry, install, ContinuousKind::CannotGainAbilities)
        && !lost_abilities(state, registry, install)
}

/// Every install that has lost its abilities right now — what a scan that
/// asks [`lost_abilities`] of many cards reads instead, once. Empty, and
/// unallocated, in every game where no card takes abilities away.
pub(crate) fn installs_without_abilities(state: &GameState, registry: &CardRegistry) -> Vec<InstallId> {
    let mut lost: Vec<InstallId> = state
        .lingering
        .iter()
        .filter(|effect| effect.what == crate::rules::lingering::Lingering::LosesAbilities && effect.holds(state))
        .flat_map(|effect| match effect.on {
            crate::rules::lingering::On::Install(install) => vec![install],
            crate::rules::lingering::On::RootOfAttackedServer => crate::rules::lingering::in_attacked_root(state).collect(),
            _ => Vec::new(),
        })
        .collect();
    if currents_taking(state, registry).next().is_some() || current_takes_runner_identity(state, registry) {
        lost.extend(
            state.corp.installed.iter().map(|card| card.install_id).chain([InstallId::CORP_IDENTITY, InstallId::RUNNER_IDENTITY]).filter(|install| current_takes(state, registry, *install)),
        );
    }
    for card in state.runner.rig.iter().filter(|card| card.hosted_on_ice.is_some() || card.hosted_on_rig_card.is_some()) {
        if host_takes(state, registry, card.install_id, ContinuousKind::LosesAbilities) {
            lost.push(card.install_id);
            continue;
        }
        if host_says(registry, &card.card, ContinuousKind::LosesAbilities)
            && let Some(host) = card.hosted_on_ice.or(card.hosted_on_rig_card)
        {
            lost.push(host);
        }
    }
    lost
}

/// The filters of every current in play that takes away the abilities of
/// the Corp installs they match — Rumor Mill's "Each unique (◆) non-region
/// asset and upgrade loses its printed abilities". A current is the one
/// card that says this of a Corp install from outside the table, and it is
/// in a play area, never an install, so its own loss is never asked and
/// nothing here can loop (CR 9.12.1e's worry is a host and what it hosts).
fn currents_taking<'a>(state: &'a GameState, registry: &'a CardRegistry) -> impl Iterator<Item = &'a CardFilter> + 'a {
    state
        .runner
        .in_play
        .iter()
        .chain(state.corp.play_area.iter())
        .filter_map(|played| registry.get(&played.card))
        .flat_map(|definition| definition.continuous.iter())
        .filter_map(|effect| match &effect.applies_to {
            Scope::CorpInstalled(filter) if effect.kind == ContinuousKind::LosesAbilities => Some(filter),
            _ => None,
        })
}

/// Whether a Corp current in play takes the abilities of the Runner's
/// identity — Cerebral Static's "The Runner's identity loses its printed
/// abilities" (`Scope::Rig` of the identity's type), Employee Strike's
/// sentence about the other side. An identity is not in the rig, as the
/// Corp's is not installed; the scope is the side's word for its table.
fn current_takes_runner_identity(state: &GameState, registry: &CardRegistry) -> bool {
    let Some(identity) = state.runner.identity.as_ref().and_then(|card| registry.get(card)) else { return false };
    state
        .corp
        .play_area
        .iter()
        .filter_map(|played| registry.get(&played.card))
        .flat_map(|definition| definition.continuous.iter())
        .any(|effect| effect.kind == ContinuousKind::LosesAbilities && matches!(&effect.applies_to, Scope::Rig(filter) if card_matches_filter(identity, filter)))
}

/// Whether a current in play takes the abilities of the Corp install
/// `install` ([`currents_taking`]). The filter is a definition's words, as
/// every other `CorpInstalled` is read, and the copy's.
///
/// The Corp's identity is asked by its handle too: Employee Strike's "The
/// Corp's identity loses its printed abilities" is the same scope with the
/// identity's type as its filter. An identity is not installed, but it is
/// the one other Corp card on the table a current names, and a scope of its
/// own would be a second reader of the same sentence.
fn current_takes(state: &GameState, registry: &CardRegistry, install: InstallId) -> bool {
    if install == InstallId::RUNNER_IDENTITY {
        return current_takes_runner_identity(state, registry);
    }
    if install == InstallId::CORP_IDENTITY {
        let Some(definition) = state.corp.identity.as_ref().and_then(|card| registry.get(card)) else { return false };
        return currents_taking(state, registry).any(|filter| card_matches_filter(definition, filter));
    }
    let Some(definition) = state.corp.installed.iter().find(|card| card.install_id == install).and_then(|card| registry.get(&card.card)) else {
        return false;
    };
    currents_taking(state, registry).any(|filter| card_matches_filter(definition, filter) && crate::rules::pending_choice::copy_matches(state, filter, Some(install)))
}

/// Whether a card hosted on `install` declares `kind` about its host.
fn hosted_says(state: &GameState, registry: &CardRegistry, install: InstallId, kind: ContinuousKind) -> bool {
    state
        .runner
        .rig
        .iter()
        .filter(|card| card.hosted_on_ice == Some(install) || card.hosted_on_rig_card == Some(install))
        .any(|card| host_says(registry, &card.card, kind.clone()))
}

/// Whether the rig card `install` is hosted on a rezzed piece of ice that
/// declares `kind` about what it hosts (`Scope::Hosted`, Magnet's "Each
/// hosted program loses all abilities and cannot gain abilities"). **The
/// hosted card's word wins** (CR 9.12.1e: in a loop, "treat effects from
/// hosted objects as if they did not depend on effects from the objects
/// they are hosted on"): a Hush moved onto a Magnet takes Magnet's
/// abilities, this one among them, and keeps its own — so the ice's
/// standing is asked of what it hosts and of the lingering list, and the
/// hosted card's never of its host. An unrezzed Magnet is not active and
/// takes nothing (CR 9.1).
fn host_takes(state: &GameState, registry: &CardRegistry, install: InstallId, kind: ContinuousKind) -> bool {
    let Some(host) = state.runner.rig.iter().find(|card| card.install_id == install).and_then(|card| card.hosted_on_ice) else {
        return false;
    };
    state.corp.installed.iter().find(|ice| ice.install_id == host).is_some_and(|ice| {
        ice.rezzed
            && !crate::rules::lingering::loses_abilities(state, host)
            && !hosted_says(state, registry, host, ContinuousKind::LosesAbilities)
            && registry.get(&ice.card).is_some_and(|definition| definition.continuous.iter().any(|effect| effect.kind == kind && effect.applies_to == crate::dsl::Scope::Hosted))
    })
}

fn host_says(registry: &CardRegistry, card: &CardId, kind: ContinuousKind) -> bool {
    registry.get(card).is_some_and(|definition| definition.continuous.iter().any(|effect| effect.kind == kind && effect.applies_to == crate::dsl::Scope::Host))
}

/// The cards whose text the abilities of the install (or handle) `id` are
/// printed on, in the order its ability indices run
/// (`PlayerAction::ActivateAbility::ability_index`): **the one lookup of a
/// card's text**, which `activate_ability`, the action list, the windows'
/// "could anyone act" and the action mask all ask, so they cannot disagree
/// about what an index names.
///
/// Usually one card, the install's own. A card can have another's text as
/// well or instead:
/// - a rig card hosting an identity it gains the text of (DJ Fenris's,
///   `GameState::rig_abilities_card`), instead;
/// - a current that gained an agenda's text (Media Blitz's,
///   `PlayedOperation::text_of`), after its own;
/// - a program that gains the paid abilities of what it hosts (Baba Yaga's,
///   `ContinuousKind::GainsPaidAbilitiesOfHosted`), after its own, each
///   hosted card that the filter admits in the order it was hosted.
///
/// Whatever is gained resolves as `id`: the install the effect boosts and
/// compares, the copy a use limit is spent on. Empty for a handle that
/// names nothing.
pub(crate) fn ability_texts<'a>(state: &'a GameState, registry: &'a CardRegistry, id: InstallId) -> Vec<&'a CardId> {
    match id {
        InstallId::CORP_IDENTITY => return state.corp.identity.iter().collect(),
        InstallId::RUNNER_IDENTITY => return state.runner.identity.iter().collect(),
        InstallId::RUN_EVENT => return crate::rules::run::run_event(state, registry).into_iter().collect(),
        _ => {}
    }
    if let Some(card) = state.find_corp_install(id).map(|card| &card.card).or_else(|| state.corp.find_scored(id).map(|scored| &scored.card)).or_else(|| state.runner.find_stolen(id).map(|scored| &scored.card)) {
        return vec![card];
    }
    if let Some(played) = state.corp.play_area.iter().chain(state.runner.in_play.iter()).find(|played| played.handle == id) {
        return std::iter::once(&played.card).chain(played.text_of.iter()).collect();
    }
    if let Some(card) = state.rig_abilities_card(id) {
        let mut texts = vec![card];
        if let Some(filter) = gained_from_hosted(registry, card) {
            texts.extend(
                state
                    .runner
                    .rig
                    .iter()
                    .filter(|hosted| hosted.hosted_on_rig_card == Some(id))
                    .filter(|hosted| registry.get(&hosted.card).is_some_and(|definition| card_matches_filter(definition, filter)))
                    .map(|hosted| &hosted.card),
            );
        }
        return texts;
    }
    state.find_condition(id).map(|condition| &condition.card).into_iter().collect()
}

/// The filter of what `card` gains the paid abilities of, when it says so
/// of itself (`ContinuousKind::GainsPaidAbilitiesOfHosted`). Read off the
/// printed card, as `host_says` reads a host: whether the card has its
/// abilities at all is asked where they are used (`lost_abilities`).
pub fn gained_from_hosted<'a>(registry: &'a CardRegistry, card: &CardId) -> Option<&'a CardFilter> {
    registry.get(card)?.continuous.iter().find_map(|effect| match (&effect.kind, &effect.applies_to) {
        (ContinuousKind::GainsPaidAbilitiesOfHosted(filter), Scope::This) => Some(filter),
        _ => None,
    })
}

/// Which card's text, and which of its abilities, the `index`th ability of
/// a card with the texts `texts` is (`ability_texts`): the indices run
/// through each card's printed abilities in turn. Over a list rather than
/// the state, so a client reads the same answer off a view.
pub fn ability_in<'a>(registry: &CardRegistry, texts: impl IntoIterator<Item = &'a CardId>, index: usize) -> Option<(&'a CardId, usize)> {
    let mut index = index;
    for card in texts {
        let count = registry.get(card).map_or(0, |definition| definition.abilities.len());
        if index < count {
            return Some((card, index));
        }
        index -= count;
    }
    None
}

/// [`ability_in`] over [`ability_texts`]: the card and printed index the
/// `index`th ability of `id` resolves.
pub(crate) fn ability_at<'a>(state: &'a GameState, registry: &'a CardRegistry, id: InstallId, index: usize) -> Option<(&'a CardId, usize)> {
    ability_in(registry, ability_texts(state, registry, id), index)
}
