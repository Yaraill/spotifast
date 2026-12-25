//! The full screen player: the playing cover large in the middle, its song
//! and progress beneath, and soft lights in the cover's colours drifting
//! slowly behind.
//!
//! The buttons and the pointer go once the pointer rests, leaving the cover,
//! the song and its progress. The lights move only while music plays, and
//! hold still when the desktop asks for less motion.

use egui::{Align, Align2, Color32, Frame, Layout, Rect, UiBuilder, pos2, vec2};

use super::{player_bar, widgets};
use crate::app::{App, NowPlaying};
use crate::i18n::gettext;
use crate::model::Action;
use crate::theme::{self, Icon};

/// What the lights drift over: near black, so they set the mood alone.
const BASE: Color32 = Color32::from_rgb(0x0a, 0x0a, 0x0e);
/// The most frames a second the lights ask for. They cross the window over
/// tens of seconds, so more would only cost power.
const LIGHTS_FPS: u32 = 30;
/// The longest step the lights take at once, so they never jump after a
/// pause between frames.
const LONGEST_STEP: f64 = 0.1;
/// How long the lights take to turn to the next cover's colours.
const COLOUR_FADE_SECONDS: f32 = 1.2;
/// How long the controls stay after the pointer last moved.
const CONTROLS_SECONDS: f64 = 3.0;
/// How long they take to come and go.
const CONTROLS_FADE_SECONDS: f32 = 0.25;
/// The buttons' size over the player bar's.
const BUTTON_SCALE: f32 = 1.35;

/// What the view keeps between frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Memory {
    /// How long the lights have drifted, in seconds of music.
    drifted: f64,
    /// When the last frame was drawn, for the next step.
    drawn_at: f64,
    /// The pass that drew it: a gap means the view was away.
    drawn_in: u64,
    /// Where the pointer was, to tell when it moves or comes back.
    pointer: Option<egui::Pos2>,
    /// Until when the controls stay.
    controls_until: f64,
    /// The colours of the last cover that gave any, kept while the next
    /// cover's are being read.
    colours: [Color32; LIGHTS.len()],
}

/// One drifting light: where it rests, how far it strays and how wide it is,
/// as fractions of the window; how long its way round takes, in seconds
/// across and down; and how bright it is at its centre.
struct Light {
    rest: [f32; 2],
    stray: [f32; 2],
    radii: [f32; 2],
    period: [f64; 2],
    strength: f32,
}

/// The periods share no common beat, so the picture never seems to repeat.
const LIGHTS: [Light; 4] = [
    Light {
        rest: [0.22, 0.20],
        stray: [0.16, 0.14],
        radii: [0.62, 0.78],
        period: [37.0, 29.0],
        strength: 0.55,
    },
    Light {
        rest: [0.82, 0.30],
        stray: [0.13, 0.18],
        radii: [0.56, 0.74],
        period: [31.0, 43.0],
        strength: 0.48,
    },
    Light {
        rest: [0.72, 0.92],
        stray: [0.20, 0.10],
        radii: [0.64, 0.66],
        period: [47.0, 33.0],
        strength: 0.46,
    },
    Light {
        rest: [0.12, 0.88],
        stray: [0.11, 0.16],
        radii: [0.50, 0.62],
        period: [41.0, 53.0],
        strength: 0.42,
    },
];

impl Light {
    /// Where its centre is after drifting for `seconds`.
    fn center(&self, index: usize, seconds: f64) -> [f32; 2] {
        // Each light starts elsewhere on its way, so they don't set off
        // together.
        let start = index as f64 * 1.7;
        let along = |axis: usize| {
            let turn = seconds / self.period[axis] * std::f64::consts::TAU;
            (turn + start + axis as f64 * 0.9).sin() as f32
        };
        [
            self.rest[0] + self.stray[0] * along(0),
            self.rest[1] + self.stray[1] * along(1),
        ]
    }
}

/// How far the lights have drifted by a frame at `now`, after one at `last`.
fn drift(drifted: f64, last: f64, now: f64, moving: bool) -> f64 {
    if moving {
        drifted + (now - last).clamp(0.0, LONGEST_STEP)
    } else {
        drifted
    }
}

/// A colour for each light, going round `colours` when they are fewer.
fn spread(colours: &[Color32]) -> Option<[Color32; LIGHTS.len()]> {
    (!colours.is_empty()).then(|| std::array::from_fn(|index| colours[index % colours.len()]))
}

/// The lights' colours, from the playing cover's or, without those, the
/// theme's accent. A cover with any hue lights the room in its hues alone,
/// since its greys would only wash them out, and one with a single hue gets
/// the two beside it for company. A cover in black and white stays grey.
fn light_colours(art: Option<&[[u8; 3]]>, accent: Color32) -> Vec<Color32> {
    use egui::ecolor::Hsva;
    let hues: Vec<[u8; 3]> = art
        .into_iter()
        .flatten()
        .copied()
        .filter(|&rgb| crate::images::has_hue(rgb))
        .collect();
    if hues.is_empty() {
        return player_bar::vis_colours(art, accent, true);
    }
    let mut colours = player_bar::vis_colours(Some(&hues), accent, true);
    if let [only] = colours[..] {
        for turn in [1.0 / 14.0, -1.0 / 14.0] {
            let mut beside = Hsva::from(only);
            beside.h = (beside.h + turn).rem_euclid(1.0);
            colours.push(beside.into());
        }
    }
    colours
}

/// The frames a second the lights ask for, given what visualizers may draw:
/// `None` while nobody can see them, and 0 is the display's own rate.
fn lights_fps(visualisers: Option<u32>) -> Option<u32> {
    visualisers.map(|rate| match rate {
        0 => LIGHTS_FPS,
        rate => rate.min(LIGHTS_FPS),
    })
}

/// Where everything sits in the window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Places {
    cover: Rect,
    /// The title and the artists.
    words: Rect,
    progress: egui::Pos2,
    progress_width: f32,
    buttons: egui::Pos2,
    /// The title's size.
    title: f32,
}

/// The cover as large as the window lets it be with the song under it, the
/// whole centred as one block.
fn places(window: Rect) -> Places {
    const COVER_GAP: f32 = 30.0;
    const PROGRESS_GAP: f32 = 24.0;
    const BUTTONS_GAP: f32 = 42.0;
    let side = (window.height() * 0.54)
        .min(window.height() - 290.0)
        .min(window.width() * 0.72)
        .clamp(140.0, 760.0);
    let title = if side >= 420.0 { 32.0 } else { 24.0 };
    let words = title * 1.35 + 6.0 + 24.0;
    let half_buttons = 18.0 * BUTTON_SCALE;
    let height = side + COVER_GAP + words + PROGRESS_GAP + BUTTONS_GAP + half_buttons;
    let center = window.center().x;
    let top = window.center().y - height / 2.0;
    let cover = Rect::from_min_size(pos2(center - side / 2.0, top), vec2(side, side));
    // The words and the progress may be wider than a small cover.
    let width = side.max(460.0).min(window.width() - 48.0);
    let words = Rect::from_min_size(
        pos2(center - width / 2.0, cover.bottom() + COVER_GAP),
        vec2(width, words),
    );
    let progress = pos2(center, words.bottom() + PROGRESS_GAP);
    Places {
        cover,
        words,
        progress,
        // Room for the times at either end.
        progress_width: width - 96.0,
        buttons: pos2(center, progress.y + BUTTONS_GAP),
        title,
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let saved = app.begin_effective_palette(ui);
    // Dark whatever the theme: the lights need it, as the full screen
    // lyrics' backdrop does.
    if !app.palette.dark {
        app.palette = theme::Palette::dark();
    }
    let palette = app.palette;
    theme::apply_local(ui, &palette);
    egui::CentralPanel::default()
        .frame(Frame::new().fill(BASE))
        .show(ui, |ui| {
            let rect = ui.max_rect();
            let now = app.now_playing();
            let controls = frame_state(app, ui, rect, now.as_ref());
            header(app, ui, rect, controls);
            match &now {
                Some(now) => song(app, ui, places(rect), now, controls),
                None => {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        gettext(app.locale, "Nothing playing"),
                        theme::semibold(22.0),
                        palette.secondary,
                    );
                }
            }
        });
    app.end_effective_palette(saved);
}

/// Moves the lights on and paints them, and answers how visible the controls
/// are, from 0 to 1.
fn frame_state(app: &App, ui: &egui::Ui, rect: Rect, now: Option<&NowPlaying>) -> f32 {
    let ctx = ui.ctx();
    let id = egui::Id::unique("full-screen-player");
    let accent = app.palette.accent;
    let playing = now.is_some_and(|now| now.playing);
    let art = app.now_playing_palette();
    let colours = spread(&light_colours(art, accent));
    let waiting = art.is_none() && app.settings.accent_from_art && now.is_some();

    let time = ctx.input(|input| input.time);
    let pass = ctx.cumulative_pass_nr();
    let known = ctx.data(|data| data.get_temp::<Memory>(id));
    // Each time it opens, its controls show at first.
    let opened = known.is_none_or(|memory| pass > memory.drawn_in + 1);
    let mut memory = known.unwrap_or(Memory {
        drawn_at: time,
        colours: colours.unwrap_or_default(),
        ..Default::default()
    });
    let moving = playing && !crate::motion::reduced(ctx);
    memory.drifted = drift(memory.drifted, memory.drawn_at, time, moving);
    memory.drawn_at = time;
    memory.drawn_in = pass;
    if let Some(colours) = colours
        && !waiting
    {
        memory.colours = colours;
    }
    // The pointer brings the controls back, and so does Tab, which moves
    // between them. They stay while there is something to press: a paused
    // song, a drag of the progress, or an open dialog.
    let pointer = ctx.input(|input| input.pointer.latest_pos());
    let moved = pointer.is_some() && pointer != memory.pointer;
    memory.pointer = pointer;
    let called = opened
        || moved
        || ctx.input(|input| input.pointer.any_down() || input.key_pressed(egui::Key::Tab));
    if called {
        memory.controls_until = time + CONTROLS_SECONDS;
    }
    ctx.data_mut(|data| data.insert_temp(id, memory));

    let painter = ui.painter().with_clip_rect(rect);
    for (index, light) in LIGHTS.iter().enumerate() {
        let colour = theme::ease_color(
            ctx,
            id.with(index),
            memory.colours[index],
            COLOUR_FADE_SECONDS,
        );
        painter.add(theme::glass::light(
            rect,
            light.center(index, memory.drifted),
            light.radii,
            colour,
            light.strength,
        ));
    }
    if moving {
        theme::visualiser_frame(ctx, lights_fps(app.visualiser_fps()));
    }

    let stay = !playing || app.seek_preview.is_some() || app.dialog.is_some() || app.show_devices;
    let left = memory.controls_until - time;
    let shown = stay || left > 0.0;
    if shown && !stay {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
    } else if !shown {
        ctx.set_cursor_icon(egui::CursorIcon::None);
    }
    ctx.animate_bool_with_time(
        id.with("controls"),
        shown,
        crate::motion::seconds(ctx, CONTROLS_FADE_SECONDS),
    )
}

/// The way to the lyrics and the way out, in the top right corner, and the
/// volume in the bottom right one.
fn header(app: &mut App, ui: &mut egui::Ui, rect: Rect, controls: f32) {
    let palette = app.palette;
    let corner = |ui: &mut egui::Ui, center_y: f32| {
        let band = Rect::from_min_max(
            pos2(rect.left() + 28.0, center_y - 18.0),
            pos2(rect.right() - 28.0, center_y + 18.0),
        );
        let mut corner = ui.new_child(
            UiBuilder::new()
                .max_rect(band)
                .layout(Layout::right_to_left(Align::Center)),
        );
        corner.set_opacity(controls);
        corner.spacing_mut().item_spacing.x = 10.0;
        corner
    };
    let top = rect.top() + theme::titlebar_inset(ui.ctx()) + 36.0;
    let mut buttons = corner(ui, top);
    for (icon, tip, action) in [
        (
            Icon::Shrink,
            gettext(app.locale, "Leave full screen (Esc)"),
            Action::SetPlayerFullscreen(false),
        ),
        (
            Icon::Mic,
            gettext(app.locale, "Full screen lyrics"),
            Action::SetLyricsFullscreen(true),
        ),
    ] {
        if theme::icon_button(&mut buttons, icon, 20.0, palette.text, palette.text, &tip).clicked()
        {
            app.actions.push(action);
        }
    }
    let now = app.now_playing();
    let mut volume = corner(ui, rect.bottom() - 36.0);
    player_bar::volume_control(app, &mut volume, now.as_ref());
}

/// The cover, the song's name and artists, its progress and its buttons.
fn song(app: &mut App, ui: &mut egui::Ui, at: Places, now: &NowPlaying, controls: f32) {
    let radius = 14.0;
    ui.painter().add(
        egui::epaint::Shadow {
            offset: [0, 24],
            blur: 72,
            spread: 0,
            color: Color32::from_black_alpha(150),
        }
        .as_shape(at.cover, radius),
    );
    widgets::playing_cover(
        ui,
        &app.palette,
        app.backend.art(),
        "full-screen-player",
        now.art_url.as_deref().or(now.art_small.as_deref()),
        at.cover,
        radius,
    );
    let mut words = ui.new_child(
        UiBuilder::new()
            .max_rect(at.words)
            .layout(Layout::top_down(Align::Center)),
    );
    words.spacing_mut().item_spacing.y = 6.0;
    for (text, font, colour) in [
        (&now.title, theme::semibold(at.title), Color32::WHITE),
        (&now.subtitle, theme::regular(17.0), Color32::from_gray(215)),
    ] {
        words.add(
            egui::Label::new(egui::RichText::new(text).font(font).color(colour))
                .truncate()
                .selectable(false),
        );
    }
    player_bar::progress_row(app, ui, Some(now), at.progress, at.progress_width);
    let mut buttons = ui.new_child(UiBuilder::new().max_rect(ui.max_rect()));
    buttons.set_opacity(controls);
    player_bar::transport_buttons(app, &mut buttons, Some(now), at.buttons, BUTTON_SCALE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_fits_the_window_at_any_size() {
        for size in [
            [640.0, 480.0],
            [1280.0, 720.0],
            [1920.0, 1080.0],
            [3440.0, 1440.0],
            [1080.0, 1920.0],
            [3840.0, 2160.0],
        ] {
            let window = Rect::from_min_size(egui::Pos2::ZERO, size.into());
            let at = places(window);
            let buttons = Rect::from_center_size(at.buttons, vec2(200.0, 36.0) * BUTTON_SCALE);
            assert!(window.contains_rect(at.cover), "{size:?}: {at:?}");
            assert!(window.contains_rect(at.words), "{size:?}: {at:?}");
            assert!(window.contains_rect(buttons), "{size:?}: {at:?}");
            assert!(at.cover.bottom() < at.words.top());
            assert!(at.words.bottom() < at.progress.y - 8.0);
            assert!(at.progress.y + 8.0 < buttons.top(), "{size:?}: {at:?}");
            assert!((at.cover.center().x - window.center().x).abs() < 0.5);
        }
    }

    #[test]
    fn the_lights_drift_only_with_the_music_and_never_jump() {
        assert_eq!(drift(5.0, 10.0, 10.03, false), 5.0, "paused");
        assert!((drift(5.0, 10.0, 10.03, true) - 5.03).abs() < 1e-9);
        assert_eq!(drift(5.0, 10.0, 70.0, true), 5.0 + LONGEST_STEP, "a gap");
        for (index, light) in LIGHTS.iter().enumerate() {
            for second in 0..600 {
                let seconds = f64::from(second);
                let from = light.center(index, seconds);
                let to = light.center(index, seconds + 1.0 / f64::from(LIGHTS_FPS));
                for axis in 0..2 {
                    assert!((from[axis] - to[axis]).abs() < 0.002, "a visible jump");
                    let strayed = (from[axis] - light.rest[axis]).abs();
                    assert!(strayed <= light.stray[axis] + 1e-4);
                }
            }
        }
    }

    #[test]
    fn every_light_has_a_colour_however_few_the_cover_gives() {
        assert_eq!(spread(&[]), None);
        assert_eq!(spread(&[Color32::RED]), Some([Color32::RED; 4]));
        let [a, b, c, d] = spread(&[Color32::RED, Color32::BLUE]).unwrap();
        assert_eq!([a, b], [Color32::RED, Color32::BLUE]);
        assert_eq!([c, d], [Color32::RED, Color32::BLUE]);
    }

    #[test]
    fn a_covers_greys_give_way_to_its_hues() {
        let grey = [128, 128, 128];
        let accent = Color32::GREEN;
        let coloured = |art: &[[u8; 3]]| light_colours(Some(art), accent);
        let saturated = |colour: &Color32| egui::ecolor::Hsva::from(*colour).s > 0.3;

        let mixed = coloured(&[grey, [200, 40, 40], [30, 60, 200]]);
        assert_eq!(mixed.len(), 2, "the grey is left out");
        assert!(mixed.iter().all(saturated));

        let one = coloured(&[grey, [200, 40, 40]]);
        assert_eq!(one.len(), 3, "a single hue brings its neighbours");
        assert!(one.iter().all(saturated));
        assert!(one[0] != one[1] && one[1] != one[2]);

        let plain = coloured(&[grey]);
        assert!(!plain.iter().any(saturated), "black and white stays so");
        assert!(light_colours(None, accent).iter().all(saturated));
    }

    #[test]
    fn the_lights_never_ask_for_more_than_their_rate() {
        assert_eq!(lights_fps(None), None, "nobody can see them");
        assert_eq!(lights_fps(Some(0)), Some(LIGHTS_FPS));
        assert_eq!(lights_fps(Some(144)), Some(LIGHTS_FPS));
        assert_eq!(lights_fps(Some(15)), Some(15));
    }

    /// The whitest cover gives the brightest lights; the song's name still
    /// reads over them wherever they drift.
    #[test]
    fn the_words_read_over_the_brightest_cover() {
        let colours = spread(&light_colours(Some(&[[255, 255, 255]]), Color32::WHITE)).unwrap();
        let window = Rect::from_min_size(egui::Pos2::ZERO, vec2(1920.0, 1080.0));
        let words = places(window).words;
        for second in (0..1800).step_by(5) {
            let mut behind = f32::from(BASE.r());
            for (index, light) in LIGHTS.iter().enumerate() {
                let center = light.center(index, f64::from(second));
                let at = |fraction: f32, center: f32, radius: f32| (fraction - center) / radius;
                let x = at(words.center().x / window.width(), center[0], light.radii[0]);
                let y = at(
                    words.center().y / window.height(),
                    center[1],
                    light.radii[1],
                );
                let t = x.hypot(y).min(1.0);
                let alpha = light.strength * (1.0 - t * t * (3.0 - 2.0 * t));
                behind += (f32::from(colours[index].r()) - behind) * alpha;
            }
            let luminance = egui::Rgba::from(Color32::from_gray(behind as u8)).r();
            let contrast = 1.05 / (luminance + 0.05);
            assert!(contrast >= 4.5, "{contrast} at {second}s");
        }
    }
}
