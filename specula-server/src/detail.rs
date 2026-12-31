//! The detail stream (stream 2): what the selection panels
//! show beyond the status bars, for every entity, sent only to viewers that
//! have something selected. Varints and zigzag as in `wire.rs`.
//!
//! - kind 1 keyframe: varint turn, u8 detail version (15; a viewer also
//!   reads 14, which had no status effects, turret counts, entity limits or
//!   shared dropsite flag, 13, which had no spy cost fields, 12, which had
//!   no control, 11, which had no market or trade garrison group, 10, which
//!   also had no trade route group, 9, whose player table also had no trade
//!   state, 8, which had no cleared masks, 7, which also had no stances,
//!   formations, commands or upgrades and no player table, 6, which had no buildable lists, 5, which also had no stats, 4,
//!   which also had no data table, 3, which also had no rally points,
//!   2, whose lists are also of names only, and 1, which also had no
//!   garrison owners, and ignores the stream at any other), u64 match id
//!   (the visual stream's), list table, data table, player table, varint n, n x {varint template, varint mask, groups}: each
//!   template's defaults, then varint count, count x {varint id delta,
//!   varint cleared, varint mask, groups}. A keyframe leaves out a group
//!   equal to the default of the entity's template (the template of the
//!   visual stream's entity of that id) and an entity with nothing left;
//!   cleared names the groups the entity lacks although its template's
//!   defaults have them. The groups of
//!   production queues, foundations and repairs are never defaults, and in
//!   a keyframe each is followed by varint turns since it was sent. From
//!   version 13 the keyframe ends with the control (kind 3).
//! - kind 2 delta: varint turn, the lists added to the table, the data
//!   table's entries that are new or changed, u8 1 and the player table
//!   when it changed (else 0), varint
//!   count, count x {varint id delta, varint cleared, varint mask, groups}
//!   of the groups that changed, cleared naming those the entity no longer
//!   has, varint count, count x id delta of the entities gone.
//!   Every turn of the visual stream has one, empty or not, so the two
//!   streams line up turn by turn.
//! - kind 3 control: varint turn, then the control: u8 own flags (1 this
//!   seat may end the game, 2 it may claim victory), varint n, n x {u8
//!   player, u8 flags (1 host, 2 kicked, 4 absent, 8 banned, 16 offline:
//!   a human whose player has no live /play socket)} for every
//!   human seat at launch, by player number. Sent into the open frame
//!   whenever it changes, paused or not. The observers' stream always
//!   carries the empty control, `[0, 0]`, which a keyframe also has until a
//!   seat's control is set.
//!
//! An entity's groups are kept until it is gone or a delta clears them; one
//! a delta does not list is unchanged. A seat stops sending most groups of
//! an entity that changes hands (`view/seat.rs`), which keeps its id. A
//! group a keyframe left out is sent in the delta of the turn its entity
//! leaves the visual stream (garrisoned), since a viewer can no longer
//! find its template; the defaults assume that entities of
//! one template have the same groups. The mask bits are the hook's kind 12 group bits
//! (`SpeculaFeed.h`), and each group is sent as the panels show it:
//! - 1 health: varint hitpoints, varint max, both rounded up;
//! - 2 capture: varint n, n x varint points by player index, rounded,
//!   varint max rounded up;
//! - 4 resource supply: varint amount, varint max, both rounded up;
//! - 8 gatherers: u8 count, u8 max;
//! - 16 carried: varint n, n x {varint resource type, varint amount
//!   rounded, varint capacity rounded up};
//! - 32 experience: varint experience rounded down, varint required
//!   rounded up;
//! - 64 production queue: u8 autoqueue, varint n, n x {varint item id, u8
//!   kind (0 unit, 1 technology), varint template or technology, varint
//!   count, u8 paused, varint missing population, varint time remaining,
//!   varint total time, both in 100 ms};
//! - 128 garrison: varint capacity, varint occupied slots, varint n, n x
//!   {zigzag id minus the one before (from 0), varint template, zigzag
//!   owner, -1 for none or unknown};
//! - 256 foundation, 512 repair: u8 builders, varint seconds remaining in
//!   1/10;
//! - 1024 unit AI: u8 idle, varint stance, varint formation controller id
//!   (0: none);
//! - 2048 trainable, 4096 researchable: varint index into the list table
//!   (the hook's bits 262144 and 524288, or an older hook's 2048 and
//!   4096);
//! - 8192 progress: u8 pack, u8 upgrade, each 255 when not running, else
//!   0..=254 of done, varint upgrade target;
//! - 16384 holder: varint id of the entity it is garrisoned in or a turret
//!   on, 0 for none;
//! - 32768 trader: varint goods type, varint total gain rounded;
//! - 65536 rally points (the hook's 1048576): varint marker actor, varint
//!   n, n x {zigzag x, zigzag z, varint m, m x {zigzag x, zigzag z}}, each
//!   point followed by the line to it, from the point back to the previous
//!   one or the footprint's edge; positions in 1/16 m, a line's first
//!   relative to its point and each other to the one before;
//! - 131072 stats (the hook's 2097152): u64 hash of the JSON the attack
//!   and resistance tooltip reads, at `/data/<hash>` (the hook's kind 20);
//! - 262144 buildable (the hook's 4194304): varint index into the list
//!   table, a Builder's list, its items read as trainable ones;
//! - 524288 stances (the hook's 8388608): varint n, n x varint stance;
//! - 1048576 formations (16777216): varint the entity's formation template,
//!   varint n, n x varint formation template its UnitAI can use;
//! - 2097152 commands (33554432): varint flags (1 has work orders, 2 can
//!   guard, 4 guards, 8 can patrol, 16 gate locked, 32 packed, 64 sharable
//!   dropsite, 128 shared, 256 ejectable), varint AlertRaiser's target
//!   classes, varint ejectable turret occupants, varint turret points with an
//!   occupant, varint turret points;
//! - 4194304 upgrades (67108864): varint index into the list table, the
//!   upgrades of an Upgrade, each with the costs, requirements and limits
//!   of the upgrade as the Upgrade panel reads them (time left out);
//! - 8388608 trade route (134217728): varint first and second market ids,
//!   0 for none, f32 `GetTraderGainMultiplier`;
//! - 16777216 market (268435456): f32 `GetInternationalBonus`;
//! - 33554432 trade garrison (536870912): f32 a trader's
//!   `GetGarrisonGainMultiplier`, for those that have one;
//! - 67108864 status effects (the hook's 1073741824): varint n, n x {varint
//!   code string, varint JSON string of the effect's data, varint time
//!   elapsed in 100 ms}; an entity whose effects end gets n 0.
//!
//! Strings (resource types, templates and technologies, stances, the
//! upgrade target, goods, the marker actor) are 1-based indices into the visual stream's
//! string table, 0 for none; templates in a garrison are 0-based indices
//! into its template table. A list is varint n, n x {varint template or
//! technology string, u8 flags, varint can be added + 1 (0 for no limit),
//! varint m, m x {varint resource type, varint cost in 1/100, rounded}},
//! each item read for the producer's owner (the hook's kind 17), so the
//! list table is varint count, count x list; it only grows during a match.
//! Flags: 1 the requirements are met, 2 the panels hide it (no template
//! data, or a technology the owner's civ cannot research), 4 the top of a pair whose bottom is the next item, 8 from an older
//! hook, which sent only the name (a pair as one "top bottom" string), so
//! the other fields say nothing.
//!
//! The data table names the JSON the tooltips read, served at
//! `/data/<hash as 16 hex digits>`: varint n, n x {u8 kind, varint name,
//! key, u64 hash}. Kind 0 is a template's `GetTemplateData` for a player
//! (the hook's kind 18), whose key is the zigzag player; kind 1 a
//! technology's data for a civ (kind 19), whose key is the civ string.
//! Names and civs are strings as above. Kind 2 is a formation template's
//! info (the hook's kind 22), whose key is empty.
//!
//! The player table (the hook's kind 21): varint n, n x {varint f, f x
//! varint formation template the civ may use, varint m, m x {varint
//! resource code, f32 buy price, f32 sell price}}; index 0 is gaia. From
//! version 10 each player then has u8 can barter, varint n, n x {varint
//! resource code, u8 percent} (trading goods), and 5 x varint trader counts
//! (land total, trading, garrisoned; ship total, trading). From version 14
//! each player ends with f32 spy cost multiplier, u8 spy flags
//! (1 requirements met, 2 the template is disabled), f32 failed bribe cost
//! ratio.
//! From version 15 each player then ends with u8 flags (1 shares dropsites),
//! varint n, n x {varint category, varint limit (`u32::MAX` for none),
//! varint count, u8 m, m x {varint changer, zigzag change}}, varint k, k x
//! {varint template, varint count} (the match counts).
//!
//! Reckoning: while the first item of a queue is not paused, its time
//! remaining goes down by 200 ms a turn from the turn it was sent; while a
//! foundation or repair has builders, its seconds remaining go down by 0.2
//! a turn. The server resends a group when the reckoning is more than
//! `SLACK_MS` off. Resource supplies, carried resources and experience are
//! sent at most every `SLOW_TURNS` turns.
//!
//! It is cut into segments and served as the visual stream is (`view.rs`),
//! at `/match/<match id>/detail/<n>` and over the `/detail` WebSocket.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use specula_assets::wire::DETAIL_VERSION;

use crate::feed::Building;
use crate::feed::DataKey;
use crate::feed::Details;
use crate::feed::EntityDetails;
use crate::feed::PlayerGui;
use crate::feed::ProductionItem;
use crate::feed::Queue;
use crate::feed::QueueItem;
use crate::wire::Writer;

const MESSAGE_KEYFRAME: u8 = 1;
const MESSAGE_DELTA: u8 = 2;
const MESSAGE_CONTROL: u8 = 3;
/// The control's own flags.
pub const CONTROL_END_ALLOWED: u8 = 1;
pub const CONTROL_CLAIM: u8 = 2;
/// The control's per-seat flags.
pub const CONTROL_HOST: u8 = 1;
pub const CONTROL_KICKED: u8 = 2;
pub const CONTROL_ABSENT: u8 = 4;
pub const CONTROL_BANNED: u8 = 8;
pub const CONTROL_OFFLINE: u8 = 16;
const HEALTH: usize = 0;
const CAPTURE: usize = 1;
const SUPPLY: usize = 2;
const GATHERERS: usize = 3;
const CARRYING: usize = 4;
const EXPERIENCE: usize = 5;
const QUEUE: usize = 6;
const GARRISON: usize = 7;
const FOUNDATION: usize = 8;
const REPAIR: usize = 9;
const UNIT_AI: usize = 10;
const TRAINABLE: usize = 11;
const RESEARCHABLE: usize = 12;
const PROGRESS: usize = 13;
const HOLDER: usize = 14;
const TRADER: usize = 15;
const RALLY: usize = 16;
const STATS: usize = 17;
const BUILDABLE: usize = 18;
const STANCES: usize = 19;
const FORMATIONS: usize = 20;
const COMMANDS: usize = 21;
const UPGRADES: usize = 22;
const TRADE_ROUTE: usize = 23;
const MARKET: usize = 24;
const TRADE_GARRISON: usize = 25;
const STATUS_EFFECTS: usize = 26;
const SLOTS: usize = 27;
/// Rally positions are sent in 1/16 m, finer than a line is wide.
const RALLY_UNITS_PER_METRE: f32 = 16.0;
const TURN_MS: f64 = 200.0;
/// Production and construction advance in 1 s timer steps, so a reckoning
/// that runs smoothly is up to 1 s off between steps; this is a step plus
/// a turn.
const SLACK_MS: f64 = 1200.0;
/// The control flags of a match whose hook sends none.
const EMPTY_CONTROL: [u8; 2] = [0, 0];
/// Once a second: the panels cannot show the difference.
const SLOW_TURNS: u32 = 5;
const PROGRESS_NONE: u8 = 255;

type Groups = [Option<Vec<u8>>; SLOTS];

fn is_slow(slot: usize) -> bool {
    matches!(slot, SUPPLY | CARRYING | EXPERIENCE)
}

fn is_reckoned(slot: usize) -> bool {
    matches!(slot, QUEUE | FOUNDATION | REPAIR)
}

fn one_based(index: Option<u32>) -> u64 {
    index.map_or(0, |index| u64::from(index) + 1)
}

fn up(value: f32) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.ceil() as u64
    } else {
        0
    }
}

fn round(value: f32) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.round() as u64
    } else {
        0
    }
}

fn down(value: f32) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.floor() as u64
    } else {
        0
    }
}

fn progress_byte(progress: f32) -> u8 {
    if progress < 0.0 || !progress.is_finite() {
        PROGRESS_NONE
    } else {
        (progress * 254.0).round().clamp(0.0, 254.0) as u8
    }
}

/// The group in `slot` as the wire sends it, `None` when the entity does
/// not have it. Queue and build times are those of this turn.
fn encode_group(slot: usize, details: &EntityDetails) -> Option<Vec<u8>> {
    let mut out = Writer::default();
    match slot {
        HEALTH | SUPPLY => {
            let (value, max) = if slot == HEALTH {
                details.health?
            } else {
                details.supply?
            };
            out.varint(up(value));
            out.varint(up(max));
        }
        CAPTURE => {
            let capture = details.capture.as_ref()?;
            out.varint(capture.points.len() as u64);
            for points in &capture.points {
                out.varint(round(*points));
            }
            out.varint(up(capture.max));
        }
        GATHERERS => {
            let (count, max) = details.gatherers?;
            out.u8(count);
            out.u8(max);
        }
        CARRYING => {
            let carrying = details.carrying.as_ref()?;
            out.varint(carrying.len() as u64);
            for carried in carrying {
                out.varint(one_based(carried.kind));
                out.varint(round(carried.amount));
                out.varint(up(carried.capacity));
            }
        }
        EXPERIENCE => {
            let (experience, required) = details.experience?;
            out.varint(down(experience));
            out.varint(up(required));
        }
        QUEUE => write_queue(&mut out, details.queue.as_ref()?),
        GARRISON => {
            let garrison = details.garrison.as_ref()?;
            out.varint(u64::from(garrison.capacity));
            out.varint(u64::from(garrison.occupied));
            out.varint(garrison.entities.len() as u64);
            let owners = details.garrison_owners.as_deref().unwrap_or_default();
            let mut previous = 0i64;
            for (index, (id, template)) in garrison.entities.iter().enumerate() {
                out.zigzag(i64::from(*id) - previous);
                previous = i64::from(*id);
                out.varint(u64::from(*template));
                // An older hook sends no owners.
                let owner = if owners.len() == garrison.entities.len() {
                    owners[index]
                } else {
                    -1
                };
                out.zigzag(i64::from(owner));
            }
        }
        FOUNDATION | REPAIR => {
            let building = if slot == FOUNDATION {
                details.foundation.as_ref()?
            } else {
                details.repair.as_ref()?
            };
            write_building(&mut out, building);
        }
        UNIT_AI => {
            // The FSM state changes with every order step and no panel
            // shows it; the idle filter and the stance do.
            let unit_ai = details.unit_ai.as_ref()?;
            out.u8(u8::from(unit_ai.idle));
            out.varint(one_based(unit_ai.stance));
            out.varint(u64::from(unit_ai.formation_controller));
        }
        TRAINABLE => out.varint(u64::from(details.trainable?)),
        RESEARCHABLE => out.varint(u64::from(details.researchable?)),
        BUILDABLE => out.varint(u64::from(details.buildable?)),
        UPGRADES => out.varint(u64::from(details.upgrades?)),
        TRADE_ROUTE => {
            let route = details.trade_route.as_ref()?;
            out.varint(u64::from(route.first));
            out.varint(u64::from(route.second));
            out.f32(route.multiplier);
        }
        MARKET => out.f32(details.market_bonus?),
        TRADE_GARRISON => out.f32(details.trade_garrison?),
        STANCES => {
            let stances = details.stances.as_ref()?;
            out.varint(stances.len() as u64);
            for stance in stances {
                out.varint(one_based(*stance));
            }
        }
        FORMATIONS => {
            let formations = details.formations.as_ref()?;
            out.varint(one_based(formations.current));
            out.varint(formations.list.len() as u64);
            for formation in &formations.list {
                out.varint(one_based(*formation));
            }
        }
        COMMANDS => {
            let commands = details.commands.as_ref()?;
            out.varint(u64::from(commands.flags));
            out.varint(one_based(commands.alert_classes));
            out.varint(u64::from(commands.turrets));
            out.varint(u64::from(commands.turrets_occupied));
            out.varint(u64::from(commands.turret_points));
        }
        STATUS_EFFECTS => {
            let effects = details.status_effects.as_ref()?;
            out.varint(effects.len() as u64);
            for effect in effects {
                out.varint(one_based(effect.code));
                out.varint(one_based(effect.json));
                out.varint(round(effect.elapsed / 100.0));
            }
        }
        PROGRESS => {
            let progress = details.progress.as_ref()?;
            out.u8(progress_byte(progress.pack));
            out.u8(progress_byte(progress.upgrade));
            out.varint(one_based(progress.upgrade_target));
        }
        HOLDER => out.varint(u64::from(details.holder?)),
        TRADER => {
            let trader = details.trader.as_ref()?;
            out.varint(one_based(trader.goods));
            out.varint(round(trader.gain));
        }
        STATS => out.u64(details.stats?),
        RALLY => {
            let rally = details.rally.as_ref()?;
            let units = |metres: f32| i64::from((metres * RALLY_UNITS_PER_METRE).round() as i32);
            out.varint(one_based(rally.marker));
            out.varint(rally.points.len() as u64);
            for point in &rally.points {
                let mut previous = [units(point.x), units(point.z)];
                out.zigzag(previous[0]);
                out.zigzag(previous[1]);
                out.varint(point.path.len() as u64);
                for [x, z] in &point.path {
                    let at = [units(*x), units(*z)];
                    out.zigzag(at[0] - previous[0]);
                    out.zigzag(at[1] - previous[1]);
                    previous = at;
                }
            }
        }
        _ => unreachable!(),
    }
    Some(out.0)
}

fn write_queue_item(out: &mut Writer, item: &QueueItem) {
    out.varint(u64::from(item.id));
    out.u8(u8::from(item.technology));
    out.varint(one_based(item.name));
    out.varint(u64::from(item.count));
    out.u8(u8::from(item.paused));
    out.varint(u64::from(item.missing_population));
}

/// Everything but the times, which the client reckons.
fn queue_structure(queue: &Queue) -> Vec<u8> {
    let mut out = Writer::default();
    out.u8(u8::from(queue.autoqueue));
    out.varint(queue.items.len() as u64);
    for item in &queue.items {
        write_queue_item(&mut out, item);
    }
    out.0
}

fn write_queue(out: &mut Writer, queue: &Queue) {
    out.u8(u8::from(queue.autoqueue));
    out.varint(queue.items.len() as u64);
    for item in &queue.items {
        write_queue_item(out, item);
        let remaining = item.time_remaining.max(0.0);
        // The total lets the client draw progress from the time it reckons.
        let total = if item.progress < 1.0 {
            remaining / (1.0 - item.progress.max(0.0))
        } else {
            remaining
        };
        out.varint(round(remaining / 100.0));
        out.varint(round(total / 100.0));
    }
}

fn write_building(out: &mut Writer, building: &Building) {
    out.u8(building.builders);
    out.varint(round(building.seconds_remaining * 10.0));
}

/// What a viewer reckons a group from: the first queue item's time
/// remaining in ms and whether it runs, or a building's seconds remaining
/// in ms and whether it has builders, as of `turn`.
#[derive(Clone, Copy)]
struct Base {
    ms: f64,
    running: bool,
    turn: u32,
}

impl Base {
    fn reckon(&self, turn: u32) -> f64 {
        if self.running {
            (self.ms - TURN_MS * f64::from(turn - self.turn)).max(0.0)
        } else {
            self.ms
        }
    }
}

fn queue_base(queue: &Queue, turn: u32) -> Base {
    let first = queue.items.first();
    Base {
        ms: first.map_or(0.0, |item| f64::from(item.time_remaining)),
        running: first.is_some_and(|item| !item.paused),
        turn,
    }
}

fn building_base(building: &Building, turn: u32) -> Base {
    Base {
        ms: f64::from(building.seconds_remaining) * 1000.0,
        running: building.builders > 0,
        turn,
    }
}

/// What viewers hold of one entity.
#[derive(Default)]
struct Sent {
    groups: Groups,
    /// The queue's structure as last sent, to tell a new item from time
    /// passing.
    queue_structure: Option<Vec<u8>>,
    /// By slot, for the reckoned ones.
    bases: [Option<Base>; SLOTS],
    /// The slots the last keyframe left out as its template's defaults,
    /// and no delta has sent since.
    defaulted: u32,
}

pub struct DetailEncoder {
    /// By id; entities with no group keep an entry until they go.
    sent: BTreeMap<u32, Sent>,
    /// Entities whose slow groups changed since they were last sampled.
    pending_slow: BTreeSet<u32>,
    /// The list table: 1-based strings.
    lists: Vec<Vec<ProductionItem>>,
    lists_sent: usize,
    /// The data table as viewers hold it.
    data: BTreeMap<DataKey, u64>,
    /// The player table as viewers hold it.
    players: Vec<PlayerGui>,
    /// The control as viewers hold it: the bytes after the turn, which a
    /// keyframe ends with.
    control: Vec<u8>,
}

impl DetailEncoder {
    pub fn new() -> Self {
        DetailEncoder {
            sent: BTreeMap::new(),
            pending_slow: BTreeSet::new(),
            lists: Vec::new(),
            lists_sent: 0,
            data: BTreeMap::new(),
            players: Vec::new(),
            control: EMPTY_CONTROL.to_vec(),
        }
    }

    /// The control of a seat, as the detail frame carries it. Answers the
    /// kind 3 message when it changed, `None` when viewers hold it already.
    pub fn control(&mut self, turn: u32, body: &[u8]) -> Option<Vec<u8>> {
        if body == self.control.as_slice() {
            return None;
        }
        self.control = body.to_vec();
        let mut out = Writer::default();
        out.u8(MESSAGE_CONTROL);
        out.varint(u64::from(turn));
        out.0.extend_from_slice(body);
        Some(out.0)
    }

    /// A new feed numbers its entities and lists afresh.
    pub fn reset(&mut self) {
        *self = DetailEncoder::new();
    }

    /// The turn's delta; afterwards `sent` is what a viewer holds.
    /// `in_visual` tells whether the visual stream has an entity of the id
    /// after this turn.
    pub fn delta(
        &mut self,
        turn: u32,
        details: &Details,
        in_visual: impl Fn(u32) -> bool,
    ) -> Vec<u8> {
        // The hook numbers its lists densely and sends each before its
        // first use.
        while let Some(list) = details.lists.get(&(self.lists.len() as u32)) {
            self.lists.push(list.clone());
        }
        let sample = turn.is_multiple_of(SLOW_TURNS);
        // A viewer finds a group left out by the entity's template, which
        // it can no longer look up once the entity leaves the visual stream
        // (garrisoned), so those groups go out explicitly then.
        let leaving: BTreeMap<u32, u32> = self
            .sent
            .iter()
            .filter(|(id, sent)| sent.defaulted != 0 && !in_visual(**id))
            .map(|(id, sent)| (*id, sent.defaulted))
            .collect();
        let mut full: BTreeSet<u32> = details.changed.iter().copied().collect();
        if sample {
            full.extend(std::mem::take(&mut self.pending_slow));
        }
        full.extend(leaving.keys());
        let mut candidates = full.clone();
        candidates.extend(
            self.sent
                .iter()
                .filter(|(_, sent)| sent.bases.iter().flatten().any(|base| base.running))
                .map(|(id, _)| *id),
        );
        let mut out = Writer::default();
        out.u8(MESSAGE_DELTA);
        out.varint(u64::from(turn));
        write_lists(&mut out, &self.lists[self.lists_sent..]);
        self.lists_sent = self.lists.len();
        let changed: Vec<(DataKey, u64)> = details
            .data_changed
            .iter()
            .filter_map(|key| Some((*key, *details.data.get(key)?)))
            .filter(|(key, hash)| self.data.get(key) != Some(hash))
            .collect();
        write_data(&mut out, &changed);
        self.data.extend(changed);
        if self.players == details.player_gui {
            out.u8(0);
        } else {
            out.u8(1);
            write_players(&mut out, &details.player_gui);
            self.players = details.player_gui.clone();
        }
        let mut body = Writer::default();
        let mut count = 0u64;
        let mut previous = 0u32;
        for id in candidates {
            let Some(now) = details.entities.get(&id) else {
                continue;
            };
            let mut mask = 0u64;
            let mut cleared = 0u64;
            let mut groups = Writer::default();
            let forced = leaving.get(&id).copied().unwrap_or(0);
            let all_slots = full.contains(&id);
            let sent = self.sent.entry(id).or_default();
            for slot in 0..SLOTS {
                if !all_slots && !is_reckoned(slot) {
                    continue;
                }
                let force = forced & 1 << slot != 0;
                let had = sent.groups[slot].is_some();
                if let Some(group) = Self::decide(
                    sent,
                    &mut self.pending_slow,
                    id,
                    slot,
                    now,
                    turn,
                    sample,
                    force,
                ) {
                    sent.defaulted &= !(1 << slot);
                    mask |= 1 << slot;
                    groups.0.extend_from_slice(&group);
                } else if had && sent.groups[slot].is_none() {
                    cleared |= 1 << slot;
                }
            }
            if mask == 0 && cleared == 0 {
                continue;
            }
            body.varint(u64::from(id - previous));
            previous = id;
            body.varint(cleared);
            body.varint(mask);
            body.0.extend_from_slice(&groups.0);
            count += 1;
        }
        out.varint(count);
        out.0.extend_from_slice(&body.0);
        let mut gone: Vec<u32> = details
            .gone
            .iter()
            .copied()
            .filter(|id| self.sent.remove(id).is_some())
            .collect();
        gone.sort_unstable();
        for id in &gone {
            self.pending_slow.remove(id);
        }
        out.varint(gone.len() as u64);
        let mut previous = 0u32;
        for id in gone {
            out.varint(u64::from(id - previous));
            previous = id;
        }
        out.0
    }

    /// The group as it goes into the delta, or `None` when what the viewer
    /// holds, or reckons, is close enough and it is not `force`d, or when
    /// the entity no longer has it, which forgets what the viewer holds.
    #[allow(clippy::too_many_arguments)]
    fn decide(
        sent: &mut Sent,
        pending_slow: &mut BTreeSet<u32>,
        id: u32,
        slot: usize,
        now: &EntityDetails,
        turn: u32,
        sample: bool,
        force: bool,
    ) -> Option<Vec<u8>> {
        let base = match slot {
            QUEUE => now.queue.as_ref().map(|queue| queue_base(queue, turn)),
            FOUNDATION => now.foundation.as_ref().map(|b| building_base(b, turn)),
            REPAIR => now.repair.as_ref().map(|b| building_base(b, turn)),
            _ => None,
        };
        let Some(group) = encode_group(slot, now) else {
            sent.bases[slot] = None;
            if slot == QUEUE {
                sent.queue_structure = None;
            }
            sent.defaulted &= !(1 << slot);
            sent.groups[slot] = None;
            return None;
        };
        if is_reckoned(slot) {
            let base = base?;
            let stale = match (sent.bases[slot], &sent.groups[slot]) {
                (Some(sent_base), Some(sent_group)) => {
                    let structure_changed = if slot == QUEUE {
                        let structure = now.queue.as_ref().map(queue_structure);
                        let changed = sent.queue_structure != structure;
                        sent.queue_structure = structure;
                        changed
                    } else {
                        // The builder count is the first byte.
                        sent_group.first() != group.first()
                    };
                    structure_changed
                        || sent_base.running != base.running
                        || (sent_base.reckon(turn) - base.ms).abs() > SLACK_MS
                }
                _ => {
                    if slot == QUEUE {
                        sent.queue_structure = now.queue.as_ref().map(queue_structure);
                    }
                    true
                }
            };
            if !stale {
                return None;
            }
            sent.bases[slot] = Some(base);
            sent.groups[slot] = Some(group.clone());
            return Some(group);
        }
        if force {
            sent.groups[slot] = Some(group.clone());
            return Some(group);
        }
        if sent.groups[slot].as_deref() == Some(group.as_slice()) {
            return None;
        }
        // A slow group a viewer has not got at all goes at once.
        if is_slow(slot) && !sample && sent.groups[slot].is_some() {
            pending_slow.insert(id);
            return None;
        }
        sent.groups[slot] = Some(group.clone());
        Some(group)
    }

    /// What a viewer holds after the last delta; `template_of` gives the
    /// template of the visual stream's entity of an id, for the defaults.
    pub fn keyframe(
        &mut self,
        turn: u32,
        match_id: u64,
        template_of: impl Fn(u32) -> Option<u32>,
    ) -> Vec<u8> {
        let templates: HashMap<u32, u32> = self
            .sent
            .keys()
            .filter_map(|id| Some((*id, template_of(*id)?)))
            .collect();
        let defaults = self.defaults(&templates);
        let mut out = Writer::default();
        out.u8(MESSAGE_KEYFRAME);
        out.varint(u64::from(turn));
        out.u8(DETAIL_VERSION);
        out.u64(match_id);
        write_lists(&mut out, &self.lists);
        let data: Vec<(DataKey, u64)> = self.data.iter().map(|(key, hash)| (*key, *hash)).collect();
        write_data(&mut out, &data);
        write_players(&mut out, &self.players);
        out.varint(defaults.len() as u64);
        for (template, groups) in &defaults {
            out.varint(u64::from(*template));
            write_groups(&mut out, groups, None);
        }
        let mut body = Writer::default();
        let mut count = 0u64;
        let mut previous = 0u32;
        for (id, sent) in &mut self.sent {
            let template_defaults = templates
                .get(id)
                .and_then(|template| defaults.get(template));
            let mut groups: Groups = sent.groups.clone();
            let mut cleared = 0u64;
            sent.defaulted = 0;
            if let Some(template_defaults) = template_defaults {
                for slot in 0..SLOTS {
                    if groups[slot].is_some() && groups[slot] == template_defaults[slot] {
                        groups[slot] = None;
                        sent.defaulted |= 1 << slot;
                    } else if groups[slot].is_none() && template_defaults[slot].is_some() {
                        // An enemy's entity of a template the seat's own
                        // player has would take the owner's groups.
                        cleared |= 1 << slot;
                    }
                }
            }
            if groups.iter().all(Option::is_none) && cleared == 0 {
                continue;
            }
            body.varint(u64::from(id - previous));
            previous = *id;
            body.varint(cleared);
            write_groups(&mut body, &groups, Some((&sent.bases, turn)));
            count += 1;
        }
        out.varint(count);
        out.0.extend_from_slice(&body.0);
        out.0.extend_from_slice(&self.control);
        out.0
    }

    /// Each template's most common value of each group among its entities,
    /// the reckoned ones left out.
    fn defaults(&self, templates: &HashMap<u32, u32>) -> BTreeMap<u32, Groups> {
        let mut counts: HashMap<(u32, usize, &[u8]), u32> = HashMap::new();
        for (id, sent) in &self.sent {
            let Some(template) = templates.get(id) else {
                continue;
            };
            for (slot, group) in sent.groups.iter().enumerate() {
                if let Some(group) = group
                    && !is_reckoned(slot)
                {
                    *counts.entry((*template, slot, group)).or_default() += 1;
                }
            }
        }
        let mut best: HashMap<(u32, usize), (u32, &[u8])> = HashMap::new();
        for ((template, slot, group), count) in counts {
            let entry = best.entry((template, slot)).or_insert((0, group));
            // Ties go to the smaller bytes, so the table does not depend on
            // the hash order.
            if count > entry.0 || (count == entry.0 && group < entry.1) {
                *entry = (count, group);
            }
        }
        let mut defaults: BTreeMap<u32, Groups> = BTreeMap::new();
        for ((template, slot), (count, group)) in best {
            // A value only one entity has saves nothing.
            if count > 1 {
                defaults
                    .entry(template)
                    .or_insert_with(|| std::array::from_fn(|_| None))[slot] = Some(group.to_vec());
            }
        }
        defaults
    }
}

fn write_lists(out: &mut Writer, lists: &[Vec<ProductionItem>]) {
    out.varint(lists.len() as u64);
    for list in lists {
        out.varint(list.len() as u64);
        for item in list {
            out.varint(one_based(item.name));
            out.u8(item.flags);
            out.varint(item.can_be_added.map_or(0, |limit| u64::from(limit) + 1));
            out.varint(item.costs.len() as u64);
            for (resource, cost) in &item.costs {
                out.varint(one_based(*resource));
                out.varint(round(cost * 100.0));
            }
        }
    }
}

fn write_data(out: &mut Writer, entries: &[(DataKey, u64)]) {
    out.varint(entries.len() as u64);
    for (key, hash) in entries {
        match key {
            DataKey::Template { name, player } => {
                out.u8(0);
                out.varint(u64::from(*name) + 1);
                out.zigzag(i64::from(*player));
            }
            DataKey::Technology { name, civ } => {
                out.u8(1);
                out.varint(u64::from(*name) + 1);
                out.varint(u64::from(*civ) + 1);
            }
            DataKey::Formation { name } => {
                out.u8(2);
                out.varint(u64::from(*name) + 1);
            }
        }
        out.u64(*hash);
    }
}

fn write_players(out: &mut Writer, players: &[PlayerGui]) {
    out.varint(players.len() as u64);
    for player in players {
        out.varint(player.formations.len() as u64);
        for formation in &player.formations {
            out.varint(one_based(*formation));
        }
        out.varint(player.prices.len() as u64);
        for (resource, buy, sell) in &player.prices {
            out.varint(one_based(*resource));
            out.f32(*buy);
            out.f32(*sell);
        }
        out.u8(u8::from(player.can_barter));
        out.varint(player.trading_goods.len() as u64);
        for (resource, percent) in &player.trading_goods {
            out.varint(one_based(*resource));
            out.u8(*percent);
        }
        for count in player.traders {
            out.varint(u64::from(count));
        }
        out.f32(player.spy_multiplier);
        out.u8(player.spy_flags);
        out.f32(player.spy_failure_ratio);
        out.u8(u8::from(player.shared_dropsites));
        out.varint(player.limits.categories.len() as u64);
        for category in &player.limits.categories {
            out.varint(one_based(category.name));
            out.varint(if category.limit.is_finite() {
                round(category.limit)
            } else {
                u64::from(u32::MAX)
            });
            out.varint(round(category.count));
            let changers = u8::try_from(category.changers.len()).unwrap_or(u8::MAX);
            out.u8(changers);
            for (name, change) in category.changers.iter().take(usize::from(changers)) {
                out.varint(one_based(*name));
                out.zigzag(change.round() as i64);
            }
        }
        out.varint(player.limits.matches.len() as u64);
        for (template, count) in &player.limits.matches {
            out.varint(one_based(*template));
            out.varint(round(*count));
        }
    }
}

/// The mask, then the groups; with `bases`, each reckoned group is followed
/// by the turns since it was sent.
fn write_groups(out: &mut Writer, groups: &Groups, bases: Option<(&[Option<Base>; SLOTS], u32)>) {
    let mask = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| group.is_some())
        .fold(0u64, |mask, (slot, _)| mask | 1 << slot);
    out.varint(mask);
    for (slot, group) in groups.iter().enumerate() {
        let Some(group) = group else {
            continue;
        };
        out.0.extend_from_slice(group);
        if let Some((bases, turn)) = bases
            && is_reckoned(slot)
        {
            let since = bases[slot].map_or(0, |base| turn - base.turn);
            out.varint(u64::from(since));
        }
    }
}
