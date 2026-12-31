//! The random settings of a `--demo` match: a watchable AI-only game, with
//! enough variety that the stream is not the same match again and again.

use rand::Rng;
use rand::seq::SliceRandom;

use super::Choice;
use super::ObserverMode;
use super::Settings;
use super::gamesetup::Change;
use super::gamesetup::MAX_TEAMS;
use super::gamesetup::map_list;
use crate::catalog::AI_BEHAVIORS;
use crate::catalog::Catalog;
use crate::catalog::MapType;

/// A map for fewer players than this is a poor stage for a big battle.
const WIDE_MAP_PLAYERS: usize = 6;
/// The player count above which the demo tries the next map size up.
const BIGGER_MAP_PLAYERS: usize = super::MAX_PLAYERS_SMALL_MAP;
/// How many random maps to try when looking for one wide enough.
const MAP_TRIES: usize = 20;
/// Must match the map filter the lobby's multiplayer list uses.
const DEMO_MAP_FILTER: &str = "multiplayer";
const BOT: &str = "petra";

fn weighted<T: Clone, R: Rng + ?Sized>(rng: &mut R, items: &[(T, u32)]) -> Result<T, String> {
    items
        .choose_weighted(rng, |(_, weight)| *weight)
        .map(|(item, _)| item.clone())
        .map_err(|error| error.to_string())
}

impl Settings {
    /// The settings of one demo match, for a map picked at random.
    pub fn demo<R: Rng + ?Sized>(
        catalog: &Catalog,
        default_delay_secs: u32,
        rng: &mut R,
    ) -> Result<Settings, String> {
        let demo = &crate::config::tuning().demo;
        let mut settings = Settings::open(catalog, None, &[], default_delay_secs)?;
        let mut maps = map_list(catalog, MapType::Skirmish, DEMO_MAP_FILTER);
        maps.extend(map_list(catalog, MapType::Random, DEMO_MAP_FILTER));
        if maps.is_empty() {
            return Err("no multiplayer map to play".to_string());
        }
        // The player cap is only known once the map is chosen, so try
        // maps until one is wide enough, and keep the last if none is.
        for attempt in 0..MAP_TRIES {
            let map = maps[rng.gen_range(0..maps.len())];
            settings.apply(
                catalog,
                Change::BrowseMap {
                    kind: map.kind,
                    filter: DEMO_MAP_FILTER.to_string(),
                    map: Choice::Fixed(map.path.clone()),
                },
                &[],
            )?;
            if settings.player_count.max >= WIDE_MAP_PLAYERS || attempt + 1 == MAP_TRIES {
                break;
            }
        }
        let max = settings.player_count.max.min(demo.max_players);
        let low = demo.min_players.min(max);
        // The larger of two draws leans toward big matches.
        let players = rng.gen_range(low..=max).max(rng.gen_range(low..=max));
        if settings.map.kind == Some(MapType::Random) {
            settings.apply(catalog, Change::PlayerCount(players), &[])?;
        }
        let players = settings.player_count.players;

        if players >= BIGGER_MAP_PLAYERS {
            let bigger = catalog
                .map_sizes
                .iter()
                .skip_while(|size| size.tiles != settings.map_size.default)
                .nth(1)
                .map(|size| size.tiles);
            if let Some(tiles) = bigger.filter(|_| rng.gen_bool(0.5)) {
                // A map with a fixed size refuses it; the default stands.
                let _ = settings.apply(catalog, Change::MapSize(tiles), &[]);
            }
        }

        let difficulty = *demo.difficulties.choose(rng).ok_or("no demo difficulty")?;
        for index in 0..players {
            settings.apply(
                catalog,
                Change::Ai {
                    index,
                    bot: BOT.to_string(),
                },
                &[],
            )?;
            settings.set_ai_difficulty(index, difficulty);
            let behavior = AI_BEHAVIORS[rng.gen_range(0..AI_BEHAVIORS.len())];
            settings.set_ai_behavior(index, behavior.to_string());
            settings.apply(
                catalog,
                Change::Civ {
                    index,
                    civ: Choice::Random,
                },
                &[],
            )?;
        }

        let teams = weighted(rng, &demo.team_counts)?;
        // Shuffled, so a team is not always the first slots.
        let mut order: Vec<usize> = (0..players).collect();
        order.shuffle(rng);
        for (rank, index) in order.into_iter().enumerate() {
            let locked = settings.player_team.locked.get(index) == Some(&true);
            if teams > 0 && !locked && players >= 2 * teams as usize {
                let team = (rank as i32 % teams).min(MAX_TEAMS - 1);
                settings.apply(catalog, Change::Team { index, team }, &[])?;
            } else if !locked {
                settings.apply(catalog, Change::Team { index, team: -1 }, &[])?;
            }
        }

        // Scenario-like maps refuse these; the engine defaults then stand.
        let resources = weighted(rng, &demo.resources)?;
        let _ = settings.apply(catalog, Change::StartingResources(resources), &[]);
        let population = weighted(rng, &demo.population)?;
        let _ = settings.apply(catalog, Change::PopulationCapType(population), &[]);

        // Off first: the default conquest keeps Civic Centers disabled
        // until it is switched off.
        for condition in &catalog.victory_conditions {
            if condition.name != demo.victory {
                let _ = settings.apply(
                    catalog,
                    Change::VictoryCondition {
                        name: condition.name.clone(),
                        enabled: false,
                    },
                    &[],
                );
            }
        }
        settings.apply(
            catalog,
            Change::VictoryCondition {
                name: demo.victory.clone(),
                enabled: true,
            },
            &[],
        )?;

        settings.observers.mode = ObserverMode::Everything;
        settings.observers.delay_secs = 0;
        Ok(settings)
    }
}
