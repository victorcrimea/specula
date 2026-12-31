mod assets;
mod audio;
mod barter;
mod bench;
mod blend;
mod boot;
mod chat;
mod chat_window;
mod command_row;
mod control_groups;
mod detail;
mod diplomacy;
mod diplomacy_window;
mod far;
mod fasthash;
mod field;
mod flare;
mod game_menu;
mod gpu;
mod icons;
mod idle;
mod impostor;
mod lang;
mod leave_guard;
mod left;
mod los;
mod march;
mod match_settings;
mod message_box;
mod minimap;
mod notices;
mod opfs;
mod orders;
mod overlay;
mod panel;
mod particles;
mod pause;
mod pick;
mod placement;
mod pose;
mod postproc;
mod predict;
mod projectile;
mod render;
mod research;
mod selection;
mod setup;
mod shadow;
mod silhouette;
mod sky;
mod stored;
mod stream;
mod summary;
mod terrain;
mod territory;
mod timeline;
mod timing;
mod tips;
mod tooltip;
mod top;
mod trade;
mod trade_window;
mod unit;
mod uplink;
mod usage;
mod variation;
mod warmup;
mod water;
mod worker;

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use specula_assets::command::Command;
use specula_assets::files::MusicKind;
use specula_assets::files::TEXTURE_TIER_SIDES;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen_futures::JsFuture;
use web_sys::Document;
use web_sys::HtmlButtonElement;
use web_sys::HtmlCanvasElement;
use web_sys::HtmlElement;
use web_sys::HtmlInputElement;
use web_sys::HtmlOptionElement;
use web_sys::HtmlSelectElement;
use web_sys::MessageEvent;
use web_sys::MouseEvent;
use web_sys::Response;
use web_sys::Worker;
use web_sys::WorkerOptions;
use web_sys::WorkerType;

use crate::assets::Downloads;
use crate::assets::Store;
use crate::audio::Audio;
use crate::audio::DEFAULT_EFFECTS_VOLUME;
use crate::audio::DEFAULT_MASTER_VOLUME;
use crate::audio::DEFAULT_MUSIC_VOLUME;
use crate::audio::Settings;
use crate::bench::Bench;
use crate::bench::BenchInfo;
use crate::bench::CameraPose;
use crate::boot::Boot;
use crate::chat_window::ChatWindow;
use crate::detail::Control;
use crate::detail::Details;
use crate::diplomacy::Perspective;
use crate::diplomacy_window::DiplomacyWindow;
use crate::field::Field;
use crate::game_menu::GameMenu;
use crate::icons::IconAtlas;
use crate::match_settings::MatchSettings;
use crate::message_box::MessageBox;
use crate::message_box::Pending;
use crate::minimap::Minimap;
use crate::orders::Preselect;
use crate::panel::DetailsPanel;
use crate::panel::Request;
use crate::pause::PauseOverlay;
use crate::placement::Placement;
use crate::postproc::Upscale;
use crate::predict::Predictions;
use crate::render::Renderer;
use crate::research::ResearchProgress;
use crate::stream::Ground;
use crate::stream::POSITION_UNITS_PER_METRE;
use crate::stream::Player;
use crate::stream::PlayerState;
use crate::stream::Scene;
use crate::stream::Sound;
use crate::stream::SoundTarget;
use crate::stream::Stance;
use crate::summary::Source;
use crate::summary::SummaryWindow;
use crate::terrain::TerrainImage;
use crate::top::TopPanel;
use crate::trade_window::TradeWindow;
use crate::uplink::Uplink;
use crate::warmup::Warmup;
use crate::worker::COMMAND_CURRENT_MATCH;
use crate::worker::COMMAND_DETAIL;
use crate::worker::COMMAND_LIVE;
use crate::worker::COMMAND_PAUSE;
use crate::worker::COMMAND_PLAY;
use crate::worker::COMMAND_SCRUB;
use crate::worker::COMMAND_SEEK;
use crate::worker::COMMAND_SPEED;
use crate::worker::POST_DETAIL;
use crate::worker::POST_DISPLACED;
use crate::worker::POST_FLARE;
use crate::worker::POST_HIDDEN;
use crate::worker::POST_LOADING;
use crate::worker::POST_OBSERVERS_ADMITTED;
use crate::worker::POST_OBSERVERS_FULL;
use crate::worker::POST_SCENE;
use crate::worker::POST_STARTS;
use crate::worker::POST_STATUS;
use crate::worker::POST_TERRAIN;
use crate::worker::STATUS_ARCHIVE;
use crate::worker::STATUS_ENDED;
use crate::worker::STATUS_LIVE;
use crate::worker::STATUS_NEXT_READY;
use crate::worker::STATUS_PAUSED;

type FrameCallback = Closure<dyn FnMut(f64)>;

/// The page is a seat's own view on `/g/<uuid>`, whose files come from the
/// seat's routes, rather than the observers'.
static SEATED: AtomicBool = AtomicBool::new(false);

pub fn seated() -> bool {
    SEATED.load(Ordering::Relaxed)
}

/// A multiplayer turn is 200 ms of simulation time (DEFAULT_TURN_LENGTH);
/// the real interval depends on game speed and is measured.
const TURN_MS: f64 = 200.0;
/// Lower clamp of a measured turn interval, so high speeds do not update
/// faster than frames can show.
const TURN_MS_MIN: f64 = 50.0;
/// Upper clamp of a measured turn interval; a longer gap is a stall or a
/// hidden tab, not the game's pace.
const TURN_MS_MAX: f64 = 1000.0;

pub(crate) fn scene_ms(scene: &Scene) -> f64 {
    f64::from(scene.turn) * TURN_MS
}

/// `timeToString`: `mm:ss` under an hour, else `HH:mm:ss`.
pub(crate) fn time_to_string(ms: f64) -> String {
    let seconds = (ms / 1000.0) as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let hours = (hours > 0).then(|| format!("{hours:02}:"));
    format!("{}{minutes:02}:{seconds:02}", hours.unwrap_or_default())
}

/// A pause budget under this counts as spent (D41).
const MIN_PAUSE_LEFT_MS: f64 = 1000.0;

/// Whether a seat's pause budget is spent.
pub(crate) fn pause_exhausted(left: Option<f64>) -> bool {
    left.is_some_and(|left| left < MIN_PAUSE_LEFT_MS)
}

/// How often a seat's growing terrain rebuilds the view: the terrain mesh
/// and blends are made for the whole map at once.
const TERRAIN_REBUILD_MS: f64 = 1000.0;
/// WebGL2 guarantees textures at least this wide; the first frame resizes.
const WEBGL2_MIN_TEXTURE_SIDE: u32 = 2048;
/// The download chip's delay without the Cache API, where requests may still
/// be HTTP cache hits.
const UNCACHED_LOADING_DELAY_MS: f64 = 1000.0;
/// Gaia white: an observer's flare has no player colour.
const OBSERVER_FLARE_COLOR: u32 = 0xFFFF_FFFF;
/// Low enough that network jitter does not make the pace wobble.
const TURN_SMOOTHING: f64 = 0.1;
/// Playback speeds in game time; the match's own speed is added if missing.
const SPEEDS: [f32; 5] = [0.5, 1.0, 2.0, 4.0, 8.0];
/// localStorage key of the sound settings: "on,master,effects,music".
const SOUND_SETTINGS_KEY: &str = "specula.sound";
/// localStorage key of the shadow map size, 0 for no shadows.
const SHADOW_SETTINGS_KEY: &str = "specula.shadows";
/// localStorage key of the shadow cutoff distance in metres.
const SHADOW_CUTOFF_SETTINGS_KEY: &str = "specula.shadowscutoff";
/// localStorage key of the texture quality: 1 low, 2 medium, 3 high.
const TEXTURE_SETTINGS_KEY: &str = "specula.textures";
/// localStorage key of the material maps setting: 0 off, 1 on.
const MAP_SETTINGS_KEY: &str = "specula.maps";
/// localStorage key of the triplanar setting: 0 off, 1 on.
const TRIPLANAR_SETTINGS_KEY: &str = "specula.triplanar";
/// localStorage key of the wind setting: 0 off, 1 on.
const WIND_SETTINGS_KEY: &str = "specula.wind";
/// localStorage keys of the post-processing, bloom, depth of field and fog
/// settings: 0 off, 1 on.
const POSTPROC_SETTINGS_KEY: &str = "specula.postproc";
const BLOOM_SETTINGS_KEY: &str = "specula.bloom";
const DOF_SETTINGS_KEY: &str = "specula.dof";
/// localStorage keys of the antialiasing and sharpening settings, 0 off
/// and 1 FXAA or CAS, and of the sharpness factor, from 0 to 1.
const ANTIALIASING_SETTINGS_KEY: &str = "specula.antialiasing";
const SHARPENING_SETTINGS_KEY: &str = "specula.sharpening";
const SHARPNESS_SETTINGS_KEY: &str = "specula.sharpness";
/// localStorage keys of the resolution scale, a factor of the canvas's
/// size, and of the upscale technique, "fsr", "bilinear" or "pixelated".
const RENDER_SCALE_SETTINGS_KEY: &str = "specula.renderscale";
const UPSCALE_SETTINGS_KEY: &str = "specula.upscale";
const FOG_SETTINGS_KEY: &str = "specula.fog";
const WATER_SETTINGS_KEY: &str = "specula.water";
const SKY_SETTINGS_KEY: &str = "specula.sky";
const WORLD_SUPPORT_SETTINGS_KEY: &str = "specula.worldsupport";
const PARTICLES_SETTINGS_KEY: &str = "specula.particles";
const SILHOUETTES_SETTINGS_KEY: &str = "specula.silhouettes";
const PROJECTILES_SETTINGS_KEY: &str = "specula.projectiles";
/// localStorage key of the detailed tooltips setting, the engine's
/// showdetailedtooltips: 0 off, 1 on.
const DETAILED_TOOLTIPS_SETTINGS_KEY: &str = "specula.detailedtooltips";
/// localStorage key of the status bars setting, the engine's
/// `g_ShowAllStatusBars`: 0 off, 1 on.
const STATUS_BARS_SETTINGS_KEY: &str = "specula.statusbars";
/// How long the copy button says the link was copied.
const COPIED_MS: i32 = 2000;
/// localStorage keys of the attack, aura and heal range overlays, in that
/// order: 0 off, 1 on.
const RANGES_SETTINGS_KEYS: [&str; 3] = [
    "specula.rangesattack",
    "specula.rangesaura",
    "specula.rangesheal",
];
const REFRACTION_SETTINGS_KEY: &str = "specula.waterrefraction";
const REAL_DEPTH_SETTINGS_KEY: &str = "specula.waterrealdepth";
const REFLECTION_SETTINGS_KEY: &str = "specula.waterreflection";
const FANCY_WATER_SETTINGS_KEY: &str = "specula.waterfancyeffects";
/// localStorage key of when the storage notice was last shown, in ms since
/// the epoch.
const STORAGE_NOTICE_KEY: &str = "specula.storage-notice";
const STORAGE_NOTICE_INTERVAL_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// The camera a sound is placed against, as the engine's listener sits at
/// it: the view-projection matrix (row-major), the eye in metres and the
/// viewport in CSS pixels.
pub struct Listener {
    pub view_projection: [[f32; 4]; 4],
    pub eye: [f32; 3],
    pub width: f32,
    pub height: f32,
}

/// A sound group an entity's animation reached this frame.
pub struct AnimationSound {
    /// Index into `Scene::strings`.
    pub group: u32,
    pub owner: i32,
    pub visibility: u32,
    /// In metres.
    pub position: [f32; 3],
}

/// The select sound of an entity a selection just added, or an order's.
pub struct EntitySound {
    /// The sound group, relative to audio/.
    pub group: String,
    pub owner: i32,
    /// In metres.
    pub position: [f32; 3],
}

/// What draws the match: the minimap view of `/map.html` or the 3D view
/// of `/`. The stream, playback and controls are the same.
trait View {
    fn max_size(&self) -> u32;
    fn resize(&mut self, width: u32, height: u32, device_pixel_ratio: f32);
    /// Returns false when no frame could be drawn, so the caller retries.
    fn draw(&mut self, progress: f32) -> bool;
    /// `palette` is the displayed colour of each player id.
    fn set_scene(&mut self, scene: &Scene, palette: &[u32]);
    /// The renames of every message applied since the last `set_scene`,
    /// in order, before it.
    fn set_renames(&mut self, _renames: &[(u32, u32)]) {}
    /// `None` for a new match whose terrain has not arrived yet.
    fn set_terrain(&mut self, image: Option<&TerrainImage>);
    fn set_icon_atlas(&mut self, _atlas: IconAtlas) {}
    /// `/selection.bin`, where it draws selection overlays.
    fn set_selection_atlas(&mut self, _bytes: &[u8]) {}
    /// Whether it moves between turns on its own, and so needs every frame.
    fn animating(&self) -> bool {
        false
    }
    /// Whether to draw projectiles, where it draws any.
    fn set_projectiles(&mut self, _on: bool) {}
    /// Whose on-screen entities show their status bars too, where it draws
    /// any; `None` for only the selected and highlighted ones.
    fn set_all_status_bars(&mut self, _shown: Option<Perspective>) {}
    /// The shown perspective, which picking, the status bars and the
    /// selection follow, where it picks any; `controls` on a seat's page, whose
    /// player is not an observer.
    fn set_perspective(&mut self, _perspective: Perspective, _controls: bool) {}
    /// Moves the camera to the seat's base the next scene, once, where it
    /// has a camera: `camera` is the map's starting camera for the seat.
    fn start_at_seat(&mut self, _seat: usize, _camera: Option<[f32; 2]>) {}
    /// Whether the attack, aura and heal range overlays are drawn, where it
    /// draws any. Its own keys toggle them too, hence the getter.
    fn set_ranges(&mut self, _ranges: [bool; 3]) {}
    fn ranges(&self) -> [bool; 3] {
        [false; 3]
    }
    /// The shadow map's size, 0 for none, where it draws shadows.
    fn set_shadows(&mut self, _size: u32) {}
    /// How far ahead shadows reach, in metres, likewise.
    fn set_shadow_cutoff(&mut self, _metres: f32) {}
    /// The texture quality, as a count of `TEXTURE_TIER_SIDES`, where it
    /// draws textures.
    fn set_texture_tiers(&mut self, _tiers: usize) {}
    /// Whether normal, specular and ambient occlusion maps are fetched and
    /// drawn, where it draws them.
    fn set_material_maps(&mut self, _on: bool) {}
    /// Whether the terrains whose material asks for it are mapped
    /// triplanar, where it draws terrain textures.
    fn set_triplanar(&mut self, _on: bool) {}
    /// Whether the wind sways the models whose material asks for it,
    /// where it draws models.
    fn set_wind(&mut self, _on: bool) {}
    /// Whether the map's post effect runs, where it draws the match.
    fn set_postproc(&mut self, _on: bool) {}
    /// Whether the post effect blooms, likewise.
    fn set_bloom(&mut self, _on: bool) {}
    /// Whether a map's DOF effect blurs by depth, likewise.
    fn set_dof(&mut self, _on: bool) {}
    /// Whether FXAA runs after the map's effect, likewise.
    fn set_antialiasing(&mut self, _on: bool) {}
    /// Whether CAS sharpens after FXAA, likewise.
    fn set_sharpening(&mut self, _on: bool) {}
    /// CAS's strength, from 0 to 1, likewise.
    fn set_sharpness(&mut self, _sharpness: f32) {}
    /// The factor of the canvas's size the scene is drawn at, likewise.
    fn set_render_scale(&mut self, _scale: f32) {}
    /// How a scene drawn below the canvas's size is brought up to it.
    fn set_upscale(&mut self, _upscale: Upscale) {}
    /// Whether the map's fog is drawn, likewise.
    fn set_fog(&mut self, _on: bool) {}
    /// Whether the water is drawn as the engine's fancy water, likewise.
    fn set_water_effects(&mut self, _on: bool) {}
    /// Whether the map's sky is drawn behind everything, likewise.
    fn set_sky(&mut self, _on: bool) {}
    /// Whether the elephants and the turtle under the map are drawn, likewise.
    fn set_world_support(&mut self, _on: bool) {}
    /// Whether the actors' particles are drawn, likewise.
    fn set_particles(&mut self, _on: bool) {}
    /// Whether units behind structures, gaia and the ground are drawn as
    /// silhouettes, likewise.
    fn set_silhouettes(&mut self, _on: bool) {}
    /// Whether the water refracts what is under it, and takes its depth
    /// from that, likewise.
    fn set_water_refraction(&mut self, _on: bool) {}
    fn set_water_real_depth(&mut self, _on: bool) {}
    /// Whether the water mirrors what is over it, likewise.
    fn set_water_reflection(&mut self, _on: bool) {}
    /// Whether the water has shore waves and foam, likewise.
    fn set_fancy_water(&mut self, _on: bool) {}
    /// The highest texture quality the device is given.
    fn max_texture_tiers(&self) -> usize {
        TEXTURE_TIER_SIDES.len()
    }
    /// Downloads, for the download indicator and the benchmark.
    fn downloads(&self) -> Downloads {
        Downloads::default()
    }
    /// What the stream has brought for the shown match, for statistics.
    fn set_stream_bytes(&mut self, _bytes: StreamBytes) {}
    /// The engine's mean time per turn in microseconds over the last
    /// second, for statistics; none until the stream has told.
    fn set_sim_time(&mut self, _micros: Option<u32>) {}
    /// The ground the camera sees, x and z in metres, for the minimap.
    fn view_outline(&self) -> Option<[[f32; 2]; 4]> {
        None
    }
    /// Looks at the ground point `x`, `z` in metres.
    fn move_to(&mut self, _x: f32, _z: f32) {}
    /// Keeps the camera over entity `id`, as `setCameraFollow`.
    fn follow(&mut self, _id: u32) {}
    /// Selects only `ids`, or with `remove` leaves them out of the
    /// selection: a selection panel group button.
    fn select_group(&mut self, _ids: &[u32], _remove: bool) {}
    /// Adds `ids` to the selection in one pick, so one select sound plays:
    /// a control group's recall with Shift.
    fn add_group(&mut self, _ids: &[u32]) {}
    /// Selects only `id`, or with `add` adds it: a hero button.
    fn select_entity(&mut self, _id: u32, _add: bool) {}
    /// The asset bake it draws from, which also holds the sounds.
    fn asset_store(&self) -> Option<Rc<RefCell<Store>>> {
        None
    }
    fn listener(&self) -> Option<Listener> {
        None
    }
    /// The animation sounds due since the last call.
    fn take_animation_sounds(&mut self, _progress: f32) -> Vec<AnimationSound> {
        Vec::new()
    }
    /// The entities selected, in the order added.
    fn selected(&self) -> &[u32] {
        &[]
    }
    /// The select sounds of the selections made since the last call, and
    /// the sounds `queue_sound` queued.
    fn take_entity_sounds(&mut self) -> Vec<EntitySound> {
        Vec::new()
    }
    /// Plays entity `id`'s sound group `name` (e.g. `order_walk`), as the
    /// session GUI's `PlaySound` does.
    fn queue_sound(&mut self, _id: u32, _name: &str) {}
    /// Where the right clicks since the last call landed, where it takes
    /// orders.
    fn take_order_targets(&mut self) -> Vec<orders::Target> {
        Vec::new()
    }
    /// Whether the left and right buttons place a structure rather than
    /// select and order.
    fn set_placing(&mut self, _on: bool) {}
    /// Whether a left click gives the preselected action's order rather
    /// than select.
    fn set_preselecting(&mut self, _on: bool) {}
    /// The `orders::HOTKEY_*` held now.
    fn hotkeys(&self) -> u8 {
        0
    }
    /// The placement presses, releases and cancels since the last call.
    fn take_place_inputs(&mut self) -> Vec<placement::Input> {
        Vec::new()
    }
    /// The mouse over the ground while placing.
    fn place_pointer(&self) -> Option<placement::Pointer> {
        None
    }
    /// The entity the mouse is over, if any, while the mouse is over the
    /// view and neither places nor drags a bandbox: the input states the
    /// engine picks a right click's cursor in.
    fn hovered(&self) -> Option<Option<u32>> {
        None
    }
    /// The placement previews to draw.
    fn set_ghosts(&mut self, _ghosts: Vec<placement::Ghost>) {}
    /// Shows a walk order's target marker at x and z in metres.
    fn add_target_marker(&mut self, _x: f32, _z: f32) {}
    /// Shows a flare's target marker at x and z in metres, owned by
    /// `owner` (0 for an observer).
    fn add_flare_marker(&mut self, _x: f32, _z: f32, _owner: u8) {}
    /// Where the camera is, for the benchmark to hold it there.
    fn camera(&self) -> Option<CameraPose> {
        None
    }
    fn set_camera(&mut self, _pose: CameraPose) {}
    /// What the benchmark report describes the view with.
    fn bench_info(&self) -> BenchInfo {
        BenchInfo::default()
    }
}

/// Bytes for the shown match, as the worker counts them: live messages,
/// history segments and the terrain, and the detail stream's apart.
#[derive(Clone, Copy, Default)]
struct StreamBytes {
    live: u64,
    segments: u64,
    terrain: u64,
    /// Since the counts began, as of `received_at` on the page's clock; the
    /// worker's clock has another origin.
    live_ms: f64,
    received_at: f64,
    /// The most live bytes in `worker::PEAK_WINDOW_S` seconds.
    peak_window: u64,
    /// The detail stream's live and history bytes, and how long it was
    /// followed as of `received_at`, which goes on while `detail_on`.
    detail_live: u64,
    detail_segments: u64,
    detail_ms: f64,
    detail_on: bool,
}

impl View for Renderer {
    fn max_size(&self) -> u32 {
        Renderer::max_size(self)
    }

    fn resize(&mut self, width: u32, height: u32, device_pixel_ratio: f32) {
        Renderer::resize(self, width, height, device_pixel_ratio);
    }

    fn draw(&mut self, progress: f32) -> bool {
        Renderer::draw(self, progress)
    }

    fn set_scene(&mut self, scene: &Scene, palette: &[u32]) {
        Renderer::set_scene(self, scene, palette);
    }

    fn set_terrain(&mut self, image: Option<&TerrainImage>) {
        Renderer::set_terrain(self, image);
    }

    fn set_icon_atlas(&mut self, atlas: IconAtlas) {
        Renderer::set_icon_atlas(self, atlas);
    }

    fn set_perspective(&mut self, perspective: Perspective, _controls: bool) {
        Renderer::set_perspective(self, perspective);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Map,
    Observer,
}

/// A finished request and the next one's Cache API lookup leave a frame or
/// two with nothing on the network, which must not blink the chip.
const LOADING_LINGER_MS: f64 = 500.0;

/// How long a bribed unit is waited for: a few turns, as the spy-response
/// comes before the turn that shows it.
const PENDING_FOLLOW_MS: f64 = 5000.0;
/// How often a follower asks whether the host's rematch opened.
const REMATCH_POLL_MS: f64 = 3000.0;
/// How often the match-over panel retries fetching its replay.
const REPLAY_POLL_MS: f64 = 10_000.0;
/// Vanilla's own screens were laid out for this many players.
const VANILLA_MAX_PLAYERS: usize = 8;

/// The observer page's download chip, `#loading` with `#loading-text`.
struct LoadingBar {
    bar: HtmlElement,
    text: HtmlElement,
    /// Without the Cache API a request may still be an HTTP cache hit.
    delay_ms: f64,
    /// Since when requests have been on the network without a pause.
    busy_since: Option<f64>,
    /// When the last request finished, so a gap between two does not blink.
    idle_since: Option<f64>,
    /// `Downloads::bytes` when this burst started.
    base: u64,
    /// What is shown, so the DOM is touched only on change.
    shown: String,
}

impl LoadingBar {
    fn show(&mut self, downloads: Downloads, now: f64) {
        if downloads.in_flight > 0 {
            self.idle_since = None;
            if self.busy_since.is_none() {
                self.busy_since = Some(now);
                self.base = downloads.bytes;
            }
        } else if self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
        if self
            .idle_since
            .is_some_and(|since| now - since >= LOADING_LINGER_MS)
        {
            self.busy_since = None;
        }
        let visible = self
            .busy_since
            .is_some_and(|since| now - since >= self.delay_ms);
        let label = if visible {
            lang::format(
                &lang::translate("Downloading %(done)s MB"),
                &[(
                    "done",
                    &format!("{:.1}", (downloads.bytes - self.base) as f64 / 1e6),
                )],
            )
        } else {
            String::new()
        };
        let key = format!("{visible}|{label}");
        if key == self.shown {
            return;
        }
        self.shown = key;
        self.bar.set_hidden(!visible);
        self.text.set_text_content(Some(&label));
    }
}

struct App {
    page: Page,
    canvas: HtmlCanvasElement,
    renderer: Box<dyn View>,
    minimap: Option<Minimap>,
    loading: Option<LoadingBar>,
    /// The loading screen, until the first view is in.
    boot: Option<Boot>,
    /// The minimap icons and selection atlas not yet arrived or failed.
    interface_pending: u8,
    /// The match shows nothing to load for: hidden from observers, or no
    /// room for another observer.
    nothing_to_load: bool,
    /// A seat's report of its first view and the start hold's answers.
    start_hold: Rc<RefCell<StartHoldPoll>>,
    /// The worker's last `worker::LOADING_*`, 0 before it runs.
    worker_loading: u8,
    scene: Scene,
    /// How far the last drawn frame moved the dots towards the current turn.
    progress: f32,
    /// Frame timestamp at which the current turn started to play.
    turn_start: f64,
    turn_interval: f64,
    /// Live turns come at the host's pace, which is measured; played back
    /// ones come at a pace the worker states.
    measure_turns: bool,
    turn_arrived: bool,
    scene_changed: bool,
    /// `Scene::renames` of the messages applied since the view last took
    /// the scene; each message clears the scene's own.
    renames: Vec<(u32, u32)>,
    dirty: bool,
    /// The terrain shown; 0 for none.
    terrain_id: u64,
    /// The terrain the worker handed over: until a keyframe shows it, then
    /// for a seat's, to add the reveals to.
    terrain_image: Option<(u64, TerrainImage)>,
    /// A seat's terrain has reveals the view has not been rebuilt with,
    /// and when it last was, by the frame clock.
    terrain_revealed: bool,
    terrain_rebuilt_at: f64,
    diplomacy_colors: bool,
    perspective: Perspective,
    /// The status bars setting, which follows the perspective.
    all_status_bars: bool,
    /// The displayed colour of each player id.
    palette: Vec<u32>,
    diplomacy_button: HtmlButtonElement,
    perspective_select: HtmlSelectElement,
    /// The players the perspective list was built for, gaia excluded.
    player_names: Vec<String>,
    worker: Worker,
    clock: HtmlElement,
    /// The turn the clock shows.
    clock_turn: Option<u32>,
    /// `/` only.
    live_delay: Option<HtmlElement>,
    /// What `live_delay` shows; empty while hidden.
    live_delay_text: String,
    /// The server admin watches: the stream is live, and its delay is the
    /// one everyone else sees it with.
    admin_live: bool,
    play_button: HtmlButtonElement,
    speed_select: HtmlSelectElement,
    /// The match speed the speed list was built for; 0 before any.
    speeds_for: f32,
    timeline: HtmlInputElement,
    /// Status updates must not pull the thumb from under the pointer.
    dragging: bool,
    live_button: HtmlButtonElement,
    live: bool,
    paused: bool,
    /// When the scene's ledger last came in, on the frame clock; charged
    /// budgets and countdowns run down from it.
    ledger_at: f64,
    /// The turn the timeline shows, for the copied link.
    playhead: u32,
    /// `/` only.
    copy_link: Option<HtmlButtonElement>,
    /// Puts the button's label back after "Link copied".
    copy_link_timer: Option<i32>,
    /// The UUID the shown match's link names, once fetched: under the
    /// broadcast's UUID each match has its own.
    link_uuid: Option<(u64, String)>,
    /// The match whose UUID was asked for, so it is asked once.
    link_fetch: u64,
    stream_bytes: StreamBytes,
    /// The newest simulation time the stream brought, in microseconds.
    sim_micros: Option<u32>,
    match_over: MatchOver,
    stream_start: StreamStart,
    time_limit: Option<TimeLimit>,
    time_notifications: TimeNotifications,
    /// `g_LastAttack`, which camera.lastattackfocus focuses.
    last_attack: Option<chat_window::Attack>,
    /// Only the 3D page plays sound.
    sound: Option<SoundControls>,
    /// Only the 3D page has assets to warm up.
    warmup: Option<Warmup>,
    /// The worker was last told that something is selected.
    detail_wanted: bool,
    /// Only the 3D page has the selection details panel.
    details: Option<DetailsPanel>,
    /// What the panel was last filled from changed: a turn, the palette or
    /// the perspective; the selection and the portrait index are compared.
    details_dirty: bool,
    details_selected: Vec<u32>,
    details_index: bool,
    /// Only the 3D page has the top panel.
    top: Option<TopPanel>,
    /// Only the 3D page has the research overlay; it shows on a seat's page.
    research: Option<ResearchProgress>,
    /// Only the 3D page has the diplomacy window.
    diplomacy_window: Option<DiplomacyWindow>,
    /// Only a hosted match's 3D page has the chat (M32).
    chat_window: Option<ChatWindow>,
    chat_timestamps: bool,
    chat_nick: bool,
    chat_hide_observers: bool,
    /// gui.session.notifications.attack.
    chat_notify_attack: bool,
    /// The other gui.session.notifications.* settings.
    notice_settings: notices::Settings,
    /// Only the 3D page has the Barter & Trade dialog.
    trade_window: Option<TradeWindow>,
    /// Only the 3D page has the Match Settings dialog.
    match_settings: Option<MatchSettings>,
    /// session.massbarter (Shift) is held.
    mass_barter: bool,
    /// Only the 3D page has the message box; a seat's page asks before
    /// deleting, and a hosted match's observer page offers Play this setup.
    message_box: Option<MessageBox>,
    /// On a seat's page: Resign and Exit.
    game_menu: Option<GameMenu>,
    /// Shown whenever a player has the game paused, on `/` and a seat's page.
    pause_overlay: Option<PauseOverlay>,
    /// On a seat's page: the seat was reported resigned, beaten or victorious.
    finish_noticed: bool,
    /// On a seat's page: a bribed unit to follow and until when, in page ms. The
    /// spy-response comes ahead of the turn that shows the unit, and the
    /// camera drops a follow of an entity it does not have.
    pending_follow: Option<(u32, f64)>,
    /// On a seat's page: the claim-victory popup was offered on this page.
    claim_offered: bool,
    /// On a seat's page: the seat's kick was noticed, which its popup says once.
    kicked_noticed: bool,
    /// On a seat's page: the worker's seat stream was closed because another
    /// page took the seat over (D64).
    stream_displaced: bool,
    /// On a seat's page: the takeover's popup was shown, once.
    displaced_noticed: bool,
    /// On a seat's page: the observers' view is being checked for now that the
    /// seat's last ally fell; cleared when the answer left the page on its
    /// stream, so the check is asked again.
    watch_asked: Rc<Cell<bool>>,
    /// Only the 3D page has the match summary.
    summary: Option<Rc<RefCell<SummaryWindow>>>,
    /// On a seat's page: the visitor's seat while the game is theirs, running or
    /// not, whose own copy of the summary the page reads.
    owner_seat: Option<usize>,
    /// The outcome of the result offer that View summary was pressed on,
    /// which closing the summary returns to.
    offer_return: Option<bool>,
    /// The toggles a seat's page ordered that the stream has not reported yet.
    predictions: Predictions,
    /// A turn, the palette or the perspective changed since it was filled;
    /// the portrait index is compared.
    top_dirty: bool,
    top_index: bool,
    /// Only the 3D page draws range overlays.
    ranges: Option<RangeControls>,
    /// Only the 3D page has panels with tooltips.
    tooltips: Option<tooltip::Tooltips>,
    /// The JSON the tooltips read, fetched as they ask for it.
    data_files: tips::DataFiles,
    detailed_tooltips: bool,
    /// On a seat's page: where the player's orders go, and who they command.
    uplink: Option<Uplink>,
    /// The seat the perspective was last moved to.
    seat_shown: Option<i32>,
    /// The view's `data-tooltip`, the hovered action's; `None` after
    /// placement cleared it.
    action_tooltip: Option<String>,
    /// The `data-cursor` of the view, empty for the default arrow.
    cursor: String,
    /// The structure being placed on a seat's page.
    placement: Placement,
    /// The command button action waiting for a left click on a seat's page.
    preselected: Option<Preselect>,
    /// On a seat's page: the minimap's idle worker button.
    idle_worker: Option<IdleWorker>,
    idle_finder: idle::Finder,
    /// On a seat's page: the server's control groups, and their panel.
    control_groups: Option<control_groups::ControlGroups>,
    control_group_panel: Option<control_groups::Panel>,
    /// The minimap's flare button and animation, on a match's pages.
    flares: Option<flare::Flares>,
    /// The stored chat, flares and notifications (M43), read on the
    /// observer page only, which is where `flares` is set.
    chat_timeline: Rc<RefCell<timeline::Timeline>>,
}

/// The minimap's idle worker button and its count.
struct IdleWorker {
    button: HtmlButtonElement,
    count: HtmlElement,
    /// The count shown, `None` before the first.
    shown: Option<usize>,
}

impl IdleWorker {
    fn new(document: &Document) -> Result<Self, String> {
        let button: HtmlButtonElement = element(document, "idle-worker")?;
        let count: HtmlElement = element(document, "idle-worker-count")?;
        let _ = button.set_attribute(
            tooltip::ATTRIBUTE,
            &format!(
                "{}{}",
                command_row::hotkey_prefix("selection.idleworker"),
                lang::translate("Find idle worker\nNumber of idle workers.")
            ),
        );
        button.set_hidden(false);
        count.set_hidden(false);
        Ok(IdleWorker {
            button,
            count,
            shown: None,
        })
    }

    /// `MiniMapIdleWorkerButton.rebuild`.
    fn show(&mut self, count: usize) {
        if self.shown == Some(count) {
            return;
        }
        self.shown = Some(count);
        self.button.set_disabled(count == 0);
        self.count.set_text_content(Some(&if count == 0 {
            String::new()
        } else {
            count.to_string()
        }));
    }
}

/// The range overlay lists, and the values they and the storage last got,
/// which the view's keys may have changed since.
struct RangeControls {
    selects: [HtmlSelectElement; 3],
    shown: [bool; 3],
}

impl RangeControls {
    fn show(&mut self, ranges: [bool; 3]) {
        if ranges == self.shown {
            return;
        }
        self.shown = ranges;
        let storage = web_sys::window().and_then(|window| window.local_storage().ok().flatten());
        for ((select, key), on) in self.selects.iter().zip(RANGES_SETTINGS_KEYS).zip(ranges) {
            select.set_value(if on { "1" } else { "0" });
            // Best effort: without storage the choice lasts only this visit.
            if let Some(storage) = &storage {
                let _ = storage.set_item(key, if on { "1" } else { "0" });
            }
        }
    }
}

/// The sound toggle and volumes, and what they play.
struct SoundControls {
    audio: Audio,
    button: HtmlButtonElement,
    volumes: HtmlElement,
    master: HtmlInputElement,
    effects: HtmlInputElement,
    music: HtmlInputElement,
}

impl SoundControls {
    fn show(&self) {
        let settings = self.audio.settings();
        let _ = self
            .button
            .set_attribute("aria-pressed", if settings.on { "true" } else { "false" });
        lang::set_text(
            &self.button,
            if settings.on { "Sound on" } else { "Sound off" },
        );
        self.volumes.set_hidden(!settings.on);
        self.master.set_value(&settings.master.to_string());
        self.effects.set_value(&settings.effects.to_string());
        self.music.set_value(&settings.music.to_string());
    }

    /// From a user gesture on the controls.
    fn changed(&mut self, on: bool) {
        let volume = |input: &HtmlInputElement, default: f32| {
            input
                .value()
                .parse::<f32>()
                .map_or(default, |value| value.clamp(0.0, 1.0))
        };
        let settings = Settings {
            on,
            master: volume(&self.master, DEFAULT_MASTER_VOLUME),
            effects: volume(&self.effects, DEFAULT_EFFECTS_VOLUME),
            music: volume(&self.music, DEFAULT_MUSIC_VOLUME),
        };
        self.audio.set_settings(settings);
        save_sound_settings(settings);
        self.show();
    }
}

/// The popup and button shown while the match on screen has ended.
struct MatchOver {
    button: HtmlButtonElement,
    popup: HtmlElement,
    text: HtmlElement,
    popup_button: HtmlButtonElement,
    close_button: HtmlButtonElement,
    ended: bool,
    next_ready: bool,
    /// A stored match opened by its link: it is played from its segments,
    /// and the button leaves it for the live stream.
    archived: bool,
    /// When the worker moves on, on the frame clock.
    switch_at: f64,
    /// Closed by the viewer; it opens again when another match ends.
    closed: bool,
    shown: String,
    /// On a follower's page (M35): when `play/status` is asked next for the
    /// rematch setup.
    poll_at: f64,
    polling: Rc<Cell<bool>>,
    /// Why New match was refused, shown in place of "Match over".
    error: Rc<RefCell<Option<String>>>,
    /// The server admin ended the match (D55), as `play/status` says once
    /// it has ended.
    admin_ended: Rc<Cell<bool>>,
    /// `play/status` was asked why this match ended.
    reason_asked: bool,
    /// On a seat's page, where the next match is one the player starts: New
    /// match, and Rematch if the server keeps the last setup. The bar's
    /// button is then New match too.
    owner: Option<OwnerButtons>,
    /// Download replay; None on a page with no match of its own.
    replay: Option<ReplayLink>,
}

/// The vanilla replay's download, shown once the server serves it: only
/// after the delayed view has reached the end and the engine has exited,
/// which on a seat's live page is later than the end it saw.
struct ReplayLink {
    button: HtmlButtonElement,
    ready: Rc<Cell<bool>>,
    asking: Rc<Cell<bool>>,
    /// When the server is asked next, on the frame clock.
    ask_at: f64,
    /// Whether the tooltip carries the note on more than 8 players.
    noted: bool,
}

struct OwnerButtons {
    new_match: HtmlButtonElement,
    rematch: HtmlButtonElement,
    /// The follower's Join rematch (M35), shown once the setup opens.
    join: HtmlButtonElement,
    lobby: HtmlButtonElement,
    can_rematch: bool,
    /// The rematch setup's id, empty until the server says one.
    next: Rc<RefCell<String>>,
}

impl MatchOver {
    fn show_status(&mut self, flags: u8, switch_in_ms: u32, now: f64) {
        self.archived = flags & STATUS_ARCHIVE != 0;
        if self.archived {
            self.ended = false;
            self.button.set_hidden(false);
            self.button.set_disabled(false);
            self.popup.set_hidden(true);
            return;
        }
        let ended = flags & STATUS_ENDED != 0;
        if ended && !self.ended {
            self.closed = false;
        }
        if !ended {
            self.reason_asked = false;
            self.admin_ended.set(false);
            show_challenge_link("");
        } else if !self.reason_asked && !match_base().is_empty() {
            self.reason_asked = true;
            let admin_ended = Rc::clone(&self.admin_ended);
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(status) = game_menu::status().await {
                    admin_ended.set(status.admin_ended);
                    show_challenge_link(&status.challenge);
                }
            });
        }
        self.ended = ended;
        self.next_ready = flags & STATUS_NEXT_READY != 0;
        self.switch_at = now + f64::from(switch_in_ms);
        self.button.set_hidden(!ended);
        if let Some(owner) = &self.owner {
            self.button.set_disabled(false);
            self.popup_button.set_hidden(true);
            owner.new_match.set_hidden(false);
            owner.rematch.set_hidden(!owner.can_rematch);
            owner.lobby.set_hidden(false);
            if owner.can_rematch {
                owner.join.set_hidden(true);
            }
        } else {
            self.button.set_disabled(!self.next_ready);
            self.popup_button.set_disabled(!self.next_ready);
        }
        self.popup.set_hidden(!ended || self.closed);
    }

    fn close(&mut self) {
        self.closed = true;
        self.popup.set_hidden(true);
        // Seen: else `frame` would open the popup again at once.
        *self.error.borrow_mut() = None;
    }

    fn frame(&mut self, now: f64, players: usize) {
        // A follower asks the server whether the host's rematch opened
        // (M35); the host's own Rematch answers at once. It keeps asking
        // after one did, since that setup can close again (D15, D16, D14).
        if self.ended
            && let Some(owner) = &self.owner
            && !owner.can_rematch
            && now >= self.poll_at
            && !self.polling.get()
        {
            self.poll_at = now + REMATCH_POLL_MS;
            self.polling.set(true);
            let next = Rc::clone(&owner.next);
            let polling = Rc::clone(&self.polling);
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(status) = game_menu::status().await {
                    *next.borrow_mut() = status.next;
                }
                polling.set(false);
            });
        }
        if let Some(owner) = &self.owner {
            let hidden = owner.can_rematch || owner.next.borrow().is_empty();
            if owner.join.hidden() != hidden {
                owner.join.set_hidden(hidden);
            }
        }
        // A refusal of New match opens the popup that shows it, even after
        // the viewer closed it; closing it again clears the refusal.
        if self.ended && self.error.borrow().is_some() {
            self.closed = false;
            self.popup.set_hidden(false);
        }
        if let Some(replay) = &mut self.replay {
            if self.ended && !replay.ready.get() && !replay.asking.get() && now >= replay.ask_at {
                replay.ask_at = now + REPLAY_POLL_MS;
                replay.asking.set(true);
                let (ready, asking) = (Rc::clone(&replay.ready), Rc::clone(&replay.asking));
                wasm_bindgen_futures::spawn_local(async move {
                    ready.set(replay_served().await);
                    asking.set(false);
                });
            }
            let hidden = !(self.ended && replay.ready.get());
            if replay.button.hidden() != hidden {
                replay.button.set_hidden(hidden);
            }
            // Vanilla's own screens were laid out for 8 players, so a
            // downloader of a bigger game is told what to expect.
            let noted = players > VANILLA_MAX_PLAYERS;
            if noted != replay.noted {
                replay.noted = noted;
                let mut title =
                    lang::translate("Unzip it into the replays folder of 0 A.D. 0.28.0.");
                if noted {
                    title.push(' ');
                    title.push_str(&lang::translate(
                        "Vanilla 0 A.D. shows at most 8 players in some screens.",
                    ));
                }
                replay.button.set_title(&title);
            }
        }
        if !self.ended || self.closed {
            return;
        }
        let left = self.switch_at - now;
        let text = if let Some(error) = self.error.borrow().clone() {
            error
        } else if self.admin_ended.get() {
            lang::translate("Match over: the server administrator ended it.")
        } else if self.owner.is_some() {
            lang::translate("Match over")
        } else if left > 0.0 {
            let seconds = (left / 1000.0).ceil() as u64;
            lang::format(
                &lang::translate("Match over. Next match in %(time)s"),
                &[("time", &format_minutes(seconds))],
            )
        } else {
            lang::translate("Match over. Waiting for the next match")
        };
        if text != self.shown {
            self.text.set_text_content(Some(&text));
            self.shown = text;
        }
    }
}

/// Where the match's vanilla replay is served.
fn replay_url() -> String {
    format!("{}/replay.zip", match_base())
}

/// Whether the server serves the replay yet, asked without its body.
async fn replay_served() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    // Through Reflect: RequestInit is not among web-sys's enabled features.
    let Some(fetch) = js_sys::Reflect::get(&window, &"fetch".into())
        .ok()
        .and_then(|fetch| fetch.dyn_into::<js_sys::Function>().ok())
    else {
        return false;
    };
    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &"method".into(), &"HEAD".into());
    let Some(promise) = fetch
        .call2(&window, &replay_url().into(), &init)
        .ok()
        .and_then(|promise| promise.dyn_into::<js_sys::Promise>().ok())
    else {
        return false;
    };
    JsFuture::from(promise)
        .await
        .ok()
        .and_then(|response| response.dyn_into::<Response>().ok())
        .is_some_and(|response| response.ok())
}

/// The match over popup's way back to the challenge the game was an
/// attempt at, its result and its leaderboard; hidden for `""`. An older
/// page has no such button.
fn show_challenge_link(slug: &str) {
    let Some(button) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("match-over-challenge"))
        .and_then(|element| element.dyn_into::<HtmlElement>().ok())
    else {
        return;
    };
    if !slug.is_empty() {
        let _ = button.set_attribute("data-href", &format!("/{slug}"));
    }
    button.set_hidden(slug.is_empty());
}

/// The match over popup's New match and Rematch, and the bar's button
/// relabelled New match; an older page has none.
fn owner_buttons(document: &Document, status: Option<&game_menu::Status>) -> Option<OwnerButtons> {
    let new_match = element(document, "match-over-new").ok()?;
    let rematch = element(document, "match-over-rematch").ok()?;
    let join = element(document, "match-over-join").ok()?;
    let lobby = element(document, "match-over-lobby").ok()?;
    let bar: HtmlElement = element(document, "current").ok()?;
    lang::set_text(&bar, "New match");
    Some(OwnerButtons {
        new_match,
        rematch,
        join,
        lobby,
        can_rematch: status.is_some_and(|status| status.rematch),
        next: Rc::new(RefCell::new(String::new())),
    })
}

/// The warnings of a hosted match's time limit (D18 to D20): a notice for
/// a while at each of `WARNINGS` left, and a countdown in the last minute.
/// The server stops the engine at the limit; the delay shows that later.
struct TimeLimit {
    element: HtmlElement,
    /// When the wall time limit stops the engine, on the frame clock.
    wall_at: f64,
    /// The game clock at which the game time limit stops it.
    game_limit_ms: f64,
    shown: String,
}

impl TimeLimit {
    /// The server's `LIMIT_WARNINGS`, in ms.
    const WARNINGS: [f64; 3] = [15.0 * 60_000.0, 5.0 * 60_000.0, 60_000.0];
    const NOTICE_MS: f64 = 15_000.0;

    /// None for a match with no limit (the broadcast, a stored match), and
    /// on an older cached page without the element.
    fn new(document: &Document, status: Option<&game_menu::Status>, now: f64) -> Option<Self> {
        let status = status?;
        Some(TimeLimit {
            element: element(document, "time-limit").ok()?,
            wall_at: now + status.wall_left_ms?,
            game_limit_ms: status.game_limit_ms?,
            shown: String::new(),
        })
    }

    /// `turn` is the one shown, which follows pauses and the delay, so the
    /// game time needs no correction; the wall time does, as an observer's
    /// view reaches the engine's end `delay_ms` later.
    fn frame(&mut self, now: f64, turn: u32, delay_ms: u32, over: bool) {
        let wall_left = self.wall_at + f64::from(delay_ms) - now;
        let game_left = self.game_limit_ms - f64::from(turn) * TURN_MS;
        let left = wall_left.min(game_left).max(0.0);
        let warned = left <= Self::WARNINGS[2]
            || Self::WARNINGS
                .iter()
                .any(|&at| left <= at && left > at - Self::NOTICE_MS);
        let text = if over || !warned {
            String::new()
        } else {
            lang::format(
                &lang::translate("Time limit: this match ends in %(time)s."),
                &[("time", &format_minutes((left / 1000.0).ceil() as u64))],
            )
        };
        if text != self.shown {
            self.element.set_hidden(text.is_empty());
            self.element.set_text_content(Some(&text));
            self.shown = text;
        }
    }
}

/// `TimeNotificationOverlay`: the engine's untyped notifications for the
/// viewed player, each shown until its end in game time, so a pause holds
/// it. They are keyframed state (`Scene::time_notes`), so a page that
/// opens late has them.
struct TimeNotifications {
    /// None on an older cached page without the element.
    element: Option<HtmlElement>,
    /// The scene's notes, parsed once for as long as they stay the same.
    parsed: Vec<(stream::TimeNote, JsValue)>,
    /// What the element was last written for: the lines and the whole
    /// seconds left, so it is rewritten only when it would read differently.
    shown: String,
    /// The big countdown to the next attack wave; None on an older page.
    wave_countdown: Option<HtmlElement>,
    /// What it last showed, so each second gets one new pulse.
    wave_shown: String,
    /// The inputs the current lines were built for, so frames that changed
    /// none of them skip the work.
    key: Option<(i32, Option<u8>, notices::Settings)>,
}

/// Seconds before a wave that the big countdown shows, and how long its
/// "Wave N!" stays once the wave starts.
const WAVE_COUNTDOWN_MS: f64 = 10_000.0;
const WAVE_STARTED_MS: f64 = 2_000.0;

/// A time note for an attack-waves AI's next wave, in the engine's form so
/// `notices::time_line` writes it like the others. With several wave AIs
/// each line names its player.
fn wave_note(wave: u32, player: u32, several: bool) -> JsValue {
    let note = js_sys::Object::new();
    let parameters = js_sys::Object::new();
    let message = if several {
        let _ = js_sys::Reflect::set(&parameters, &"_player_".into(), &f64::from(player).into());
        "%(_player_)s: wave %(wave)s in %(time)s"
    } else {
        "Wave %(wave)s in %(time)s"
    };
    let _ = js_sys::Reflect::set(&parameters, &"wave".into(), &f64::from(wave).into());
    let _ = js_sys::Reflect::set(&note, &"message".into(), &message.into());
    let _ = js_sys::Reflect::set(&note, &"translateMessage".into(), &true.into());
    let _ = js_sys::Reflect::set(&note, &"translateParameters".into(), &js_sys::Array::new());
    let _ = js_sys::Reflect::set(&note, &"parameters".into(), &parameters);
    note.into()
}

impl TimeNotifications {
    /// The big countdown: digits for the last seconds before any wave AI's
    /// next wave, then "Wave N!" as it starts.
    fn frame_wave_countdown(&mut self, scene: &Scene, dirty: bool) {
        let Some(element) = &self.wave_countdown else {
            return;
        };
        if !dirty {
            return;
        }
        let now = diplomacy_window::scene_ms(scene);
        let mut shown = String::new();
        let mut started = false;
        let mut soonest = f64::INFINITY;
        for waves in &scene.waves {
            let (first, interval) = (f64::from(waves.first_ms), f64::from(waves.interval_ms));
            if now >= first && interval > 0.0 {
                let index = ((now - first) / interval).floor();
                let start = first + index * interval;
                if now - start < WAVE_STARTED_MS && start < f64::from(waves.end_ms) {
                    shown = lang::format(
                        &lang::translate("Wave %(wave)s!"),
                        &[("wave", &(index as u32 + 1).to_string())],
                    );
                    started = true;
                    break;
                }
            }
            if let Some((_, start)) = waves.next(now) {
                soonest = soonest.min(start - now);
            }
        }
        if !started && soonest <= WAVE_COUNTDOWN_MS {
            shown = (soonest / 1000.0).ceil().to_string();
        }
        if shown == self.wave_shown {
            return;
        }
        self.wave_shown = shown.clone();
        element.set_text_content(None);
        element.set_hidden(shown.is_empty());
        let Some(document) = element.owner_document() else {
            return;
        };
        // A new span each time, so its CSS pulse starts over.
        if let Ok(span) = document.create_element("span") {
            span.set_text_content(Some(&shown));
            if started {
                span.set_class_name("started");
            }
            let _ = element.append_child(&span);
        }
    }

    fn frame(
        &mut self,
        scene: &Scene,
        viewed: i32,
        palette: &[u32],
        settings: notices::Settings,
        seat: Option<u8>,
        dirty: bool,
    ) {
        let Some(element) = &self.element else {
            return;
        };
        let key = (viewed, seat, settings);
        if !dirty && self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        let ctx = notice_context(scene, palette, settings, seat);
        let same = self.parsed.len() == scene.time_notes.len()
            && self
                .parsed
                .iter()
                .zip(&scene.time_notes)
                .all(|((held, _), note)| held == note);
        if !same {
            self.parsed = scene
                .time_notes
                .iter()
                .map(|note| {
                    let json = js_sys::JSON::parse(&note.json).unwrap_or(JsValue::UNDEFINED);
                    (note.clone(), json)
                })
                .collect();
        }
        let now = diplomacy_window::scene_ms(scene);
        // `AddTimeNotification` keeps them by end time, the latest first.
        let mut shown: Vec<&(stream::TimeNote, JsValue)> = self
            .parsed
            .iter()
            .filter(|(note, _)| note.players.contains(&viewed) && f64::from(note.end_ms) > now)
            .collect();
        shown.sort_by_key(|(note, _)| std::cmp::Reverse(note.end_ms));
        let mut lines: Vec<Vec<notices::Piece>> = shown
            .iter()
            .map(|(note, json)| notices::time_line(json, f64::from(note.end_ms) - now, &ctx))
            .collect();
        // Everyone sees the waves coming, players and observers alike.
        let several = scene.waves.len() > 1;
        for waves in &scene.waves {
            if let Some((wave, start)) = waves.next(now) {
                let note = wave_note(wave, waves.player, several);
                lines.push(notices::time_line(&note, start - now, &ctx));
            }
        }
        let key = lines
            .iter()
            .map(|pieces| {
                pieces
                    .iter()
                    .map(|piece| match piece {
                        notices::Piece::Text(text) => text.clone(),
                        notices::Piece::Name { text, color } => format!("{text}{color}"),
                        notices::Piece::Icon(name) => (*name).to_string(),
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if key == self.shown {
            return;
        }
        self.shown = key;
        element.set_text_content(None);
        element.set_hidden(lines.is_empty());
        let Some(document) = element.owner_document() else {
            return;
        };
        for pieces in &lines {
            let Ok(line) = document.create_element("div") else {
                continue;
            };
            for piece in pieces {
                let Ok(span) = document.create_element("span") else {
                    continue;
                };
                match piece {
                    notices::Piece::Text(text) => span.set_text_content(Some(text)),
                    notices::Piece::Name { text, color } => {
                        span.set_text_content(Some(text));
                        if let Some(span) = span.dyn_ref::<HtmlElement>() {
                            let _ = span.style().set_property("color", color);
                        }
                    }
                    notices::Piece::Icon(_) => {}
                }
                let _ = line.append_child(&span);
            }
            let _ = element.append_child(&line);
        }
    }
}

/// How often a seat waiting under the start hold asks again.
const START_HOLD_POLL_MS: f64 = 1000.0;

/// A seat's `play/loaded` posts: the first says its view is in, the next
/// ones only ask how the start hold stands.
#[derive(Default)]
struct StartHoldPoll {
    in_flight: bool,
    answered: bool,
    hold: Option<boot::Hold>,
    next_at: f64,
}

/// The countdown shown while the server holds back the match's first
/// turns, so that a viewer joining then does not face an empty view.
struct StreamStart {
    /// `/` only.
    element: Option<HtmlElement>,
    /// When the first turn is due, on the frame clock; `None` once one has
    /// arrived.
    at: Option<f64>,
    shown: String,
}

impl StreamStart {
    fn frame(&mut self, now: f64) {
        let Some(element) = &self.element else {
            return;
        };
        let text = self.at.map_or_else(String::new, |at| {
            let seconds = ((at - now).max(0.0) / 1000.0).ceil() as u64;
            lang::format(
                &lang::translate("Live stream starts in %(time)s"),
                &[("time", &format_minutes(seconds))],
            )
        });
        if text != self.shown {
            element.set_hidden(text.is_empty());
            element.set_text_content(Some(&text));
            self.shown = text;
        }
    }
}

impl App {
    fn boot_frame(&mut self, now: f64) {
        let Some(boot) = &mut self.boot else {
            return;
        };
        if boot.finished() {
            return;
        }
        let index = self.renderer.asset_store().is_none_or(|store| {
            let store = store.borrow();
            store.index_name().is_some() || store.index_failed()
        });
        let view = self.terrain_id != 0
            && self
                .terrain_image
                .as_ref()
                .is_some_and(|(id, _)| *id == self.terrain_id);
        let seat = seated() && boot.view_loaded();
        if seat {
            poll_start_hold(&self.start_hold);
        }
        let (asking, told, hold) = {
            let poll = self.start_hold.borrow();
            (
                seat && !poll.answered,
                seat && (poll.in_flight || poll.answered),
                poll.hold.clone(),
            )
        };
        let signals = boot::Signals {
            interface: self.interface_pending == 0,
            index,
            view,
            worker_loading: self.worker_loading,
            downloads: self.renderer.downloads(),
            seat: seated(),
            nothing_to_load: self.nothing_to_load || self.stream_start.at.is_some(),
            asking,
            told,
            hold: hold.filter(|_| seat),
        };
        boot.frame(now, &signals);
    }

    /// `now` is the requestAnimationFrame timestamp in milliseconds.
    fn frame(&mut self, now: f64) {
        let start = page_now();
        self.sync_displaced();
        usage::frame(
            now,
            match (self.page, self.live) {
                (Page::Map, _) => "map",
                (Page::Observer, true) => "live",
                (Page::Observer, false) => "replay",
            },
        );
        let mut drew = false;
        let (width, height, ratio) = canvas_size(&self.canvas, self.renderer.max_size());
        if width != self.canvas.width() || height != self.canvas.height() {
            self.canvas.set_width(width);
            self.canvas.set_height(height);
            self.renderer.resize(width, height, ratio);
            self.dirty = true;
        }
        if self.turn_arrived {
            self.turn_arrived = false;
            let gap = now - self.turn_start;
            // A longer gap is a stall or a hidden tab, not the game's pace.
            if self.measure_turns && gap <= TURN_MS_MAX {
                self.turn_interval += (gap - self.turn_interval) * TURN_SMOOTHING;
                self.turn_interval = self.turn_interval.clamp(TURN_MS_MIN, TURN_MS_MAX);
            }
            self.turn_start = now;
        }
        // A seat's terrain grows a little most turns; the view is rebuilt
        // with it at most once a second (CONTROL-IMPL V48).
        if self.terrain_revealed
            && now - self.terrain_rebuilt_at >= TERRAIN_REBUILD_MS
            && let Some((id, image)) = &self.terrain_image
            && *id == self.terrain_id
        {
            self.terrain_revealed = false;
            self.terrain_rebuilt_at = now;
            self.renderer.set_terrain(Some(image));
            if let Some(minimap) = &mut self.minimap {
                minimap.set_terrain(Some(image));
            }
            if let Some(warmup) = &mut self.warmup {
                warmup.set_terrains(image.names.clone());
            }
            self.dirty = true;
        }
        let scene_changed = self.scene_changed;
        self.update_control_groups(self.scene_changed);
        if self.scene_changed {
            self.scene_changed = false;
            self.renderer.set_renames(&self.renames);
            self.renames.clear();
            self.renderer.set_scene(&self.scene, &self.palette);
            self.details_dirty = true;
            self.top_dirty = true;
            if let Some(minimap) = &mut self.minimap {
                minimap.set_scene(&self.scene, &self.palette);
            }
            if let Some(idle_worker) = &mut self.idle_worker {
                let count = self
                    .uplink
                    .as_ref()
                    .and_then(Uplink::seat)
                    .map_or(0, |player| idle::count(&self.scene, player, idle::WORKERS));
                idle_worker.show(count);
            }
            self.dirty = true;
        }
        if let Some([x, z]) = self.minimap.as_ref().and_then(Minimap::take_target) {
            self.renderer.move_to(x, z);
        }
        self.boot_frame(now);
        if let Some(loading) = &mut self.loading
            && self.boot.as_ref().is_none_or(Boot::finished)
        {
            loading.show(self.renderer.downloads(), now);
        }
        self.renderer.set_stream_bytes(self.stream_bytes);
        self.renderer.set_sim_time(self.sim_micros);
        let progress = ((now - self.turn_start) / self.turn_interval).clamp(0.0, 1.0) as f32;
        if self.dirty || progress != self.progress || self.renderer.animating() {
            self.dirty = !self.renderer.draw(progress);
            drew = !self.dirty;
            if !self.dirty {
                self.progress = progress;
            }
        }
        if let Some(minimap) = &mut self.minimap {
            minimap.frame(progress, self.renderer.view_outline());
        }
        self.match_over
            .frame(now, self.scene.players.len().saturating_sub(1));
        self.sync_pause();
        self.stream_start.frame(now);
        if let Some(time_limit) = &mut self.time_limit {
            time_limit.frame(
                now,
                self.scene.turn,
                // A seat's keyframes name the observers' delay too.
                if seated() { 0 } else { self.scene.delay_ms },
                self.match_over.ended || self.match_over.archived,
            );
        }
        {
            let seat = self.uplink.as_ref().and_then(Uplink::seat);
            let viewed = match (seat, self.perspective) {
                (Some(seat), _) => seat,
                (None, Perspective::Player(player)) => player as i32,
                (None, Perspective::Observer) => -1,
            };
            self.time_notifications.frame(
                &self.scene,
                viewed,
                &self.palette,
                self.notice_settings,
                seat.and_then(|seat| u8::try_from(seat).ok()),
                scene_changed,
            );
            self.time_notifications
                .frame_wave_countdown(&self.scene, scene_changed);
        }
        if let Some(warmup) = &mut self.warmup {
            let index_loaded = self
                .renderer
                .asset_store()
                .is_some_and(|store| store.borrow().index_name().is_some());
            warmup.frame(index_loaded);
            if warmup.take_request() {
                self.start_warmup();
            }
        }
        self.play_sounds(now, progress);
        self.flare_input();
        self.give_orders();
        if let Some(flares) = &mut self.flares {
            flares.frame(page_now(), self.scene.map_size as f32);
        }
        self.timeline_frame(page_now());
        if let Some(chat_window) = &mut self.chat_window {
            let ring = chat_window.frame(
                page_now(),
                &self.palette,
                seated(),
                self.chat_hide_observers,
                self.chat_timestamps,
            );
            if ring
                && self.chat_nick
                && let Some(sound) = &mut self.sound
            {
                sound.audio.play_ui(chat_window::NICK_SOUND, page_now());
            }
        }
        if let Some(attack) = self.chat_window.as_ref().and_then(ChatWindow::take_focus) {
            self.focus_attack(attack);
        }
        if let Some(ranges) = &mut self.ranges {
            ranges.show(self.renderer.ranges());
        }
        self.follow_selection();
        self.follow_pending();
        self.update_top(now);
        // Field borrows only, as the window is borrowed mutably too.
        let control = Some(&self.scene.details.control).filter(|control| !control.seats.is_empty());
        let own = self.own_seat();
        if let Some(diplomacy_window) = &mut self.diplomacy_window {
            diplomacy_window.update(&diplomacy_window::View {
                scene: &self.scene,
                palette: &self.palette,
                perspective: self.perspective,
                control,
                own,
                data: &self.data_files,
            });
        }
        // A Kick or Ban asks once no other box is open, which it must not
        // replace; until then the press waits in the window.
        if let Some(message_box) = &mut self.message_box
            && !message_box.is_open()
            && let Some((player, kick)) = self.diplomacy_window.as_ref().and_then(|window| {
                window
                    .take_kick()
                    .map(|player| (player, true))
                    .or_else(|| window.take_ban().map(|player| (player, false)))
            })
        {
            let name = self
                .scene
                .players
                .get(usize::from(player))
                .map_or("", |player| player.name.as_str());
            if kick {
                message_box.confirm_kick(player, name);
            } else {
                message_box.confirm_ban(player, name);
            }
        }
        let tribute = self
            .diplomacy_window
            .as_mut()
            .and_then(|window| window.take_tributes(&self.scene, &self.palette));
        self.send_trade_order(tribute);
        let requests = self
            .diplomacy_window
            .as_mut()
            .map(DiplomacyWindow::take_requests)
            .unwrap_or_default();
        for order in requests {
            self.send_trade_order(Some(order));
        }
        if let Some(trade_window) = &mut self.trade_window {
            trade_window.update(&trade_window::View {
                scene: &self.scene,
                perspective: self.perspective,
                player: self.uplink.as_ref().and_then(Uplink::seat),
                mass_barter: self.mass_barter,
            });
        }
        // The frame moves from the turn before the scene's to the scene's.
        if let Some(details) = &mut self.details
            && !self.renderer.selected().is_empty()
        {
            details.tick(f64::from(self.scene.turn) - 1.0 + f64::from(progress));
        }
        if let Some(research) = &mut self.research {
            research.tick(f64::from(self.scene.turn) - 1.0 + f64::from(progress));
        }
        if let Some(tooltips) = &self.tooltips {
            tooltips.frame(now);
        }
        timing::frame(page_now() - start, drew);
    }

    /// Takes the server's pushes and redraws the panel when they or a new
    /// turn changed what it shows.
    fn update_control_groups(&mut self, turn: bool) {
        let (Some(groups), Some(uplink)) = (&mut self.control_groups, &self.uplink) else {
            return;
        };
        for contents in uplink.take_groups() {
            groups.set(contents);
        }
        let changed = groups.take_dirty();
        let Some(panel) = &mut self.control_group_panel else {
            return;
        };
        if !changed && !turn {
            return;
        }
        let store = self.renderer.asset_store();
        let portrait = |icon: &str| store.as_ref()?.borrow().portrait_url(icon);
        panel.refresh(groups, &self.scene, &self.data_files, &portrait);
    }

    /// `performGroup`.
    fn perform_group(&mut self, action: control_groups::Action, group: usize) {
        use control_groups::Action;
        let Some(groups) = &mut self.control_groups else {
            return;
        };
        match action {
            Action::Select | Action::Snap => {
                let ids = groups.members(group).to_vec();
                // An empty group clears the selection, as vanilla's reset.
                self.renderer.select_group(&ids, false);
                if action == Action::Snap {
                    self.snap_to(&ids);
                }
            }
            Action::Add => {
                let ids = groups.members(group).to_vec();
                self.renderer.add_group(&ids);
            }
            Action::Save | Action::BreakUp => {
                let ids = if action == Action::Save {
                    self.renderer.selected().to_vec()
                } else {
                    Vec::new()
                };
                let disjoint = action == Action::Save && control_groups::disjoint();
                groups.save_local(group, &ids, disjoint);
                if let Some(uplink) = &self.uplink {
                    uplink.save_group(&specula_assets::command::GroupSave {
                        group: group as u8,
                        disjoint,
                        entities: ids,
                    });
                }
            }
        }
    }

    /// The camera to the group's lowest member, or its holder when it is
    /// garrisoned; one that is nowhere is left alone.
    fn snap_to(&mut self, ids: &[u32]) {
        let Some(&lowest) = ids.iter().min() else {
            return;
        };
        let holder = match self.scene.details.group(lowest, None, detail::HOLDER) {
            Some(detail::Group::Holder(holder)) if *holder != 0 => *holder,
            _ => lowest,
        };
        if let Some(dot) = self.scene.dots.get(&holder) {
            self.renderer.move_to(
                dot.x as f32 / POSITION_UNITS_PER_METRE,
                dot.z as f32 / POSITION_UNITS_PER_METRE,
            );
        }
    }

    /// `findIdleUnit(classes)` on a seat's page, with selection.add and
    /// selection.offscreen as `append` and `offscreen`.
    fn find_idle(&mut self, classes: &[&str], append: bool, offscreen: bool) {
        let Some(player) = self.uplink.as_ref().and_then(Uplink::seat) else {
            return;
        };
        let selected = self.renderer.selected().to_vec();
        let found =
            self.idle_finder
                .find(&self.scene, player, classes, &selected, append, offscreen);
        let Some(found) = found else {
            if let Some(sound) = &mut self.sound {
                sound
                    .audio
                    .play_group(idle::NO_IDLE_UNIT_SOUND, [0.0; 3], true, page_now());
            }
            return;
        };
        if append {
            for id in found.ids {
                self.renderer.select_entity(id, true);
            }
        } else {
            self.renderer.select_group(&found.ids, false);
        }
        if let Some([x, z]) = found.focus {
            self.renderer.move_to(x, z);
        }
    }

    /// Closes Match Settings unless the call is closing the dialog, as
    /// `closeOpenDialogs` closes other dialogs.
    fn toggle_trade(&mut self, open: Option<bool>) {
        if open != Some(false)
            && let Some(match_settings) = &mut self.match_settings
        {
            match_settings.close();
        }
        toggle_trade(
            &mut self.trade_window,
            &mut self.diplomacy_window,
            self.perspective,
            open,
        );
    }

    /// session.masstribute is the same Shift as session.massbarter, so its
    /// release is handled where that is tracked, which exists only on
    /// `Page::Observer`, as the diplomacy window does.
    fn release_mass_tribute(&mut self) {
        let Some(window) = &mut self.diplomacy_window else {
            return;
        };
        for command in window.mass_release(&self.scene, &self.palette) {
            if let Some(uplink) = &self.uplink {
                uplink.send(&command);
            }
        }
    }

    /// An order from the trade or diplomacy dialog, for the player of a seat's
    /// page.
    fn send_trade_order(&self, order: Option<Command>) {
        if let (Some(order), Some(uplink)) = (order, &self.uplink) {
            uplink.send(&order);
        }
    }

    /// `INPUT_FLARE`: the button's mode and a held K turn the next press, on
    /// the view or the minimap, into a flare (`gui/session/input.js`).
    fn flare_input(&mut self) {
        let Some(flares) = self.flares.as_mut() else {
            return;
        };
        let enabled = self.live && !self.match_over.ended;
        flares.set_enabled(enabled);
        let armed = flares.armed();
        self.renderer
            .set_preselecting(self.preselected.is_some() || armed);
        if let Some(minimap) = &mut self.minimap {
            minimap.set_flare_armed(armed);
            minimap.set_cursor(armed.then(|| flares.cursor()));
        }
        let mut sends = Vec::new();
        if armed {
            for target in self.renderer.take_order_targets() {
                if flares.held || target.left {
                    if let Some([x, z]) = target.point {
                        sends.push([x, z]);
                    }
                    if flares.toggled {
                        flares.toggled = false;
                    }
                } else {
                    flares.toggled = false;
                }
            }
        }
        let presses = self
            .minimap
            .as_ref()
            .map(Minimap::take_flare_presses)
            .unwrap_or_default();
        for (point, left) in presses {
            if flares.held || left {
                sends.push(point);
                if flares.toggled {
                    flares.toggled = false;
                }
            } else {
                flares.toggled = false;
            }
        }
        // On an observer page `give_orders` returns before it sets a cursor.
        if self.uplink.is_none() {
            let cursor = if armed {
                flares.cursor().to_string()
            } else {
                String::new()
            };
            if cursor != self.cursor {
                let _ = if cursor.is_empty() {
                    self.canvas.remove_attribute("data-cursor")
                } else {
                    self.canvas.set_attribute("data-cursor", &cursor)
                };
                self.cursor = cursor;
            }
        }
        for [x, z] in sends {
            self.send_flare(x, z);
        }
    }

    /// Sends a flare at x and z in metres, to be shown at once, as
    /// `triggerFlareAction` does.
    fn send_flare(&mut self, x: f32, z: f32) {
        let Some(flares) = self.flares.as_mut() else {
            return;
        };
        if !flares.take_send(page_now()) {
            return;
        }
        let observer = flares.observer;
        let sender = if observer {
            0
        } else {
            self.uplink.as_ref().and_then(Uplink::seat).unwrap_or(0) as u8
        };
        self.show_flare(sender, x, z);
        wasm_bindgen_futures::spawn_local(flare::send(observer, x, z));
    }

    /// `renderAndPlayFlare`: the 3D marker owned by the sender (gaia white
    /// for an observer), the minimap flare in the sender's colour, and the
    /// sound.
    fn show_flare(&mut self, sender: u8, x: f32, z: f32) {
        self.renderer.add_flare_marker(x, z, sender);
        let color = self
            .palette
            .get(sender as usize)
            .copied()
            .unwrap_or(OBSERVER_FLARE_COLOR);
        if let Some(document) = web_sys::window().and_then(|window| window.document())
            && let Some(flares) = &mut self.flares
        {
            flares.add(&document, x, z, color, page_now());
        }
        if let Some(sound) = &mut self.sound {
            sound.audio.play_ui(flare::SOUND, page_now());
        }
    }

    /// `handleFlare`: a flare from the stream, subject to the receive limit.
    fn accept_flare(&mut self, sender: u8, observer_name: Option<String>, x: f32, z: f32) {
        let allowed = {
            let Some(flares) = self.flares.as_mut() else {
                return;
            };
            if !self.live {
                return;
            }
            flares.take_received(page_now())
        };
        if !allowed {
            let name = self
                .scene
                .players
                .get(sender as usize)
                .filter(|_| sender != 0)
                .map_or("an observer", |player| player.name.as_str());
            web_sys::console::warn_1(
                &format!("Received too many flares. Dropping a flare request by '{name}'.").into(),
            );
            return;
        }
        self.show_flare(sender, x, z);
        let seat = self
            .uplink
            .as_ref()
            .and_then(Uplink::seat)
            .and_then(|seat| u8::try_from(seat).ok());
        let ctx = notice_context(&self.scene, &self.palette, self.notice_settings, seat);
        if let Some(notice) = notices::flare(sender, observer_name.as_deref(), x, z, &ctx)
            && let Some(chat_window) = &mut self.chat_window
        {
            chat_window.push_notice(page_now(), notice);
        }
    }

    /// A stored flare: the marker, the minimap flare and the sound only
    /// while it is played (`marker`), and its line in the overlay and the
    /// history as asked. It is not subject to the receive limit, which
    /// guards against a flood, not against a recording.
    #[allow(clippy::too_many_arguments)]
    fn replay_flare(
        &mut self,
        player: u8,
        name: Option<String>,
        x: f32,
        z: f32,
        marker: bool,
        overlay: bool,
        history: bool,
        ms: f64,
    ) {
        if marker {
            self.show_flare(player, x, z);
        }
        let seat = self
            .uplink
            .as_ref()
            .and_then(Uplink::seat)
            .and_then(|seat| u8::try_from(seat).ok());
        let ctx = notice_context(&self.scene, &self.palette, self.notice_settings, seat);
        if let Some(notice) = notices::flare(player, name.as_deref(), x, z, &ctx)
            && let Some(chat_window) = &mut self.chat_window
        {
            chat_window.push_notice_at(page_now(), notice, ms, overlay, history);
        }
    }

    /// Shows stored lines: `overlay` and `history` choose where their
    /// text goes, `effects` whether a flare is also marked on the map.
    fn deliver(&mut self, lines: Vec<timeline::Line>, overlay: bool, history: bool, effects: bool) {
        for line in lines {
            match line.kind {
                timeline::Kind::Chat(entry) => {
                    if let Some(chat_window) = &mut self.chat_window {
                        chat_window.push_entry(
                            page_now(),
                            entry,
                            &self.palette,
                            self.chat_timestamps,
                            overlay,
                            history,
                        );
                    }
                }
                timeline::Kind::Flare { player, name, x, z } => {
                    self.replay_flare(player, name, x, z, effects, overlay, history, line.ms);
                }
                timeline::Kind::Event(json) => {
                    if let Some(notice) = event_notice(self, &json)
                        && let Some(chat_window) = &mut self.chat_window
                    {
                        chat_window.push_notice_at(page_now(), notice, line.ms, overlay, history);
                    }
                }
            }
        }
    }

    /// After a turn or keyframe applied: shows the timeline's lines of the
    /// turns the page moved over. A seek rebuilds a stored match's history;
    /// a rewound running match only plays its overlay and flares, and keeps
    /// the live chat in its window.
    fn timeline_step(&mut self, keyframe: bool, turn_ms: f64) {
        if self.flares.is_none() {
            return;
        }
        let turn = self.scene.turn;
        let archived = self.match_over.archived;
        // `turn_ms` is the worker's playback signal; live deltas have none.
        let active = archived || turn_ms > 0.0 || (keyframe && !self.live);
        if !active {
            self.chat_timeline.borrow_mut().cursor = Some(turn);
            return;
        }
        if keyframe {
            let lines = {
                let mut timeline = self.chat_timeline.borrow_mut();
                timeline.cursor = Some(turn);
                archived.then(|| timeline.upto(turn).to_vec())
            };
            if let Some(lines) = lines {
                if let Some(chat_window) = &mut self.chat_window {
                    chat_window.clear_history();
                }
                self.deliver(lines, false, true, false);
            }
            return;
        }
        let lines = {
            let mut timeline = self.chat_timeline.borrow_mut();
            let lines = match timeline.cursor {
                Some(cursor) if turn > cursor => timeline.between(cursor, turn).to_vec(),
                _ => Vec::new(),
            };
            timeline.cursor = Some(turn);
            lines
        };
        self.deliver(lines, true, archived, true);
    }

    /// Once a frame: takes in what a fetch brought and asks again when it
    /// is time (a stored match once, a rewound running one now and then).
    fn timeline_frame(&mut self, now: f64) {
        if self.flares.is_none() {
            return;
        }
        let archived = self.match_over.archived;
        let (arrived, fetch) = {
            let mut timeline = self.chat_timeline.borrow_mut();
            let arrived = timeline.absorb();
            (arrived, timeline.next_fetch(archived, !self.live, now))
        };
        if arrived == Some(true) {
            let turn = self.scene.turn;
            let lines = {
                let mut timeline = self.chat_timeline.borrow_mut();
                timeline.cursor = Some(turn);
                timeline.upto(turn).to_vec()
            };
            if !lines.is_empty()
                && let Some(chat_window) = &mut self.chat_window
            {
                chat_window.set_replay();
            }
            if let Some(chat_window) = &mut self.chat_window {
                chat_window.clear_history();
            }
            self.deliver(lines, false, true, false);
        }
        if let Some(finished) = fetch {
            timeline::fetch(&self.chat_timeline, finished, now);
        }
    }

    /// On a seat's page: turns the right clicks into the seat's orders, and shows
    /// the match from the seat once it is known. Elsewhere the clicks are
    /// dropped.
    fn give_orders(&mut self) {
        let targets = self.renderer.take_order_targets();
        let Some(seat) = self.uplink.as_ref().and_then(Uplink::seat) else {
            return;
        };
        let players = self.scene.players.len();
        if self.seat_shown != Some(seat) && usize::try_from(seat).is_ok_and(|seat| seat < players) {
            self.seat_shown = Some(seat);
            let camera = self.uplink.as_ref().and_then(Uplink::starting_camera);
            self.renderer.start_at_seat(seat as usize, camera);
            self.perspective = Perspective::Player(seat as usize);
            self.perspective_select.set_value(&seat.to_string());
            self.update_palette();
            // The panels' buttons work for the seat's own from now on.
            self.details_dirty = true;
        }
        // The perspective stays on the seat until it has won, as the engine
        // then reveals the whole map to a winner; a defeated seat sees as
        // its team (D47), and its stream holds only that, so other
        // perspectives would show nothing true.
        let own_state = usize::try_from(seat)
            .ok()
            .and_then(|seat| self.scene.players.get(seat))
            .map(|player| player.state);
        let locked = own_state.is_some_and(|state| state != PlayerState::Won);
        if self.perspective_select.disabled() != locked {
            self.perspective_select.set_disabled(locked);
        }
        let summary_open = self
            .summary
            .as_ref()
            .is_some_and(|summary| summary.try_borrow().is_ok_and(|summary| summary.is_open()));
        let finished = own_state.filter(|state| *state != PlayerState::Active);
        if let Some(state) = finished
            && !self.finish_noticed
        {
            self.finish_noticed = true;
            let won = state == PlayerState::Won;
            // Without the summary window there is nothing to offer, so the
            // page keeps its old behavior.
            let offer = self.summary.is_some() && !self.match_over.ended;
            if offer && summary_open {
                // The summary already stands in for the offer; closing it
                // shows the offer.
                self.offer_return = Some(won);
            } else if offer && self.message_box.is_some() {
                if let Some(message_box) = &mut self.message_box {
                    message_box.offer_result(won);
                }
            } else if !won {
                game_menu::after_defeat();
            }
        }
        if self.finish_noticed
            && !self.watch_asked.get()
            && own_state == Some(PlayerState::Defeated)
            && !team_active(&self.scene.players, seat as usize)
            && !self.message_box.as_ref().is_some_and(MessageBox::is_offer)
            && !summary_open
        {
            self.watch_asked.set(true);
            let watch_asked = Rc::clone(&self.watch_asked);
            game_menu::after_defeat_with_retry(move || watch_asked.set(false));
        }
        if locked && self.perspective != Perspective::Player(seat as usize) {
            self.perspective = Perspective::Player(seat as usize);
            self.perspective_select.set_value(&seat.to_string());
            self.update_palette();
        }
        let formation = self
            .details
            .as_ref()
            .and_then(DetailsPanel::default_formation)
            .unwrap_or_default();
        let selected = self.renderer.selected();
        // The engine's "slight hack": no selection, no preselected action.
        if selected.is_empty() || self.placement.active() {
            self.preselected = None;
        }
        let mut sounds = Vec::new();
        let mut markers = Vec::new();
        for target in targets {
            let action = match (self.preselected, target.left) {
                (Some(preselect), true) => {
                    let action = orders::preselected(
                        &self.scene,
                        selected,
                        seat,
                        &target,
                        &formation,
                        preselect,
                    );
                    // The mode stays for more with session.queue (Shift).
                    if action.is_some() && !target.queued {
                        self.preselected = None;
                    }
                    action
                }
                // The right button only ends the mode.
                (Some(_), false) => {
                    self.preselected = None;
                    None
                }
                (None, true) => None,
                (None, false) => match orders::freehand(&self.scene, selected, seat, &target) {
                    Some((action, line_markers)) => {
                        markers.extend(line_markers.into_iter().map(|[x, z]| (x, z)));
                        Some(action)
                    }
                    None => orders::action(
                        &self.scene,
                        selected,
                        seat,
                        &target,
                        &formation,
                        &self.data_files,
                    ),
                },
            };
            if let Some(action) = action
                && let Some(order) = action.command
                && let Some(uplink) = &self.uplink
            {
                uplink.send(&order);
                if let Command::Walk { x, z, .. }
                | Command::Patrol { x, z, .. }
                | Command::AttackWalk { x, z, .. } = order
                {
                    markers.push((x, z));
                }
                sounds.extend(action.sound);
            }
        }
        self.renderer.set_preselecting(
            self.preselected.is_some() || self.flares.as_ref().is_some_and(flare::Flares::armed),
        );
        for (name, id) in sounds {
            self.renderer.queue_sound(id, name);
        }
        for (x, z) in markers {
            self.renderer.add_target_marker(x, z);
        }
        let selected = self.renderer.selected();
        let hotkeys = self.renderer.hotkeys();
        // As `updateCursorAndTooltip`: the preselected action's or the
        // right click's cursor, else the default arrow.
        let cursor = self
            .renderer
            .hovered()
            .and_then(|entity| {
                let target = orders::Target {
                    entity,
                    point: None,
                    queued: false,
                    hotkeys,
                    left: false,
                    line: Vec::new(),
                };
                match self.preselected {
                    Some(preselect) => orders::preselected(
                        &self.scene,
                        selected,
                        seat,
                        &target,
                        &formation,
                        preselect,
                    ),
                    None => orders::action(
                        &self.scene,
                        selected,
                        seat,
                        &target,
                        &formation,
                        &self.data_files,
                    ),
                }
            })
            .map(|action| (action.cursor, action.tooltip))
            .unwrap_or_default();
        let (cursor, tooltip) = cursor;
        let cursor = match &self.flares {
            Some(flares) if flares.armed() => flares.cursor().to_string(),
            _ => cursor,
        };
        if self.action_tooltip.as_deref() != Some(tooltip.as_str()) {
            let _ = self.canvas.set_attribute(tooltip::ATTRIBUTE, &tooltip);
            self.action_tooltip = Some(tooltip);
        }
        if cursor != self.cursor {
            let _ = if cursor.is_empty() {
                self.canvas.remove_attribute("data-cursor")
            } else {
                self.canvas.set_attribute("data-cursor", &cursor)
            };
            self.cursor = cursor;
        }
        if let Some(uplink) = &self.uplink {
            let was_placing = self.placement.active();
            self.placement
                .update(&mut *self.renderer, uplink, &self.scene, seat);
            // Placement removes the canvas tooltip when it ends; forget the
            // cached action tooltip so the next frame writes it again.
            if was_placing && !self.placement.active() {
                self.action_tooltip = None;
            }
        }
    }

    /// `focusAttack`: follows a unit the scene still has, else looks at
    /// where the attack was.
    fn focus_attack(&mut self, attack: chat_window::Attack) {
        // A unit that just died can linger in the scene, and the follow then
        // drops without moving the camera, so the cached position comes
        // first and the follow, if the unit is drawn, takes over from it.
        self.renderer.move_to(attack.x, attack.z);
        if attack.unit && self.scene.dots.contains_key(&attack.target) {
            self.renderer.follow(attack.target);
        }
    }

    /// Follows `pending_follow` once the scene has the unit.
    fn follow_pending(&mut self) {
        let Some((id, until)) = self.pending_follow else {
            return;
        };
        if self.scene.dots.contains_key(&id) {
            self.renderer.follow(id);
            self.pending_follow = None;
        } else if page_now() > until {
            self.pending_follow = None;
        }
    }

    /// Asks for the detail stream while something is selected.
    fn follow_selection(&mut self) {
        let selected = self.renderer.selected();
        // The player's idle units are counted and found from it. Not before
        // the worker's first scene: until its wasm is loaded it has no
        // handler, and the command would be lost.
        let wanted = !selected.is_empty() || (self.uplink.is_some() && self.scene.match_id != 0);
        if wanted != self.detail_wanted {
            self.detail_wanted = wanted;
            self.command(COMMAND_DETAIL, f64::from(u8::from(wanted)));
        }
        let Some(details) = &mut self.details else {
            return;
        };
        for request in details.take_requests() {
            match request {
                Request::Order(order) => {
                    if let Some(uplink) = &self.uplink {
                        uplink.send(&order);
                        self.predictions.record(&order, &self.scene, page_now());
                        self.details_dirty = true;
                    }
                }
                Request::Orders(orders) => {
                    if let Some(uplink) = &self.uplink {
                        for order in &orders {
                            uplink.send(order);
                            self.predictions.record(order, &self.scene, page_now());
                        }
                        self.details_dirty = true;
                    }
                }
                Request::Preselect(preselect) => {
                    if self.uplink.is_some() {
                        self.preselected = Some(preselect);
                    }
                }
                Request::Place(place) => {
                    if self.uplink.is_some() {
                        self.placement.start(place);
                    }
                }
                Request::ConfirmDelete(entities) => {
                    if let Some(message_box) = &mut self.message_box {
                        // `closeOpenDialogs`.
                        if let Some(diplomacy_window) = &mut self.diplomacy_window {
                            diplomacy_window.set_open(false);
                        }
                        if let Some(trade_window) = &mut self.trade_window {
                            trade_window.set_open(false, self.perspective);
                        }
                        message_box.confirm_delete(entities);
                    }
                }
                Request::ToggleTrade => toggle_trade(
                    &mut self.trade_window,
                    &mut self.diplomacy_window,
                    self.perspective,
                    None,
                ),
                request => apply_request(&mut *self.renderer, request, &self.scene),
            }
        }
        if details.take_redraw() {
            self.details_dirty = true;
        }
        let store = self.renderer.asset_store();
        let index = store
            .as_ref()
            .is_some_and(|store| store.borrow().index_name().is_some());
        // A tooltip's data that arrived is shown at once.
        if self.data_files.take_loaded() {
            self.details_dirty = true;
        }
        if self.predictions.reconcile(&self.scene, page_now()) {
            self.details_dirty = true;
        }
        let selected = self.renderer.selected();
        if !self.details_dirty && index == self.details_index && selected == self.details_selected {
            return;
        }
        self.details_dirty = false;
        self.details_index = index;
        self.details_selected = selected.to_vec();
        let portrait = |icon: &str| store.as_ref()?.borrow().portrait_url(icon);
        let technology_portrait =
            |technology: &str| store.as_ref()?.borrow().technology_portrait_url(technology);
        let template_portrait =
            |template: &str| store.as_ref()?.borrow().template_portrait_url(template);
        let view = panel::View {
            scene: &self.scene,
            selected,
            palette: &self.palette,
            perspective: self.perspective,
            portrait: &portrait,
            technology_portrait: &technology_portrait,
            template_portrait: &template_portrait,
            data: &self.data_files,
            detailed: self.detailed_tooltips,
            player: self.uplink.as_ref().and_then(Uplink::seat),
            mass_barter: self.mass_barter,
            predicted: &self.predictions,
        };
        details.update(&view);
        if let Some(research) = &mut self.research {
            research.update(&view);
        }
    }

    /// Fills the top panel when its sources changed, and runs its fades.
    fn update_top(&mut self, now: f64) {
        if let Some(research) = &self.research {
            for request in research.take_requests() {
                apply_request(&mut *self.renderer, request, &self.scene);
            }
        }
        let Some(top) = &mut self.top else {
            return;
        };
        for request in top.take_requests() {
            apply_request(&mut *self.renderer, request, &self.scene);
        }
        let store = self.renderer.asset_store();
        let index = store
            .as_ref()
            .is_some_and(|store| store.borrow().index_name().is_some());
        if self.top_dirty || index != self.top_index {
            self.top_dirty = false;
            self.top_index = index;
            let portrait = |icon: &str| store.as_ref()?.borrow().portrait_url(icon);
            top.update(
                &top::View {
                    scene: &self.scene,
                    palette: &self.palette,
                    perspective: self.perspective,
                    portrait: &portrait,
                },
                now,
            );
        }
        top.tick(now);
    }

    /// Covers the civs, the terrains and the entities on the map now.
    fn start_warmup(&mut self) {
        let (Some(store), Some(warmup)) = (self.renderer.asset_store(), &mut self.warmup) else {
            return;
        };
        let actors: BTreeSet<&str> = self
            .scene
            .dots
            .values()
            .filter_map(|dot| {
                let index = dot.actor.checked_sub(1)?;
                self.scene.strings.get(index as usize).map(String::as_str)
            })
            .collect();
        let actors: Vec<&str> = actors.into_iter().collect();
        warmup.start(&store.borrow(), &actors);
    }

    fn play_sounds(&mut self, now: f64, progress: f32) {
        // Taken even when nothing plays them, so they do not pile up.
        let entity_sounds = self.renderer.take_entity_sounds();
        let Some(sound) = &mut self.sound else {
            return;
        };
        if sound.audio.settings().on {
            for animation in self.renderer.take_animation_sounds(progress) {
                let Some(group) = self.scene.strings.get(animation.group as usize) else {
                    continue;
                };
                if let Some(owned) = hears(self.perspective, animation.owner, animation.visibility)
                {
                    sound
                        .audio
                        .play_group(group, animation.position, owned, now);
                }
            }
        }
        // `CCmpSoundManager::PlaySoundGroup` with no LOS test: selection
        // under a player perspective works as under Observer, and an order
        // goes to the player's own, which it always sees.
        for entity_sound in entity_sounds {
            let owned = matches!(self.perspective, Perspective::Player(shown) if usize::try_from(entity_sound.owner) == Ok(shown));
            sound
                .audio
                .play_group(&entity_sound.group, entity_sound.position, owned, now);
        }
        let (civ, kind) = music_for(&self.scene, self.perspective);
        sound.audio.set_music(civ, kind);
        sound.audio.frame(now, self.renderer.listener().as_ref());
    }

    /// The sounds of the delta just applied.
    fn play_turn_sounds(&mut self) {
        let Some(sound) = &mut self.sound else {
            return;
        };
        let now = page_now();
        for event in &self.scene.sounds {
            let Some(group) = self.scene.strings.get(event.group as usize) else {
                continue;
            };
            if let Some((position, owned)) = heard_event(self.perspective, event) {
                sound.audio.play_group(group, position, owned, now);
            }
        }
    }

    /// Whether the viewer's own seat has the game paused.
    fn own_pause(&self) -> bool {
        let Some(seat) = self.owner_seat else {
            return false;
        };
        if self.scene.ledger.is_empty() {
            return self.scene.paused_by.contains(&(seat as u32));
        }
        self.scene
            .ledger
            .iter()
            .any(|entry| entry.player == seat as u32 && entry.flags & stream::LEDGER_HOLDS != 0)
    }

    /// The viewer's own pause time left, in ms, as of the last ledger.
    fn own_pause_left(&self) -> Option<f64> {
        let seat = self.owner_seat? as u32;
        let entry = self
            .scene
            .ledger
            .iter()
            .find(|entry| entry.player == seat)?;
        Some(ledger_left(entry, page_now() - self.ledger_at).0)
    }

    /// Shows the pause veil and the Menu's button as the scene has them.
    fn sync_pause(&mut self) {
        let own = self.owner_seat;
        let elapsed = page_now() - self.ledger_at;
        if let Some(overlay) = &mut self.pause_overlay {
            overlay.update(
                &self.scene.paused_by,
                &self.scene.players,
                own,
                &self.scene.ledger,
                elapsed,
            );
        }
        self.update_menu();
        self.sync_control_notices();
    }

    /// The seats' control, once the page has heard of a seat.
    fn control(&self) -> Option<&Control> {
        let control = &self.scene.details.control;
        (!control.seats.is_empty()).then_some(control)
    }

    /// The visitor's own seat, as the control names it.
    fn own_seat(&self) -> Option<u8> {
        self.owner_seat.map(|seat| seat as u8)
    }

    /// Whether the visitor's seat is out of the game, by the feed or by the
    /// server's report.
    fn own_out(&self) -> bool {
        self.finish_noticed
            || self
                .owner_seat
                .and_then(|seat| self.scene.players.get(seat))
                .is_some_and(|player| player.state != PlayerState::Active)
    }

    /// Whether leaving the page now abandons a seat in a running match;
    /// once the seat is out, kicked or taken over, or the match has ended,
    /// there is nothing left to lose.
    pub(crate) fn warn_on_leave(&self) -> bool {
        self.page == Page::Observer
            && seated()
            && self.owner_seat.is_some()
            && !self.own_out()
            && !self.match_over.ended
            && !self.kicked_noticed
            && !self.stream_displaced
    }

    /// Whether the leave question should hold a pause: a game nobody is
    /// holding paused yet, with pause time left to pay for the hold.
    pub(crate) fn should_guard_pause(&self) -> bool {
        self.warn_on_leave()
            && self.scene.paused_by.is_empty()
            && !self.own_pause()
            && !pause_exhausted(self.own_pause_left())
    }

    /// The Menu as the pause, the feed and the control have it.
    fn update_menu(&self) {
        if let Some(menu) = &self.game_menu {
            menu.update(
                !seated() || self.finish_noticed,
                self.match_over.ended,
                self.own_pause(),
                self.own_pause_left(),
                self.control(),
                self.own_seat(),
            );
        }
    }

    /// The names of the seats that have left and are still in the game, as
    /// Claim victory names the seats it resigns.
    fn left_names(&self) -> String {
        let Some(control) = self.control() else {
            return String::new();
        };
        let separator = lang::translate_context("Separator for a list of players", ", ");
        let names: Vec<&str> = control
            .seats
            .iter()
            .filter(|seat| seat.kicked || seat.absent)
            .filter_map(|seat| self.scene.players.get(usize::from(seat.player)))
            .filter(|player| player.state == PlayerState::Active)
            .map(|player| player.name.as_str())
            .collect();
        names.join(&separator)
    }

    /// Another page took the seat over (D64): every seat socket of this one
    /// goes, so it neither commands nor watches, and the popup says so
    /// over whatever was open.
    fn sync_displaced(&mut self) {
        if self.displaced_noticed {
            return;
        }
        let uplink_displaced = self.uplink.as_ref().is_some_and(Uplink::displaced);
        if !uplink_displaced && !self.stream_displaced {
            return;
        }
        self.displaced_noticed = true;
        if let Some(uplink) = &self.uplink {
            uplink.shut();
        }
        self.worker.terminate();
        if let Some(diplomacy_window) = &mut self.diplomacy_window {
            diplomacy_window.set_open(false);
        }
        if let Some(trade_window) = &mut self.trade_window {
            trade_window.set_open(false, self.perspective);
        }
        if let Some(message_box) = &mut self.message_box {
            message_box.notify_displaced();
        }
    }

    /// The control's two popups: the seat was kicked, once; a claim is
    /// available, once per page. Each waits for no other box to be open,
    /// and the kick closes the dialogs.
    fn sync_control_notices(&mut self) {
        let Some(own) = self.own_seat() else {
            return;
        };
        let Some(control) = self.control() else {
            return;
        };
        let kicked = control
            .seats
            .iter()
            .any(|seat| seat.player == own && seat.kicked);
        let claim = control.claim;
        if kicked && !self.kicked_noticed {
            self.kicked_noticed = true;
            if let Some(diplomacy_window) = &mut self.diplomacy_window {
                diplomacy_window.set_open(false);
            }
            if let Some(trade_window) = &mut self.trade_window {
                trade_window.set_open(false, self.perspective);
            }
            if let Some(message_box) = &mut self.message_box {
                message_box.notify_kicked();
            }
        } else if claim
            && !self.claim_offered
            && self
                .message_box
                .as_ref()
                .is_none_or(|message_box| !message_box.is_open())
        {
            self.claim_offered = true;
            let names = self.left_names();
            if let Some(message_box) = &mut self.message_box {
                message_box.offer_claim(&names);
            }
        }
    }

    /// A message replaced the player table.
    fn players_changed(&mut self) {
        let players = &self.scene.players;
        if !players
            .iter()
            .skip(1)
            .map(|player| &player.name)
            .eq(self.player_names.iter())
        {
            self.player_names = players
                .iter()
                .skip(1)
                .map(|player| player.name.clone())
                .collect();
            // Keeps the "Observer" entry from the page.
            self.perspective_select.set_length(1);
            for (index, name) in self.player_names.iter().enumerate() {
                let id = (index + 1).to_string();
                if let Ok(option) = HtmlOptionElement::new_with_text_and_value(name, &id) {
                    let _ = self
                        .perspective_select
                        .add_with_html_option_element(&option);
                }
            }
            // Other names are another match, where the old choice means
            // nothing.
            self.perspective = Perspective::Observer;
            self.perspective_select.set_value("0");
            self.seat_shown = None;
        }
        if let Some(warmup) = &mut self.warmup {
            warmup.set_civs(
                players
                    .iter()
                    .skip(1)
                    .map(|player| player.civ.clone())
                    .collect(),
            );
        }
        self.update_palette();
    }

    fn show_controls(&self) {
        let pressed = if self.diplomacy_colors {
            "true"
        } else {
            "false"
        };
        let _ = self.diplomacy_button.set_attribute("aria-pressed", pressed);
    }

    fn command(&self, command: u8, value: f64) {
        let mut bytes = vec![command];
        bytes.extend_from_slice(&value.to_le_bytes());
        let _ = self
            .worker
            .post_message(&js_sys::Uint8Array::from(&bytes[..]));
    }

    fn show_clock(&mut self) {
        let turn = self.scene.turn;
        if self.clock_turn != Some(turn) {
            self.clock_turn = Some(turn);
            self.clock.set_text_content(Some(&format_clock(turn)));
        }
        self.show_live_delay();
    }

    /// The engine's `NetworkDelayOverlay`, here for the server's delay.
    /// Retranslated on every call, since a formatted text is not one i18n.js
    /// can redo on a language change.
    fn show_live_delay(&mut self) {
        let Some(live_delay) = &self.live_delay else {
            return;
        };
        let text = if self.scene.delay_ms == 0 || self.match_over.ended || self.match_over.archived
        {
            String::new()
        } else {
            let seconds = f64::from(self.scene.delay_ms) / 1000.0;
            let delay = format!("{seconds:.*}", if seconds < 5.0 { 1 } else { 0 });
            let template = if self.admin_live {
                "LIVE. Others see it %(delay)ss later"
            } else {
                "Delay to live stream: %(delay)ss"
            };
            lang::format(&lang::translate(template), &[("delay", &delay)])
        };
        if text != self.live_delay_text {
            live_delay.set_hidden(text.is_empty());
            live_delay.set_text_content(Some(&text));
            self.live_delay_text = text;
        }
    }

    fn show_status(&mut self, first: u32, newest: u32, playhead: u32, flags: u8, speed: f32) {
        self.live = flags & STATUS_LIVE != 0;
        self.paused = flags & STATUS_PAUSED != 0;
        self.playhead = playhead;
        if let Some(copy_link) = &self.copy_link {
            copy_link.set_disabled(false);
        }
        // A stored match has no live edge to go to.
        self.live_button
            .set_hidden(seated() || flags & STATUS_ARCHIVE != 0);
        self.play_button.set_disabled(false);
        lang::set_text(
            &self.play_button,
            if self.paused { "Play" } else { "Pause" },
        );
        // For the phone layout's icon, which CSS cannot take from the text.
        let paused = if self.paused { "true" } else { "false" };
        let _ = self.play_button.set_attribute("data-paused", paused);
        self.live_button.set_disabled(false);
        let pressed = if self.live { "true" } else { "false" };
        let _ = self.live_button.set_attribute("aria-pressed", pressed);
        self.timeline.set_disabled(false);
        if !self.dragging {
            self.timeline.set_min(&first.to_string());
            self.timeline.set_max(&newest.to_string());
            self.timeline.set_value(&playhead.to_string());
        }
        let match_speed = self.scene.game_speed;
        if match_speed != self.speeds_for {
            self.speeds_for = match_speed;
            self.speed_select.set_length(0);
            let mut speeds = SPEEDS.to_vec();
            if !speeds.contains(&match_speed) {
                speeds.push(match_speed);
                speeds.sort_by(f32::total_cmp);
            }
            for speed in speeds {
                let label = format!("{speed}x");
                if let Ok(option) =
                    HtmlOptionElement::new_with_text_and_value(&label, &speed.to_string())
                {
                    let _ = self.speed_select.add_with_html_option_element(&option);
                }
            }
        }
        self.speed_select.set_value(&speed.to_string());
        // Live plays at the match's own pace.
        self.speed_select.set_disabled(self.live);
        // A capture covers 30 s; while the window is open, ask only once
        // the playhead leaves what it can stand for.
        let at_end = playhead >= newest && (self.match_over.ended || self.match_over.archived);
        if let (Some(summary), Some(source)) = (self.summary.clone(), summary_source(self)) {
            summary::follow(&summary, source, playhead, at_end);
        }
    }

    fn update_palette(&mut self) {
        self.palette =
            diplomacy::palette(&self.scene.players, self.diplomacy_colors, self.perspective);
        self.renderer
            .set_all_status_bars(self.all_status_bars.then_some(self.perspective));
        self.renderer
            .set_perspective(self.perspective, self.uplink.is_some());
        if let Some(minimap) = &mut self.minimap {
            minimap.set_perspective(self.perspective);
        }
        self.scene_changed = true;
    }
}

fn set_panic_hook() {
    // Without this a panic shows up only as "unreachable" in the console.
    std::panic::set_hook(Box::new(|info| {
        web_sys::console::error_1(&info.to_string().into());
    }));
}

/// Entry point of map.html; the stream worker's is `worker::worker_main`.
/// `glue_url`, `wasm_url` and `icons_url` as for `observer_main`.
#[wasm_bindgen]
pub fn page_main(glue_url: String, wasm_url: String, icons_url: Option<String>) {
    set_panic_hook();
    lang::start_page();
    let icons_url = icons_url.unwrap_or_else(|| "/icons.bin".to_string());
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = run(Page::Map, glue_url, wasm_url, icons_url, None).await {
            usage::fail(&error);
            web_sys::console::error_1(&error.into());
        }
    });
}

/// Entry point of index.html: the same stream and controls as the
/// page's, drawn in 3D. `glue_url` and `wasm_url` are the URLs the page loaded
/// this module from; the stream worker loads the same ones, so a cached
/// older worker can never pair an old glue with this wasm.
/// `selection_url` and `icons_url` name the selection and minimap icon
/// atlases by their versions; a page from before them passes none.
#[wasm_bindgen]
pub fn observer_main(
    glue_url: String,
    wasm_url: String,
    selection_url: Option<String>,
    icons_url: Option<String>,
) {
    set_panic_hook();
    let selection_url = selection_url.unwrap_or_else(|| "/selection.bin".to_string());
    let icons_url = icons_url.unwrap_or_else(|| "/icons.bin".to_string());
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = run(
            Page::Observer,
            glue_url,
            wasm_url,
            icons_url,
            Some(selection_url),
        )
        .await
        {
            usage::fail(&error);
            if let Some(mut boot) = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| Boot::new(&document))
            {
                boot.fail(&error);
            }
            web_sys::console::error_1(&error.into());
        }
    });
}

/// Entry point of lobby.html, the server's front page: the language, for the
/// page's own script to translate with, and its list.
#[wasm_bindgen]
pub fn lobby_main() {
    set_panic_hook();
    let select = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("language"))
        .and_then(|element| element.dyn_into::<HtmlSelectElement>().ok());
    match select {
        Some(select) => wasm_bindgen_futures::spawn_local(lang::wire_selector(select, || {})),
        None => lang::start_page(),
    }
}

/// A civ's name in the language, for the lobby's player lists.
#[wasm_bindgen]
pub fn lobby_civ_name(code: &str) -> String {
    crate::lang::civ_name(code)
}

/// A setup's description, as the setup page and the Match Settings
/// dialog show it, into `element`: for a challenge's page, which has its
/// attributes, the observers' `{mode, delay}` and `/catalog.json`.
#[wasm_bindgen]
pub fn describe_setup(
    element: &web_sys::HtmlElement,
    attributes: &JsValue,
    observers: &JsValue,
    catalog: &JsValue,
) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let lines = setup::game_description(attributes, observers, catalog);
    setup::render_description(&document, element, &lines);
}

/// Entry point of setup.html, a match's setup (D13): the host edits the
/// settings and the visitors watch, over the setup socket.
#[wasm_bindgen]
pub fn setup_main() {
    set_panic_hook();
    wasm_bindgen_futures::spawn_local(async {
        if let Err(error) = setup::run().await {
            web_sys::console::error_1(&error.into());
        }
    });
}

/// Entry point of unit.html.
#[wasm_bindgen]
pub fn unit_main() {
    set_panic_hook();
    wasm_bindgen_futures::spawn_local(async {
        if let Err(error) = unit::run().await {
            web_sys::console::error_1(&error.into());
        }
    });
}

/// `icons_url` is the minimap icon atlas, `selection_url` the selection
/// atlas to draw selections with, if any.
async fn run(
    page: Page,
    glue_url: String,
    wasm_url: String,
    icons_url: String,
    selection_url: Option<String>,
) -> Result<(), String> {
    let window = web_sys::window().ok_or("no window")?;
    usage::start();
    let canvas: HtmlCanvasElement = window
        .document()
        .and_then(|document| document.get_element_by_id("view"))
        .and_then(|element| element.dyn_into().ok())
        .ok_or("no <canvas id=\"view\">")?;
    // The real limit is known only once there is a device; start within the
    // WebGL2 minimum and let the first frame resize.
    let (width, height, ratio) = canvas_size(&canvas, WEBGL2_MIN_TEXTURE_SIDE);
    canvas.set_width(width);
    canvas.set_height(height);
    // Before the renderer, whose start can take seconds.
    let boot = match page {
        Page::Map => None,
        Page::Observer => window.document().and_then(|document| Boot::new(&document)),
    };
    let renderer: Box<dyn View> = match page {
        Page::Map => Box::new(Renderer::new(canvas.clone(), ratio).await?),
        Page::Observer => Box::new(Field::new(canvas.clone()).await?),
    };
    let document = window.document().ok_or("no document")?;
    let minimap = match page {
        Page::Map => None,
        Page::Observer => Some(Minimap::new(element(&document, "minimap")?).await?),
    };
    let loading = match page {
        Page::Map => None,
        Page::Observer => Some(LoadingBar {
            bar: element(&document, "loading")?,
            text: element(&document, "loading-text")?,
            delay_ms: if stored::usable() {
                0.0
            } else {
                UNCACHED_LOADING_DELAY_MS
            },
            busy_since: None,
            idle_since: None,
            base: 0,
            shown: String::new(),
        }),
    };
    let diplomacy_button = element(&document, "diplomacy")?;
    let perspective_select = element(&document, "perspective")?;
    let sound = match (page, renderer.asset_store()) {
        (Page::Observer, Some(store)) => Some(SoundControls {
            audio: Audio::new(store, load_sound_settings()),
            button: element(&document, "sound")?,
            volumes: element(&document, "volumes")?,
            master: element(&document, "volume-master")?,
            effects: element(&document, "volume-effects")?,
            music: element(&document, "volume-music")?,
        }),
        _ => None,
    };
    let details = match page {
        Page::Map => None,
        // An older page has no panel; the match still shows.
        Page::Observer => DetailsPanel::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("details: {error}").into()))
            .ok(),
    };
    let top = match page {
        Page::Map => None,
        // An older page has no top panel; the match still shows.
        Page::Observer => TopPanel::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("top panel: {error}").into()))
            .ok(),
    };
    let research = match page {
        Page::Map => None,
        // An older page has no research overlay; the match still shows.
        Page::Observer => ResearchProgress::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("research: {error}").into()))
            .ok(),
    };
    let diplomacy_window = match page {
        Page::Map => None,
        // An older page has no diplomacy window; the match still shows.
        Page::Observer => DiplomacyWindow::new(&document)
            .inspect_err(|error| {
                web_sys::console::error_1(&format!("diplomacy window: {error}").into())
            })
            .ok(),
    };
    let chat_window = match page {
        // A broadcast of the engine's own match has no chat route either.
        Page::Map => None,
        Page::Observer if match_base().is_empty() => None,
        // An older page has no chat window; the match still shows.
        Page::Observer => ChatWindow::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("chat window: {error}").into()))
            .ok(),
    };
    let summary = match page {
        Page::Map => None,
        // An older page has no summary window; the match still shows.
        Page::Observer => SummaryWindow::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("summary: {error}").into()))
            .ok(),
    };
    let trade_window = match page {
        Page::Map => None,
        // A trade dialog that fails to build is left out; the match still
        // shows.
        Page::Observer => TradeWindow::new(&document)
            .inspect_err(|error| {
                web_sys::console::error_1(&format!("trade window: {error}").into())
            })
            .ok(),
    };
    let match_settings = match page {
        Page::Map => None,
        // An older page has no Match Settings dialog; the match still shows.
        Page::Observer => MatchSettings::new(&document)
            .inspect_err(|error| {
                web_sys::console::error_1(&format!("match settings: {error}").into())
            })
            .ok(),
    };
    let tooltips = match page {
        Page::Map => None,
        // An older page has no tooltip box; the panels still show.
        Page::Observer => tooltip::Tooltips::new(&document).ok(),
    };
    let warmup = match page {
        Page::Map => None,
        Page::Observer => Some(Warmup::new(element(&document, "warmup")?)),
    };
    let search = window.location().search().unwrap_or_default();
    // `/g/<uuid>` is the 3D page of a match; for the visitor who holds its
    // seat it is the player's page, the live stream and orders, unless
    // `?watch` asks for the observers' view (D24).
    // Asked under `?watch` too, for the time limit every viewer is warned
    // of (D20).
    let asked = page == Page::Observer && !match_base().is_empty();
    let watch = query_param(&search, "watch").is_some();
    let mut status = if asked {
        game_menu::status()
            .await
            .inspect_err(|error| web_sys::console::error_1(&error.into()))
            .ok()
    } else {
        None
    };
    let time_limit = TimeLimit::new(&document, status.as_ref(), page_now());
    if status.as_ref().is_some_and(|status| status.ai_only)
        && let Ok(note) = element::<HtmlElement>(&document, "ai-only-note")
    {
        note.set_hidden(false);
    }
    // The host of an all-AI game holds no seat, so has no game menu; the
    // note carries their End game instead. `rematch` is the visitor being
    // the host.
    let ai_host = status
        .as_ref()
        .is_some_and(|status| status.ai_only && status.rematch);
    let ai_end = if ai_host {
        element::<HtmlElement>(&document, "ai-only-end").ok()
    } else {
        None
    };
    if let Some(button) = &ai_end {
        button.set_hidden(false);
    }
    let admin_live = status.as_ref().is_some_and(|status| status.admin_live);
    if watch {
        status = None;
    }
    let owner = status.as_ref().is_some_and(|status| status.seat != 0);
    // A player who resigned or was beaten keeps their team's vision on the
    // seat's stream (D47), and watches as the observers do, with their
    // delay, once no ally is left.
    let seated = owner && !status.as_ref().is_some_and(|status| status.watch);
    // On their own seat the admin plays like anyone; only the observers'
    // view is theirs undelayed.
    let admin_live = admin_live && !owner;
    let commanding = seated && !status.as_ref().is_some_and(|status| status.defeated);
    SEATED.store(seated, Ordering::Relaxed);
    // Always there, even empty, so the tooltips follow the view from the
    // first move and show an action's text as soon as it has one.
    if commanding && page == Page::Observer {
        let _ = canvas.set_attribute(tooltip::ATTRIBUTE, "");
        let _ = canvas.set_attribute(tooltip::STYLE_ATTRIBUTE, tooltip::INFORMATION);
    }
    // An older page has no message box; Delete then does nothing without
    // Shift.
    // Also on a hosted match's observer page, for Play this setup's question.
    let message_box = if owner
        || ai_end.is_some()
        || (page == Page::Observer && !match_base().is_empty())
    {
        MessageBox::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("message box: {error}").into()))
            .ok()
    } else {
        None
    };
    // An older page has no menu; the game then ends only by itself.
    let game_menu = if owner {
        GameMenu::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("game menu: {error}").into()))
            .ok()
    } else {
        None
    };
    // An older page has no overlay; the game then pauses without a sign.
    let pause_overlay = if page == Page::Observer {
        PauseOverlay::new(&document)
            .inspect_err(|error| {
                web_sys::console::error_1(&format!("pause overlay: {error}").into())
            })
            .ok()
    } else {
        None
    };
    // An older page has no button; the hotkeys still work.
    let idle_worker = if commanding {
        IdleWorker::new(&document)
            .inspect_err(|error| web_sys::console::error_1(&format!("idle worker: {error}").into()))
            .ok()
    } else {
        None
    };
    // An older page has no panel; the keys still work.
    let control_groups = commanding.then(control_groups::ControlGroups::new);
    let control_group_panel = if commanding {
        control_groups::Panel::new(&document)
            .inspect_err(|error| {
                web_sys::console::error_1(&format!("control groups: {error}").into())
            })
            .ok()
    } else {
        None
    };
    // An older page has no flare button; flares are then not sent.
    let flares = if page == Page::Observer && !match_base().is_empty() {
        flare::Flares::new(&document, !seated)
            .inspect_err(|error| web_sys::console::error_1(&format!("flare: {error}").into()))
            .ok()
    } else {
        None
    };
    let live_delay = match page {
        Page::Map => None,
        // The player's stream has no delay, whatever the observers' is.
        Page::Observer if seated => None,
        // A cached older page has no label; the match still shows.
        Page::Observer => element(&document, "live-delay").ok(),
    };
    let stream_start = match page {
        Page::Map => None,
        // A cached older page has no countdown; the match still shows.
        Page::Observer => element(&document, "stream-start").ok(),
    };
    let options = WorkerOptions::new();
    options.set_type(WorkerType::Module);
    let mut worker_url = format!(
        "/worker.js?glue={}&wasm={}&base={}",
        js_sys::encode_uri_component(&glue_url),
        js_sys::encode_uri_component(&wasm_url),
        js_sys::encode_uri_component(&match_base())
    );
    if seated {
        worker_url.push_str("&play=1&tab=");
        worker_url.push_str(&tab_id());
    }
    // A shared link names a match and a moment in it; the worker opens it.
    if let Some(value) = query_param(&search, "t") {
        worker_url.push_str(&format!("&t={}", js_sys::encode_uri_component(&value)));
    }
    // The page's script compiled the wasm; handed over, it is neither
    // fetched nor compiled again.
    let module = js_sys::Reflect::get(&window, &"speculaWasmModule".into())
        .ok()
        .filter(|module| module.is_instance_of::<js_sys::WebAssembly::Module>());
    if module.is_some() {
        worker_url.push_str("&module=1");
    }
    let worker = Worker::new_with_options(&worker_url, &options)
        .map_err(|_| "cannot start the stream worker")?;
    if let Some(module) = module {
        let _ = worker.post_message(&module);
    }

    let app = Rc::new(RefCell::new(App {
        page,
        canvas,
        renderer,
        minimap,
        loading,
        boot,
        interface_pending: 1 + u8::from(selection_url.is_some()),
        nothing_to_load: false,
        start_hold: Rc::default(),
        worker_loading: 0,
        scene: Scene::for_page(),
        progress: 1.0,
        turn_start: 0.0,
        turn_interval: TURN_MS,
        measure_turns: true,
        turn_arrived: false,
        scene_changed: false,
        renames: Vec::new(),
        dirty: true,
        terrain_id: 0,
        terrain_image: None,
        terrain_revealed: false,
        terrain_rebuilt_at: 0.0,
        diplomacy_colors: false,
        perspective: Perspective::Observer,
        all_status_bars: false,
        palette: Vec::new(),
        diplomacy_button,
        perspective_select,
        player_names: Vec::new(),
        worker,
        clock: element(&document, "clock")?,
        clock_turn: None,
        live_delay,
        live_delay_text: String::new(),
        admin_live,
        play_button: element(&document, "play")?,
        speed_select: element(&document, "speed")?,
        speeds_for: 0.0,
        timeline: element(&document, "timeline")?,
        dragging: false,
        live_button: element(&document, "live")?,
        live: true,
        paused: false,
        ledger_at: 0.0,
        playhead: 0,
        copy_link: match page {
            Page::Map => None,
            Page::Observer => element(&document, "copy-link").ok(),
        },
        copy_link_timer: None,
        link_uuid: None,
        link_fetch: 0,
        stream_bytes: StreamBytes::default(),
        sim_micros: None,
        match_over: MatchOver {
            button: element(&document, "current")?,
            popup: element(&document, "match-over")?,
            text: element(&document, "match-over-text")?,
            popup_button: element(&document, "match-over-current")?,
            close_button: element(&document, "match-over-close")?,
            ended: false,
            next_ready: false,
            archived: false,
            switch_at: 0.0,
            closed: false,
            shown: String::new(),
            poll_at: 0.0,
            polling: Rc::new(Cell::new(false)),
            error: Rc::new(RefCell::new(None)),
            admin_ended: Rc::new(Cell::new(false)),
            reason_asked: false,
            owner: if owner {
                owner_buttons(&document, status.as_ref())
            } else {
                None
            },
            replay: element(&document, "match-over-replay")
                .ok()
                .filter(|_| !match_base().is_empty())
                .map(|button| ReplayLink {
                    button,
                    ready: Rc::new(Cell::new(false)),
                    asking: Rc::new(Cell::new(false)),
                    ask_at: 0.0,
                    noted: false,
                }),
        },
        stream_start: StreamStart {
            element: stream_start,
            at: None,
            shown: String::new(),
        },
        time_limit,
        time_notifications: TimeNotifications {
            element: element(&document, "notification-text").ok(),
            parsed: Vec::new(),
            shown: String::new(),
            wave_countdown: element(&document, "wave-countdown").ok(),
            wave_shown: String::new(),
            key: None,
        },
        last_attack: None,
        sound,
        warmup,
        detail_wanted: false,
        details,
        details_dirty: true,
        details_selected: Vec::new(),
        details_index: false,
        top,
        research,
        diplomacy_window,
        chat_window,
        chat_timestamps: chat::setting(chat::TIMESTAMP_KEY, true),
        chat_nick: chat::setting(chat::NICK_KEY, true),
        chat_hide_observers: chat::setting(chat::HIDE_OBSERVERS_KEY, false),
        chat_notify_attack: chat::setting(chat::NOTIFY_ATTACK_KEY, true),
        notice_settings: stored_notice_settings(),
        trade_window,
        match_settings,
        mass_barter: false,
        message_box,
        game_menu,
        pause_overlay,
        finish_noticed: status.as_ref().is_some_and(|status| status.defeated),
        pending_follow: None,
        claim_offered: false,
        kicked_noticed: false,
        stream_displaced: false,
        displaced_noticed: false,
        watch_asked: Rc::new(Cell::new(false)),
        summary,
        owner_seat: status
            .as_ref()
            .map(|status| status.seat)
            .filter(|seat| owner && *seat != 0),
        offer_return: None,
        predictions: Predictions::default(),
        top_dirty: true,
        top_index: false,
        ranges: None,
        tooltips,
        data_files: tips::DataFiles::default(),
        detailed_tooltips: false,
        uplink: seated.then(Uplink::open),
        idle_worker,
        idle_finder: idle::Finder::default(),
        control_groups,
        control_group_panel,
        flares,
        chat_timeline: Rc::new(RefCell::new(timeline::Timeline::new())),
        seat_shown: None,
        cursor: String::new(),
        action_tooltip: None,
        placement: Placement::default(),
        preselected: None,
    }));
    if page == Page::Observer {
        leave_guard::start(Rc::downgrade(&app));
    }
    wire_controls(&app);
    wire_details(&app);
    wire_top(&app);
    wire_research(&app);
    wire_diplomacy_window(&app, &window);
    wire_trade_window(&app, &window);
    wire_match_settings(&app, &window);
    wire_chat_window(&app, &window);
    wire_message_box(&app, &window);
    wire_game_menu(&app);
    if let Some(button) = &ai_end {
        let target = Rc::clone(&app);
        on_click(button, move || {
            if let Ok(mut app) = target.try_borrow_mut()
                && let Some(message_box) = &mut app.message_box
                && !message_box.is_open()
            {
                message_box.confirm_end_game();
            }
        });
    }
    wire_pause(&app, &window);
    wire_flare(&app, &window);
    wire_summary(&app, &window);
    wire_command_hotkeys(&app, &window);
    wire_idle(&app, &window);
    wire_control_groups(&app, &window, &document);
    wire_last_attack(&app, &window);
    if page == Page::Observer {
        let shadows: HtmlSelectElement = element(&document, "shadows")?;
        wire_shadows(&app, shadows.clone());
        wire_shadow_cutoff(
            &app,
            element(&document, "shadowscutoff")?,
            element(&document, "shadowscutoff-value")?,
            &shadows,
        );
        if let (Ok(slider), Ok(readout)) = (
            element::<HtmlInputElement>(&document, "flarelifetime"),
            element::<HtmlElement>(&document, "flarelifetime-value"),
        ) {
            wire_flare_lifetime(&app, slider, readout);
        }
        wire_language(&app, element(&document, "language")?);
        wire_textures(&app, element(&document, "textures")?);
        wire_maps(&app, element(&document, "maps")?);
        wire_triplanar(&app, element(&document, "triplanar")?);
        wire_wind(&app, element(&document, "wind")?);
        let postproc: HtmlSelectElement = element(&document, "postproc")?;
        let bloom: HtmlSelectElement = element(&document, "bloom")?;
        let dof: HtmlSelectElement = element(&document, "dof")?;
        let antialiasing: HtmlSelectElement = element(&document, "antialiasing")?;
        let sharpening: HtmlSelectElement = element(&document, "sharpening")?;
        let render_scale: HtmlSelectElement = element(&document, "renderscale")?;
        wire_switch(
            &app,
            postproc.clone(),
            POSTPROC_SETTINGS_KEY,
            |view, on| view.set_postproc(on),
            vec![
                bloom.clone(),
                dof.clone(),
                antialiasing.clone(),
                sharpening.clone(),
                render_scale.clone(),
            ],
        );
        wire_render_scale(
            &app,
            render_scale,
            element(&document, "upscale")?,
            postproc.clone(),
        );
        wire_switch(
            &app,
            antialiasing,
            ANTIALIASING_SETTINGS_KEY,
            |view, on| view.set_antialiasing(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            sharpening.clone(),
            SHARPENING_SETTINGS_KEY,
            |view, on| view.set_sharpening(on),
            Vec::new(),
        );
        wire_sharpness(
            &app,
            element(&document, "sharpness")?,
            element(&document, "sharpness-value")?,
            vec![postproc, sharpening],
        );
        wire_switch(
            &app,
            bloom,
            BLOOM_SETTINGS_KEY,
            |view, on| view.set_bloom(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            dof,
            DOF_SETTINGS_KEY,
            |view, on| view.set_dof(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            element(&document, "fog")?,
            FOG_SETTINGS_KEY,
            |view, on| view.set_fog(on),
            Vec::new(),
        );
        let water: HtmlSelectElement = element(&document, "water")?;
        let fancy: HtmlSelectElement = element(&document, "waterfancyeffects")?;
        let reflection: HtmlSelectElement = element(&document, "waterreflection")?;
        let refraction: HtmlSelectElement = element(&document, "waterrefraction")?;
        let real_depth: HtmlSelectElement = element(&document, "waterrealdepth")?;
        wire_switch(
            &app,
            water.clone(),
            WATER_SETTINGS_KEY,
            |view, on| view.set_water_effects(on),
            vec![fancy.clone(), reflection.clone(), refraction.clone()],
        );
        wire_switch(
            &app,
            fancy,
            FANCY_WATER_SETTINGS_KEY,
            |view, on| view.set_fancy_water(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            reflection,
            REFLECTION_SETTINGS_KEY,
            |view, on| view.set_water_reflection(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            refraction.clone(),
            REFRACTION_SETTINGS_KEY,
            |view, on| view.set_water_refraction(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            real_depth.clone(),
            REAL_DEPTH_SETTINGS_KEY,
            |view, on| view.set_water_real_depth(on),
            Vec::new(),
        );
        wire_depends_on_all(&real_depth, vec![water, refraction]);
        wire_switch(
            &app,
            element(&document, "sky")?,
            SKY_SETTINGS_KEY,
            |view, on| view.set_sky(on),
            Vec::new(),
        );
        wire_switch_default(
            &app,
            element(&document, "worldsupport")?,
            WORLD_SUPPORT_SETTINGS_KEY,
            |view, on| view.set_world_support(on),
            Vec::new(),
            true,
        );
        wire_switch(
            &app,
            element(&document, "particles")?,
            PARTICLES_SETTINGS_KEY,
            |view, on| view.set_particles(on),
            Vec::new(),
        );
        wire_switch(
            &app,
            element(&document, "silhouettes")?,
            SILHOUETTES_SETTINGS_KEY,
            |view, on| view.set_silhouettes(on),
            Vec::new(),
        );
        wire_projectiles(&app, element(&document, "projectiles")?);
        wire_detailed_tooltips(&app, element(&document, "detailed-tooltips")?);
        wire_status_bars(&app, element(&document, "status-bars")?);
        wire_ranges(
            &app,
            [
                element(&document, "ranges-attack")?,
                element(&document, "ranges-aura")?,
                element(&document, "ranges-heal")?,
            ],
        );
    }
    wire_sound(&app, &window);
    wire_warmup(&app);
    if page == Page::Observer
        && let Ok(lobby) = element::<HtmlElement>(&document, "lobby-open")
    {
        on_click(&lobby, || {
            if let Some(window) = web_sys::window() {
                let _ = window.location().set_href("/");
            }
        });
    }
    if page == Page::Observer {
        wire_storage_notice(&app, &document)?;
    }
    wire_playback(&app);
    if seated {
        // A seat always watches its own game live; "#current" stays, it
        // carries the owner's controls.
        // The page's CSS drops the panels to the screen's edge with the bar
        // gone.
        if let Some(root) = document.document_element() {
            let _ = root.set_attribute("data-seated", "");
        }
        let app = app.borrow();
        app.play_button.set_hidden(true);
        app.speed_select.set_hidden(true);
        app.timeline.set_hidden(true);
        app.live_button.set_hidden(true);
        if let Some(copy_link) = &app.copy_link {
            copy_link.set_hidden(true);
        }
    }
    let bench = match page {
        Page::Map => None,
        Page::Observer => {
            let bench = Rc::new(RefCell::new(Bench::new(&document)?));
            bench::wire(&bench, &app);
            Some(bench)
        }
    };
    connect(&app);
    wasm_bindgen_futures::spawn_local(load_icons(Rc::clone(&app), icons_url));
    if let Some(url) = selection_url {
        wasm_bindgen_futures::spawn_local(load_selection_atlas(Rc::clone(&app), url));
    }
    boot_while_hidden(&app);
    animate(app, bench);
    Ok(())
}

/// A hidden tab gets no animation frames, so its loading screen would
/// never tell the server it is in and every seat would wait out the start
/// hold; a timer, which a hidden tab still runs about once a second,
/// carries it on until it is done.
fn boot_while_hidden(app: &Rc<RefCell<App>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let app = Rc::clone(app);
    let id: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let own_id = Rc::clone(&id);
    let tick = Closure::<dyn FnMut()>::new(move || {
        let Ok(mut app) = app.try_borrow_mut() else {
            return;
        };
        if app.boot.as_ref().is_none_or(Boot::finished) {
            if let (Some(window), Some(id)) = (web_sys::window(), own_id.take()) {
                window.clear_interval_with_handle(id);
            }
            return;
        }
        let hidden = web_sys::window()
            .and_then(|window| window.document())
            .is_some_and(|document| document.hidden());
        if hidden {
            app.boot_frame(page_now());
        }
    });
    if let Ok(handle) = window.set_interval_with_callback_and_timeout_and_arguments_0(
        tick.as_ref().unchecked_ref(),
        HIDDEN_BOOT_TICK_MS,
    ) {
        id.set(Some(handle));
    }
    tick.forget();
}

/// Tells the server the seat's view is in, and asks again while the start
/// hold lasts; a failed post counts as no hold, so the page is not stuck.
fn poll_start_hold(poll: &Rc<RefCell<StartHoldPoll>>) {
    {
        let mut state = poll.borrow_mut();
        let now = page_now();
        if state.in_flight || (state.answered && state.hold.is_none()) || now < state.next_at {
            return;
        }
        state.in_flight = true;
        state.next_at = now + START_HOLD_POLL_MS;
    }
    let poll = Rc::clone(poll);
    wasm_bindgen_futures::spawn_local(async move {
        let answer = game_menu::post("loaded").await;
        let hold = answer.ok().and_then(|body| {
            let json = js_sys::JSON::parse(&body).ok()?;
            let number = |name: &str| {
                js_sys::Reflect::get(&json, &name.into())
                    .ok()
                    .and_then(|value| value.as_f64())
            };
            let holding = js_sys::Reflect::get(&json, &"holding".into())
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let waiting = js_sys::Reflect::get(&json, &"waiting".into())
                .ok()
                .filter(js_sys::Array::is_array)
                .map(|names| {
                    js_sys::Array::from(&names)
                        .iter()
                        .filter_map(|name| name.as_string())
                        .filter(|name| !name.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            holding.then(|| boot::Hold {
                loaded: number("loaded").unwrap_or(0.0) as u32,
                players: number("players").unwrap_or(0.0) as u32,
                waiting,
                ends_at: page_now() + number("ms_left").unwrap_or(0.0),
            })
        });
        let mut state = poll.borrow_mut();
        state.in_flight = false;
        state.answered = true;
        state.hold = hold;
    });
}

/// Shows or hides one of the page's fixed notices.
fn set_notice(id: &str, shown: bool) {
    let Some(element) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(id))
    else {
        return;
    };
    if shown {
        let _ = element.remove_attribute("hidden");
    } else {
        let _ = element.set_attribute("hidden", "");
    }
}

/// A hidden observer page checks every 10 s: often enough to reopen soon
/// after the match ends without much load.
const HIDDEN_POLL_MS: i32 = 10_000;
/// Browsers run a hidden tab's timers about once a second; this keeps its
/// boot moving between those ticks.
const HIDDEN_BOOT_TICK_MS: i32 = 250;

/// The host hid the match until it ends (D56): the page says so and asks
/// `<base>/info` (404 while the match is hidden) until it is no longer live,
/// then reloads into its replay.
fn observers_hidden(app: &Rc<RefCell<App>>) {
    if app.borrow().nothing_to_load {
        return;
    }
    app.borrow_mut().nothing_to_load = true;
    app.borrow().worker.terminate();
    set_notice("hidden-notice", true);
    let Some(window) = web_sys::window() else {
        return;
    };
    let base = match_base();
    if base.is_empty() {
        return;
    }
    let url = format!("{base}/info");
    let poll = Closure::<dyn FnMut()>::new(move || {
        let url = url.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let Some(window) = web_sys::window() else {
                return;
            };
            let Ok(response) = wasm_bindgen_futures::JsFuture::from(window.fetch_with_str(&url))
                .await
                .and_then(|response| response.dyn_into::<web_sys::Response>())
            else {
                return;
            };
            if !response.ok() {
                return;
            }
            let Ok(promise) = response.text() else {
                return;
            };
            let Some(text) = wasm_bindgen_futures::JsFuture::from(promise)
                .await
                .ok()
                .and_then(|text| text.as_string())
            else {
                return;
            };
            // "<match hex> <segments> <live 0|1>"
            if text.trim_end().ends_with(" 0") {
                let _ = window.location().reload();
            }
        });
    });
    let _ = window.set_interval_with_callback_and_timeout_and_arguments_0(
        poll.as_ref().unchecked_ref(),
        HIDDEN_POLL_MS,
    );
    poll.forget();
}

fn element<T: JsCast>(document: &Document, id: &str) -> Result<T, String> {
    document
        .get_element_by_id(id)
        .and_then(|element| element.dyn_into().ok())
        .ok_or_else(|| format!("no element #{id} of the right kind"))
}

/// The details panel's portrait follows its entity; a group button
/// selects its group, or with Ctrl (session.deselectgroup) or the right
/// button removes it.
fn wire_details(app: &Rc<RefCell<App>>) {
    let (portrait, buttons, (sells, buys), commands, formations) = {
        let app = app.borrow();
        let Some(details) = &app.details else {
            return;
        };
        (
            details.portrait_button().clone(),
            details.group_buttons().cloned().collect::<Vec<_>>(),
            details.barter_buttons(),
            details.command_buttons(),
            details.formation_buttons(),
        )
    };
    // On a seat's page they give the player's orders; for an observer they do
    // nothing, as in the game.
    for (command, button) in commands {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            if let Ok(mut app) = target.try_borrow_mut() {
                if let Some(details) = &mut app.details {
                    details.command_clicked(command, event.shift_key(), event.ctrl_key());
                }
                app.details_dirty = true;
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        on_click.forget();
    }
    let target = Rc::clone(app);
    let on_click = Closure::<dyn FnMut()>::new(move || {
        if let Some(details) = &target.borrow().details {
            details.portrait_clicked();
        }
    });
    portrait.set_onclick(Some(on_click.as_ref().unchecked_ref()));
    // The panel lives as long as the page, so its handlers do too.
    on_click.forget();
    for (index, button) in sells.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut()>::new(move || {
            if let Some(details) = &target.borrow().details {
                details.barter_clicked(index);
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        on_click.forget();
    }
    for (index, button) in buys.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            if let Some(details) = &target.borrow().details {
                details.barter_buy_clicked(index, event.shift_key());
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        on_click.forget();
    }
    for (index, button) in formations.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_menu = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            event.prevent_default();
            if let Some(details) = &target.borrow().details {
                details.formation_right_clicked(index);
            }
        });
        button.set_oncontextmenu(Some(on_menu.as_ref().unchecked_ref()));
        on_menu.forget();
    }
    for (index, button) in buttons.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            if let Some(details) = &target.borrow().details {
                details.group_clicked(index, event.ctrl_key());
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        on_click.forget();
        let target = Rc::clone(app);
        let on_menu = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            event.prevent_default();
            if let Some(details) = &target.borrow().details {
                details.group_clicked(index, true);
            }
        });
        button.set_oncontextmenu(Some(on_menu.as_ref().unchecked_ref()));
        on_menu.forget();
    }
}

/// `TradeDialog.toggle`, or with `open` set to it; opening closes the
/// diplomacy window, as `closeOpenDialogs`.
fn toggle_trade(
    trade_window: &mut Option<TradeWindow>,
    diplomacy_window: &mut Option<DiplomacyWindow>,
    perspective: Perspective,
    open: Option<bool>,
) {
    let Some(trade_window) = trade_window else {
        return;
    };
    let open = open.unwrap_or(!trade_window.is_open());
    if open && let Some(diplomacy_window) = diplomacy_window {
        diplomacy_window.set_open(false);
    }
    trade_window.set_open(open, perspective);
}

/// What a panel's button asked for.
fn apply_request(renderer: &mut dyn View, request: Request, scene: &Scene) {
    match request {
        Request::Follow(id) => renderer.follow(id),
        Request::Group { ids, remove } => renderer.select_group(&ids, remove),
        Request::Select { id, add } => renderer.select_entity(id, add),
        // `selectAndMoveTo` does nothing without a position.
        Request::SelectAndFollow(id) => {
            if scene.dots.contains_key(&id) {
                renderer.select_entity(id, false);
                renderer.follow(id);
            }
        }
        Request::Focus { x, z } => renderer.move_to(x, z),
        // The caller sends it, as it holds the uplink.
        Request::Order(_)
        | Request::Orders(_)
        | Request::Preselect(_)
        | Request::Place(_)
        | Request::ConfirmDelete(_)
        | Request::ToggleTrade => {}
    }
}

/// The button that opens the window (`#top-diplomacy` in the top bar, as
/// `diplomacyButton`), its Close, and
/// the engine's session.gui.diplomacy.toggle (Ctrl+H); Escape closes it,
/// as `closeOpenDialogs`.
fn wire_diplomacy_window(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some(close) = app
        .borrow()
        .diplomacy_window
        .as_ref()
        .map(|diplomacy_window| diplomacy_window.close_button().clone())
    else {
        return;
    };
    let set = |app: &Rc<RefCell<App>>, open: Option<bool>| {
        let app = &mut *app.borrow_mut();
        if let Some(diplomacy_window) = &mut app.diplomacy_window {
            let open = open.unwrap_or(!diplomacy_window.is_open());
            // `closeOpenDialogs`.
            if open && let Some(trade_window) = &mut app.trade_window {
                trade_window.set_open(false, app.perspective);
            }
            if open && let Some(match_settings) = &mut app.match_settings {
                match_settings.close();
            }
            diplomacy_window.set_open(open);
        }
    };
    let target = Rc::clone(app);
    on_click(&close, move || set(&target, Some(false)));
    let Some(document) = window.document() else {
        return;
    };
    // An older page lacks it; the window still opens by key.
    if let Ok(button) = element::<HtmlElement>(&document, "top-diplomacy") {
        let target = Rc::clone(app);
        on_click(&button, move || set(&target, None));
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("altKey")
            || flag("metaKey")
        {
            return;
        }
        match text(&event, "code").as_str() {
            "KeyH" if flag("ctrlKey") && !flag("shiftKey") => {
                // The browser's history panel would take it otherwise.
                event.prevent_default();
                if !flag("repeat") {
                    set(&target, None);
                }
            }
            "Escape" if !flag("ctrlKey") && !flag("shiftKey") => set(&target, Some(false)),
            _ => {}
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();
}

/// Opens the chat window on `channel`, closing the other dialogs first as
/// `closeOpenDialogs` does.
fn open_chat(app: &mut App, channel: chat::Channel, to: Option<usize>) {
    let Some(chat_window) = &mut app.chat_window else {
        return;
    };
    if !chat_window.available() {
        return;
    }
    if let Some(diplomacy_window) = &mut app.diplomacy_window {
        diplomacy_window.set_open(false);
    }
    if let Some(trade_window) = &mut app.trade_window {
        trade_window.set_open(false, app.perspective);
    }
    if let Some(match_settings) = &mut app.match_settings {
        match_settings.close();
    }
    chat_window.open(channel, to, &app.palette);
}

/// The chat (M32): Enter, T and L open it as the engine's `chat`, `teamchat`
/// and `privatechat` hotkeys; its input sends on Enter and closes on
/// Escape, and its settings tab keeps the timestamps, the nick sound and the
/// hiding of observers.
fn wire_chat_window(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some(controls) = app.borrow().chat_window.as_ref().map(ChatWindow::controls) else {
        return;
    };
    let target = Rc::clone(app);
    on_click(&controls.send, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(chat_window) = &mut app.chat_window
        {
            chat_window.submit();
        }
    });
    let target = Rc::clone(app);
    on_click(&controls.cancel, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(chat_window) = &mut app.chat_window
        {
            chat_window.close();
        }
    });
    let target = Rc::clone(app);
    on_change(&controls.extended, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(chat_window) = &mut app.chat_window
        {
            chat_window.extended_changed();
        }
    });
    let target = Rc::clone(app);
    on_change(&controls.filter, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(chat_window) = &mut app.chat_window
        {
            chat_window.filter_changed();
        }
    });
    let target = Rc::clone(app);
    on_click(&controls.ban, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some((member, name)) = app.chat_window.as_ref().and_then(ChatWindow::ban_target)
            && let Some(message_box) = &mut app.message_box
            // As the Kick's: an open question (Resign, a Kick) is not
            // replaced by this one.
            && !message_box.is_open()
        {
            message_box.confirm_ban_member(member, &name);
        }
    });
    let target = Rc::clone(app);
    on_change(&controls.to, move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(chat_window) = &mut app.chat_window
        {
            chat_window.addressee_changed();
        }
    });
    // The input is a text field, so the page's key handlers skip it: its
    // own keys are here.
    let target = Rc::clone(app);
    let on_input_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let code = js_sys::Reflect::get(&event, &"code".into())
            .ok()
            .and_then(|value| value.as_string())
            .unwrap_or_default();
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        let Some(chat_window) = &mut app.chat_window else {
            return;
        };
        // Stopped here: the window's Escape handlers would also close a
        // message box or the summary under the chat.
        match code.as_str() {
            "Enter" | "NumpadEnter" => {
                event.prevent_default();
                event.stop_propagation();
                chat_window.submit();
            }
            "Escape" => {
                event.prevent_default();
                event.stop_propagation();
                chat_window.close();
            }
            _ => {}
        }
    });
    let _ = controls
        .input
        .add_event_listener_with_callback("keydown", on_input_key.as_ref().unchecked_ref());
    on_input_key.forget();

    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("altKey")
            || flag("metaKey")
            || flag("ctrlKey")
            || flag("shiftKey")
            || flag("repeat")
        {
            return;
        }
        let code = text(&event, "code");
        // A focused button or link takes Enter as its own press.
        if matches!(code.as_str(), "Enter" | "NumpadEnter")
            && matches!(tag.as_str(), "BUTTON" | "A")
        {
            return;
        }
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        // A question or the summary waits for its own answer first.
        let modal = app.message_box.as_ref().is_some_and(MessageBox::is_open)
            || app
                .summary
                .as_ref()
                .is_some_and(|summary| summary.try_borrow().is_ok_and(|summary| summary.is_open()));
        if modal && code != "Escape" {
            return;
        }
        let observer = app.chat_window.as_ref().is_none_or(ChatWindow::is_observer);
        let last_private = app.chat_window.as_ref().and_then(ChatWindow::last_private);
        match code.as_str() {
            "Enter" | "NumpadEnter" => {
                event.prevent_default();
                open_chat(&mut app, chat::Channel::Everyone, None);
            }
            "KeyT" => {
                event.prevent_default();
                let channel = if observer {
                    chat::Channel::Observers
                } else {
                    chat::Channel::Allies
                };
                open_chat(&mut app, channel, None);
            }
            // Before any private message the engine's hotkey has no partner
            // to select.
            "KeyL" if last_private.is_some() => {
                event.prevent_default();
                open_chat(&mut app, chat::Channel::Private, last_private);
            }
            "Escape" => {
                if let Some(chat_window) = &mut app.chat_window {
                    chat_window.close();
                }
            }
            _ => {}
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();

    let Some(document) = window.document() else {
        return;
    };
    type Setting = (&'static str, &'static str, bool, fn(&mut App, bool));
    let settings: [Setting; 6] = [
        ("chat-timestamp", chat::TIMESTAMP_KEY, true, |app, on| {
            app.chat_timestamps = on
        }),
        ("chat-nick", chat::NICK_KEY, true, |app, on| {
            app.chat_nick = on
        }),
        (
            "chat-hide-observers",
            chat::HIDE_OBSERVERS_KEY,
            false,
            |app, on| app.chat_hide_observers = on,
        ),
        (
            "chat-notify-attack",
            chat::NOTIFY_ATTACK_KEY,
            true,
            |app, on| app.chat_notify_attack = on,
        ),
        (
            "chat-notify-tribute",
            chat::NOTIFY_TRIBUTE_KEY,
            true,
            |app, on| app.notice_settings.tribute = on,
        ),
        (
            "chat-notify-barter",
            chat::NOTIFY_BARTER_KEY,
            true,
            |app, on| app.notice_settings.barter = on,
        ),
    ];
    for (id, key, default, apply) in settings {
        // An older page lacks the tab; the chat still works.
        let Ok(checkbox) = element::<HtmlInputElement>(&document, id) else {
            continue;
        };
        checkbox.set_checked(chat::setting(key, default));
        let target = Rc::clone(app);
        let box_ = checkbox.clone();
        on_change(&checkbox, move || {
            let on = box_.checked();
            chat::store_setting(key, on);
            if let Ok(mut app) = target.try_borrow_mut() {
                apply(&mut app, on);
            }
        });
    }
    for (id, key, default, allowed) in [
        (
            "chat-notify-flare",
            chat::NOTIFY_FLARE_KEY,
            "always",
            ["never", "observer", "always"],
        ),
        (
            "chat-notify-phase",
            chat::NOTIFY_PHASE_KEY,
            "completed",
            ["none", "completed", "all"],
        ),
    ] {
        let Ok(select) = element::<web_sys::HtmlSelectElement>(&document, id) else {
            continue;
        };
        select.set_value(chat::choice(key, default, &allowed));
        let target = Rc::clone(app);
        let box_ = select.clone();
        on_change(&select, move || {
            let value = box_.value();
            chat::store_choice(key, &value);
            if let Ok(mut app) = target.try_borrow_mut() {
                app.notice_settings = stored_notice_settings();
            }
        });
    }
    // Observers have nothing to hide from themselves.
    // Observers have no attacks to be told of either.
    if !seated() {
        for id in ["chat-hide-observers-setting", "chat-notify-attack-setting"] {
            if let Ok(label) = element::<HtmlElement>(&document, id) {
                label.set_hidden(true);
            }
        }
    }
}

/// The Match Settings dialog: `#top-match-settings`, its Close, Play this
/// setup, and the engine's session.gui.matchsettings.toggle (Ctrl+O) and
/// Escape. Opening closes the diplomacy and trade windows, as
/// `closeOpenDialogs`.
fn wire_match_settings(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some((button, close, copy)) = app.borrow().match_settings.as_ref().map(|dialog| {
        (
            dialog.button().clone(),
            dialog.close_button().clone(),
            dialog.copy_button().clone(),
        )
    }) else {
        return;
    };
    if !match_base().is_empty()
        && let Some(dialog) = &app.borrow().match_settings
    {
        dialog.probe();
    }
    let set = |app: &Rc<RefCell<App>>, open: Option<bool>| {
        let Ok(mut app) = app.try_borrow_mut() else {
            return;
        };
        let app = &mut *app;
        let mid = app.scene.match_id;
        let Some(dialog) = &mut app.match_settings else {
            return;
        };
        let open = open.unwrap_or(!dialog.is_open());
        if open {
            if let Some(diplomacy_window) = &mut app.diplomacy_window {
                diplomacy_window.set_open(false);
            }
            if let Some(trade_window) = &mut app.trade_window {
                trade_window.set_open(false, app.perspective);
            }
        }
        dialog.set_open(open, mid);
    };
    let target = Rc::clone(app);
    on_click(&close, move || set(&target, Some(false)));
    let target = Rc::clone(app);
    on_click(&button, move || set(&target, None));
    let target = Rc::clone(app);
    on_click(&copy, move || {
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        let app = &mut *app;
        let (Some(dialog), Some(message_box)) = (&app.match_settings, &mut app.message_box) else {
            return;
        };
        // An open question is not replaced by this one.
        if !message_box.is_open() && dialog.loaded().is_some() {
            message_box.offer_seeds(dialog.same_seeds());
        }
    });
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("altKey")
            || flag("metaKey")
        {
            return;
        }
        match text(&event, "code").as_str() {
            "KeyO" if flag("ctrlKey") && !flag("shiftKey") => {
                // The browser's open file dialog would take it otherwise.
                event.prevent_default();
                if !flag("repeat") {
                    set(&target, None);
                }
            }
            "Escape" if !flag("ctrlKey") && !flag("shiftKey") => {
                // The seeds question over it takes the Escape first.
                let asking = target
                    .try_borrow()
                    .is_ok_and(|app| app.message_box.as_ref().is_some_and(MessageBox::is_open));
                if !asking {
                    set(&target, Some(false));
                }
            }
            _ => {}
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The dialog lives as long as the page, so its handler does too.
    on_key.forget();
}

/// The Barter & Trade dialog: `#top-trade` (`tradeButton`), its Close, its
/// barter and trade buttons, and the engine's session.gui.barter.toggle
/// (Ctrl+B); Escape closes it, as `closeOpenDialogs`. Shift is also
/// session.massbarter and session.fulltradeswap, held while pressing, and
/// the barter captions follow it as the engine's do.
fn wire_trade_window(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some((close, sells, buys, trades)) =
        app.borrow().trade_window.as_ref().map(|trade_window| {
            let barter = trade_window.barter();
            (
                trade_window.close_button().clone(),
                barter.sell_buttons().cloned().collect::<Vec<_>>(),
                barter.buy_buttons().cloned().collect::<Vec<_>>(),
                trade_window.trade_buttons(),
            )
        })
    else {
        return;
    };
    let target = Rc::clone(app);
    on_click(&close, move || {
        target.borrow_mut().toggle_trade(Some(false))
    });
    if let Some(button) = window
        .document()
        .and_then(|document| element::<HtmlElement>(&document, "top-trade").ok())
    {
        let target = Rc::clone(app);
        on_click(&button, move || target.borrow_mut().toggle_trade(None));
    }
    for (index, button) in sells.into_iter().enumerate() {
        let target = Rc::clone(app);
        on_click(&button, move || {
            if let Some(trade_window) = &target.borrow().trade_window {
                trade_window.barter().sell_clicked(index);
            }
        });
    }
    for (index, button) in buys.iter().enumerate() {
        on_shift_click(app, button, move |app, shift| {
            let order = app
                .trade_window
                .as_ref()
                .and_then(|trade_window| trade_window.barter().buy_clicked(index, shift));
            app.send_trade_order(order);
        });
    }
    for (index, (button, up, down)) in trades.iter().enumerate() {
        on_shift_click(app, button, move |app, shift| {
            let order = app
                .trade_window
                .as_mut()
                .and_then(|trade_window| trade_window.trade_clicked(index, shift));
            app.send_trade_order(order);
        });
        for (arrow, is_up) in [(up, true), (down, false)] {
            on_shift_click(app, arrow, move |app, _| {
                let order = app
                    .trade_window
                    .as_mut()
                    .and_then(|trade_window| trade_window.arrow_clicked(index, is_up));
                app.send_trade_order(order);
            });
        }
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        // On every key, as a Shift released over another window is only
        // seen on the next key or blur.
        let shift = flag("shiftKey");
        if shift != app.mass_barter {
            if !shift && let Some(details) = &mut app.details {
                details.flush_batch();
            }
            if !shift {
                app.release_mass_tribute();
            }
            app.mass_barter = shift;
            app.details_dirty = true;
        }
        if event.type_() != "keydown" {
            return;
        }
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("altKey")
            || flag("metaKey")
        {
            return;
        }
        match text(&event, "code").as_str() {
            "KeyB" if flag("ctrlKey") && !shift => {
                // The browser's bookmarks panel would take it otherwise.
                event.prevent_default();
                if !flag("repeat") {
                    app.toggle_trade(None);
                }
            }
            "Escape" if !flag("ctrlKey") && !shift => app.toggle_trade(Some(false)),
            _ => {}
        }
    });
    for kind in ["keydown", "keyup"] {
        let _ = window.add_event_listener_with_callback(kind, on_key.as_ref().unchecked_ref());
    }
    // The dialog lives as long as the page, so its handler does too.
    on_key.forget();
    let target = Rc::clone(app);
    let on_blur = Closure::<dyn FnMut()>::new(move || {
        if let Ok(mut app) = target.try_borrow_mut()
            && app.mass_barter
        {
            if let Some(details) = &mut app.details {
                details.flush_batch();
            }
            app.release_mass_tribute();
            app.mass_barter = false;
            app.details_dirty = true;
        }
    });
    let _ = window.add_event_listener_with_callback("blur", on_blur.as_ref().unchecked_ref());
    on_blur.forget();
}

/// A click on `button` calls `handler` with whether Shift was held.
fn on_shift_click(
    app: &Rc<RefCell<App>>,
    button: &HtmlElement,
    handler: impl Fn(&mut App, bool) + 'static,
) {
    let target = Rc::clone(app);
    let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
        if let Ok(mut app) = target.try_borrow_mut() {
            handler(&mut app, event.shift_key());
        }
    });
    button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
    // The page's buttons live as long as it does, so their handlers do too.
    on_click.forget();
}

/// What a Menu button that closes the menu asks for.
#[derive(Clone, Copy, PartialEq)]
enum MenuAction {
    Resign,
    Claim,
    End,
    Exit,
}

/// The Menu and its Resign, Claim victory, End game and Exit, which ask
/// first as the session's do.
fn wire_game_menu(app: &Rc<RefCell<App>>) {
    let Some((open, pause, resign, claim, end, exit)) =
        app.borrow().game_menu.as_ref().map(|menu| {
            let buttons = menu.buttons();
            (
                buttons.open.clone(),
                buttons.pause.clone(),
                buttons.resign.clone(),
                buttons.claim.clone(),
                buttons.end.clone(),
                buttons.exit.clone(),
            )
        })
    else {
        return;
    };
    let target = Rc::clone(app);
    on_click(&open, move || {
        if let Some(menu) = &target.borrow().game_menu {
            menu.toggle();
        }
    });
    // Captured, as the view's own handlers may stop the press.
    let target = Rc::clone(app);
    let on_press = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        if let Some(menu) = &target.borrow().game_menu {
            let node = event
                .target()
                .and_then(|node| node.dyn_into::<web_sys::Node>().ok());
            menu.close_unless_on(node.as_ref());
        }
    });
    if let Some(window) = web_sys::window() {
        let _ = window.add_event_listener_with_callback_and_bool(
            "pointerdown",
            on_press.as_ref().unchecked_ref(),
            true,
        );
    }
    on_press.forget();
    let target = Rc::clone(app);
    on_click(&pause, move || {
        if let Some(menu) = &target.borrow().game_menu {
            menu.close();
        }
        toggle_pause(&target);
    });
    for (button, action) in [
        (resign, MenuAction::Resign),
        (claim, MenuAction::Claim),
        (end, MenuAction::End),
        (exit, MenuAction::Exit),
    ] {
        let target = Rc::clone(app);
        on_click(&button, move || {
            let app = &mut *target.borrow_mut();
            if let Some(menu) = &app.game_menu {
                menu.close();
            }
            // `closeOpenDialogs`.
            if let Some(diplomacy_window) = &mut app.diplomacy_window {
                diplomacy_window.set_open(false);
            }
            if let Some(trade_window) = &mut app.trade_window {
                trade_window.set_open(false, app.perspective);
            }
            // A seat out of the game leaves at once, as an observer does.
            if action == MenuAction::Exit && app.own_out() {
                game_menu::watch();
                return;
            }
            let names = if action == MenuAction::Claim {
                app.left_names()
            } else {
                String::new()
            };
            if let Some(message_box) = &mut app.message_box {
                match action {
                    MenuAction::Resign => message_box.confirm_resign(),
                    MenuAction::Claim => message_box.confirm_claim(&names),
                    MenuAction::End => message_box.confirm_end_game(),
                    MenuAction::Exit => message_box.confirm_exit(),
                }
            }
        });
    }
}

/// `PauseControl.setPaused(!explicitPause, true)`: asks the server to pause
/// the game for the viewer's seat, or to resume it if the seat has paused it.
fn toggle_pause(app: &Rc<RefCell<App>>) {
    let Ok(app) = app.try_borrow() else {
        return;
    };
    if app.owner_seat.is_none()
        || !seated()
        || app.finish_noticed
        || app.match_over.ended
        || app.game_menu.is_none()
    {
        return;
    }
    // A seat that spent its budget cannot pause again; it can still resume
    // its own pause (D41).
    if !app.own_pause() && pause_exhausted(app.own_pause_left()) {
        return;
    }
    let action = if app.own_pause() { "resume" } else { "pause" };
    post_logged(action, || {});
}

/// The Pause and Shift+Space hotkeys, and a press on the veil, which
/// resumes a game the viewer's seat paused (`PauseOverlay.onPress`).
fn wire_pause(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    if app.borrow().game_menu.is_none() {
        return;
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("ctrlKey")
            || flag("altKey")
            || flag("metaKey")
            || flag("repeat")
        {
            return;
        }
        let pressed = match text(&event, "code").as_str() {
            "Pause" => !flag("shiftKey"),
            "Space" => flag("shiftKey"),
            _ => false,
        };
        if !pressed {
            return;
        }
        // A focused button would also take the Space as a click.
        event.prevent_default();
        toggle_pause(&target);
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    on_key.forget();
    let root = app
        .borrow()
        .pause_overlay
        .as_ref()
        .map(|overlay| overlay.root().clone());
    if let Some(root) = root {
        let target = Rc::clone(app);
        on_click(&root, move || {
            let own = target.try_borrow().is_ok_and(|app| app.own_pause());
            if own {
                toggle_pause(&target);
            }
        });
    }
}

/// Where the summary window's numbers come from: the seat's own copies on
/// a seat's page, else the match on screen, at the playhead when that is
/// behind the live edge.
fn summary_source(app: &App) -> Option<Source> {
    let turn = (!app.live).then_some(app.playhead);
    if let Some(seat) = app.owner_seat {
        return Some(Source::Play {
            seat,
            running: !app.match_over.ended,
            turn,
        });
    }
    Some(Source::Stream {
        match_id: app.scene.match_id,
        turn,
    })
}

fn open_summary(summary: &Rc<RefCell<SummaryWindow>>, source: Source, playhead: u32) {
    if let Ok(mut window) = summary.try_borrow_mut() {
        window.prepare(&source);
        window.set_open(true);
    }
    summary::refresh(summary, source, playhead);
}

/// Closes the summary; one opened from the result offer goes back to it.
fn close_summary(app: &Rc<RefCell<App>>) {
    let Ok(mut app) = app.try_borrow_mut() else {
        return;
    };
    let Some(summary) = app.summary.clone() else {
        return;
    };
    if let Ok(mut summary) = summary.try_borrow_mut() {
        summary.set_open(false);
    }
    if let Some(won) = app.offer_return.take()
        && !app.match_over.ended
        && let Some(message_box) = &mut app.message_box
    {
        message_box.offer_result(won);
    }
}

/// The buttons that open the summary (`#summary-open` in the controls, the
/// game menu's entry, the match over popup's), its Close, and Escape. It
/// changes nothing of the match: closing it never ends or restarts it.
fn wire_summary(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some(summary) = app.borrow().summary.clone() else {
        return;
    };
    let open = |app: &Rc<RefCell<App>>| {
        let (summary, source, playhead) = {
            let app = &mut *app.borrow_mut();
            // A summary opened by hand has no offer to return to, unless
            // it is opened under a pending offer.
            if !app.message_box.as_ref().is_some_and(MessageBox::is_offer) {
                app.offer_return = None;
            }
            if let Some(diplomacy_window) = &mut app.diplomacy_window {
                diplomacy_window.set_open(false);
            }
            if let Some(trade_window) = &mut app.trade_window {
                trade_window.set_open(false, app.perspective);
            }
            (app.summary.clone(), summary_source(app), app.playhead)
        };
        if let (Some(summary), Some(source)) = (summary, source) {
            open_summary(&summary, source, playhead);
        }
    };
    let mut buttons: Vec<HtmlElement> = ["summary-open", "match-over-summary"]
        .into_iter()
        .filter_map(|id| {
            window
                .document()
                .and_then(|document| element(&document, id).ok())
        })
        .collect();
    if let Some(menu) = &app.borrow().game_menu {
        buttons.push(menu.buttons().summary.clone());
    }
    for button in buttons {
        let target = Rc::clone(app);
        let from_menu = button.id() == "game-menu-summary";
        on_click(&button, move || {
            if from_menu && let Some(menu) = &target.borrow().game_menu {
                menu.close();
            }
            open(&target);
        });
    }
    let close = summary.borrow().close_button().clone();
    let target = Rc::clone(app);
    on_click(&close, move || close_summary(&target));
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let code = js_sys::Reflect::get(&event, &"code".into())
            .ok()
            .and_then(|value| value.as_string());
        if code.as_deref() != Some("Escape") {
            return;
        }
        let open = target
            .try_borrow()
            .ok()
            .and_then(|app| app.summary.clone())
            .is_some_and(|summary| summary.try_borrow().is_ok_and(|summary| summary.is_open()));
        if open {
            close_summary(&target);
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    on_key.forget();
}

/// No, or Escape, on the open message box. Continue watching of the result
/// offer goes on to the page a defeat leads to; I will return (No) to the
/// observers' view, where Escape only closes the question; and a kick
/// notice reloads the page on either.
fn cancel_message_box(app: &Rc<RefCell<App>>, no_button: bool) {
    let Ok(mut app) = app.try_borrow_mut() else {
        return;
    };
    match app.message_box.as_mut().and_then(MessageBox::cancel) {
        Some(Pending::Result { won: false }) => game_menu::after_defeat(),
        Some(Pending::ReturnQuestion) if no_button => game_menu::watch(),
        Some(Pending::Kicked | Pending::Displaced) => game_menu::reload(),
        // No is New seeds; Escape only closes the question.
        Some(Pending::CopySeeds) if no_button => copy_setup(&app, false),
        _ => {}
    }
}

/// Posts an action to the seat's uplink and logs a refusal.
fn post_logged(action: impl Into<String>, then: impl FnOnce() + 'static) {
    let action = action.into();
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = game_menu::post(&action).await {
            web_sys::console::error_1(&error.into());
        }
        then();
    });
}

/// Play this setup, with the seeds the question chose.
fn copy_setup(app: &App, same: bool) {
    if let Some(dialog) = &app.match_settings
        && let Some(mid) = dialog.loaded()
    {
        dialog.copy_setup(mid, same);
    }
}

/// The message box's No and Yes, and Escape, its cancel hotkey.
fn wire_message_box(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some((no, yes)) = app.borrow().message_box.as_ref().map(|message_box| {
        let (no, yes) = message_box.buttons();
        (no.clone(), yes.clone())
    }) else {
        return;
    };
    let target = Rc::clone(app);
    on_click(&no, move || cancel_message_box(&target, true));
    let target = Rc::clone(app);
    on_click(&yes, move || {
        let mut app = target.borrow_mut();
        match app.message_box.as_mut().and_then(MessageBox::accept) {
            Some(Pending::Delete(entities)) => {
                if let Some(uplink) = &app.uplink {
                    uplink.send(&Command::Delete { entities });
                }
            }
            // The stream reports the defeat, which moves the page on.
            Some(Pending::Resign) | Some(Pending::ReturnQuestion) => {
                post_logged("resign", || {});
            }
            // Vanilla's quit: the question whether the seat returns.
            Some(Pending::Exit) => {
                if let Some(message_box) = &mut app.message_box {
                    message_box.confirm_return();
                }
            }
            // Reloaded either way: a game that had already ended shows its
            // end on the seat's stream, sooner than the observers' delay.
            Some(Pending::EndGame) => post_logged("end", game_menu::reload),
            Some(Pending::Claim) | Some(Pending::ClaimOffer) => {
                post_logged("claim", || {});
            }
            Some(Pending::Kick(player)) => post_logged(format!("kick/{player}"), || {}),
            Some(Pending::Ban(player)) => {
                post_logged(format!("kick/{player}?ban=true"), || {});
            }
            Some(Pending::BanMember(member)) => {
                post_logged(format!("ban_member/{member}"), || {});
            }
            Some(Pending::Kicked | Pending::Displaced) => game_menu::reload(),
            Some(Pending::CopySeeds) => copy_setup(&app, true),
            Some(Pending::Result { won }) => {
                app.offer_return = Some(won);
                let source = summary_source(&app);
                if let (Some(summary), Some(source)) = (app.summary.clone(), source) {
                    let playhead = app.playhead;
                    drop(app);
                    open_summary(&summary, source, playhead);
                } else {
                    drop(app);
                    // Never strand the player when the window cannot open.
                    if !won {
                        game_menu::after_defeat();
                    }
                }
            }
            None => {}
        }
    });
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let code = js_sys::Reflect::get(&event, &"code".into())
            .ok()
            .and_then(|value| value.as_string());
        if code.as_deref() != Some("Escape") {
            return;
        }
        let open = target
            .try_borrow()
            .is_ok_and(|app| app.message_box.as_ref().is_some_and(MessageBox::is_open));
        if open {
            cancel_message_box(&target, false);
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The box lives as long as the page, so its handler does too.
    on_key.forget();
}

/// The command row's bound hotkeys (`hotkeys/misc.xml`, the engine's
/// default keys): session.unload, unloadturrets and leaveturret (U, all
/// three), session.backtowork (Y), session.stop (H) and session.kill
/// (Delete, Backspace), which asks first but with Shift. Each acts as its
/// button would, so only for the commands the viewer may use.
fn wire_command_hotkeys(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("ctrlKey")
            || flag("altKey")
            || flag("metaKey")
            || flag("repeat")
        {
            return;
        }
        let code = text(&event, "code");
        // session.queueunit.1 to 8: the Nth trainable item's button.
        let queue = [
            "KeyZ", "KeyX", "KeyC", "KeyV", "KeyB", "KeyN", "KeyM", "Comma",
        ]
        .iter()
        .position(|key| *key == code);
        let names: &[&str] = match code.as_str() {
            "KeyU" => &["unload-all", "unload-all-turrets", "leave-turret"],
            "KeyY" => &["back-to-work"],
            "KeyH" => &["stop"],
            "Delete" | "Backspace" => &["delete"],
            _ if queue.is_some() => &[],
            _ => return,
        };
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        if app.message_box.as_ref().is_some_and(MessageBox::is_open) {
            return;
        }
        if let Some(index) = queue {
            if let Some(details) = &mut app.details {
                details.training_hotkey(index, flag("shiftKey"));
            }
            app.details_dirty = true;
            return;
        }
        if let Some(details) = &app.details {
            for name in names {
                details.command_hotkey(name, flag("shiftKey"));
            }
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();
}

/// A key event's `name` property as text, or empty.
fn event_text(object: &JsValue, name: &str) -> String {
    js_sys::Reflect::get(object, &name.into())
        .ok()
        .and_then(|value| value.as_string())
        .unwrap_or_default()
}

fn event_flag(event: &web_sys::Event, name: &str) -> bool {
    js_sys::Reflect::get(event, &name.into()).is_ok_and(|value| value.is_truthy())
}

/// Whether a key event's target is a field that takes typing.
fn event_focused(event: &web_sys::Event) -> bool {
    let tag = event
        .target()
        .map(|element| event_text(&element, "tagName"))
        .unwrap_or_default();
    matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
}

/// The flare button and session.flare (K, held): the button enters the mode,
/// and a held K flares with any mouse button, as `triggerFlareAction` does.
fn wire_flare(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let Some(button) = app
        .borrow()
        .flares
        .as_ref()
        .map(|flares| flares.button.clone())
    else {
        return;
    };
    let target = Rc::clone(app);
    let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |_: MouseEvent| {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(flares) = &mut app.flares
        {
            flares.press_button();
        }
    });
    button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
    on_click.forget();

    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        if event_text(&event, "code") != "KeyK"
            || event_flag(&event, "ctrlKey")
            || event_flag(&event, "altKey")
            || event_flag(&event, "metaKey")
            || event_focused(&event)
        {
            return;
        }
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(flares) = &mut app.flares
        {
            flares.set_held(true);
        }
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();

    let target = Rc::clone(app);
    let on_keyup = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        if event_text(&event, "code") != "KeyK" {
            return;
        }
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(flares) = &mut app.flares
        {
            flares.set_held(false);
        }
    });
    let _ = window.add_event_listener_with_callback("keyup", on_keyup.as_ref().unchecked_ref());
    on_keyup.forget();

    let target = Rc::clone(app);
    let on_blur = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        if let Ok(mut app) = target.try_borrow_mut()
            && let Some(flares) = &mut app.flares
        {
            flares.set_held(false);
        }
    });
    let _ = window.add_event_listener_with_callback("blur", on_blur.as_ref().unchecked_ref());
    on_blur.forget();
}

/// camera.lastattackfocus (Space): `focusAttack(g_LastAttack)`. Shift+Space
/// is pause, so a modifier leaves it alone.
fn wire_last_attack(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    if app.borrow().uplink.is_none() {
        return;
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if text(&event, "code") != "Space"
            || matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("shiftKey")
            || flag("ctrlKey")
            || flag("altKey")
            || flag("metaKey")
            || flag("repeat")
        {
            return;
        }
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        if app.message_box.as_ref().is_some_and(MessageBox::is_open) {
            return;
        }
        let Some(attack) = app.last_attack else {
            return;
        };
        // A focused button would also take the Space as a click.
        event.prevent_default();
        app.focus_attack(attack);
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The page lives as long as the window, so its handler does too.
    on_key.forget();
}

/// The idle hotkeys (`hotkeys/misc.xml` and the idle worker button's, the
/// engine's default keys): selection.idleworker (Period, NumDecimal),
/// idlewarrior (Slash, NumDivide), idleunit (BackSlash) and idlebuilder
/// (Semicolon), with Shift as selection.add and Alt as selection.offscreen.
/// Repeats count, as the engine sends a held hotkey's KeyDown again.
fn wire_idle(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    if app.borrow().uplink.is_none() {
        return;
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |object: &JsValue, name: &str| {
            js_sys::Reflect::get(object, &name.into())
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        let tag = event
            .target()
            .map(|element| text(&element, "tagName"))
            .unwrap_or_default();
        if matches!(tag.as_str(), "INPUT" | "SELECT" | "TEXTAREA")
            || flag("ctrlKey")
            || flag("metaKey")
        {
            return;
        }
        let classes = match text(&event, "code").as_str() {
            "Period" | "NumpadDecimal" => idle::WORKERS,
            "Slash" | "NumpadDivide" => idle::WARRIORS,
            "Backslash" => idle::UNITS,
            "Semicolon" => idle::BUILDERS,
            _ => return,
        };
        // Firefox's quick find, and Alt's menu bar.
        event.prevent_default();
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        if app.message_box.as_ref().is_some_and(MessageBox::is_open) {
            return;
        }
        app.find_idle(classes, flag("shiftKey"), flag("altKey"));
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();
    let Some(button) = app
        .borrow()
        .idle_worker
        .as_ref()
        .map(|idle_worker| idle_worker.button.clone())
    else {
        return;
    };
    let target = Rc::clone(app);
    let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
        if let Ok(mut app) = target.try_borrow_mut() {
            app.find_idle(idle::WORKERS, event.shift_key(), event.alt_key());
        }
    });
    button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
    on_click.forget();
}

/// The control group hotkeys (input.js `hotkeypress` of
/// `selection.group.*`: Ctrl saves, no modifier selects, Shift adds, the
/// digits 1-9 and 0 and their numpad keys), the panel's buttons, and the
/// Gameplay tab's membership and selection settings.
fn wire_control_groups(app: &Rc<RefCell<App>>, window: &web_sys::Window, document: &Document) {
    use control_groups::Action;
    use control_groups::Key;
    if let Ok(checkbox) = element::<HtmlInputElement>(document, "selection-apart") {
        checkbox.set_checked(selection::apart());
        let box_ = checkbox.clone();
        on_change(&checkbox, move || {
            chat::store_setting(selection::APART_KEY, box_.checked());
        });
    }
    if app.borrow().uplink.is_none() {
        // Only a seat's page has groups; an observer still selects.
        if let Some(element) = document.get_element_by_id("control-group-membership-setting") {
            let _ = element.set_attribute("hidden", "");
        }
        return;
    }
    if let Ok(select) = element::<HtmlSelectElement>(document, "control-group-membership") {
        select.set_value(chat::choice(
            control_groups::MEMBERSHIP_KEY,
            "single",
            &["single", "multiple"],
        ));
        let list = select.clone();
        on_change(&select, move || {
            chat::store_choice(control_groups::MEMBERSHIP_KEY, &list.value());
        });
    }
    let target = Rc::clone(app);
    let on_key = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let text = |name: &str| event_text(&event, name);
        let flag = |name: &str| {
            js_sys::Reflect::get(&event, &name.into()).is_ok_and(|value| value.is_truthy())
        };
        if event_focused(&event)
            || flag("repeat")
            || flag("metaKey")
            || flag("altKey")
            || (flag("ctrlKey") && flag("shiftKey"))
        {
            return;
        }
        let code = text("code");
        let group = match code
            .strip_prefix("Digit")
            .or_else(|| code.strip_prefix("Numpad"))
        {
            Some("0") => 9,
            Some(digit @ ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")) => {
                digit.parse::<usize>().unwrap_or(1) - 1
            }
            _ => return,
        };
        let key = if flag("ctrlKey") {
            Key::Save
        } else if flag("shiftKey") {
            Key::Add
        } else {
            Key::Select
        };
        // Ctrl+digit is the browser's tab switch.
        event.prevent_default();
        let Ok(mut app) = target.try_borrow_mut() else {
            return;
        };
        // Vanilla handles them in INPUT_NORMAL only.
        if app.message_box.as_ref().is_some_and(MessageBox::is_open)
            || app.placement.active()
            || app.preselected.is_some()
        {
            return;
        }
        let Some(action) = app
            .control_groups
            .as_mut()
            .and_then(|groups| groups.press(key, group, page_now()))
        else {
            return;
        };
        app.perform_group(action, group);
    });
    let _ = window.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    // The window lives as long as the page, so its handler does too.
    on_key.forget();
    let buttons: Vec<HtmlButtonElement> = app
        .borrow()
        .control_group_panel
        .as_ref()
        .map(|panel| panel.buttons().cloned().collect())
        .unwrap_or_default();
    for (index, button) in buttons.into_iter().enumerate() {
        let click = Rc::clone(app);
        let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            let action = if event.shift_key() {
                Action::Add
            } else {
                Action::Select
            };
            if let Ok(mut app) = click.try_borrow_mut() {
                app.perform_group(action, index);
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        on_click.forget();
        let double = Rc::clone(app);
        let on_double = Closure::<dyn FnMut(MouseEvent)>::new(move |_: MouseEvent| {
            if let Ok(mut app) = double.try_borrow_mut() {
                app.perform_group(Action::Snap, index);
            }
        });
        button.set_ondblclick(Some(on_double.as_ref().unchecked_ref()));
        on_double.forget();
        let menu = Rc::clone(app);
        let on_menu = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            event.prevent_default();
            if let Ok(mut app) = menu.try_borrow_mut() {
                app.perform_group(Action::BreakUp, index);
            }
        });
        button.set_oncontextmenu(Some(on_menu.as_ref().unchecked_ref()));
        on_menu.forget();
    }
}

fn wire_research(app: &Rc<RefCell<App>>) {
    let buttons = {
        let app = app.borrow();
        let Some(research) = &app.research else {
            return;
        };
        research.buttons().cloned().collect::<Vec<_>>()
    };
    for (index, button) in buttons.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut()>::new(move || {
            if let Some(research) = &target.borrow().research {
                research.clicked(index);
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        // The overlay lives as long as the page, so its handlers do too.
        on_click.forget();
    }
}

/// A hero button selects its entity, with Shift (selection.add) adds it,
/// and on a double click also follows it with the camera.
fn wire_top(app: &Rc<RefCell<App>>) {
    let buttons = {
        let app = app.borrow();
        let Some(top) = &app.top else {
            return;
        };
        top.hero_buttons().cloned().collect::<Vec<_>>()
    };
    for (index, button) in buttons.into_iter().enumerate() {
        let target = Rc::clone(app);
        let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            if let Some(top) = &target.borrow().top {
                top.hero_clicked(index, event.shift_key());
            }
        });
        button.set_onclick(Some(on_click.as_ref().unchecked_ref()));
        // The panel lives as long as the page, so its handlers do too.
        on_click.forget();
        let target = Rc::clone(app);
        let on_double = Closure::<dyn FnMut()>::new(move || {
            if let Some(top) = &target.borrow().top {
                top.hero_double_clicked(index);
            }
        });
        button.set_ondblclick(Some(on_double.as_ref().unchecked_ref()));
        on_double.forget();
    }
}

/// The controls live as long as the page, so their handlers do too: the
/// closure is leaked rather than dropped with this call.
fn on_change(target: &HtmlElement, handler: impl FnMut() + 'static) {
    let closure = Closure::<dyn FnMut()>::new(handler);
    target.set_onchange(Some(closure.as_ref().unchecked_ref()));
    closure.forget();
}

/// As `on_change`.
fn on_click(target: &HtmlElement, handler: impl FnMut() + 'static) {
    let closure = Closure::<dyn FnMut()>::new(handler);
    target.set_onclick(Some(closure.as_ref().unchecked_ref()));
    closure.forget();
}

/// As `on_change`.
fn on_input(target: &HtmlElement, handler: impl FnMut() + 'static) {
    let closure = Closure::<dyn FnMut()>::new(handler);
    target.set_oninput(Some(closure.as_ref().unchecked_ref()));
    closure.forget();
}

fn wire_controls(app: &Rc<RefCell<App>>) {
    let (button, select) = {
        let app = app.borrow();
        (app.diplomacy_button.clone(), app.perspective_select.clone())
    };

    let target = Rc::clone(app);
    on_click(&button, move || {
        let app = &mut *target.borrow_mut();
        app.diplomacy_colors = !app.diplomacy_colors;
        app.show_controls();
        app.update_palette();
    });

    let target = Rc::clone(app);
    on_change(&select, move || {
        let app = &mut *target.borrow_mut();
        app.perspective = match app.perspective_select.value().parse() {
            Ok(0) | Err(_) => Perspective::Observer,
            Ok(id) => Perspective::Player(id),
        };
        app.update_palette();
    });

    app.borrow().show_controls();
}

/// The projectiles list, kept across visits; on unless turned off, as the
/// game draws them.
fn wire_projectiles(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(PROJECTILES_SETTINGS_KEY).ok().flatten())
        .is_none_or(|text| text != "0");
    select.set_value(if saved { "1" } else { "0" });
    app.borrow_mut().renderer.set_projectiles(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(PROJECTILES_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_projectiles(on);
        app.dirty = true;
    });
}

/// The detailed tooltips list, kept across visits; off unless turned on,
/// as the engine's default.cfg.
fn wire_detailed_tooltips(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| {
            storage
                .get_item(DETAILED_TOOLTIPS_SETTINGS_KEY)
                .ok()
                .flatten()
        })
        .is_some_and(|text| text == "1");
    select.set_value(if saved { "1" } else { "0" });
    app.borrow_mut().detailed_tooltips = saved;

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(DETAILED_TOOLTIPS_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.detailed_tooltips = on;
        app.details_dirty = true;
    });
}

/// The status bars list, kept across visits; off unless turned on, as the
/// game starts.
fn wire_status_bars(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(STATUS_BARS_SETTINGS_KEY).ok().flatten())
        .is_some_and(|text| text == "1");
    select.set_value(if saved { "1" } else { "0" });
    {
        let app = &mut *app.borrow_mut();
        app.all_status_bars = saved;
        app.update_palette();
    }

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(STATUS_BARS_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.all_status_bars = on;
        app.update_palette();
        app.dirty = true;
    });
}

/// The range overlay lists, kept across visits; on unless turned off, as the
/// game's defaults. Alt+C, Alt+V and Alt+B change them too, which
/// `RangeControls::show` brings back to the lists each frame.
fn wire_ranges(app: &Rc<RefCell<App>>, selects: [HtmlSelectElement; 3]) {
    let storage = web_sys::window().and_then(|window| window.local_storage().ok().flatten());
    let saved = RANGES_SETTINGS_KEYS.map(|key| {
        storage
            .as_ref()
            .and_then(|storage| storage.get_item(key).ok().flatten())
            .is_none_or(|text| text != "0")
    });
    for (select, on) in selects.iter().zip(saved) {
        select.set_value(if on { "1" } else { "0" });
    }
    {
        let app = &mut *app.borrow_mut();
        app.renderer.set_ranges(saved);
        app.ranges = Some(RangeControls {
            selects: selects.clone(),
            shown: saved,
        });
    }

    for (kind, select) in selects.into_iter().enumerate() {
        let target = Rc::clone(app);
        let list = select.clone();
        on_change(&select, move || {
            let app = &mut *target.borrow_mut();
            let mut ranges = app.renderer.ranges();
            ranges[kind] = list.value() == "1";
            app.renderer.set_ranges(ranges);
            if let Some(controls) = &mut app.ranges {
                controls.show(ranges);
            }
            app.dirty = true;
        });
    }
}

/// The language list: the browser's own order by default, or the one the
/// menu names, kept across visits. The names the engine's text is looked
/// up in change with it, so the panels are made again.
fn wire_language(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let app = Rc::clone(app);
    wasm_bindgen_futures::spawn_local(lang::wire_selector(select, move || {
        if let Ok(mut app) = app.try_borrow_mut() {
            app.details_dirty = true;
            app.top_dirty = true;
            if let Some(diplomacy_window) = &mut app.diplomacy_window {
                diplomacy_window.invalidate();
            }
            if let Some(chat_window) = &mut app.chat_window {
                chat_window.invalidate();
            }
            if let Some(summary) = &app.summary
                && let Ok(mut summary) = summary.try_borrow_mut()
            {
                summary.invalidate();
            }
            if let Some(trade_window) = &mut app.trade_window {
                trade_window.invalidate();
            }
            app.dirty = true;
        }
    }));
}

/// The texture quality list, kept across visits. A device that is not
/// given the higher qualities has them disabled.
fn wire_textures(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let max = app.borrow().renderer.max_texture_tiers();
    for at in 0..select.length() {
        if let Some(option) = select
            .item(at)
            .and_then(|option| option.dyn_into::<HtmlOptionElement>().ok())
            && option
                .value()
                .parse::<usize>()
                .is_ok_and(|tiers| tiers > max)
        {
            option.set_disabled(true);
        }
    }
    let parse = move |text: &str| text.parse::<usize>().ok().filter(|tiers| *tiers >= 1);
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(TEXTURE_SETTINGS_KEY).ok().flatten())
        .and_then(|text| parse(&text))
        .unwrap_or(TEXTURE_TIER_SIDES.len())
        .min(max);
    select.set_value(&saved.to_string());
    app.borrow_mut().renderer.set_texture_tiers(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let tiers = parse(&list.value()).unwrap_or(max).min(max);
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(TEXTURE_SETTINGS_KEY, &tiers.to_string());
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_texture_tiers(tiers);
        app.dirty = true;
    });
}

/// The texture quality and material maps the settings menu keeps, for a
/// page without a renderer to ask: every tier unless one was chosen.
fn saved_texture_settings() -> (usize, bool) {
    let storage = web_sys::window().and_then(|window| window.local_storage().ok().flatten());
    let read = |key: &str| {
        storage
            .as_ref()
            .and_then(|storage| storage.get_item(key).ok().flatten())
    };
    let tiers = read(TEXTURE_SETTINGS_KEY)
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|tiers| *tiers >= 1)
        .unwrap_or(TEXTURE_TIER_SIDES.len())
        .min(TEXTURE_TIER_SIDES.len());
    let maps = read(MAP_SETTINGS_KEY).is_some_and(|text| text == "1");
    (tiers, maps)
}

/// The material maps list, kept across visits; off unless chosen, as
/// the maps cost frame time and download.
fn wire_maps(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(MAP_SETTINGS_KEY).ok().flatten())
        .is_some_and(|text| text == "1");
    select.set_value(if saved { "1" } else { "0" });
    app.borrow_mut().renderer.set_material_maps(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(MAP_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_material_maps(on);
        app.dirty = true;
    });
}

/// An off/on list, kept across visits under `key`; off unless chosen, as
/// the game's own defaults for these are. `dependents` are the lists that
/// only apply while it is on, disabled while it is off, as the game's
/// options page does.
fn wire_switch(
    app: &Rc<RefCell<App>>,
    select: HtmlSelectElement,
    key: &'static str,
    apply: fn(&mut dyn View, bool),
    dependents: Vec<HtmlSelectElement>,
) {
    wire_switch_default(app, select, key, apply, dependents, false);
}

/// `wire_switch` for a list that is on, not off, until the visitor chooses.
fn wire_switch_default(
    app: &Rc<RefCell<App>>,
    select: HtmlSelectElement,
    key: &'static str,
    apply: fn(&mut dyn View, bool),
    dependents: Vec<HtmlSelectElement>,
    default: bool,
) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(key).ok().flatten())
        .map_or(default, |text| text == "1");
    select.set_value(if saved { "1" } else { "0" });
    apply(&mut *app.borrow_mut().renderer, saved);
    for dependent in &dependents {
        dependent.set_disabled(!saved);
    }

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(key, if on { "1" } else { "0" });
        }
        for dependent in &dependents {
            dependent.set_disabled(!on);
        }
        let app = &mut *target.borrow_mut();
        apply(&mut *app.renderer, on);
        app.dirty = true;
    });
}

/// Disables `select` while any of `parents` is off, as the game's options
/// page does for an option with several dependencies.
fn wire_depends_on_all(select: &HtmlSelectElement, parents: Vec<HtmlSelectElement>) {
    let update = {
        let select = select.clone();
        let parents = parents.clone();
        move || select.set_disabled(parents.iter().any(|parent| parent.value() != "1"))
    };
    update();
    let on_change = Closure::<dyn FnMut()>::new(update);
    for parent in &parents {
        let _ =
            parent.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
    }
    // The controls live as long as the page, so their handlers do too.
    on_change.forget();
}

/// The triplanar list, kept across visits; on unless turned off, as it
/// costs frame time only on the few terrains that use it.
fn wire_triplanar(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(TRIPLANAR_SETTINGS_KEY).ok().flatten())
        .is_none_or(|text| text != "0");
    select.set_value(if saved { "1" } else { "0" });
    app.borrow_mut().renderer.set_triplanar(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(TRIPLANAR_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_triplanar(on);
        app.dirty = true;
    });
}

/// The wind list, kept across visits; on unless turned off, as the game
/// always sways at its highest material quality.
fn wire_wind(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(WIND_SETTINGS_KEY).ok().flatten())
        .is_none_or(|text| text != "0");
    select.set_value(if saved { "1" } else { "0" });
    app.borrow_mut().renderer.set_wind(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let on = list.value() == "1";
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(WIND_SETTINGS_KEY, if on { "1" } else { "0" });
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_wind(on);
        app.dirty = true;
    });
}

/// The shadow list, kept across visits.
fn wire_shadows(app: &Rc<RefCell<App>>, select: HtmlSelectElement) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(SHADOW_SETTINGS_KEY).ok().flatten())
        .and_then(|text| text.parse::<u32>().ok())
        .filter(|size| shadow::SIZES.contains(size))
        .unwrap_or(shadow::DEFAULT_SIZE);
    select.set_value(&saved.to_string());
    app.borrow_mut().renderer.set_shadows(saved);

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(&select, move || {
        let size = list
            .value()
            .parse::<u32>()
            .ok()
            .filter(|size| shadow::SIZES.contains(size))
            .unwrap_or(shadow::DEFAULT_SIZE);
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(SHADOW_SETTINGS_KEY, &size.to_string());
        }
        let app = &mut *target.borrow_mut();
        app.renderer.set_shadows(size);
        app.dirty = true;
    });
}

/// The resolution scale and upscale technique lists, kept across visits;
/// the technique is disabled unless post-processing is on and the scale
/// below 1, as in the game's options.
fn wire_render_scale(
    app: &Rc<RefCell<App>>,
    scale: HtmlSelectElement,
    upscale: HtmlSelectElement,
    postproc: HtmlSelectElement,
) {
    wire_list(
        app,
        &scale,
        RENDER_SCALE_SETTINGS_KEY,
        "1",
        |view, value| {
            view.set_render_scale(value.parse().unwrap_or(1.0));
        },
    );
    wire_list(app, &upscale, UPSCALE_SETTINGS_KEY, "fsr", |view, value| {
        view.set_upscale(match value {
            "bilinear" => Upscale::Bilinear,
            "pixelated" => Upscale::Pixelated,
            _ => Upscale::Fsr,
        });
    });
    let update = {
        let scale = scale.clone();
        let postproc = postproc.clone();
        move || {
            let below = scale.value().parse::<f32>().is_ok_and(|scale| scale < 1.0);
            upscale.set_disabled(postproc.value() != "1" || !below);
        }
    };
    update();
    let on_change = Closure::<dyn FnMut()>::new(update);
    for parent in [&postproc, &scale] {
        let _ =
            parent.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
    }
    // The controls live as long as the page, so their handlers do too.
    on_change.forget();
}

/// A list kept across visits under `key`, `default` until chosen or when
/// the saved value is no longer offered.
fn wire_list(
    app: &Rc<RefCell<App>>,
    select: &HtmlSelectElement,
    key: &'static str,
    default: &str,
    apply: fn(&mut dyn View, &str),
) {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(key).ok().flatten());
    select.set_value(saved.as_deref().unwrap_or(default));
    // An unknown value leaves the list with none selected.
    if select.value().is_empty() {
        select.set_value(default);
    }
    apply(&mut *app.borrow_mut().renderer, &select.value());

    let target = Rc::clone(app);
    let list = select.clone();
    on_change(select, move || {
        let value = list.value();
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(key, &value);
        }
        let app = &mut *target.borrow_mut();
        apply(&mut *app.renderer, &value);
        app.dirty = true;
    });
}

/// The flare lifetime slider (`gui.session.flarelifetime`), kept across
/// visits: how long the minimap shows a flare, 0 to 60 s. The 3D marker
/// always lives 6 s, as in the game.
fn wire_flare_lifetime(app: &Rc<RefCell<App>>, slider: HtmlInputElement, readout: HtmlElement) {
    let in_range = |seconds: &f64| (0.0..=flare::MAX_LIFETIME_S).contains(seconds);
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| {
            storage
                .get_item(flare::LIFETIME_SETTINGS_KEY)
                .ok()
                .flatten()
        })
        .and_then(|text| text.parse::<f64>().ok())
        .filter(in_range)
        .unwrap_or(flare::DEFAULT_LIFETIME_S);
    slider.set_value(&saved.to_string());
    readout.set_text_content(Some(&format!("{saved}")));
    if let Some(flares) = &mut app.borrow_mut().flares {
        flares.set_lifetime(saved);
    }

    let target = Rc::clone(app);
    let input = slider.clone();
    on_input(&slider, move || {
        let seconds = input
            .value()
            .parse::<f64>()
            .ok()
            .filter(in_range)
            .unwrap_or(0.0);
        readout.set_text_content(Some(&format!("{seconds}")));
        if let Some(flares) = &mut target.borrow_mut().flares {
            flares.set_lifetime(seconds);
        }
    });

    // Saved on release only, so a drag does not write storage per step.
    let input = slider.clone();
    on_change(&slider, move || {
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(flare::LIFETIME_SETTINGS_KEY, &input.value());
        }
    });
}

/// The shadow cutoff slider, kept across visits, applied as it is
/// dragged; disabled while shadows are off, as in the game's options.
fn wire_shadow_cutoff(
    app: &Rc<RefCell<App>>,
    slider: HtmlInputElement,
    readout: HtmlElement,
    shadows: &HtmlSelectElement,
) {
    let in_range = |metres: &f32| (shadow::MIN_CUTOFF..=shadow::MAX_CUTOFF).contains(metres);
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(SHADOW_CUTOFF_SETTINGS_KEY).ok().flatten())
        .and_then(|text| text.parse::<f32>().ok())
        .filter(in_range)
        .unwrap_or(shadow::DEFAULT_CUTOFF);
    slider.set_value(&saved.to_string());
    readout.set_text_content(Some(&format!("{saved} m")));
    app.borrow_mut().renderer.set_shadow_cutoff(saved);

    let target = Rc::clone(app);
    let input = slider.clone();
    on_input(&slider, move || {
        let metres = input
            .value()
            .parse::<f32>()
            .ok()
            .filter(in_range)
            .unwrap_or(shadow::DEFAULT_CUTOFF);
        readout.set_text_content(Some(&format!("{metres} m")));
        let app = &mut *target.borrow_mut();
        app.renderer.set_shadow_cutoff(metres);
        app.dirty = true;
    });

    // Saved on release only, so a drag does not write storage per step.
    let input = slider.clone();
    on_change(&slider, move || {
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(SHADOW_CUTOFF_SETTINGS_KEY, &input.value());
        }
    });

    let update = {
        let shadows = shadows.clone();
        move || slider.set_disabled(shadows.value() == "0")
    };
    update();
    let on_shadows = Closure::<dyn FnMut()>::new(update);
    let _ = shadows.add_event_listener_with_callback("change", on_shadows.as_ref().unchecked_ref());
    on_shadows.forget();
}

/// The sharpness slider, kept across visits; usable only while all of
/// `parents` are on, as the game's slider depends on post-processing and
/// sharpening.
fn wire_sharpness(
    app: &Rc<RefCell<App>>,
    slider: HtmlInputElement,
    readout: HtmlElement,
    parents: Vec<HtmlSelectElement>,
) {
    let in_range = |sharpness: &f32| (0.0..=1.0).contains(sharpness);
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(SHARPNESS_SETTINGS_KEY).ok().flatten())
        .and_then(|text| text.parse::<f32>().ok())
        .filter(in_range)
        .unwrap_or(postproc::DEFAULT_SHARPNESS);
    slider.set_value(&saved.to_string());
    readout.set_text_content(Some(&format!("{saved:.2}")));
    app.borrow_mut().renderer.set_sharpness(saved);

    let target = Rc::clone(app);
    let input = slider.clone();
    on_input(&slider, move || {
        let sharpness = input
            .value()
            .parse::<f32>()
            .ok()
            .filter(in_range)
            .unwrap_or(postproc::DEFAULT_SHARPNESS);
        readout.set_text_content(Some(&format!("{sharpness:.2}")));
        let app = &mut *target.borrow_mut();
        app.renderer.set_sharpness(sharpness);
        app.dirty = true;
    });

    // Saved on release only, so a drag does not write storage per step.
    let input = slider.clone();
    on_change(&slider, move || {
        // Best effort: without storage the choice lasts only this visit.
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(SHARPNESS_SETTINGS_KEY, &input.value());
        }
    });

    let update = {
        let parents = parents.clone();
        move || slider.set_disabled(parents.iter().any(|parent| parent.value() != "1"))
    };
    update();
    let on_parent = Closure::<dyn FnMut()>::new(update);
    for parent in &parents {
        let _ =
            parent.add_event_listener_with_callback("change", on_parent.as_ref().unchecked_ref());
    }
    on_parent.forget();
}

fn wire_warmup(app: &Rc<RefCell<App>>) {
    let Some(button) = app
        .borrow()
        .warmup
        .as_ref()
        .map(|warmup| warmup.button().clone())
    else {
        return;
    };
    let target = Rc::clone(app);
    on_click(&button, move || {
        let app = &mut *target.borrow_mut();
        if app.renderer.asset_store().is_some() && app.warmup.is_some() {
            app.start_warmup();
            stored::persist();
        }
    });
}

/// Explains what the page stores and what Warm up is for, on the first
/// visit and then at most once a week.
fn wire_storage_notice(app: &Rc<RefCell<App>>, document: &Document) -> Result<(), String> {
    let notice: HtmlElement = element(document, "storage-notice")?;
    let ok: HtmlButtonElement = element(document, "storage-notice-ok")?;
    let warm: HtmlButtonElement = element(document, "storage-notice-warmup")?;
    let storage = web_sys::window().and_then(|window| window.local_storage().ok().flatten());
    let now = js_sys::Date::now();
    let shown_at = storage
        .as_ref()
        .and_then(|storage| storage.get_item(STORAGE_NOTICE_KEY).ok().flatten())
        .and_then(|text| text.parse::<f64>().ok());
    if shown_at.is_some_and(|at| now - at < STORAGE_NOTICE_INTERVAL_MS) {
        return Ok(());
    }
    // Recorded when shown, not when answered, so a viewer who closes the
    // tab is not asked again on every visit.
    if let Some(storage) = &storage {
        let _ = storage.set_item(STORAGE_NOTICE_KEY, &now.to_string());
    }
    notice.set_hidden(false);
    // Minimal graphics on a first visit, so the page loads on any device;
    // the preset button's handler applies and saves each setting.
    if shown_at.is_none()
        && let Ok(min) = element::<HtmlButtonElement>(document, "preset-min")
    {
        min.click();
    }

    let popup = notice.clone();
    on_click(&ok, move || popup.set_hidden(true));

    let target = Rc::clone(app);
    on_click(&warm, move || {
        notice.set_hidden(true);
        if let Some(warmup) = &mut target.borrow_mut().warmup {
            warmup.request();
        }
        // Here rather than when the run starts: Firefox asks the viewer,
        // and only from a click.
        stored::persist();
    });
    Ok(())
}

fn wire_sound(app: &Rc<RefCell<App>>, window: &web_sys::Window) {
    let controls = {
        let app = app.borrow();
        let Some(sound) = &app.sound else {
            return;
        };
        sound.show();
        (
            sound.button.clone(),
            [
                sound.master.clone(),
                sound.effects.clone(),
                sound.music.clone(),
            ],
        )
    };
    let (button, sliders) = controls;

    let target = Rc::clone(app);
    on_click(&button, move || {
        if let Some(sound) = &mut target.borrow_mut().sound {
            let on = !sound.audio.settings().on;
            sound.changed(on);
        }
    });

    let target = Rc::clone(app);
    let on_input = Closure::<dyn FnMut()>::new(move || {
        if let Some(sound) = &mut target.borrow_mut().sound {
            let on = sound.audio.settings().on;
            sound.changed(on);
        }
    });
    for slider in &sliders {
        slider.set_oninput(Some(on_input.as_ref().unchecked_ref()));
    }
    on_input.forget();

    // Sound left on at the last visit can start only in a gesture.
    let target = Rc::clone(app);
    let on_gesture = Closure::<dyn FnMut()>::new(move || {
        if let Some(sound) = &mut target.borrow_mut().sound {
            sound.audio.gesture();
        }
    });
    for event in ["pointerdown", "keydown"] {
        let _ = window.add_event_listener_with_callback(event, on_gesture.as_ref().unchecked_ref());
    }
    on_gesture.forget();
}

fn load_sound_settings() -> Settings {
    let saved = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(SOUND_SETTINGS_KEY).ok().flatten());
    let mut settings = Settings {
        on: false,
        master: DEFAULT_MASTER_VOLUME,
        effects: DEFAULT_EFFECTS_VOLUME,
        music: DEFAULT_MUSIC_VOLUME,
    };
    if let Some(saved) = saved {
        let fields: Vec<&str> = saved.split(',').collect();
        if let [on, master, effects, music] = fields[..] {
            let volume = |text: &str, default: f32| {
                text.parse::<f32>()
                    .map_or(default, |value| value.clamp(0.0, 1.0))
            };
            settings = Settings {
                on: on == "1",
                master: volume(master, DEFAULT_MASTER_VOLUME),
                effects: volume(effects, DEFAULT_EFFECTS_VOLUME),
                music: volume(music, DEFAULT_MUSIC_VOLUME),
            };
        }
    }
    settings
}

/// Best effort: without storage the settings last only this visit.
fn save_sound_settings(settings: Settings) {
    if let Some(storage) =
        web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    {
        let text = format!(
            "{},{},{},{}",
            u8::from(settings.on),
            settings.master,
            settings.effects,
            settings.music
        );
        let _ = storage.set_item(SOUND_SETTINGS_KEY, &text);
    }
}

/// Whether a mutual ally of `seat` is still in the game, whose vision a
/// defeated seat is shown (D47); the seat's stream has its own stances and
/// the others' towards it, which is all this needs.
fn team_active(players: &[Player], seat: usize) -> bool {
    let ally = |from: usize, to: usize| {
        players.get(from).and_then(|player| player.stances.get(to)) == Some(&Stance::Ally)
    };
    (1..players.len()).any(|p| {
        p != seat && players[p].state == PlayerState::Active && ally(seat, p) && ally(p, seat)
    })
}

/// `CCmpSoundManager::PlaySoundGroup`'s test for the displayed player:
/// `Some(owned)` when it hears the entity's sound. An observer sees all and
/// owns nothing.
fn hears(perspective: Perspective, owner: i32, visibility: u32) -> Option<bool> {
    match perspective {
        Perspective::Observer => Some(false),
        Perspective::Player(player) => perspective
            .hears(visibility)
            .then_some(usize::try_from(owner) == Ok(player)),
    }
}

/// Where a simulation sound is heard from, in metres, and whether the
/// displayed player owns it; `None` when that player does not hear it.
/// `PlaySoundGroupAtPosition` tests nothing, `PlaySoundGroupForPlayer`
/// plays at the origin and is owned only by its player.
fn heard_event(perspective: Perspective, sound: &Sound) -> Option<([f32; 3], bool)> {
    let metres =
        |x: i32, y: i32, z: i32| [x, y, z].map(|value| value as f32 / POSITION_UNITS_PER_METRE);
    match sound.target {
        SoundTarget::Entity {
            owner,
            x,
            z,
            y,
            visibility,
        } => hears(perspective, owner, visibility).map(|owned| (metres(x, y, z), owned)),
        SoundTarget::Position { x, z, y } => Some((metres(x, y, z), false)),
        SoundTarget::Player(player) => {
            let owned = matches!(perspective, Perspective::Player(shown) if usize::try_from(player) == Ok(shown));
            Some(([0.0; 3], owned))
        }
    }
}

/// What music.js would play: the shown player's civ, victory or defeat
/// once decided, battle while `BattleDetection` says so. The session skips
/// the battle poll for observers, who stay at peace on the defaults.
fn music_for(scene: &Scene, perspective: Perspective) -> (&str, MusicKind) {
    let Perspective::Player(id) = perspective else {
        return ("", MusicKind::Peace);
    };
    let Some(player) = scene.players.get(id) else {
        return ("", MusicKind::Peace);
    };
    let kind = match player.state {
        PlayerState::Won => MusicKind::Victory,
        PlayerState::Defeated => MusicKind::Defeat,
        PlayerState::Active if player.battle => MusicKind::Battle,
        PlayerState::Active => MusicKind::Peace,
    };
    (&player.civ, kind)
}

fn page_now() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now())
}

fn wire_playback(app: &Rc<RefCell<App>>) {
    let (play, speed, timeline, live) = {
        let app = app.borrow();
        (
            app.play_button.clone(),
            app.speed_select.clone(),
            app.timeline.clone(),
            app.live_button.clone(),
        )
    };

    let target = Rc::clone(app);
    on_click(&play, move || {
        let app = target.borrow();
        let command = if app.paused {
            COMMAND_PLAY
        } else {
            COMMAND_PAUSE
        };
        app.command(command, 0.0);
    });

    let target = Rc::clone(app);
    on_change(&speed, move || {
        let app = target.borrow();
        if let Ok(speed) = app.speed_select.value().parse::<f64>() {
            app.command(COMMAND_SPEED, speed);
        }
    });

    // While dragging only keyframes are shown; the exact turn is decoded on
    // release (init.md 3).
    let target = Rc::clone(app);
    on_input(&timeline, move || {
        let app = &mut *target.borrow_mut();
        app.dragging = true;
        if let Ok(turn) = app.timeline.value().parse::<f64>() {
            app.command(COMMAND_SCRUB, turn);
        }
    });

    let target = Rc::clone(app);
    on_change(&timeline, move || {
        let app = &mut *target.borrow_mut();
        app.dragging = false;
        if let Ok(turn) = app.timeline.value().parse::<f64>() {
            app.command(COMMAND_SEEK, turn);
        }
    });

    let target = Rc::clone(app);
    on_click(&live, move || {
        target.borrow().command(COMMAND_LIVE, 0.0);
    });

    let (current, popup_current, close) = {
        let app = app.borrow();
        (
            app.match_over.button.clone(),
            app.match_over.popup_button.clone(),
            app.match_over.close_button.clone(),
        )
    };
    let replay = app
        .borrow()
        .match_over
        .replay
        .as_ref()
        .map(|replay| replay.button.clone());
    if let Some(replay) = replay {
        // An attachment: the browser saves it and the page stays.
        on_click(&replay, || {
            if let Some(window) = web_sys::window() {
                let _ = window.location().assign(&replay_url());
            }
        });
    }
    let owner = {
        let app = app.borrow();
        app.match_over.owner.as_ref().map(|owner| {
            (
                owner.new_match.clone(),
                owner.rematch.clone(),
                owner.join.clone(),
                owner.lobby.clone(),
                Rc::clone(&owner.next),
                Rc::clone(&app.match_over.error),
            )
        })
    };
    if let Some((new_match, rematch, join, lobby, next, error)) = owner {
        let target = Rc::clone(&error);
        on_click(&new_match, move || game_menu::new_match(Rc::clone(&target)));
        let target = Rc::clone(&error);
        on_click(&rematch, move || game_menu::rematch(Rc::clone(&target)));
        on_click(&join, move || {
            let id = next.borrow().clone();
            if !id.is_empty()
                && let Some(window) = web_sys::window()
            {
                let _ = window.location().set_href(&format!("/g/{id}"));
            }
        });
        on_click(&lobby, || {
            if let Some(window) = web_sys::window() {
                let _ = window.location().set_href("/");
            }
        });
    }
    let target = Rc::clone(app);
    let on_current = Closure::<dyn FnMut()>::new(move || {
        let app = target.borrow();
        if app.match_over.owner.is_some() {
            let error = Rc::clone(&app.match_over.error);
            drop(app);
            game_menu::new_match(error);
            return;
        }
        if app.match_over.archived {
            // The pathname of a stored match redirects to its own replay;
            // `/` leads to the broadcast or the setup form.
            if let Some(window) = web_sys::window() {
                let _ = window.location().set_href("/");
            }
            return;
        }
        app.command(COMMAND_CURRENT_MATCH, 0.0);
    });
    current.set_onclick(Some(on_current.as_ref().unchecked_ref()));
    popup_current.set_onclick(Some(on_current.as_ref().unchecked_ref()));
    on_current.forget();

    let target = Rc::clone(app);
    on_click(&close, move || {
        target.borrow_mut().match_over.close();
    });

    let copy_link = app.borrow().copy_link.clone();
    if let Some(copy_link) = copy_link {
        let target = Rc::clone(app);
        on_click(&copy_link, move || {
            wasm_bindgen_futures::spawn_local(copy_match_link(Rc::clone(&target)));
        });
    }
}

/// Puts `text` on the clipboard. An insecure origin has no clipboard, and
/// the write itself may be refused; the caller's label then stays as it is.
pub(crate) async fn write_clipboard(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    // Through Reflect: the Clipboard API is not among web-sys's enabled
    // features, and it is one call.
    let navigator = window.navigator();
    let Some(promise) = js_sys::Reflect::get(&navigator, &"clipboard".into())
        .ok()
        .filter(|clipboard| !clipboard.is_undefined())
        .and_then(|clipboard| {
            let function = js_sys::Reflect::get(&clipboard, &"writeText".into())
                .ok()?
                .dyn_into::<js_sys::Function>()
                .ok()?;
            function.call1(&clipboard, &text.into()).ok()
        })
        .and_then(|promise| promise.dyn_into::<js_sys::Promise>().ok())
    else {
        return false;
    };
    JsFuture::from(promise).await.is_ok()
}

/// Copies a link to the match at the playhead; `t` is the clock's seconds.
async fn copy_match_link(app: Rc<RefCell<App>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let (match_id, playhead, path) = {
        let app = app.borrow();
        let path = match &app.link_uuid {
            Some((id, uuid)) if *id == app.scene.match_id => format!("/g/{uuid}"),
            _ => match_base(),
        };
        (app.scene.match_id, app.playhead, path)
    };
    if match_id == 0 {
        return;
    }
    let location = window.location();
    let seconds = (f64::from(playhead) * TURN_MS / 1000.0) as u64;
    let link = format!(
        "{}{path}?t={seconds}",
        location.origin().unwrap_or_default()
    );
    if !write_clipboard(&link).await {
        return;
    }
    let app_ref = &mut *app.borrow_mut();
    let Some(button) = app_ref.copy_link.clone() else {
        return;
    };
    lang::set_text(&button, "Link copied");
    if let Some(timer) = app_ref.copy_link_timer.take() {
        window.clear_timeout_with_handle(timer);
    }
    let target = Rc::downgrade(&app);
    let restore = Closure::once_into_js(move || {
        if let Some(app) = target.upgrade() {
            let mut app = app.borrow_mut();
            app.copy_link_timer = None;
            if let Some(button) = &app.copy_link {
                lang::set_text(button, "Copy link");
            }
        }
    });
    app_ref.copy_link_timer = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(restore.unchecked_ref(), COPIED_MS)
        .ok();
}

/// `/g/<uuid>` when the page is a match's, else empty: what every URL of
/// the match's routes starts with.
pub fn match_base() -> String {
    let pathname = web_sys::window()
        .and_then(|window| window.location().pathname().ok())
        .unwrap_or_default();
    match pathname.strip_prefix("/g/") {
        Some(rest) => format!("/g/{}", rest.split('/').next().unwrap_or_default()),
        None => String::new(),
    }
}

thread_local! {
    static TAB_ID: String = {
        // Not a secret (the cookie is): it only tells this page from
        // another holding the same cookie, so Math.random will do.
        (0..4)
            .map(|_| format!("{:08x}", (js_sys::Math::random() * 4_294_967_296.0) as u32))
            .collect()
    };
}

/// This page's own name for itself (D64), drawn once per page load, so
/// its reconnects keep holding the seat and a second page takes it over.
pub fn tab_id() -> String {
    TAB_ID.with(String::clone)
}

/// The `code` of a socket's close event, read without the `CloseEvent`
/// binding; 0 when there is none.
pub fn close_code(event: &JsValue) -> u16 {
    js_sys::Reflect::get(event, &"code".into())
        .ok()
        .and_then(|code| code.as_f64())
        .map_or(0, |code| code as u16)
}

/// The value of `name` in a `?a=1&b=2` query, undecoded; a caller that
/// needs the text decodes it.
pub fn query_param(search: &str, name: &str) -> Option<String> {
    search
        .trim_start_matches('?')
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

fn connect(app: &Rc<RefCell<App>>) {
    let worker = app.borrow().worker.clone();
    let receiver = Rc::clone(app);
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        let bytes = js_sys::Uint8Array::new(&event.data()).to_vec();
        match bytes.split_first() {
            Some((&POST_SCENE, rest)) => {
                if let Some((turn_ms, message)) = rest.split_first_chunk::<8>() {
                    receive(&receiver, f64::from_le_bytes(*turn_ms), message);
                }
            }
            Some((&POST_DETAIL, message)) => receive_detail(&receiver, message),
            Some((&POST_DISPLACED, _)) => receiver.borrow_mut().stream_displaced = true,
            Some((&POST_HIDDEN, _)) => observers_hidden(&receiver),
            Some((&POST_OBSERVERS_FULL, _)) => {
                receiver.borrow_mut().nothing_to_load = true;
                set_notice("observers-full", true);
            }
            Some((&POST_OBSERVERS_ADMITTED, _)) => set_notice("observers-full", false),
            Some((&POST_FLARE, rest)) => match stream::read_observer_flare(rest) {
                Ok((x, z, name)) => receiver.borrow_mut().accept_flare(0, name, x, z),
                Err(error) => {
                    web_sys::console::error_1(&format!("bad flare envelope: {error}").into())
                }
            },
            Some((&POST_STARTS, rest)) => {
                if let Some(wait_ms) = rest.first_chunk::<4>() {
                    // The frame clock, which the countdown runs on.
                    let now = page_now();
                    let at = now + f64::from(u32::from_le_bytes(*wait_ms));
                    receiver.borrow_mut().stream_start.at = Some(at);
                }
            }
            Some((&POST_LOADING, rest)) => {
                if let Some(&step) = rest.first() {
                    receiver.borrow_mut().worker_loading = step;
                }
            }
            Some((&POST_TERRAIN, rest)) => {
                if let Some((id, resource)) = rest.split_first_chunk::<8>() {
                    receive_terrain(&receiver, u64::from_le_bytes(*id), resource);
                }
            }
            Some((&POST_STATUS, rest)) => {
                let u32_at = |at: usize| {
                    rest.get(at..at + 4)
                        .and_then(|bytes| bytes.try_into().ok())
                        .map(u32::from_le_bytes)
                };
                let (Some(first), Some(newest), Some(playhead), Some(&flags), Some(speed)) = (
                    u32_at(worker::STATUS_FIRST),
                    u32_at(worker::STATUS_NEWEST),
                    u32_at(worker::STATUS_PLAYHEAD),
                    rest.get(worker::STATUS_FLAGS),
                    u32_at(worker::STATUS_SPEED),
                ) else {
                    return;
                };
                let u64_at = |at: usize| {
                    rest.get(at..at + 8)
                        .and_then(|bytes| bytes.try_into().ok())
                        .map(u64::from_le_bytes)
                };
                // The frame clock, which the popup's countdown runs on.
                let now = page_now();
                if let (
                    Some(live),
                    Some(segments),
                    Some(terrain),
                    Some(live_ms),
                    Some(peak_window),
                    Some(detail_live),
                    Some(detail_segments),
                    Some(detail_ms),
                    Some(&detail_on),
                ) = (
                    u64_at(worker::STATUS_LIVE_BYTES),
                    u64_at(worker::STATUS_SEGMENT_BYTES),
                    u64_at(worker::STATUS_TERRAIN_BYTES),
                    u64_at(worker::STATUS_LIVE_MS),
                    u64_at(worker::STATUS_PEAK_WINDOW),
                    u64_at(worker::STATUS_DETAIL_LIVE_BYTES),
                    u64_at(worker::STATUS_DETAIL_SEGMENT_BYTES),
                    u64_at(worker::STATUS_DETAIL_MS),
                    rest.get(worker::STATUS_DETAIL_ON),
                ) {
                    receiver.borrow_mut().stream_bytes = StreamBytes {
                        live,
                        segments,
                        terrain,
                        live_ms: f64::from_bits(live_ms),
                        received_at: now,
                        peak_window,
                        detail_live,
                        detail_segments,
                        detail_ms: f64::from_bits(detail_ms),
                        detail_on: detail_on != 0,
                    };
                }
                receiver.borrow_mut().match_over.show_status(
                    flags,
                    u32_at(worker::STATUS_SWITCH_IN).unwrap_or(0),
                    now,
                );
                receiver.borrow().update_menu();
                // The match over popup takes the offer's place, and the
                // game has nothing left to reload for.
                if let Ok(mut app) = receiver.try_borrow_mut()
                    && app.match_over.ended
                {
                    app.offer_return = None;
                    if let Some(message_box) = &mut app.message_box
                        && message_box.is_offer()
                    {
                        message_box.cancel();
                    }
                }
                receiver.borrow_mut().show_live_delay();
                receiver.borrow_mut().show_status(
                    first,
                    newest,
                    playhead,
                    flags,
                    f32::from_bits(speed),
                );
            }
            _ => {}
        }
    });
    worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The worker lives as long as the page, so its handler does too.
    on_message.forget();

    let on_error = Closure::<dyn FnMut()>::new(|| {
        web_sys::console::error_1(&"stream worker failed".into());
    });
    worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();
}

/// None clears them.
fn receive_detail(app: &Rc<RefCell<App>>, message: &[u8]) {
    let details = &mut app.borrow_mut().scene.details;
    if message.is_empty() {
        *details = Details::default();
    } else if let Err(error) = details.apply(message) {
        web_sys::console::error_1(&format!("bad detail message: {error}").into());
        *details = Details::default();
    }
}

/// Match ids in links are UUID strings; reject anything else before using
/// one in a URL.
fn is_uuid(text: &str) -> bool {
    text.len() == 36 && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Asks for the UUID the Copy link of `match_id` names; once, and a failure
/// leaves the link on the page's own path.
fn fetch_link_uuid(app: std::rc::Weak<RefCell<App>>, match_id: u64) {
    let url = format!("{}/match/{match_id:016x}/uuid", match_base());
    wasm_bindgen_futures::spawn_local(async move {
        let fetched = fetch_bytes(&url).await;
        let Some(app) = app.upgrade() else {
            return;
        };
        match fetched.map(String::from_utf8) {
            Ok(Ok(text)) if is_uuid(&text) => {
                app.borrow_mut().link_uuid = Some((match_id, text));
            }
            Ok(_) => web_sys::console::error_1(&"bad match uuid".into()),
            Err(error) => web_sys::console::error_1(&format!("match uuid: {error}").into()),
        }
    });
}

/// `turn_ms` is the real time per turn when played back, 0 when live.
fn receive(app_rc: &Rc<RefCell<App>>, turn_ms: f64, message: &[u8]) {
    if stream::is_flare(message) {
        receive_flare(app_rc, message);
        return;
    }
    if stream::is_notification(message) {
        receive_notification(app_rc, message);
        return;
    }
    if stream::is_event(message) {
        receive_event(app_rc, message);
        return;
    }
    if stream::is_sim_time(message) {
        match stream::sim_time_micros(message) {
            Ok(micros) => app_rc.borrow_mut().sim_micros = Some(micros),
            Err(error) => {
                web_sys::console::error_1(&format!("bad simulation time: {error}").into());
            }
        }
        return;
    }
    let app = &mut *app_rc.borrow_mut();
    match app.scene.apply(message, app.progress) {
        // Not a turn: nothing moves, the veil only comes or goes.
        Ok(()) if stream::is_pause(message) => {
            app.ledger_at = page_now();
            app.sync_pause()
        }
        // The dots now start where they are drawn, so the new turn plays
        // from 0; a second turn before the next frame starts there too.
        Ok(()) => {
            if stream::is_keyframe(message) {
                app.ledger_at = page_now();
            }
            app.timeline_step(stream::is_keyframe(message), turn_ms);
            app.stream_start.at = None;
            app.progress = 0.0;
            app.turn_arrived = true;
            let match_id = app.scene.match_id;
            if app.copy_link.is_some() && match_id != 0 && app.link_fetch != match_id {
                app.link_fetch = match_id;
                fetch_link_uuid(Rc::downgrade(app_rc), match_id);
            }
            app.scene_changed = true;
            app.renames.extend_from_slice(&app.scene.renames);
            for (revision, reveal) in std::mem::take(&mut app.scene.reveals) {
                if let Some((id, image)) = &mut app.terrain_image
                    && *id == app.scene.terrain_id
                    && image.seat.is_some()
                {
                    match image.apply_reveal(revision, &reveal) {
                        Ok(()) => app.terrain_revealed = true,
                        Err(error) => {
                            web_sys::console::error_1(&format!("bad reveal: {error}").into())
                        }
                    }
                }
            }
            if turn_ms > 0.0 {
                app.turn_interval = turn_ms;
                app.measure_turns = false;
            } else if !app.measure_turns {
                // Back to live: start measuring from the match's speed
                // rather than from the last playback speed.
                app.measure_turns = true;
                app.turn_interval =
                    (TURN_MS / f64::from(app.scene.game_speed)).clamp(TURN_MS_MIN, TURN_MS_MAX);
            }
            app.show_clock();
            app.play_turn_sounds();
            app.sync_pause();
            if app.scene.players_changed {
                app.scene.players_changed = false;
                app.players_changed();
            }
            let terrain_id = app.scene.terrain_id;
            if terrain_id != app.terrain_id {
                app.terrain_id = terrain_id;
                // A new match: the old picture belongs to another map.
                app.renderer.set_terrain(None);
                if let Some(minimap) = &mut app.minimap {
                    minimap.set_terrain(None);
                }
                if let Some(warmup) = &mut app.warmup {
                    warmup.set_terrains(Vec::new());
                }
                match &app.terrain_image {
                    Some((id, image)) if *id == terrain_id => {
                        app.renderer.set_terrain(Some(image));
                        if let Some(minimap) = &mut app.minimap {
                            minimap.set_terrain(Some(image));
                        }
                        if let Some(warmup) = &mut app.warmup {
                            warmup.set_terrains(image.names.clone());
                        }
                        app.dirty = true;
                    }
                    // Not fatal: the dots still work on a plain background.
                    _ if terrain_id != 0 => web_sys::console::error_1(
                        &format!("terrain {terrain_id:016x} was not handed over").into(),
                    ),
                    _ => {}
                }
            }
        }
        // The scene may be half-patched now and every later message would
        // build on it, so stop rather than show a wrong picture.
        Err(error) => {
            web_sys::console::error_1(&format!("bad stream message: {error}").into());
            app.worker.terminate();
        }
    }
}

fn stored_notice_settings() -> notices::Settings {
    notices::Settings {
        tribute: chat::setting(chat::NOTIFY_TRIBUTE_KEY, true),
        barter: chat::setting(chat::NOTIFY_BARTER_KEY, true),
        flare: match chat::choice(
            chat::NOTIFY_FLARE_KEY,
            "always",
            &["never", "observer", "always"],
        ) {
            "never" => notices::FlareSetting::Never,
            "observer" => notices::FlareSetting::Observer,
            _ => notices::FlareSetting::Always,
        },
        phase: match chat::choice(
            chat::NOTIFY_PHASE_KEY,
            "completed",
            &["none", "completed", "all"],
        ) {
            "none" => notices::PhaseSetting::None,
            "all" => notices::PhaseSetting::All,
            _ => notices::PhaseSetting::Completed,
        },
    }
}

/// What the notification formats need of the page: the seat's player (none
/// for an observer), the names and colours.
fn notice_context<'a>(
    scene: &'a Scene,
    palette: &'a [u32],
    settings: notices::Settings,
    seat: Option<u8>,
) -> notices::Context<'a> {
    notices::Context {
        own: seat,
        observer: seat.is_none(),
        names: scene
            .players
            .iter()
            .map(|player| player.name.as_str())
            .collect(),
        palette,
        settings,
    }
}

/// An event the engine's notifications became (kind 7): a chat line,
/// shown to a live viewer only (CONTROL-IMPL.md V105).
fn receive_event(app: &Rc<RefCell<App>>, message: &[u8]) {
    let json = match stream::read_event(message) {
        Ok((_, json)) => json,
        Err(error) => {
            web_sys::console::error_1(&format!("bad event message: {error}").into());
            return;
        }
    };
    let app = &mut *app.borrow_mut();
    if !app.live {
        return;
    }
    let Ok(json) = js_sys::JSON::parse(&json) else {
        return;
    };
    let seat = app
        .uplink
        .as_ref()
        .and_then(Uplink::seat)
        .and_then(|seat| u8::try_from(seat).ok());
    let field = |name: &str| js_sys::Reflect::get(&json, &name.into()).ok();
    // `messages.js` "spy-response": the window takes the answer, and a
    // bribed unit turns the camera to follow it, as vanilla.
    if field("type").and_then(|kind| kind.as_string()).as_deref() == Some("spy-response") {
        let target = field("target")
            .and_then(|target| target.as_f64())
            .map(|target| target as u8);
        let entity = field("entity")
            .and_then(|entity| entity.as_f64())
            .map_or(0, |entity| entity as u32);
        let requester = field("players")
            .and_then(|players| js_sys::Reflect::get(&players, &JsValue::from_f64(0.0)).ok())
            .and_then(|player| player.as_f64())
            .map(|player| player as u8);
        if let Some(window) = &mut app.diplomacy_window
            && let Some(target) = target
        {
            window.spy_response(target);
        }
        if entity != 0 && requester == seat {
            if let Some(window) = &mut app.diplomacy_window {
                window.set_open(false);
            }
            app.pending_follow = Some((entity, page_now() + PENDING_FOLLOW_MS));
        }
        return;
    }
    let Some(notice) = event_notice(app, &json) else {
        return;
    };
    if let Some(chat_window) = &mut app.chat_window {
        chat_window.push_notice(page_now(), notice);
    }
}

/// The line an event (kind 7, or its stored copy) becomes for this page.
fn event_notice(app: &App, json: &JsValue) -> Option<notices::Notice> {
    let seat = app
        .uplink
        .as_ref()
        .and_then(Uplink::seat)
        .and_then(|seat| u8::try_from(seat).ok());
    let ctx = notice_context(&app.scene, &app.palette, app.notice_settings, seat);
    notices::event(json, &ctx)
}

/// A player's flare from the stream: a mutual ally's or, on the observer
/// page, any player's.
fn receive_flare(app: &Rc<RefCell<App>>, message: &[u8]) {
    match stream::read_flare(message) {
        Ok((sender, x, z)) => app.borrow_mut().accept_flare(sender, None, x, z),
        Err(error) => web_sys::console::error_1(&format!("bad flare message: {error}").into()),
    }
}

/// A notification for the seat's player, as the session GUI handles it.
/// Only a live viewer is told, as a flare: a replay of the match already
/// knows the moment.
fn receive_notification(app: &Rc<RefCell<App>>, message: &[u8]) {
    let note = match stream::read_notification(message) {
        Ok(note) => note,
        Err(error) => {
            web_sys::console::error_1(&format!("bad notification message: {error}").into());
            return;
        }
    };
    let app = &mut *app.borrow_mut();
    if !app.live {
        return;
    }
    // `g_NotificationsTypes.attack`; kind 2 (auto-queue) is retired.
    if note.kind == stream::NOTE_ATTACKED {
        let attack = chat_window::Attack {
            target: note.target,
            unit: note.unit,
            x: note.x,
            z: note.z,
        };
        app.last_attack = Some(attack);
        if !app.chat_notify_attack {
            return;
        }
        let attacker = app
            .scene
            .players
            .get(usize::from(note.attacker))
            .map_or("", |player| player.name.as_str());
        // `colorizePlayernameByID`, Gaia's own colour included.
        let color = app
            .palette
            .get(usize::from(note.attacker))
            .copied()
            .unwrap_or(0xFFFF_FFFF);
        if let Some(chat_window) = &mut app.chat_window {
            chat_window.push_attack(
                page_now(),
                note.domestic,
                attacker,
                &panel::css_color(color, 1.0),
                attack,
            );
        }
    }
}

/// The worker hands over a match's terrain before the first keyframe that
/// names it; the scene needs its heightmap to apply that keyframe.
fn receive_terrain(app_rc: &Rc<RefCell<App>>, id: u64, resource: &[u8]) {
    let app = &mut *app_rc.borrow_mut();
    let built = terrain::build(resource).and_then(|image| {
        let ground = Ground::from_image(id, &image)?;
        Ok((image, ground))
    });
    match built {
        Ok((image, ground)) => {
            // A seat's terrain only grows; one the deltas took further is
            // kept.
            let held = |revision: Option<u32>| match (&app.terrain_image, revision) {
                (Some((held, image)), Some(revision)) if *held == id => image
                    .seat
                    .as_ref()
                    .is_some_and(|seat| seat.revision >= revision),
                _ => false,
            };
            if held(image.seat.as_ref().map(|seat| seat.revision)) {
                return;
            }
            app.scene.ground = Some(Rc::new(ground));
            let shown = app.terrain_id == id;
            app.terrain_image = Some((id, image));
            if shown {
                app.terrain_revealed = true;
                app.terrain_rebuilt_at = f64::NEG_INFINITY;
            }
        }
        // The keyframe fails without it, and that stops the stream.
        Err(error) => {
            web_sys::console::error_1(&format!("terrain {id:016x}: {error}").into());
        }
    }
}

async fn load_icons(app: Rc<RefCell<App>>, url: String) {
    let atlas = fetch_bytes(&url)
        .await
        .and_then(|bytes| icons::decode(&bytes).map_err(String::from));
    match atlas {
        Ok(atlas) => {
            let mut app = app.borrow_mut();
            match &mut app.minimap {
                Some(minimap) => minimap.set_icon_atlas(atlas),
                None => app.renderer.set_icon_atlas(atlas),
            }
            app.scene_changed = true;
        }
        // Not fatal: every entity still has its dot.
        Err(error) => web_sys::console::error_1(&format!("icons: {error}").into()),
    }
    let mut app = app.borrow_mut();
    app.interface_pending = app.interface_pending.saturating_sub(1);
}

async fn load_selection_atlas(app: Rc<RefCell<App>>, url: String) {
    match fetch_bytes(&url).await {
        Ok(bytes) => app.borrow_mut().renderer.set_selection_atlas(&bytes),
        // Not fatal: the selection works, only unseen.
        Err(error) => web_sys::console::error_1(&format!("selection.bin: {error}").into()),
    }
    let mut app = app.borrow_mut();
    app.interface_pending = app.interface_pending.saturating_sub(1);
}

/// Bytes a finished fetch of `url`, a path on this origin, moved over the
/// network and its body's size, from its Resource Timing entry; a body the
/// HTTP cache served moves at most the headers of a revalidation.
fn transfer_sizes(url: &str) -> Option<(u64, u64)> {
    let window = web_sys::window()?;
    let performance = window.performance()?;
    let origin = window.location().origin().ok()?;
    let entries = performance.get_entries_by_name(&format!("{origin}{url}"));
    let entry = entries.get(entries.length().checked_sub(1)?);
    let read = |name: &str| js_sys::Reflect::get(&entry, &name.into()).ok()?.as_f64();
    Some((
        read("transferSize")? as u64,
        read("encodedBodySize")? as u64,
    ))
}

/// As `fetch_bytes`, with the value of one response header.
pub(crate) async fn fetch_with_header(
    url: &str,
    header: &str,
) -> Result<(Vec<u8>, Option<String>), String> {
    let window = web_sys::window().ok_or("no window")?;
    let response: Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|_| "request failed")?
        .dyn_into()
        .map_err(|_| "not a response")?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    // Read through JS, as web-sys is not built with its `Headers` feature.
    let value = js_sys::Reflect::get(&response, &"headers".into())
        .ok()
        .and_then(|headers| {
            let get: js_sys::Function = js_sys::Reflect::get(&headers, &"get".into())
                .ok()?
                .dyn_into()
                .ok()?;
            get.call1(&headers, &header.into()).ok()?.as_string()
        });
    let body = response.array_buffer().map_err(|_| "no body")?;
    let buffer = JsFuture::from(body).await.map_err(|_| "body failed")?;
    Ok((js_sys::Uint8Array::new(&buffer).to_vec(), value))
}

async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let window = web_sys::window().ok_or("no window")?;
    let response: Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|_| "request failed")?
        .dyn_into()
        .map_err(|_| "not a response")?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body = response.array_buffer().map_err(|_| "no body")?;
    let buffer = JsFuture::from(body).await.map_err(|_| "body failed")?;
    Ok(js_sys::Uint8Array::new(&buffer).to_vec())
}

fn animate(app: Rc<RefCell<App>>, bench: Option<Rc<RefCell<Bench>>>) {
    let callback: Rc<RefCell<Option<FrameCallback>>> = Rc::new(RefCell::new(None));
    let next = Rc::clone(&callback);
    // The closure holds an Rc to itself, which keeps the loop alive for the
    // lifetime of the page.
    let previous = Cell::new(None);
    *callback.borrow_mut() = Some(Closure::new(move |now: f64| {
        // Between callbacks, which shows a stall the frame's own time
        // leaves out: the browser's work, or a wait on the GPU.
        if let Some(previous) = previous.replace(Some(now)) {
            timing::interval(now - previous);
        }
        app.borrow_mut().frame(now);
        if let Some(bench) = &bench {
            bench.borrow_mut().step(&app, now);
        }
        request_frame(next.borrow().as_ref().unwrap());
    }));
    request_frame(callback.borrow().as_ref().unwrap());
}

fn request_frame(callback: &FrameCallback) {
    if let Some(window) = web_sys::window() {
        let _ = window.request_animation_frame(callback.as_ref().unchecked_ref());
    }
}

/// The canvas's CSS size in device pixels, clamped to what the GPU accepts.
fn canvas_size(canvas: &HtmlCanvasElement, max: u32) -> (u32, u32, f32) {
    let ratio = web_sys::window().map_or(1.0, |window| window.device_pixel_ratio());
    let scale = |css: i32| ((f64::from(css) * ratio).round() as u32).clamp(1, max);
    (
        scale(canvas.client_width()),
        scale(canvas.client_height()),
        ratio as f32,
    )
}

/// A ledger line's pause time and countdown left, in ms, at `elapsed_ms`
/// after the ledger. A charged budget, and a running countdown, advance in
/// real time; both stop at 0.
fn ledger_left(entry: &stream::LedgerEntry, elapsed_ms: f64) -> (f64, f64) {
    let budget = if entry.flags & stream::LEDGER_CHARGED != 0 {
        f64::from(entry.budget_ms) - elapsed_ms
    } else {
        f64::from(entry.budget_ms)
    };
    let countdown = if entry.countdown_ms != 0 {
        f64::from(entry.countdown_ms) - elapsed_ms
    } else {
        0.0
    };
    (budget.max(0.0), countdown.max(0.0))
}

/// m:ss, as the engine's countdowns show a time left.
pub(crate) fn format_minutes(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Game time, `m:ss` or `h:mm:ss`.
fn format_clock(turn: u32) -> String {
    let seconds = (f64::from(turn) * TURN_MS / 1000.0) as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn log(message: &str) {
    web_sys::console::log_1(&message.into());
}
