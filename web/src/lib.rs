//! Browser build of platomon.
//!
//! A plain C ABI (no wasm-bindgen): the page writes a TOML config into the
//! input buffer, calls [`configure`], then calls [`frame`] on every animation
//! frame it decides to draw and reads the text back from the output buffer.
//! Sensors come from [`platomon::sim`], sampled at `poll_hz` like the real
//! collector, so smoothing, peaks, activity and fps behave as on a machine.
//! With a colour gradient on, [`colors_ptr`] / [`colors_len`] give one
//! `0xRRGGBB` (or [`color::NONE`]) per character of the output text.
//!
//! Sound halo ([`sound`]): as in the `platomon-scr` screensaver, a second
//! wireframe of each solid follows the sound level and spectrum. Between full
//! frames the page calls [`halo_frame`] at the display rate, which redraws
//! only the halo over the last rendered picture.

pub mod chiptune;
pub mod sound;

use std::cell::RefCell;

use glam::Vec2;
use platomon::ascii::Ramp;
use platomon::aspect::{self, AspectMode, Viewport};
use platomon::clock::{activity_to_fps, slew_limit};
use platomon::color::{self, ColorBy, ColorMap};
use platomon::config::{Config, SlotSpec};
use platomon::drive::Drives;
use platomon::metrics::{MetricsState, Reading, activity_score};
use platomon::overlay::{HALO_SWINGS, Halo, OverlayOptions, Overlays, TagFont};
use platomon::render::{QualityGovernor, RenderSettings, Renderer, TraceSettings};
use platomon::scene::camera::CameraParams;
use platomon::scene::{AnimParams, Ground, Scene, SlotLayout};
use platomon::sim::{Profile, Sim};
use platomon::ui;
use sound::{SoundHalo, Source};

/// Everything that lives between frames.
pub struct App {
    cfg: Config,
    slots: Vec<SlotSpec>,
    ratio: Option<f32>,
    anim: AnimParams,
    scene: Scene,
    metrics: MetricsState,
    /// Each solid's inputs (size, spin, colour, complexity) over the metrics.
    drives: Drives,
    /// Web-only tag style: block-letter scale with `tag_blocks` (1..=3) and font.
    tag_scale: u8,
    tag_font: TagFont,
    weights: Vec<f32>,
    renderer: Renderer,
    governor: QualityGovernor,
    overlays: Overlays,
    sim: Sim,
    since_sample: f64,
    target: f32,
    activity: f32,
    labels: Vec<String>,
    /// Solid tags (key `t`): one short reading per solid.
    tag_labels: Vec<String>,
    cmap: Option<ColorMap>,
    levels: Vec<f32>,
    text: String,
    /// One colour per char of `text` (newlines included); empty when monochrome.
    colors: Vec<u32>,
    /// The picture's glyphs (`vp.w × vp.h`) and display colours.
    pic_chars: Vec<char>,
    pic_colors: Vec<u32>,
    sound: SoundHalo,
    /// Layout of the last full frame, for halo-only frames.
    last: Option<LastFrame>,
    /// Sound time already advanced by halo-only frames since the last full
    /// frame (so a full frame's `dt` is not counted twice).
    halo_time: f32,
}

/// What a halo-only frame reuses from the last full frame.
struct LastFrame {
    vp: Viewport,
    cols: usize,
    area_h: usize,
    stats: Option<String>,
}

/// Lay the picture out in the `cols × area_h` area (letterbox margins) plus
/// the stats line. `colors` tracks `text` char for char when `pic_colors` is
/// non-empty, and is left empty otherwise.
fn assemble(
    text: &mut String,
    colors: &mut Vec<u32>,
    (chars, pic_colors): (&[char], &[u32]),
    vp: &Viewport,
    (cols, area_h): (usize, usize),
    stats: Option<&str>,
) {
    let colored = !pic_colors.is_empty();
    text.clear();
    colors.clear();
    let none = |colors: &mut Vec<u32>, n: usize| {
        if colored {
            colors.extend(std::iter::repeat_n(color::NONE, n));
        }
    };
    let blank = |text: &mut String, n: usize| text.extend(std::iter::repeat_n(' ', n));
    for _ in 0..vp.y {
        blank(text, cols);
        text.push('\n');
        none(colors, cols + 1);
    }
    for y in 0..vp.h {
        blank(text, vp.x);
        none(colors, vp.x);
        let (lo, hi) = ((y * vp.w).min(chars.len()), ((y + 1) * vp.w).min(chars.len()));
        text.extend(&chars[lo..hi]);
        blank(text, vp.w - (hi - lo));
        text.push('\n');
        if colored {
            let row = pic_colors.get(lo..hi.min(pic_colors.len())).unwrap_or(&[]);
            colors.extend_from_slice(row);
            none(colors, vp.w - row.len() + 1);
        }
    }
    for _ in (vp.y + vp.h)..area_h {
        blank(text, cols);
        text.push('\n');
        none(colors, cols + 1);
    }
    if let Some(line) = stats {
        none(colors, line.chars().count());
        text.push_str(line);
    }
}

fn anim_params(c: &Config) -> AnimParams {
    AnimParams { min_scale: c.min_scale, max_scale: c.max_scale, idle_spin: c.idle_spin, max_spin: c.max_spin }
}

fn camera_params(c: &Config) -> CameraParams {
    CameraParams {
        mode: c.camera,
        period: c.orbit_period,
        dir: c.orbit_dir,
        radius: c.orbit_radius,
        height: c.orbit_height,
        bob: c.orbit_bob,
        seed: c.seed,
        focus_zoom: c.focus_zoom,
        focus_tau: c.focus_tau,
        auto_distance: c.auto_distance,
        fov: c.camera_fov,
    }
}

/// Parse, sanitise and validate a config.
pub fn load(toml: &str) -> Result<(Config, Vec<SlotSpec>, Option<f32>), String> {
    let mut cfg = Config::from_toml(toml)?;
    cfg.sanitize();
    // Split CPU: one solid per core of the simulated machine (not of the
    // computer the page runs on).
    let slots = Config { split_cpu: false, ..cfg.clone() }.resolve_slots()?;
    let slots = if cfg.split_cpu { platomon::config::split_cpu_slots(slots, platomon::sim::CORES) } else { slots };
    let ratio = aspect::parse_aspect(&cfg.aspect)?;
    cfg.color_map().map_err(|e| format!("color: {e}"))?;
    cfg.tag_color.parse::<color::TagColor>().map_err(|e| format!("tag_color: {e}"))?;
    Ok((cfg, slots, ratio))
}

impl App {
    /// Build everything from scratch (scene, camera, metrics history).
    pub fn new(cfg: Config, slots: Vec<SlotSpec>, ratio: Option<f32>, sim: Sim) -> Self {
        let anim = anim_params(&cfg);
        let layout: Vec<SlotLayout> = slots.iter().map(|s| SlotLayout { solid: s.solid, ring: s.ring }).collect();
        let mut scene = Scene::arranged(&layout, &anim, &camera_params(&cfg), &cfg.arrangement(&slots))
            .with_ground(&cfg.ground_params());
        scene.set_dynamic_lights(cfg.dyn_lights as usize, cfg.dyn_motion, &cfg.dyn_light_colors(), cfg.seed.unwrap_or(0));
        scene.dyn_lights.set_look(cfg.dyn_style, cfg.dyn_intensity);
        scene.set_bursting(&SlotSpec::bursting(&slots), cfg.explode_radius);
        let drives = Drives::new(&SlotSpec::drives(&slots), cfg.delta_period);
        let metrics = MetricsState::new(&cfg, drives.sources());
        let weights = drives.weights(&cfg.weights);
        let overlays = Overlays::new(&scene);
        let target = if cfg.fps_invert { cfg.fps_max } else { cfg.fps_min };
        Self {
            anim,
            scene,
            metrics,
            drives,
            tag_scale: 1,
            tag_font: TagFont::Strokes,
            weights,
            renderer: Renderer::new(),
            governor: QualityGovernor::default(),
            overlays,
            sim,
            since_sample: f64::INFINITY, // sample on the first frame
            target,
            activity: 0.0,
            labels: Vec::new(),
            tag_labels: Vec::new(),
            cmap: cfg.color_map().ok().flatten(),
            levels: Vec::new(),
            text: String::new(),
            colors: Vec::new(),
            pic_chars: Vec::new(),
            pic_colors: Vec::new(),
            sound: SoundHalo::default(),
            last: None,
            halo_time: 0.0,
            cfg,
            slots,
            ratio,
        }
    }

    /// Apply the settings that can change without a restart; the rest of
    /// `new` is ignored until the next restart.
    pub fn apply_live(&mut self, new: &Config, ratio: Option<f32>) {
        let c = &mut self.cfg;
        c.fps_min = new.fps_min;
        c.fps_max = new.fps_max;
        c.fps_curve = new.fps_curve;
        c.fps_slew = new.fps_slew;
        c.fps_invert = new.fps_invert;
        c.spp = new.spp;
        c.bounces = new.bounces;
        c.max_steps = new.max_steps;
        c.max_dist = new.max_dist;
        c.adaptive_quality = new.adaptive_quality;
        c.ramp = new.ramp.clone();
        c.char_aspect = new.char_aspect;
        c.exposure = new.exposure;
        c.show_stats = new.show_stats;
        c.aspect = new.aspect.clone();
        c.aspect_mode = new.aspect_mode;
        c.legend = new.legend;
        c.legend_size = new.legend_size;
        c.legend_opacity = new.legend_opacity;
        c.legend_pos = new.legend_pos;
        c.wireframe = new.wireframe;
        c.tags = new.tags;
        c.tag_color = new.tag_color.clone();
        c.tag_blocks = new.tag_blocks;
        c.tag_place = new.tag_place;
        c.dyn_style = new.dyn_style;
        c.dyn_intensity = new.dyn_intensity;
        c.dyn_react = new.dyn_react;
        c.explode_radius = new.explode_radius;
        self.scene.set_bursting(&SlotSpec::bursting(&self.slots), c.explode_radius);
        self.scene.dyn_lights.set_look(c.dyn_style, c.dyn_intensity);
        c.halo_color = new.halo_color;
        c.color = new.color.clone();
        c.color_by = new.color_by;
        c.color_reverse = new.color_reverse;
        c.colors = new.colors;
        c.bg_color = new.bg_color.clone();
        c.tag_fixed_len = new.tag_fixed_len;
        c.far_ground = new.far_ground;
        self.cmap = c.color_map().ok().flatten();
        c.min_scale = new.min_scale;
        c.max_scale = new.max_scale;
        c.idle_spin = new.idle_spin;
        c.max_spin = new.max_spin;
        c.weights = new.weights;
        self.weights = self.drives.weights(&c.weights);
        self.ratio = ratio;
        self.anim = anim_params(c);
        let ground = new.ground_params();
        if ground != c.ground_params() {
            // Z-up world: the floor is the x-y plane.
            let pivot = Vec2::new(self.scene.centroid.x, self.scene.centroid.y);
            self.scene.ground = Ground::new(&ground, pivot);
            c.bg_lum = new.bg_lum;
            c.bg_pattern = new.bg_pattern;
            c.bg_contrast = new.bg_contrast;
            c.bg_scale = new.bg_scale;
            c.bg_scroll = new.bg_scroll;
            c.bg_sway = new.bg_sway;
            c.bg_sway_period = new.bg_sway_period;
            c.bg_rotate = new.bg_rotate;
            c.bg_rotate_period = new.bg_rotate_period;
            c.bg_waves = new.bg_waves;
            c.bg_wave_speed = new.bg_wave_speed;
            c.bg_drops = new.bg_drops;
            c.bg_ripple = new.bg_ripple;
            c.bg_drop_life = new.bg_drop_life;
            c.bg_wind = new.bg_wind;
            c.bg_chop = new.bg_chop;
            c.bg_julia_iter = new.bg_julia_iter;
            c.bg_julia_shape = new.bg_julia_shape;
            c.bg_carpet_levels = new.bg_carpet_levels;
            c.bg_octaves = new.bg_octaves;
            c.bg_roughness = new.bg_roughness;
            c.bg_sectors = new.bg_sectors;
            c.bg_dot_size = new.bg_dot_size;
            c.bg_dot_spacing = new.bg_dot_spacing;
            c.bg_dot_variability = new.bg_dot_variability;
            c.bg_invert_half = new.bg_invert_half;
            c.bg_tri_colors = new.bg_tri_colors;
            c.bg_cell_edge = new.bg_cell_edge;
            c.bg_cell_cycle = new.bg_cell_cycle;
            c.bg_fractal = new.bg_fractal;
            c.bg_zoom = new.bg_zoom;
            c.bg_zoom_rate = new.bg_zoom_rate;
            c.bg_cycle = new.bg_cycle;
            c.bg_sound = new.bg_sound;
            debug_assert_eq!(c.ground_params(), ground, "every ground setting copied");
        }
        self.target = self.target.clamp(c.fps_min, c.fps_max);
        // Halo-only frames wait for a full frame with the new settings.
        self.last = None;
    }

    /// Sound halo settings (see [`set_sound`]).
    pub fn set_sound(&mut self, source: Source, swing: f32, bands: bool) {
        self.sound.configure(source, swing, bands, &self.scene);
    }

    /// Block-letter tag size (1..=3, with `tag_blocks`) and font (index into
    /// [`TagFont::ALL`]-like order: strokes, hash, dots, stars, at, bricks).
    pub fn set_tag_style(&mut self, scale: u8, font: u32) {
        self.tag_scale = scale.clamp(1, 3);
        self.tag_font = match font {
            1 => TagFont::Hash,
            2 => TagFont::Dots,
            3 => TagFont::Stars,
            4 => TagFont::At,
            5 => TagFont::Bricks,
            _ => TagFont::Strokes,
        };
        self.last = None;
    }

    /// Carry on from the app before a restart: solids glide from where they
    /// were to their new places (and shapes); camera, floor, lights and the
    /// sound halo carry on.
    pub fn inherit(&mut self, old: App) {
        self.scene.inherit(&old.scene);
        self.sound = old.sound;
        self.sound.reset_places(&self.scene);
        self.halo_time = 0.0;
    }

    /// Sound tuning (see [`set_sound_tuning`]) and how fast the sound
    /// metrics follow, seconds.
    pub fn set_sound_tuning(&mut self, tuning: platomon::audio::SoundTuning, response: f32) {
        self.sound.tuning = tuning;
        self.metrics.set_sound_response(response);
    }

    pub fn sound(&self) -> &SoundHalo {
        &self.sound
    }

    pub fn sound_mut(&mut self) -> &mut SoundHalo {
        &mut self.sound
    }

    pub fn target_fps(&self) -> f32 {
        self.target
    }

    /// Advance by `dt` seconds and render a `cols × rows` frame into `text`.
    /// `achieved` is the page's measured fps, `last_render` the previous
    /// frame's render time in seconds (drives the quality governor).
    pub fn frame(&mut self, dt: f32, cols: usize, rows: usize, achieved: f32, last_render: f32) -> &str {
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.25) } else { 0.0 };
        // Sensors at poll_hz, like the collector thread.
        self.since_sample += dt as f64;
        let interval = 1.0 / self.cfg.poll_hz as f64;
        if self.since_sample >= interval {
            let elapsed = if self.since_sample.is_finite() { self.since_sample } else { interval };
            let raw = self.sim.sample(elapsed);
            self.metrics.ingest(&raw);
            self.since_sample = 0.0;
        }
        // Sound first: the sound metrics hear it, the floor listens to it, and
        // its per-solid bands are the colour values for `color_by = "sound"`.
        let halo = self.sound.next((dt - std::mem::take(&mut self.halo_time)).max(0.0));
        let heard = self.sound.heard();
        self.metrics.hear(|_| heard, dt);
        self.metrics.tick(dt);
        self.drives.tick(&self.metrics, dt);
        // shape, curvature and truncation: each glides to its setting
        for (i, k) in self.drives.shapes().enumerate() {
            self.scene.aim_kind(i, k);
        }
        for (i, &c) in self.drives.curvatures().iter().enumerate() {
            self.scene.aim_curvature(i, c);
        }
        for (i, &t) in self.drives.truncations().iter().enumerate() {
            self.scene.aim_truncation(i, t);
        }
        let channels = self.drives.channels();
        self.activity = activity_score(channels, &self.weights);
        let a = if self.cfg.fps_invert { 1.0 - self.activity } else { self.activity };
        let want = activity_to_fps(a, self.cfg.fps_min, self.cfg.fps_max, self.cfg.fps_curve);
        self.target = slew_limit(self.target, want, self.cfg.fps_slew, dt).clamp(self.cfg.fps_min, self.cfg.fps_max);
        if heard.is_some() && self.scene.ground.listens() {
            self.scene.ground.hear(self.sound.loud, self.sound.place, dt);
        }
        self.scene.update(channels, &self.anim, dt);
        // Light reactivity: loudness sets the dynamic lights' brightness and
        // pitch their colour (as the screensaver does with its output device).
        let react = self.cfg.dyn_react && self.sound.source != Source::Off && self.scene.dyn_lights.moving() > 0;
        self.scene.dyn_lights.react(react.then_some((self.sound.loud, self.sound.place)));
        if self.cfg.color_by == ColorBy::Sound {
            self.levels.clear();
            self.levels.extend_from_slice(self.sound.colour_levels());
            self.levels.resize(self.scene.solids.len(), 0.0);
        } else {
            self.scene.color_values(self.cfg.color_by, self.drives.color_channels(), &mut self.levels);
        }

        let area_h = rows.saturating_sub(self.cfg.show_stats as usize);
        let vp = aspect::viewport(cols, area_h, self.ratio, self.cfg.aspect_mode, self.cfg.char_aspect);
        let base = RenderSettings {
            spp: self.cfg.spp,
            trace: TraceSettings {
                bounces: self.cfg.bounces,
                max_steps: self.cfg.max_steps,
                max_dist: self.cfg.max_dist,
                ..TraceSettings::default()
            }
            .with_far_ground(self.cfg.far_ground),
            char_aspect: self.cfg.char_aspect,
            fit_aspect: self.ratio,
        };
        if dt > 0.0 {
            self.governor.update(last_render, self.target, dt);
        }
        let rs = if self.cfg.adaptive_quality { self.governor.apply(base) } else { base };
        self.renderer.render(&self.scene, vp.w, vp.h, &rs);

        let readings = self.metrics.readings();
        // Legend and tags: one reading per solid (its first input).
        let per_solid: Vec<&Reading> = self.drives.readings(&self.metrics).into_iter().flatten().collect();
        if self.cfg.legend {
            self.labels.clear();
            let block = self.cfg.legend_size >= 3;
            self.labels.extend(per_solid.iter().map(|r| if block { ui::short_label(r) } else { ui::segment(r) }));
        }
        if self.cfg.tags {
            self.tag_labels.clear();
            self.tag_labels.extend(per_solid.iter().map(|r| ui::short_label(r)));
        }
        let ramp = Ramp::new(&self.cfg.ramp);
        let legend = self.cfg.legend_params();
        let opt = OverlayOptions {
            wireframe: self.cfg.wireframe,
            legend: self.cfg.legend.then_some(&legend),
            labels: &self.labels,
            char_aspect: self.cfg.char_aspect,
            ramp: &ramp,
            exposure: self.cfg.exposure,
            color: self.cmap.as_ref(),
            levels: &self.levels,
            halo,
            halo_factors: self.sound.factors(),
            tags: self.cfg.tags,
            tag_labels: &self.tag_labels,
            tag_ink: self.cfg.tag_ink(self.cmap.as_ref()),
            halo_color: self.cfg.halo_color,
            tag_scale: if self.cfg.tag_blocks { self.tag_scale } else { 0 },
            tag_place: self.cfg.tag_place,
            tag_font: self.tag_font,
            tag_fixed: self.cfg.tag_fixed_len,
        };
        self.pic_chars.clear();
        self.pic_colors.clear();
        if let Some(view) = self.renderer.view() {
            let cells = self.overlays.compose(&view, vp.w, vp.h, &self.scene, &opt);
            self.pic_chars.extend_from_slice(cells.chars);
            if let Some(c) = cells.colors {
                self.pic_colors.extend_from_slice(c);
            }
        }

        let stats = self.cfg.show_stats.then(|| {
            let q = self.governor.level();
            let extra = format!(
                "{} | sim {} {:.0}%",
                if q > 0 && self.cfg.adaptive_quality { format!(" | q-{q}") } else { String::new() },
                self.sim.profile.id(),
                100.0 * self.sim.envelope(self.sim.time())
            );
            ui::stats_line_fit(&readings, achieved, self.target, &extra, cols)
        });
        assemble(
            &mut self.text,
            &mut self.colors,
            (&self.pic_chars, &self.pic_colors),
            &vp,
            (cols, area_h),
            stats.as_deref(),
        );
        self.last = self.renderer.view().is_some().then_some(LastFrame { vp, cols, area_h, stats });
        &self.text
    }

    /// Between full frames: advance the sound by `dt` and redraw only the
    /// halo over the last full frame. `None` when there is nothing to redraw
    /// (halo off, no full frame yet, or no cell changed).
    pub fn halo_frame(&mut self, dt: f32) -> Option<&str> {
        if self.sound.source == Source::Off {
            return None;
        }
        let last = self.last.as_ref()?;
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.25) } else { 0.0 };
        self.halo_time += dt;
        let halo: Option<Halo> = self.sound.next(dt);
        let ramp = Ramp::new(&self.cfg.ramp);
        let legend = self.cfg.legend_params();
        let opt = OverlayOptions {
            wireframe: self.cfg.wireframe,
            legend: self.cfg.legend.then_some(&legend),
            labels: &self.labels,
            char_aspect: self.cfg.char_aspect,
            ramp: &ramp,
            exposure: self.cfg.exposure,
            color: self.cmap.as_ref(),
            levels: &self.levels,
            halo,
            halo_factors: self.sound.factors(),
            tags: self.cfg.tags,
            tag_labels: &self.tag_labels,
            tag_ink: self.cfg.tag_ink(self.cmap.as_ref()),
            halo_color: self.cfg.halo_color,
            tag_scale: if self.cfg.tag_blocks { self.tag_scale } else { 0 },
            tag_place: self.cfg.tag_place,
            tag_font: self.tag_font,
            tag_fixed: self.cfg.tag_fixed_len,
        };
        let view = self.renderer.view()?;
        let vp = last.vp;
        let u = self.overlays.update_halo(&view, vp.w, vp.h, &self.scene, &opt);
        if u.dirty.is_empty() {
            return None;
        }
        self.pic_chars.clear();
        self.pic_chars.extend_from_slice(u.chars);
        self.pic_colors.clear();
        if let Some(c) = u.colors {
            self.pic_colors.extend_from_slice(c);
        }
        assemble(
            &mut self.text,
            &mut self.colors,
            (&self.pic_chars, &self.pic_colors),
            &vp,
            (last.cols, last.area_h),
            last.stats.as_deref(),
        );
        Some(&self.text)
    }

    /// Per-character colours of the last frame's text; empty when monochrome.
    pub fn colors(&self) -> &[u32] {
        &self.colors
    }

    pub fn sim_mut(&mut self) -> &mut Sim {
        &mut self.sim
    }

    pub fn quality(&self) -> u8 {
        self.governor.level()
    }

    pub fn activity(&self) -> f32 {
        self.activity
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    pub fn aspect_mode(&self) -> AspectMode {
        self.cfg.aspect_mode
    }
}

// ------------------------------------------------------------------ C ABI

#[derive(Default)]
struct Host {
    app: Option<App>,
    input: Vec<u8>,
    output: Vec<u8>,
    colors: Vec<u32>,
    message: Vec<u8>,
    sim: Sim,
    /// Sound settings, kept across restarts: source, halo swing, bands.
    sound: (Source, f32, bool),
    /// The rendered chiptune loop and its rate (kept while it plays: the
    /// halo reads it at the page's playback position), and its WAV file
    /// until the page has copied it.
    tune: Vec<f32>,
    tune_rate: f32,
    tune_wav: Vec<u8>,
    tune_window: Vec<f32>,
    /// Sound tuning and the sound metrics' response time, kept across restarts.
    tuning: Option<(platomon::audio::SoundTuning, f32)>,
    /// Tag block scale and font, kept across restarts.
    tag_style: (u8, u32),
    /// Samples written by the page (see [`audio_buffer`]).
    audio: Vec<f32>,
}

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

/// Reserve `len` bytes for the page to write a string into; returns its address.
#[unsafe(no_mangle)]
pub extern "C" fn input_buffer(len: usize) -> *mut u8 {
    HOST.with_borrow_mut(|h| {
        h.input.clear();
        h.input.resize(len, 0);
        h.input.as_mut_ptr()
    })
}

/// Apply the TOML config in the input buffer (`len` bytes). `restart` = 1
/// rebuilds everything; 0 applies only the live settings. Returns 1 on
/// success, 0 on error (the message buffer holds the reason).
#[unsafe(no_mangle)]
pub extern "C" fn configure(len: usize, restart: u32) -> u32 {
    HOST.with_borrow_mut(|h| {
        let n = len.min(h.input.len());
        let text = String::from_utf8_lossy(&h.input[..n]).into_owned();
        match load(&text) {
            Ok((cfg, slots, ratio)) => {
                match h.app.as_mut() {
                    Some(app) if restart == 0 => app.apply_live(&cfg, ratio),
                    _ => {
                        let sim = h.sim.clone();
                        let mut app = App::new(cfg, slots, ratio, sim);
                        if let Some(old) = h.app.take() {
                            app.inherit(old);
                        }
                        let (src, wide, bands) = h.sound;
                        app.set_sound(src, wide, bands);
                        let (scale, font) = h.tag_style;
                        app.set_tag_style(scale, font);
                        if let Some((t, r)) = h.tuning {
                            app.set_sound_tuning(t, r);
                        }
                        h.app = Some(app);
                    }
                }
                h.message.clear();
                1
            }
            Err(e) => {
                h.message = e.into_bytes();
                0
            }
        }
    })
}

/// Simulated load: profile index into [`Profile::ALL`], speed (sim s per s),
/// manual level 0..1, seed. Changing profile or seed restarts the sequence.
#[unsafe(no_mangle)]
pub extern "C" fn set_sim(profile: u32, speed: f64, manual: f64, seed: u32) {
    HOST.with_borrow_mut(|h| {
        let p = Profile::ALL.get(profile as usize).copied().unwrap_or_default();
        let manual = if manual.is_finite() { manual.clamp(0.0, 1.0) } else { 0.5 };
        let speed = if speed.is_finite() { speed.clamp(0.0, 100.0) } else { 1.0 };
        let mut next = h.app.as_ref().map_or(&h.sim, |a| &a.sim).clone();
        if next.profile != p || next.seed() != seed as u64 {
            next = Sim::new(p, speed, seed as u64);
        }
        // Same profile and seed: keep the timeline, change speed / level only.
        next.speed = speed;
        next.manual = manual;
        if let Some(app) = h.app.as_mut() {
            *app.sim_mut() = next.clone();
        }
        h.sim = next;
    })
}

/// Sound halo: `source` 0 = off, 1 = simulated music, 2 = samples from the
/// page ([`audio_push`]); `swing` 0/1/2 = halo size swing ±10/30/60% of the radius;
/// `bands` 1 = each solid follows its own frequency band, 0 = overall level.
#[unsafe(no_mangle)]
pub extern "C" fn set_sound(source: u32, swing: u32, bands: u32) {
    HOST.with_borrow_mut(|h| {
        let swing = HALO_SWINGS[(swing as usize).min(HALO_SWINGS.len() - 1)];
        h.sound = (Source::from_index(source), swing, bands != 0);
        if let Some(app) = h.app.as_mut() {
            app.set_sound(h.sound.0, h.sound.1, h.sound.2);
        }
    })
}

/// Tag style: block-letter `scale` 1..=3 (used with `tag_blocks`) and `font`
/// 0 strokes, 1 hash, 2 dots, 3 stars, 4 at, 5 bricks.
#[unsafe(no_mangle)]
pub extern "C" fn set_tag_style(scale: u32, font: u32) {
    HOST.with_borrow_mut(|h| {
        h.tag_style = (scale.clamp(1, 3) as u8, font);
        if let Some(app) = h.app.as_mut() {
            app.set_tag_style(h.tag_style.0, font);
        }
    })
}

/// Render the [`chiptune`] loop at `rate` Hz as a WAV file for the page's
/// media element; returns its length in bytes (read them at
/// [`chiptune_wav_ptr`], then call [`chiptune_wav_free`]).
#[unsafe(no_mangle)]
pub extern "C" fn chiptune_wav(rate: u32) -> usize {
    HOST.with_borrow_mut(|h| {
        let rate = rate.clamp(8_000, 96_000);
        h.tune = chiptune::render(rate as f32);
        h.tune_rate = rate as f32;
        h.tune_wav = chiptune::wav(&h.tune, rate);
        h.tune_wav.len()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn chiptune_wav_ptr() -> *const u8 {
    HOST.with_borrow(|h| h.tune_wav.as_ptr())
}

/// Drop the WAV bytes (the samples stay for [`chiptune_push`]).
#[unsafe(no_mangle)]
pub extern "C" fn chiptune_wav_free() {
    HOST.with_borrow_mut(|h| h.tune_wav = Vec::new())
}

/// Feed the halo the chiptune samples just before `t` seconds into the loop
/// (the media element's playback position); a negative `t` (paused) feeds
/// silence. Sound source 2 only.
#[unsafe(no_mangle)]
pub extern "C" fn chiptune_push(t: f64) {
    HOST.with_borrow_mut(|h| {
        let Host { app, tune, tune_rate, tune_window, .. } = h;
        let t = if t >= 0.0 { t } else { f64::NAN };
        chiptune::window_at(tune, *tune_rate, t, platomon::audio::FFT_N, tune_window);
        if let Some(app) = app.as_mut() {
            app.sound_mut().set_window(tune_window, *tune_rate);
        }
    })
}

/// Free the chiptune samples (when another source is chosen).
#[unsafe(no_mangle)]
pub extern "C" fn chiptune_stop() {
    HOST.with_borrow_mut(|h| {
        h.tune = Vec::new();
        h.tune_wav = Vec::new();
    })
}

/// Sound tuning, applied before the halo, the lights, the floor and the sound
/// metrics follow the sound: `gain` (sensitivity, ×), a gate `gate_db`
/// decibels below full scale (0 = none), the bass / mid / treble levels (×),
/// and the sound metrics' response time `response_ms`.
#[unsafe(no_mangle)]
pub extern "C" fn set_sound_tuning(gain: f32, gate_db: u32, bass: f32, mid: f32, treble: f32, response_ms: u32) {
    HOST.with_borrow_mut(|h| {
        let ok = |v: f32, hi: f32| if v.is_finite() { v.clamp(0.0, hi) } else { 1.0 };
        let t = platomon::audio::SoundTuning {
            gain: ok(gain, 20.0),
            gate: platomon::audio::SoundTuning::gate_of_db(gate_db.min(90) as u8),
            parts: [ok(bass, 4.0), ok(mid, 4.0), ok(treble, 4.0)],
        };
        let response = response_ms.clamp(1, 5000) as f32 / 1000.0;
        h.tuning = Some((t, response));
        if let Some(app) = h.app.as_mut() {
            app.set_sound_tuning(t, response);
        }
    })
}

/// Reserve room for `len` f32 samples for [`audio_push`]; returns the address.
#[unsafe(no_mangle)]
pub extern "C" fn audio_buffer(len: usize) -> *mut f32 {
    HOST.with_borrow_mut(|h| {
        h.audio.clear();
        h.audio.resize(len.min(1 << 16), 0.0);
        h.audio.as_mut_ptr()
    })
}

/// Hand the page's latest `len` mono samples at `rate` Hz to the halo
/// (source 2 only). Call before each frame / halo frame.
#[unsafe(no_mangle)]
pub extern "C" fn audio_push(len: usize, rate: f32) {
    HOST.with_borrow_mut(|h| {
        let Host { app, audio, .. } = h;
        if let Some(app) = app.as_mut() {
            let n = len.min(audio.len());
            app.sound_mut().set_window(&audio[..n], rate);
        }
    })
}

/// Halo-only frame between full frames; returns the text length in the
/// output buffer, or 0 when the screen does not need repainting.
#[unsafe(no_mangle)]
pub extern "C" fn halo_frame(dt: f32) -> usize {
    HOST.with_borrow_mut(|h| {
        let Host { app, output, colors, .. } = h;
        let Some(app) = app.as_mut() else { return 0 };
        let Some(s) = app.halo_frame(dt) else { return 0 };
        output.clear();
        output.extend_from_slice(s.as_bytes());
        colors.clear();
        colors.extend_from_slice(app.colors());
        output.len()
    })
}

/// Sound meter: 0 = raw peak, 1 = bass-weighted spectrum level, 2 = halo
/// size (x radius), 3 = halo luminosity; 0 when off.
#[unsafe(no_mangle)]
pub extern "C" fn sound_info(what: u32) -> f32 {
    HOST.with_borrow(|h| {
        let Some(s) = h.app.as_ref().map(App::sound) else { return 0.0 };
        let halo = s.last();
        match what {
            0 => s.meter.0,
            1 => s.meter.1,
            2 => halo.map_or(0.0, |x| x.factor),
            3 => halo.map_or(0.0, |x| x.lum),
            _ => 0.0,
        }
    })
}

/// Advance and render one frame; returns the text length in the output buffer.
#[unsafe(no_mangle)]
pub extern "C" fn frame(dt: f32, cols: u32, rows: u32, achieved: f32, last_render: f32) -> usize {
    HOST.with_borrow_mut(|h| {
        let Host { app, output, colors, .. } = h;
        output.clear();
        colors.clear();
        if let Some(app) = app.as_mut() {
            let s = app.frame(dt, cols.min(1000) as usize, rows.min(500) as usize, achieved, last_render);
            output.extend_from_slice(s.as_bytes());
            colors.extend_from_slice(app.colors());
        }
        output.len()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn output_ptr() -> *const u8 {
    HOST.with_borrow(|h| h.output.as_ptr())
}

/// Per-character colours of the last frame (`0xRRGGBB`, `0xFFFFFFFF` = default).
#[unsafe(no_mangle)]
pub extern "C" fn colors_ptr() -> *const u32 {
    HOST.with_borrow(|h| h.colors.as_ptr())
}

/// Number of entries at [`colors_ptr`]: the text's char count, or 0 when monochrome.
#[unsafe(no_mangle)]
pub extern "C" fn colors_len() -> usize {
    HOST.with_borrow(|h| h.colors.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn message_ptr() -> *const u8 {
    HOST.with_borrow(|h| h.message.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn message_len() -> usize {
    HOST.with_borrow(|h| h.message.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn target_fps() -> f32 {
    HOST.with_borrow(|h| h.app.as_ref().map_or(30.0, App::target_fps))
}

#[unsafe(no_mangle)]
pub extern "C" fn quality() -> u32 {
    HOST.with_borrow(|h| h.app.as_ref().map_or(0, |a| a.quality() as u32))
}

#[unsafe(no_mangle)]
pub extern "C" fn activity() -> f32 {
    HOST.with_borrow(|h| h.app.as_ref().map_or(0.0, App::activity))
}

/// Current simulated overall load, 0..1.
#[unsafe(no_mangle)]
pub extern "C" fn sim_load() -> f64 {
    HOST.with_borrow(|h| {
        let s = h.app.as_ref().map_or(&h.sim, |a| &a.sim);
        s.envelope(s.time())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(toml: &str) -> App {
        let (c, s, r) = load(toml).unwrap();
        App::new(c, s, r, Sim::new(Profile::Cycle, 4.0, 1))
    }

    #[test]
    fn renders_frames_of_the_requested_size() {
        let mut a = app("show_stats = true\nlegend = true\nwireframe = true\n");
        for _ in 0..20 {
            let t = a.frame(1.0 / 30.0, 80, 24, 30.0, 0.01).to_string();
            let lines: Vec<&str> = t.split('\n').collect();
            assert_eq!(lines.len(), 24, "{t}");
            assert!(lines[..23].iter().all(|l| l.chars().count() == 80));
            assert!(lines[23].contains("sim cycle"), "{}", lines[23]);
        }
    }

    #[test]
    fn live_changes_keep_the_scene_and_restart_rebuilds() {
        let mut a = app("");
        a.frame(0.1, 60, 20, 10.0, 0.01);
        let angles = a.scene.angles.clone();
        let (c, _, r) = load("fps_invert = true\nbg_lum = 0.0\nshow = [\"cpu\"]\n").unwrap();
        a.apply_live(&c, r);
        assert!(a.cfg.fps_invert && !a.scene.ground.enabled);
        assert_eq!(a.slot_count(), 5, "show needs a restart");
        assert_eq!(a.scene.angles, angles);
    }

    #[test]
    fn inverted_fps_rises_when_idle() {
        let (c, s, r) = load("fps_invert = true\nfps_slew = 1000.0\n").unwrap();
        let mut a = App::new(c, s, r, Sim::new(Profile::Idle, 1.0, 1));
        for _ in 0..60 {
            a.frame(0.1, 40, 12, 10.0, 0.001);
        }
        assert!(a.target_fps() > 100.0, "target {}", a.target_fps());
    }

    #[test]
    fn bad_config_reports_error() {
        assert!(load("show = [\"cpu-fan\"]").unwrap_err().contains("unknown metric"));
        assert!(load("nope = 1").is_err());
        assert!(load("color = \"plaid\"").unwrap_err().contains("unknown gradient"));
        assert!(load("layout = \"cube\"").is_err());
        assert!(load("tag_color = \"plaid\"").unwrap_err().contains("tag_color"));
    }

    #[test]
    fn colours_track_the_text_char_for_char() {
        let mut a = app("show_stats = true\nlegend = true\naspect = \"square\"\n");
        a.frame(0.1, 70, 20, 10.0, 0.01);
        assert!(a.colors().is_empty(), "monochrome by default");
        for toml in [
            "color = \"inferno\"\nshow_stats = true\naspect = \"square\"\nlegend = true\n",
            "color = \"traffic\"\ncolor_by = \"load\"\ncolor_depth = \"256\"\nshow_stats = true\n",
        ] {
            let (c, _, r) = load(toml).unwrap();
            a.apply_live(&c, r);
            for _ in 0..3 {
                let t = a.frame(0.1, 70, 20, 10.0, 0.01).to_string();
                assert_eq!(a.colors().len(), t.chars().count(), "{toml}");
                assert!(a.colors().iter().any(|&c| c != color::NONE), "{toml}");
                for (ch, &c) in t.chars().zip(a.colors()) {
                    if ch == '\n' {
                        assert_eq!(c, color::NONE);
                    }
                }
            }
        }
    }

    #[test]
    fn sphere_layout_and_focus_camera_render() {
        let mut a = app("layout = \"sphere\"\ncamera = \"focus\"\nfocus_zoom = 0.9\nshow = [\"cpu\", \"ram\", \"gpu\"]\n");
        for _ in 0..30 {
            let t = a.frame(1.0 / 30.0, 80, 24, 30.0, 0.01);
            assert_eq!(t.lines().count(), 24);
        }
        assert_eq!(a.cfg.layout, platomon::scene::Layout::Sphere);
    }

    #[test]
    fn sound_halo_draws_and_halo_frames_redraw_it() {
        let mut a = app("show_stats = true\nlegend = true\n");
        a.set_sound(Source::Off, HALO_SWINGS[0], true);
        let quiet = a.frame(0.1, 100, 30, 10.0, 0.01).to_string();
        assert!(a.halo_frame(0.016).is_none(), "halo off: nothing to redraw");
        a.set_sound(Source::Sim, HALO_SWINGS[1], true);
        let mut changed = 0;
        let mut sizes = Vec::new();
        for i in 0..40 {
            let t = if i % 8 == 0 {
                a.frame(0.1, 100, 30, 10.0, 0.01).to_string()
            } else {
                match a.halo_frame(1.0 / 60.0) {
                    Some(t) => {
                        changed += 1;
                        t.to_string()
                    }
                    None => continue,
                }
            };
            assert_eq!(t.split('\n').count(), 30, "same layout");
            let bad: Vec<_> = t.lines().enumerate().filter(|(_, l)| l.chars().count() != 100).map(|(i, l)| (i, l.chars().count())).collect();
            assert!(bad.iter().all(|&(i, _)| i == 29), "{bad:?}");
            sizes.push(a.sound().last().unwrap().factor);
        }
        assert!(changed > 0, "halo-only frames repaint");
        assert_ne!(a.frame(0.1, 100, 30, 10.0, 0.01), quiet, "halo visible");
        let (lo, hi) = sizes.iter().fold((f32::MAX, f32::MIN), |(l, h), &v| (l.min(v), h.max(v)));
        assert!(lo >= 0.9 && hi <= 1.5 && hi > lo, "±30% swing range {lo}..{hi}");
        assert_eq!(a.sound().factors().len(), 5, "one size per solid by frequency");
    }

    #[test]
    fn host_samples_drive_the_halo() {
        let mut a = app("");
        a.set_sound(Source::Host, HALO_SWINGS[0], false);
        let rate = 48_000.0;
        let tone: Vec<f32> = (0..4096).map(|i| 0.8 * (std::f32::consts::TAU * 60.0 * i as f32 / rate).sin()).collect();
        for _ in 0..20 {
            a.sound_mut().set_window(&tone, rate);
            a.frame(0.05, 60, 20, 20.0, 0.01);
        }
        let s = a.sound();
        assert!(s.meter.0 > 0.7, "peak {:?}", s.meter);
        assert!(s.meter.1 > 0.3, "60 Hz counts as bass {:?}", s.meter);
        assert!(s.last().unwrap().factor > 1.2 && s.factors().is_empty());
    }

    #[test]
    fn sound_metrics_bounce_fractal_explode_cameras() {
        // Sound metrics follow the page's sound; a gate above it silences them.
        let toml = "show = [\"sound\", \"sound-bass\", \"sound-treble\", \"sound-pitch\"]\nshow_stats = true\n";
        let mut a = app(toml);
        a.set_sound(Source::Sim, HALO_SWINGS[0], true);
        for _ in 0..40 {
            a.frame(0.05, 80, 24, 20.0, 0.01);
        }
        let levels: Vec<f32> = a.drives.channels().iter().map(|c| c.level).collect();
        assert!(levels.iter().all(|&l| l > 0.0), "sound metrics hear the track: {levels:?}");
        let gate = platomon::audio::SoundTuning { gate: 2.0, ..Default::default() };
        a.set_sound_tuning(gate, 0.05);
        for _ in 0..60 {
            a.frame(0.05, 80, 24, 20.0, 0.01);
        }
        let gated: Vec<f32> = a.drives.channels().iter().take(3).map(|c| c.level).collect();
        assert!(gated.iter().all(|&l| l < 0.05), "gated: {gated:?}");
        // Bounce layout, fractal floor zooming and pulsing with the sound, an
        // exploding solid, looping cameras with a wide field of view.
        for cam in ["pendulum", "figure8", "swoop", "ellipse"] {
            let toml = format!(
                "layout = \"bounce\"\nbounce_mode = \"wave\"\ncamera = \"{cam}\"\ncamera_fov = 60.0\nbg_pattern = \"fractal\"\n\
                 bg_fractal = \"mandelbrot\"\nbg_zoom = true\nbg_sound = \"pulse\"\nexplode_radius = 1.0\n\
                 bindings = [\"auto|cpu@explode|cpu|off|off\", \"auto|ram|ram|off|off\"]\n"
            );
            let mut b = app(&toml);
            b.set_sound(Source::Sim, HALO_SWINGS[0], true);
            for _ in 0..8 {
                assert_eq!(b.frame(0.1, 80, 24, 10.0, 0.01).lines().count(), 24, "{cam}");
            }
            assert!(b.scene.ground.listens(), "the floor listens");
            assert_eq!(platomon::config::SlotSpec::bursting(&b.slots), [true, false]);
        }
    }

    #[test]
    fn lights_shapes_sensors_and_gliding_restarts() {
        // Solar layout with a sun, three reactive dynamic lights, curved and
        // truncated solids, the Voronoi floor.
        let toml = "layout = \"solar\"\nsolar_sun = true\ndyn_lights = 3\ndyn_react = true\ncurvature = 4.0\ntruncation = 0.4\n\
                    bg_pattern = \"voronoi\"\nshow_stats = true\ntags = true\n";
        let mut a = app(toml);
        a.set_sound(Source::Sim, HALO_SWINGS[0], true);
        for _ in 0..20 {
            let t = a.frame(0.05, 100, 30, 20.0, 0.01).to_string();
            assert_eq!(t.split('\n').count(), 30);
        }
        assert!(a.scene.dyn_lights.moving() >= 3, "dynamic lights: {}", a.scene.dyn_lights.moving());
        assert!(a.sound().loud > 0.0, "loudness drives the lights");
        // Simulated sensors and per-core CPU read as metrics.
        let mut b = app("show = [\"cpu-temp\", \"gpu-freq\", \"cpu-volt\", \"disk-temp\", \"cpu:3\"]\nshow_stats = true\n");
        for _ in 0..12 {
            b.frame(0.25, 100, 30, 4.0, 0.01);
        }
        let r = b.metrics.readings();
        assert!(r.iter().take(4).all(|x| x.value.is_some()), "{:?}", r.iter().map(|x| x.value).collect::<Vec<_>>());
        assert!(r[4].pct.is_some(), "cpu:3");
        let (c, s, _) = load("split_cpu = true\nshow = [\"cpu\", \"ram\"]\n").unwrap();
        assert_eq!(s.len(), platomon::sim::CORES + 1, "one solid per simulated core, plus ram ({})", c.split_cpu);
        // A restart carries the scene on: solids keep their turn.
        let mut h = app("");
        h.frame(0.5, 60, 20, 10.0, 0.01);
        let angles = h.scene.angles.clone();
        let (c, s, r) = load("layout = \"line\"\n").unwrap();
        let mut next = App::new(c, s, r, Sim::new(Profile::Cycle, 4.0, 1));
        next.inherit(h);
        assert_eq!(next.scene.angles, angles);
    }

    #[test]
    fn v14_colour_cameras_and_floor() {
        // Sound colouring follows each solid's own band of the simulated track.
        let mut a = app("color = \"viridis\"\ncolor_by = \"sound\"\ncolors = 64\nshow_stats = true\n");
        a.set_sound(Source::Sim, HALO_SWINGS[2], true);
        for _ in 0..10 {
            let t = a.frame(0.1, 80, 24, 10.0, 0.01).to_string();
            assert_eq!(a.colors().len(), t.chars().count());
        }
        assert_eq!(a.levels.len(), 5);
        assert!(a.levels.iter().any(|&l| l > 0.0), "{:?}", a.levels);
        assert_eq!(a.cmap.as_ref().map(|m| m.size), Some(64));
        // Tilt / resonance cameras with auto distance, the extended floor and a
        // background gradient of its own.
        for cam in ["tilt", "resonance"] {
            let toml = format!("camera = \"{cam}\"\nauto_distance = true\nfar_ground = true\nbg_color = \"ice\"\ntags = true\ntag_fixed_len = true\n");
            let mut b = app(&toml);
            for _ in 0..5 {
                assert_eq!(b.frame(0.2, 80, 24, 10.0, 0.01).lines().count(), 24, "{cam}");
            }
            assert!(!b.colors().is_empty(), "background coloured on its own");
        }
        assert!(load("bg_color = \"plaid\"").is_err());
        assert!(load("color_depth = \"256\"").is_ok(), "old key ignored");
    }

    #[test]
    fn tags_and_quasicrystal_render() {
        let mut a = app("tags = true\ntag_blocks = false\nshow_stats = true\nbg_pattern = \"quasicrystal\"\nbg_waves = 9\n");
        let plain = {
            let mut b = app("show_stats = true\nbg_pattern = \"quasicrystal\"\nbg_waves = 9\n");
            b.set_sound(Source::Off, HALO_SWINGS[0], true);
            b.frame(0.1, 120, 40, 10.0, 0.01).to_string()
        };
        a.set_sound(Source::Off, HALO_SWINGS[0], true);
        let t = a.frame(0.1, 120, 40, 10.0, 0.01).to_string();
        assert_eq!(t.split('\n').count(), 40);
        assert!(t.lines().take(39).any(|l| l.contains("CPU")), "a tag names its metric");
        assert!(!plain.lines().take(39).any(|l| l.contains("CPU")));
        let (c, _, r) = load("tags = true\ncolor = \"viridis\"\ntag_color = \"#ff0000\"\nbg_pattern = \"quasicrystal\"\nbg_wave_speed = 0.0\n").unwrap();
        a.apply_live(&c, r);
        assert_eq!((a.cfg.tag_color.as_str(), a.cfg.bg_wave_speed), ("#ff0000", 0.0));
        a.frame(0.1, 120, 40, 10.0, 0.01);
        assert!(!a.colors().is_empty());
    }

}
