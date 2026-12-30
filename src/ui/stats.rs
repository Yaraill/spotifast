//! Spotify Mobile-style Listening Stats page computed from local + merged history.

use std::sync::Arc;

use egui::{CornerRadius, Rect, Sense, Vec2, pos2, vec2};

use crate::api::models::PlayHistory;
use crate::app::App;
use crate::history::{
    DayBucket, ListeningSummary, RankedAlbum, RankedArtist, RankedTrack, StatsPeriod,
    daily_breakdown_week_in, listening_summary_in, top_albums_in, top_artists_in,
    top_tracks_with_counts_in, week_bounds_monday,
};
use crate::i18n::{gettext, pgettext};
use crate::model::{Action, Page, RowContext};
use crate::theme::{self, Icon};

use super::widgets;

const TRACK_ROW_COUNT: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StatsCacheKey {
    counted_revision: u64,
    plays_len: usize,
    head_fingerprint: Option<(String, Option<String>, Option<u32>)>,
    tail_fingerprint: Option<(String, Option<String>)>,
    period: StatsPeriod,
    today: jiff::civil::Date,
    tz_key: String,
}

impl StatsCacheKey {
    fn new(
        counted_revision: u64,
        plays: &[PlayHistory],
        period: StatsPeriod,
        today: jiff::civil::Date,
        tz_key: &str,
    ) -> Self {
        Self {
            counted_revision,
            plays_len: plays.len(),
            head_fingerprint: plays.first().map(|play| {
                (
                    play.track.uri.clone(),
                    play.played_at.clone(),
                    play.listened_ms,
                )
            }),
            tail_fingerprint: plays
                .last()
                .map(|play| (play.track.uri.clone(), play.played_at.clone())),
            period,
            today,
            tz_key: tz_key.to_owned(),
        }
    }

    // Compare borrowed strings so a cache hit doesn't allocate a new key.
    fn matches(
        &self,
        counted_revision: u64,
        plays: &[PlayHistory],
        period: StatsPeriod,
        today: jiff::civil::Date,
        tz_key: &str,
    ) -> bool {
        self.counted_revision == counted_revision
            && self.plays_len == plays.len()
            && self.period == period
            && self.today == today
            && self.tz_key == tz_key
            && self
                .head_fingerprint
                .as_ref()
                .map(|(uri, at, ms)| (uri, at, *ms))
                == plays
                    .first()
                    .map(|p| (&p.track.uri, &p.played_at, p.listened_ms))
            && self.tail_fingerprint.as_ref().map(|(uri, at)| (uri, at))
                == plays.last().map(|p| (&p.track.uri, &p.played_at))
    }
}

fn system_tz_key() -> String {
    let tz = jiff::tz::TimeZone::system();
    let offset = tz.to_offset(jiff::Timestamp::now());
    match tz.iana_name() {
        Some(name) => format!("{name}@{offset}"),
        None => offset.to_string(),
    }
}

struct StatsSnapshot {
    earliest_date: Option<jiff::civil::Date>,
    summary: ListeningSummary,
    week_buckets: [DayBucket; 7],
    artists: Vec<RankedArtist>,
    albums: Vec<RankedAlbum>,
    tracks: Vec<RankedTrack>,
}

struct StatsCache {
    key: StatsCacheKey,
    snapshot: Arc<StatsSnapshot>,
}

fn cached_stats(
    ctx: &egui::Context,
    counted_revision: u64,
    plays: &[PlayHistory],
    period: StatsPeriod,
    today: jiff::civil::Date,
    tz_key: &str,
) -> Arc<StatsSnapshot> {
    let id = egui::Id::unique("spotifast-stats-cache");
    if let Some(cache) = ctx.data(|data| data.get_temp::<Arc<StatsCache>>(id))
        && cache
            .key
            .matches(counted_revision, plays, period, today, tz_key)
    {
        return Arc::clone(&cache.snapshot);
    }

    let range = period.date_range(today);
    let snapshot = Arc::new(StatsSnapshot {
        earliest_date: crate::history::earliest_play_date_in(plays),
        summary: listening_summary_in(plays, period, today),
        week_buckets: daily_breakdown_week_in(plays, chart_day(period, today)),
        artists: top_artists_in(plays, range, 10),
        albums: top_albums_in(plays, range, 5),
        tracks: top_tracks_with_counts_in(plays, range, TRACK_ROW_COUNT),
    });
    let cache = Arc::new(StatsCache {
        key: StatsCacheKey::new(counted_revision, plays, period, today, tz_key),
        snapshot: Arc::clone(&snapshot),
    });
    ctx.data_mut(|data| data.insert_temp(id, cache));
    snapshot
}

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let today = jiff::ZonedDateTime::now().date();
    let tz_key = system_tz_key();
    let stats = cached_stats(
        ui.ctx(),
        app.counted_revision(),
        app.counted_plays(),
        app.stats_period,
        today,
        &tz_key,
    );

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        theme::text(
            ui,
            gettext(locale, "Listening stats"),
            theme::bold(30.0),
            palette.text,
        );
        if app.network_reachable {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::soft_button(
                    ui,
                    &palette,
                    Some(Icon::Refresh),
                    &gettext(locale, "Refresh"),
                    false,
                )
                .clicked()
                {
                    app.actions.push(Action::Reload(Page::ListeningStats));
                }
            });
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        theme::text(
            ui,
            period_range_label(locale, app.stats_period, today),
            theme::regular(13.5),
            palette.secondary,
        );
        if let Some(date) = stats.earliest_date {
            let date_text = format_history_since_date(locale, date);
            let badge =
                gettext(locale, "Spotifast history since {date}").replace("{date}", &date_text);
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(if app.stats_period == StatsPeriod::AllTime {
                    palette.accent.gamma_multiply(0.14)
                } else {
                    palette.surface_hover.gamma_multiply(0.55)
                })
                .stroke(egui::Stroke::new(
                    1.0,
                    if app.stats_period == StatsPeriod::AllTime {
                        palette.accent.gamma_multiply(0.48)
                    } else {
                        palette.outline
                    },
                ))
                .corner_radius(palette.pill_radius(24.0))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    theme::text(
                        ui,
                        &badge,
                        theme::medium(11.5),
                        if app.stats_period == StatsPeriod::AllTime {
                            palette.accent
                        } else {
                            palette.secondary
                        },
                    );
                });
        }
    });
    ui.add_space(12.0);

    let labels: Vec<_> = StatsPeriod::ALL
        .iter()
        .map(|p| (*p, p.label(locale)))
        .collect();
    let options: Vec<(StatsPeriod, &str)> = labels.iter().map(|(p, l)| (*p, l.as_ref())).collect();
    if let Some(period) = widgets::chips(ui, &palette, &options, app.stats_period) {
        app.actions.push(Action::SetStatsPeriod(period));
    }
    ui.add_space(14.0);

    let summary = &stats.summary;
    if summary.plays == 0 && app.counted_plays().is_empty() {
        widgets::empty_state(
            ui,
            &palette,
            Icon::Headphones,
            &gettext(locale, "No plays in this period"),
            &gettext(locale, "Play music to see your listening insights here."),
        );
        return;
    }

    kpi_grid(ui, &palette, locale, summary);
    ui.add_space(14.0);

    weekly_chart_card(ui, &palette, locale, &stats.week_buckets, today);
    ui.add_space(14.0);

    if summary.plays == 0 {
        widgets::empty_state(
            ui,
            &palette,
            Icon::Headphones,
            &gettext(locale, "No plays in this period"),
            &gettext(locale, "Play music to see your listening insights here."),
        );
        return;
    }

    insights_row(
        app,
        ui,
        &stats.artists,
        &stats.albums,
        &summary.time_of_day_plays,
    );
    ui.add_space(16.0);

    top_tracks_section(app, ui, &stats.tracks);
}

/// A day of the week the weekly chart shows: the one the period ends in.
fn chart_day(period: StatsPeriod, today: jiff::civil::Date) -> jiff::civil::Date {
    period.date_range(today).map_or(today, |(_, end)| end)
}

fn period_range_label(
    locale: crate::i18n::Locale,
    period: StatsPeriod,
    today: jiff::civil::Date,
) -> String {
    match period.date_range(today) {
        Some((start, end)) if start == end => format_date_short(locale, start),
        Some((start, _)) if period == StatsPeriod::ThisWeek => {
            let (_, sun) = week_bounds_monday(today);
            format!(
                "{} – {}",
                format_date_short(locale, start),
                format_date_short(locale, sun)
            )
        }
        Some((start, end)) => {
            format!(
                "{} – {}",
                format_date_short(locale, start),
                format_date_short(locale, end)
            )
        }
        None => gettext(locale, "All time").into_owned(),
    }
}

fn month_short(locale: crate::i18n::Locale, month: i8) -> std::borrow::Cow<'static, str> {
    match month {
        1 => pgettext(locale, "month", "Jan"),
        2 => pgettext(locale, "month", "Feb"),
        3 => pgettext(locale, "month", "Mar"),
        4 => pgettext(locale, "month", "Apr"),
        5 => pgettext(locale, "month", "May"),
        6 => pgettext(locale, "month", "Jun"),
        7 => pgettext(locale, "month", "Jul"),
        8 => pgettext(locale, "month", "Aug"),
        9 => pgettext(locale, "month", "Sep"),
        10 => pgettext(locale, "month", "Oct"),
        11 => pgettext(locale, "month", "Nov"),
        _ => pgettext(locale, "month", "Dec"),
    }
}

fn format_date_short(locale: crate::i18n::Locale, date: jiff::civil::Date) -> String {
    format!("{} {}", date.day(), month_short(locale, date.month()))
}

fn format_history_since_date(locale: crate::i18n::Locale, date: jiff::civil::Date) -> String {
    format!("{} {}", format_date_short(locale, date), date.year())
}

fn weekday_short(locale: crate::i18n::Locale, idx: u8) -> std::borrow::Cow<'static, str> {
    match idx {
        0 => gettext(locale, "Mon"),
        1 => gettext(locale, "Tue"),
        2 => gettext(locale, "Wed"),
        3 => gettext(locale, "Thu"),
        4 => gettext(locale, "Fri"),
        5 => gettext(locale, "Sat"),
        _ => gettext(locale, "Sun"),
    }
}

/// How the listening time compares with the period before.
fn delta_label(locale: crate::i18n::Locale, total_ms: u64, prev_ms: u64) -> String {
    let diff = ((total_ms as f64 - prev_ms as f64) / prev_ms as f64 * 100.0).round() as i64;
    let sign = if diff >= 0 { "+" } else { "-" };
    let diff = diff.unsigned_abs();
    // Where a language writes the percent sign first, as Turkish does, the
    // plus or minus still comes before both.
    gettext(locale, "{delta}% vs previous")
        .replace("%{delta}", &format!("{sign}%{diff}"))
        .replace("{delta}", &format!("{sign}{diff}"))
}

fn kpi_grid(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    summary: &ListeningSummary,
) {
    let time_val = if summary.total_ms > 0 {
        crate::util::format_total_ms(locale, summary.total_ms)
    } else {
        gettext(locale, "0 min").into_owned()
    };
    let delta_sub = match summary.prev_total_ms {
        Some(prev) if prev > 0 => delta_label(locale, summary.total_ms, prev),
        _ => gettext(locale, "Local history").into_owned(),
    };

    let plays_val = crate::util::format_count(summary.plays as u64);
    let plays_sub = gettext(locale, "Plays").into_owned();

    let discovery_val = format!(
        "{} / {}",
        crate::util::format_count(summary.unique_artists as u64),
        crate::util::format_count(summary.unique_tracks as u64)
    );
    let discovery_sub = gettext(locale, "Artists / Songs").into_owned();

    let streak_val = gettext(locale, "{days}d").replace("{days}", &summary.streak_days.to_string());
    let peak_sub = match summary.peak_hour {
        Some(hour) => gettext(locale, "Peak: {hour}").replace("{hour}", &format!("{hour:02}:00")),
        None => gettext(locale, "Streak").into_owned(),
    };

    let cards = [
        (
            Icon::Clock,
            gettext(locale, "Listening time"),
            time_val,
            delta_sub,
        ),
        (
            Icon::Headphones,
            gettext(locale, "Total plays"),
            plays_val,
            plays_sub,
        ),
        (
            Icon::Sparkles,
            gettext(locale, "Variety"),
            discovery_val,
            discovery_sub,
        ),
        (
            Icon::TrendingUp,
            gettext(locale, "Streak"),
            streak_val,
            peak_sub,
        ),
    ];

    let gap = 10.0;
    let w = ui.available_width();
    let cols = if w >= 880.0 {
        4
    } else if w >= 520.0 {
        2
    } else {
        1
    };
    let card_w = ((w - gap * (cols as f32 - 1.0)) / cols as f32).max(140.0);

    for (row, chunk) in cards.chunks(cols).enumerate() {
        if row > 0 {
            ui.add_space(gap);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (icon, title, value, sub) in chunk {
                egui::Frame::new()
                    .fill(palette.surface)
                    .stroke(egui::Stroke::new(1.0, palette.outline))
                    .corner_radius(CornerRadius::same(palette.corner(theme::FLOATING_RADIUS)))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_min_width((card_w - 30.0).max(100.0));
                        ui.set_width((card_w - 30.0).max(100.0));
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                theme::icon(ui, *icon, 14.0, palette.accent);
                                theme::text(
                                    ui,
                                    title.as_ref(),
                                    theme::medium(12.5),
                                    palette.secondary,
                                );
                            });
                            theme::text(ui, value, theme::bold(22.0), palette.accent);
                            theme::text(ui, sub, theme::regular(11.5), palette.secondary);
                        });
                    });
            }
        });
    }
}

/// The time above a bar, at most `width` wide: with seconds if that fits,
/// without if not, and on two lines if it is still too wide.
fn bar_label(
    painter: &egui::Painter,
    locale: crate::i18n::Locale,
    duration_ms: u64,
    width: f32,
) -> Arc<egui::Galley> {
    let font = theme::medium(10.5);
    let color = egui::Color32::PLACEHOLDER;
    let full = painter.layout_no_wrap(
        crate::util::format_total_ms(locale, duration_ms),
        font.clone(),
        color,
    );
    if full.size().x <= width {
        return full;
    }
    let text = crate::util::format_episode_ms(locale, u32::try_from(duration_ms).unwrap_or(u32::MAX));
    let short = painter.layout_no_wrap(text.clone(), font.clone(), color);
    if short.size().x <= width {
        return short;
    }
    // Just over half, so the hours and the minutes get a line each.
    painter.layout(text, font, color, (short.size().x * 0.6).min(width))
}

fn weekly_chart_card(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    buckets: &[DayBucket; 7],
    today: jiff::civil::Date,
) {
    let w = ui.available_width();
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(palette.corner(theme::FLOATING_RADIUS)))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width((w - 34.0).max(200.0));
            ui.horizontal(|ui| {
                theme::icon(ui, Icon::AudioLines, 15.0, palette.accent);
                theme::text(
                    ui,
                    gettext(locale, "Weekly activity (Mon-Sun)").as_ref(),
                    theme::bold(15.0),
                    palette.text,
                );
            });
            ui.add_space(10.0);

            let max_ms = buckets
                .iter()
                .map(|b| b.duration_ms)
                .max()
                .unwrap_or(0)
                .max(1);
            let inner_w = ui.available_width();
            let gap = 10.0;
            let bar_col_w = ((inner_w - gap * 6.0) / 7.0).max(24.0);
            let chart_h = 112.0;
            let labels = buckets.each_ref().map(|bucket| {
                (bucket.plays > 0).then(|| {
                    bar_label(ui.painter(), locale, bucket.duration_ms, bar_col_w + gap * 0.5)
                })
            });
            let label_h = labels
                .iter()
                .flatten()
                .map(|label| label.size().y)
                .fold(0.0, f32::max);
            let max_bar_h = chart_h - (label_h + 4.0).max(18.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (bucket, label) in buckets.iter().zip(labels) {
                    let (col_rect, resp) =
                        ui.allocate_exact_size(vec2(bar_col_w, chart_h + 24.0), Sense::hover());
                    if ui.is_rect_visible(col_rect) {
                        let is_today = bucket.date == today;
                        let frac = if bucket.plays == 0 {
                            0.0
                        } else {
                            (bucket.duration_ms as f32 / max_ms as f32).clamp(0.08, 1.0)
                        };
                        let bar_h =
                            (max_bar_h * frac).max(if bucket.plays > 0 { 6.0 } else { 3.0 });
                        let bar_w = (bar_col_w * 0.56).clamp(14.0, 36.0);
                        let bottom_y = col_rect.bottom() - 22.0;
                        let bar_rect = Rect::from_min_max(
                            pos2(col_rect.center().x - bar_w / 2.0, bottom_y - bar_h),
                            pos2(col_rect.center().x + bar_w / 2.0, bottom_y),
                        );
                        let track_rect = Rect::from_min_max(
                            pos2(bar_rect.left(), bottom_y - max_bar_h),
                            pos2(bar_rect.right(), bottom_y),
                        );
                        ui.painter().rect_filled(
                            track_rect,
                            CornerRadius::same(6),
                            palette.surface_hover.gamma_multiply(0.35),
                        );
                        for step in 1..=4 {
                            let y = bottom_y - max_bar_h * (step as f32 / 4.0);
                            ui.painter().hline(
                                track_rect.x_range(),
                                y,
                                egui::Stroke::new(0.75, palette.outline.gamma_multiply(0.42)),
                            );
                        }
                        ui.painter().hline(
                            track_rect.x_range(),
                            bottom_y,
                            egui::Stroke::new(1.0, palette.secondary.gamma_multiply(0.55)),
                        );
                        let fill = if bucket.plays == 0 {
                            palette.outline.gamma_multiply(0.5)
                        } else if resp.hovered() {
                            palette.accent_hover
                        } else if is_today {
                            palette.accent
                        } else {
                            palette.accent.gamma_multiply(0.75)
                        };
                        ui.painter()
                            .rect_filled(bar_rect, CornerRadius::same(6), fill);

                        if let Some(label) = label {
                            let pos = pos2(
                                col_rect.center().x - label.size().x / 2.0,
                                bar_rect.top() - 2.0 - label.size().y,
                            );
                            let color = if resp.hovered() {
                                palette.text
                            } else {
                                palette.secondary
                            };
                            ui.painter().galley(pos, label, color);
                        }
                        let day_color = if is_today {
                            palette.accent
                        } else {
                            palette.secondary
                        };
                        ui.painter().text(
                            pos2(col_rect.center().x, col_rect.bottom() - 9.0),
                            egui::Align2::CENTER_CENTER,
                            weekday_short(locale, bucket.weekday_idx).as_ref(),
                            if is_today {
                                theme::bold(11.5)
                            } else {
                                theme::regular(11.5)
                            },
                            day_color,
                        );
                    }
                    let tip = format!(
                        "{} • {} • {}",
                        format_date_short(locale, bucket.date),
                        locale.song_count(u32::try_from(bucket.plays).unwrap_or(u32::MAX)),
                        crate::util::format_total_ms(locale, bucket.duration_ms),
                    );
                    resp.on_hover_text(tip);
                }
            });
        });
}

fn insights_row(
    app: &mut App,
    ui: &mut egui::Ui,
    artists: &[RankedArtist],
    albums: &[RankedAlbum],
    time_of_day: &[usize; 4],
) {
    let w = ui.available_width();
    let gap = 12.0;
    if w >= 720.0 {
        let half = ((w - gap) / 2.0).max(200.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                vec2(half, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| top_artists_card(app, ui, half, artists),
            );
            ui.allocate_ui_with_layout(
                vec2(half, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    time_of_day_card(ui, &app.palette, app.locale, half, time_of_day);
                    ui.add_space(12.0);
                    top_albums_card(app, ui, half, albums);
                },
            );
        });
    } else {
        top_artists_card(app, ui, w, artists);
        ui.add_space(12.0);
        time_of_day_card(ui, &app.palette, app.locale, w, time_of_day);
        ui.add_space(12.0);
        top_albums_card(app, ui, w, albums);
    }
}

fn top_artists_card(app: &mut App, ui: &mut egui::Ui, width: f32, artists: &[RankedArtist]) {
    let palette = app.palette;
    let locale = app.locale;
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(palette.corner(theme::FLOATING_RADIUS)))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width((width - 30.0).max(160.0));
            theme::text(
                ui,
                gettext(locale, "Top artists").as_ref(),
                theme::bold(15.0),
                palette.text,
            );
            ui.add_space(8.0);
            if artists.is_empty() {
                theme::subtle(ui, &palette, &gettext(locale, "Nothing here yet."));
                return;
            }
            for (rank, artist) in artists.iter().enumerate() {
                let row_w = ui.available_width();
                let sense = if artist.id.is_some() {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 48.0), sense);
                if ui.is_rect_visible(rect) {
                    if artist.id.is_some() && resp.hovered() {
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(palette.corner(8)),
                            palette.surface_hover.gamma_multiply(0.75),
                        );
                    }
                    let rank_rect = Rect::from_min_size(rect.min, vec2(26.0, 48.0));
                    ui.painter().text(
                        rank_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("#{}", rank + 1),
                        if rank < 3 {
                            theme::bold(13.0)
                        } else {
                            theme::regular(13.0)
                        },
                        if rank < 3 {
                            palette.accent
                        } else {
                            palette.secondary
                        },
                    );
                    let avatar = Rect::from_min_size(
                        pos2(rank_rect.right() + 4.0, rect.center().y - 16.0),
                        Vec2::splat(32.0),
                    );
                    widgets::paint_cover(
                        ui,
                        &palette,
                        artist.image_url.as_deref(),
                        avatar,
                        16.0,
                        Icon::User,
                        Some(app.backend.art()),
                    );
                    let badge = format!("{}×", artist.count);
                    let tr = Rect::from_min_max(
                        pos2(avatar.right() + 10.0, rect.top() + 4.0),
                        pos2(rect.right() - 46.0, rect.bottom() - 4.0),
                    );
                    super::home::paint_elided(
                        &ui.painter().with_clip_rect(tr),
                        tr.left(),
                        tr.right(),
                        rect.center().y - 7.5,
                        &artist.name,
                        theme::medium(13.0),
                        palette.text,
                    );
                    super::home::paint_elided(
                        &ui.painter().with_clip_rect(tr),
                        tr.left(),
                        tr.right(),
                        rect.center().y + 8.0,
                        &crate::util::format_total_ms(locale, artist.duration_ms),
                        theme::regular(11.5),
                        palette.secondary,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 8.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        badge,
                        theme::semibold(12.0),
                        palette.accent,
                    );
                }
                if let Some(id) = &artist.id
                    && resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    app.actions.push(Action::Open(Page::Artist(id.clone())));
                }
            }
        });
}

fn time_of_day_card(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    width: f32,
    buckets: &[usize; 4],
) {
    let total: usize = buckets.iter().sum();
    let labels = [
        gettext(locale, "Morning (06-11)"),
        gettext(locale, "Afternoon (12-17)"),
        gettext(locale, "Evening (18-23)"),
        gettext(locale, "Night (00-05)"),
    ];
    let peak = buckets
        .iter()
        .enumerate()
        .max_by_key(|(_, count)| **count)
        .map(|(index, _)| index);
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(palette.corner(theme::FLOATING_RADIUS)))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width((width - 30.0).max(160.0));
            theme::text(
                ui,
                gettext(locale, "Listening by time of day").as_ref(),
                theme::bold(15.0),
                palette.text,
            );
            ui.add_space(10.0);
            for (index, (label, &count)) in labels.iter().zip(buckets.iter()).enumerate() {
                let pct = (count * 100 + total / 2).checked_div(total).unwrap_or(0) as u32;
                ui.horizontal(|ui| {
                    theme::text(ui, label.as_ref(), theme::regular(12.5), palette.text);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        theme::text(
                            ui,
                            format!("{pct}% ({count})"),
                            theme::medium(12.0),
                            palette.secondary,
                        );
                    });
                });
                let bar_w = ui.available_width();
                let (rect, _) = ui.allocate_exact_size(vec2(bar_w, 7.0), Sense::hover());
                if ui.is_rect_visible(rect) {
                    ui.painter().rect_filled(
                        rect,
                        CornerRadius::same(3),
                        palette.surface_hover.gamma_multiply(0.7),
                    );
                    if count > 0 && total > 0 {
                        let frac = (count as f32 / total as f32).clamp(0.03, 1.0);
                        let fill_rect =
                            Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height()));
                        let fill = if peak == Some(index) {
                            palette.accent
                        } else {
                            palette.accent.gamma_multiply(0.48)
                        };
                        ui.painter()
                            .rect_filled(fill_rect, CornerRadius::same(3), fill);
                    }
                }
                ui.add_space(6.0);
            }
        });
}

fn top_albums_card(app: &mut App, ui: &mut egui::Ui, width: f32, albums: &[RankedAlbum]) {
    let palette = app.palette;
    let locale = app.locale;
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(palette.corner(theme::FLOATING_RADIUS)))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width((width - 30.0).max(160.0));
            theme::text(
                ui,
                gettext(locale, "Top albums").as_ref(),
                theme::bold(15.0),
                palette.text,
            );
            ui.add_space(8.0);
            if albums.is_empty() {
                theme::subtle(ui, &palette, &gettext(locale, "Nothing here yet."));
                return;
            }
            for ranked in albums {
                let row_w = ui.available_width();
                let clickable = !ranked.album.id.is_empty();
                let (rect, resp) = ui.allocate_exact_size(
                    vec2(row_w, 44.0),
                    if clickable {
                        Sense::click()
                    } else {
                        Sense::hover()
                    },
                );
                if ui.is_rect_visible(rect) {
                    if clickable && resp.hovered() {
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(palette.corner(8)),
                            palette.surface_hover.gamma_multiply(0.75),
                        );
                    }
                    let cover = Rect::from_min_size(
                        pos2(rect.left() + 4.0, rect.center().y - 16.0),
                        Vec2::splat(32.0),
                    );
                    widgets::paint_cover(
                        ui,
                        &palette,
                        crate::api::models::pick_image(&ranked.album.images, app.art_px(32.0)),
                        cover,
                        6.0,
                        Icon::Disc,
                        Some(app.backend.art()),
                    );
                    let tr = Rect::from_min_max(
                        pos2(cover.right() + 10.0, rect.top() + 2.0),
                        pos2(rect.right() - 46.0, rect.bottom() - 2.0),
                    );
                    super::home::paint_elided(
                        &ui.painter().with_clip_rect(tr),
                        tr.left(),
                        tr.right(),
                        rect.center().y - 7.0,
                        &ranked.album.name,
                        theme::medium(12.5),
                        palette.text,
                    );
                    super::home::paint_elided(
                        &ui.painter().with_clip_rect(tr),
                        tr.left(),
                        tr.right(),
                        rect.center().y + 7.5,
                        &ranked.artist_name,
                        theme::regular(11.0),
                        palette.secondary,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 8.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        format!("{}×", ranked.count),
                        theme::semibold(12.0),
                        palette.accent,
                    );
                }
                if clickable
                    && resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    app.actions
                        .push(Action::Open(Page::Album(ranked.album.id.clone())));
                }
            }
        });
}

fn top_tracks_section(app: &mut App, ui: &mut egui::Ui, ranked: &[RankedTrack]) {
    let palette = app.palette;
    let locale = app.locale;
    if ranked.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        theme::section_title(ui, &palette, &gettext(locale, "Your top songs"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let uris: Vec<String> = ranked.iter().map(|r| r.track.uri.clone()).collect();
            if theme::soft_button(
                ui,
                &palette,
                Some(Icon::Shuffle),
                &gettext(locale, "Shuffle"),
                false,
            )
            .clicked()
            {
                let mut shuffled = uris.clone();
                for i in (1..shuffled.len()).rev() {
                    shuffled.swap(i, rand::random_range(0..=i));
                }
                app.actions.push(Action::PlayUris {
                    uris: shuffled,
                    index: 0,
                });
            }
            if theme::soft_button(
                ui,
                &palette,
                Some(Icon::PlayFilled),
                &gettext(locale, "Play all"),
                false,
            )
            .clicked()
            {
                app.actions.push(Action::PlayUris { uris, index: 0 });
            }
        });
    });
    ui.add_space(6.0);

    let uris: Arc<[String]> = ranked
        .iter()
        .map(|entry| entry.track.uri.clone())
        .collect::<Vec<_>>()
        .into();
    let context = RowContext::Uris(Arc::clone(&uris));
    let art_px = app.art_px(38.0);
    for (index, entry) in ranked.iter().enumerate() {
        let row_w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 50.0), Sense::click());
        let is_current = app
            .current_track_uri()
            .is_some_and(|uri| uri == entry.track.uri);
        if ui.is_rect_visible(rect) {
            if resp.hovered() {
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(palette.corner(8)),
                    palette.surface_hover.gamma_multiply(0.75),
                );
            }
            let rank_rect = Rect::from_min_size(rect.min, vec2(32.0, 50.0));
            if resp.hovered() {
                theme::paint_icon(ui, Icon::PlayFilled, rank_rect, 13.0, palette.text);
            } else {
                ui.painter().text(
                    rank_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("#{}", index + 1),
                    if index < 3 {
                        theme::bold(13.5)
                    } else {
                        theme::regular(13.5)
                    },
                    if is_current || index < 3 {
                        palette.accent
                    } else {
                        palette.secondary
                    },
                );
            }
            let cover = Rect::from_min_size(
                pos2(rank_rect.right() + 4.0, rect.center().y - 18.0),
                Vec2::splat(36.0),
            );
            widgets::paint_cover(
                ui,
                &palette,
                entry.track.image(art_px),
                cover,
                6.0,
                Icon::Music,
                Some(app.backend.art()),
            );
            let duration = u32::try_from(entry.duration_ms).map_or_else(
                |_| crate::util::format_total_ms(locale, entry.duration_ms),
                crate::util::format_duration_ms,
            );
            let duration =
                ui.painter()
                    .layout_no_wrap(duration, theme::regular(12.5), palette.secondary);
            let duration_pos = pos2(
                rect.right() - 10.0 - duration.size().x,
                rect.center().y - duration.size().y * 0.5,
            );
            let count_right = (rect.right() - 56.0).min(duration_pos.x - 10.0);
            let tr = Rect::from_min_max(
                pos2(cover.right() + 10.0, rect.top() + 4.0),
                pos2(count_right - 48.0, rect.bottom() - 4.0),
            );
            super::home::paint_elided(
                &ui.painter().with_clip_rect(tr),
                tr.left(),
                tr.right(),
                rect.center().y - 8.0,
                &entry.track.name,
                theme::medium(13.5),
                if is_current {
                    palette.accent
                } else {
                    palette.text
                },
            );
            super::home::paint_elided(
                &ui.painter().with_clip_rect(tr),
                tr.left(),
                tr.right(),
                rect.center().y + 8.5,
                &entry.track.artist_names(),
                theme::regular(12.0),
                palette.secondary,
            );
            ui.painter().text(
                pos2(count_right, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                format!("{}×", entry.count),
                theme::semibold(12.5),
                palette.accent,
            );
            ui.painter()
                .galley(duration_pos, duration, palette.secondary);
        }
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            app.actions.push(Action::PlayFromRow {
                context: context.clone(),
                uri: entry.track.uri.clone(),
                index: index as u32,
            });
        }
        fastframe_ui::Menu::new()
            .id(ui.make_persistent_id(("stats-track-menu", index, &entry.track.uri)))
            .show_context(&resp, |ui| {
                widgets::item_menu(
                    ui,
                    app,
                    &crate::api::models::PlayableItem::Track(entry.track.clone()),
                    None,
                    None,
                );
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Locale;
    use jiff::civil::date;

    fn locale(tag: &str) -> Locale {
        Locale::from_tag(tag).unwrap()
    }

    #[test]
    fn stats_cache_key_tracks_history_period_date_and_timezone() {
        let today = date(2026, 12, 21);
        let period = StatsPeriod::Today;
        let tz = "UTC@+00:00";
        let mut plays = [PlayHistory::default(), PlayHistory::default()];
        plays[0].track.uri = "a".into();
        plays[0].played_at = Some("2026-12-21".into());
        plays[1].track.uri = "b".into();
        let key = StatsCacheKey::new(1, &plays, period, today, tz);
        let check = |revision, plays: &[PlayHistory], period, day, tz_key, expected| {
            let other = StatsCacheKey::new(revision, plays, period, day, tz_key);
            assert_eq!(key == other, expected);
            assert_eq!(key.matches(revision, plays, period, day, tz_key), expected);
        };
        check(1, &plays, period, today, tz, true);
        check(2, &plays, period, today, tz, false);
        check(1, &plays, StatsPeriod::ThisWeek, today, tz, false);
        check(1, &plays, period, today.tomorrow().unwrap(), tz, false);
        check(1, &plays, period, today, "Europe/Istanbul@+03:00", false);
        check(1, &plays[..1], period, today, tz, false);
        plays[1].played_at = Some("2026-12-20".into());
        check(1, &plays, period, today, tz, false);
        plays[1].played_at = None;
        plays[0].listened_ms = Some(35_000);
        check(1, &plays, period, today, tz, false);
    }

    #[test]
    fn stats_snapshot_is_reused_until_revision_or_play_changes() {
        let ctx = egui::Context::default();
        let snapshot = |rev, plays: &[PlayHistory]| {
            cached_stats(
                &ctx,
                rev,
                plays,
                StatsPeriod::AllTime,
                date(2026, 12, 21),
                "UTC@+00:00",
            )
        };
        let mut plays = [
            PlayHistory::default(),
            PlayHistory::default(),
            PlayHistory::default(),
        ];
        plays[0].listened_ms = Some(35_000);
        let first = snapshot(1, &plays);
        assert!(Arc::ptr_eq(&first, &snapshot(1, &plays)));
        plays[0].listened_ms = Some(40_000);
        let updated = snapshot(1, &plays);
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_eq!(first.summary.total_ms, 35_000);
        assert_eq!(updated.summary.total_ms, 40_000);

        // Even at the exact same slice address, a new counted_revision invalidates.
        plays[1].track.duration_ms = 120_000;
        assert_eq!(snapshot(2, &plays).summary.total_ms, 160_000);
    }

    /// On a Monday, yesterday belongs to the week before.
    #[test]
    fn the_chart_shows_the_week_of_the_period() {
        let monday = date(2026, 12, 21);
        let week = |period| week_bounds_monday(chart_day(period, monday)).0;
        let before = date(2026, 12, 14);
        assert_eq!(week(StatsPeriod::Yesterday), before);
        assert_eq!(week(StatsPeriod::LastWeek), before);
        for period in [
            StatsPeriod::Today,
            StatsPeriod::ThisWeek,
            StatsPeriod::Last4Weeks,
            StatsPeriod::AllTime,
        ] {
            assert_eq!(week(period), monday, "{period:?}");
        }
        let tuesday = date(2026, 12, 22);
        let yesterday = chart_day(StatsPeriod::Yesterday, tuesday);
        assert_eq!(week_bounds_monday(yesterday).0, monday);
    }

    /// The plus or minus comes before the number, and before a percent sign
    /// that does.
    #[test]
    fn a_change_reads_as_a_signed_percentage() {
        let (tr, en) = (locale("tr"), locale("en"));
        assert_eq!(delta_label(tr, 112, 100), "önceki döneme göre +%12");
        assert_eq!(delta_label(tr, 88, 100), "önceki döneme göre -%12");
        assert_eq!(delta_label(en, 112, 100), "+12% vs previous");
        assert_eq!(delta_label(en, 88, 100), "-12% vs previous");
        assert_eq!(delta_label(en, 100, 100), "+0% vs previous");
    }

    #[test]
    fn the_period_names_months_in_the_listener_s_language() {
        let range = |tag| period_range_label(locale(tag), StatsPeriod::ThisWeek, date(2026, 12, 24));
        assert_eq!(range("tr"), "21 Ara – 27 Ara");
        assert_eq!(range("en"), "21 Dec – 27 Dec");
    }

    /// Every bar has its time above it, clear of the ones beside it and of
    /// the heading, however narrow the page and long the words.
    #[cfg(feature = "demo")]
    #[test]
    fn every_bar_keeps_its_time() {
        use crate::ui::home::painted;
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let palette = theme::Palette::dark();
        theme::apply(&ctx, &palette);
        let monday = date(2026, 12, 21);
        let minutes = [768, 767, 766, 38, 768, 59, 1];
        let buckets: [DayBucket; 7] = std::array::from_fn(|index| DayBucket {
            date: monday
                .checked_add(jiff::Span::new().days(index as i64))
                .unwrap(),
            weekday_idx: index as u8,
            plays: 1,
            duration_ms: minutes[index] * 60_000 + 59_000,
        });
        for tag in ["en", "tr", "ru", "de-DE", "pl", "ja"] {
            for width in [380.0_f32, 453.0, 600.0, 930.0] {
                let texts = painted::texts(&ctx, width, |ui| {
                    weekly_chart_card(ui, &palette, locale(tag), &buckets, monday);
                });
                // A heading, seven times and seven days.
                assert_eq!(texts.len(), 15, "{tag} {width}");
                for (index, text) in texts.iter().enumerate() {
                    for other in &texts[index + 1..] {
                        assert!(
                            !text.rect.shrink(0.5).intersects(other.rect.shrink(0.5)),
                            "{tag} {width}: {:?} {:?} meets {:?} {:?}",
                            text.text,
                            text.rect,
                            other.text,
                            other.rect
                        );
                    }
                }
            }
        }
    }

    /// Long names end in an ellipsis, in one column and in two.
    #[cfg(feature = "demo")]
    #[test]
    fn the_rankings_cut_no_text_short() {
        use crate::api::models::{Album, ArtistRef, Track};
        use crate::ui::home::painted;
        let (mut app, root) = painted::demo_app("stats-text");
        let ctx = egui::Context::default();
        theme::install(&ctx);
        theme::apply(&ctx, &app.palette);
        let long = "The Extraordinarily Long Named Philharmonic Orchestra of Lower Saxony";
        let plays: Vec<PlayHistory> = vec![PlayHistory {
            track: Track {
                uri: "spotify:track:long".into(),
                name: format!("{long}, {long}"),
                duration_ms: 200_000,
                artists: vec![ArtistRef {
                    name: long.into(),
                    ..Default::default()
                }],
                album: Some(Album {
                    name: long.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            played_at: Some("2026-12-24T10:00:00Z".into()),
            listened_ms: None,
            context: None,
        }];
        let artists = top_artists_in(&plays, None, 10);
        let albums = top_albums_in(&plays, None, 5);
        let tracks = top_tracks_with_counts_in(&plays, None, 20);
        app.locale = locale("tr");
        for width in [453.0_f32, 720.0, 930.0] {
            let texts = painted::texts(&ctx, width, |ui| {
                insights_row(&mut app, ui, &artists, &albums, &[1, 2, 3, 4]);
                top_tracks_section(&mut app, ui, &tracks);
            });
            assert!(texts.iter().filter(|text| text.text.contains(long)).count() >= 5);
            painted::assert_whole(&texts, &width.to_string());
        }
        app.backend.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }
}
