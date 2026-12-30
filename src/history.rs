//! Local play history.
//!
//! Spotify does not record playback from librespot clients. Spotifast stores
//! local plays and merges them with `/me/player/recently-played`, which covers
//! other devices. A track counts only after enough listening time, so skips do
//! not fill the history.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::api::models::{Album, Image, PlayHistory, Track};

/// A play counts after 30 seconds, or halfway through a shorter track.
const COUNTS_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Maximum number of stored local plays.
const KEPT: usize = 10_000;

/// A play made here and a play of the same song Spotify reports within this
/// many seconds of it are the same play. Spotify dates a play at its end, so
/// its report may also come later by up to the song's length.
const SAME_PLAY: i64 = 60;

/// When a song has been listened to long enough to count.
pub fn counts_after(duration_ms: u32) -> std::time::Duration {
    let half = std::time::Duration::from_millis(u64::from(duration_ms) / 2);
    COUNTS_AFTER
        .min(half)
        .max(std::time::Duration::from_secs(1))
}

fn clamp_listened_ms(ms: u32, duration_ms: u32) -> u32 {
    if duration_ms > 0 {
        ms.min(duration_ms)
    } else {
        ms
    }
}

/// Listening time for one play. Older and remote plays have no measurement.
pub fn play_listened_ms(play: &PlayHistory) -> u64 {
    let duration = play.track.duration_ms;
    let listened = play.listened_ms.unwrap_or(duration);
    u64::from(clamp_listened_ms(listened, duration))
}

/// The plays made here, newest first.
#[derive(Default)]
pub struct History {
    plays: Vec<PlayHistory>,
    counts: HashMap<String, usize>,
    /// Monotonically incremented whenever `plays` mutates, for O(1) cache keys.
    revision: u64,
    /// Set when the in-memory list differs from the file.
    dirty: bool,
    /// Set by the file writer when a handed-over write failed.
    failed: Arc<AtomicBool>,
}

impl History {
    fn rebuild_counts(&mut self) {
        self.counts.clear();
        for play in &self.plays {
            if !play.track.uri.is_empty() {
                *self.counts.entry(play.track.uri.clone()).or_insert(0) += 1;
            }
        }
    }

    /// Reads the history, or returns an empty history if the file is unreadable.
    pub fn load(path: &Path) -> Self {
        let plays = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<PlayHistory>>(&text).ok())
            .unwrap_or_default();
        let mut history = Self {
            plays,
            revision: 1,
            ..Self::default()
        };
        history.rebuild_counts();
        history
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn plays(&self) -> &[PlayHistory] {
        &self.plays
    }

    /// Number of completed local Spotifast listens recorded for `uri`.
    pub fn play_count(&self, uri: &str) -> usize {
        self.counts.get(uri).copied().unwrap_or(0)
    }

    /// Total local plays and duration listened today on this device.
    pub fn stats_for_date(&self, date: jiff::civil::Date) -> (usize, u64) {
        stats_for_date_in(&self.plays, date)
    }

    /// Total local plays and duration listened during the Monday-to-Monday week
    /// containing `date` (`Monday 00:00` through `date`).
    pub fn stats_for_week(&self, date: jiff::civil::Date) -> (usize, u64) {
        stats_for_range_in(&self.plays, week_start_monday(date), date)
    }

    pub fn is_empty(&self) -> bool {
        self.plays.is_empty()
    }

    /// Whether the file may not hold the plays in memory.
    pub fn needs_save(&self) -> bool {
        self.dirty || self.failed.load(Ordering::SeqCst)
    }

    /// Hands the history to `files` if it changed since the last save. A
    /// write that fails leaves it to be written by the next save.
    pub fn save(&mut self, files: &fastframe_file::Writer, path: &Path) {
        let failed = self.failed.swap(false, Ordering::SeqCst);
        if !std::mem::take(&mut self.dirty) && !failed {
            return;
        }
        match serde_json::to_string(&self.plays) {
            Ok(text) => {
                // Replaced whole, as settings are: the history is written
                // when the session ends, and a shutdown that cuts the write
                // short must not leave half a file behind. The writer waits
                // until the new file and its move reach the disk, off the UI
                // thread, so a power cut cannot leave an empty history.
                // What someone listened to is theirs: on Unix the file is
                // readable by its owner only, whatever the old one allowed.
                let failed = self.failed.clone();
                files.write_or(path, text, fastframe_file::Access::Private, move || {
                    failed.store(true, Ordering::SeqCst)
                });
            }
            Err(error) => {
                self.dirty = true;
                log::warn!("could not write the play history: {error}");
            }
        }
    }

    /// Writes down that `track` was played at `at`, newest first.
    pub fn record(&mut self, track: Track, at: jiff::Timestamp) {
        self.record_with_listened(track, at, None);
    }

    /// Records a counted play and the time heard so far, when known.
    pub fn record_with_listened(
        &mut self,
        track: Track,
        at: jiff::Timestamp,
        listened_ms: Option<u32>,
    ) {
        let listened_ms = listened_ms.map(|ms| clamp_listened_ms(ms, track.duration_ms));
        if !track.uri.is_empty() {
            *self.counts.entry(track.uri.clone()).or_default() += 1;
        }
        self.plays.insert(
            0,
            PlayHistory {
                track,
                listened_ms,
                played_at: Some(at.to_string()),
                context: None,
            },
        );
        while self.plays.len() > KEPT {
            let evicted = self.plays.pop().expect("history exceeds its limit");
            if let Some(count) = self.counts.get_mut(&evicted.track.uri) {
                *count -= 1;
                if *count == 0 {
                    self.counts.remove(&evicted.track.uri);
                }
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
    }

    /// Advances only the newest local play, without counting it again.
    pub fn update_latest_listened(&mut self, uri: &str, listened_ms: u32) -> bool {
        let Some(entry) = self.plays.first_mut().filter(|play| play.track.uri == uri) else {
            return false;
        };
        let ms = clamp_listened_ms(listened_ms, entry.track.duration_ms);
        if ms <= entry.listened_ms.unwrap_or(0) {
            return false;
        }
        entry.listened_ms = Some(ms);
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
        true
    }

    pub fn clear(&mut self) {
        if self.plays.is_empty() {
            return;
        }
        self.plays.clear();
        self.counts.clear();
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
    }
}

/// Returns the Monday starting the local Monday-to-Monday week containing `date`.
pub fn week_start_monday(date: jiff::civil::Date) -> jiff::civil::Date {
    let offset = i64::from(date.weekday().to_monday_zero_offset());
    date.checked_sub(jiff::Span::new().days(offset))
        .unwrap_or(date)
}

/// Returns `(monday, sunday)` for the local Monday-to-Sunday week containing `date`.
pub fn week_bounds_monday(date: jiff::civil::Date) -> (jiff::civil::Date, jiff::civil::Date) {
    let monday = week_start_monday(date);
    let sunday = monday.checked_add(jiff::Span::new().days(6)).unwrap_or(monday);
    (monday, sunday)
}

/// Returns `(monday, sunday)` for the calendar week immediately preceding `date`'s week.
pub fn previous_week_bounds(date: jiff::civil::Date) -> (jiff::civil::Date, jiff::civil::Date) {
    let monday = week_start_monday(date);
    let prev_sunday = monday.yesterday().unwrap_or(monday);
    (week_start_monday(prev_sunday), prev_sunday)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatsPeriod {
    Today,
    Yesterday,
    #[default]
    ThisWeek,
    LastWeek,
    Last4Weeks,
    AllTime,
}

impl StatsPeriod {
    pub const ALL: [StatsPeriod; 6] = [
        Self::Today,
        Self::Yesterday,
        Self::ThisWeek,
        Self::LastWeek,
        Self::Last4Weeks,
        Self::AllTime,
    ];

    pub fn label(self, locale: crate::i18n::Locale) -> std::borrow::Cow<'static, str> {
        use crate::i18n::gettext;
        match self {
            Self::Today => gettext(locale, "Today"),
            Self::Yesterday => gettext(locale, "Yesterday"),
            Self::ThisWeek => gettext(locale, "This week"),
            Self::LastWeek => gettext(locale, "Last week"),
            Self::Last4Weeks => gettext(locale, "Last 4 weeks"),
            Self::AllTime => gettext(locale, "All time"),
        }
    }

    pub fn date_range(
        self,
        today: jiff::civil::Date,
    ) -> Option<(jiff::civil::Date, jiff::civil::Date)> {
        match self {
            Self::Today => Some((today, today)),
            Self::Yesterday => {
                let y = today.yesterday().unwrap_or(today);
                Some((y, y))
            }
            Self::ThisWeek => Some((week_start_monday(today), today)),
            Self::LastWeek => Some(previous_week_bounds(today)),
            Self::Last4Weeks => Some((
                today
                    .checked_sub(jiff::Span::new().days(27))
                    .unwrap_or(today),
                today,
            )),
            Self::AllTime => None,
        }
    }

    pub fn previous_range(
        self,
        today: jiff::civil::Date,
    ) -> Option<(jiff::civil::Date, jiff::civil::Date)> {
        match self {
            Self::Today => Self::Yesterday.date_range(today),
            Self::Yesterday => {
                let day = today
                    .checked_sub(jiff::Span::new().days(2))
                    .unwrap_or(today);
                Some((day, day))
            }
            Self::ThisWeek => {
                let (prev_mon, _) = previous_week_bounds(today);
                let elapsed = i64::from(today.weekday().to_monday_zero_offset());
                let prev_same = prev_mon
                    .checked_add(jiff::Span::new().days(elapsed))
                    .unwrap_or(prev_mon);
                Some((prev_mon, prev_same))
            }
            Self::LastWeek => {
                let (prev_mon, _) = previous_week_bounds(today);
                let prev2_sun = prev_mon.yesterday().unwrap_or(prev_mon);
                Some((week_start_monday(prev2_sun), prev2_sun))
            }
            Self::Last4Weeks => {
                let start4 = today
                    .checked_sub(jiff::Span::new().days(27))
                    .unwrap_or(today);
                let prev_end = start4.yesterday().unwrap_or(start4);
                let prev_start = prev_end
                    .checked_sub(jiff::Span::new().days(27))
                    .unwrap_or(prev_end);
                Some((prev_start, prev_end))
            }
            Self::AllTime => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListeningSummary {
    pub plays: usize,
    pub total_ms: u64,
    pub prev_total_ms: Option<u64>,
    pub unique_tracks: usize,
    pub unique_artists: usize,
    pub streak_days: usize,
    pub peak_hour: Option<u8>,
    /// Plays bucketed into Morning (06-11), Afternoon (12-17), Evening (18-23), Night (00-05).
    pub time_of_day_plays: [usize; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayBucket {
    pub date: jiff::civil::Date,
    /// `0` = Monday .. `6` = Sunday.
    pub weekday_idx: u8,
    pub plays: usize,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct RankedTrack {
    pub track: Track,
    pub count: usize,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct RankedArtist {
    pub name: String,
    pub id: Option<String>,
    pub uri: Option<String>,
    pub image_url: Option<String>,
    pub count: usize,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct RankedAlbum {
    pub album: Album,
    pub artist_name: String,
    pub count: usize,
    pub duration_ms: u64,
}

#[cfg(test)]
thread_local! {
    static PLAY_LOCAL_DATETIME_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_play_local_datetime_calls() {
    PLAY_LOCAL_DATETIME_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn play_local_datetime_calls() -> usize {
    PLAY_LOCAL_DATETIME_CALLS.with(std::cell::Cell::get)
}

fn play_local_datetime(
    play: &PlayHistory,
    tz: &jiff::tz::TimeZone,
) -> Option<(jiff::civil::Date, Option<u8>)> {
    #[cfg(test)]
    PLAY_LOCAL_DATETIME_CALLS.with(|calls| calls.set(calls.get() + 1));

    let at = play.played_at.as_deref()?;
    if let Ok(ts) = at.parse::<jiff::Timestamp>() {
        let zoned = ts.to_zoned_datetime(tz.clone());
        Some((zoned.date(), Some(zoned.hour() as u8)))
    } else {
        let date = at.get(..10)?.parse::<jiff::civil::Date>().ok()?;
        Some((date, None))
    }
}

fn play_local_date(play: &PlayHistory, tz: &jiff::tz::TimeZone) -> Option<jiff::civil::Date> {
    play_local_datetime(play, tz).map(|(date, _)| date)
}

/// Earliest calendar date represented in the listener's local history.
pub fn earliest_play_date_in(plays: &[PlayHistory]) -> Option<jiff::civil::Date> {
    let tz = jiff::tz::TimeZone::system();
    plays
        .iter()
        .filter_map(|play| play_local_date(play, &tz))
        .min()
}

fn date_in_opt_range(
    day: jiff::civil::Date,
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
) -> bool {
    match range {
        Some((start, end)) => (start..=end).contains(&day),
        None => true,
    }
}

/// Counts plays and listening time for local dates in `start..=end`.
pub fn stats_for_range_in(
    plays: &[PlayHistory],
    start: jiff::civil::Date,
    end: jiff::civil::Date,
) -> (usize, u64) {
    let tz = jiff::tz::TimeZone::system();
    let mut count = 0usize;
    let mut ms = 0u64;
    for play in plays {
        if play_local_date(play, &tz).is_some_and(|day| (start..=end).contains(&day)) {
            count += 1;
            ms += play_listened_ms(play);
        }
    }
    (count, ms)
}

/// Counts plays and listening time on local `date`.
pub fn stats_for_date_in(plays: &[PlayHistory], date: jiff::civil::Date) -> (usize, u64) {
    stats_for_range_in(plays, date, date)
}

fn track_richness(track: &Track) -> (bool, bool, bool, bool) {
    (
        track
            .album
            .as_ref()
            .is_some_and(|album| !album.images.is_empty()),
        track.id.is_some(),
        !track.artists.is_empty(),
        !track.name.is_empty(),
    )
}

/// Ranks most-played tracks whose local play date falls in `start..=end`.
///
/// Expects `plays` newest-first (as returned by `merged`): ties break by
/// earliest index in `plays` (most recently played first).
pub fn top_tracks_in(
    plays: &[PlayHistory],
    start: jiff::civil::Date,
    end: jiff::civil::Date,
    limit: usize,
) -> Vec<Track> {
    if limit == 0 {
        return Vec::new();
    }
    let tz = jiff::tz::TimeZone::system();
    struct Entry<'a> {
        track: &'a Track,
        count: usize,
        first_index: usize,
    }
    let mut by_uri: HashMap<&str, Entry<'_>> = HashMap::new();
    for (index, play) in plays.iter().enumerate() {
        let uri = play.track.uri.as_str();
        if uri.is_empty() {
            continue;
        }
        if !play_local_date(play, &tz).is_some_and(|day| (start..=end).contains(&day)) {
            continue;
        }
        match by_uri.get_mut(uri) {
            Some(entry) => {
                entry.count += 1;
                if track_richness(&play.track) > track_richness(entry.track) {
                    entry.track = &play.track;
                }
            }
            None => {
                by_uri.insert(
                    uri,
                    Entry {
                        track: &play.track,
                        count: 1,
                        first_index: index,
                    },
                );
            }
        }
    }
    let mut ranked: Vec<Entry<'_>> = by_uri.into_values().collect();
    ranked.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.first_index.cmp(&b.first_index))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|entry| entry.track.clone()).collect()
}

/// Counts local/merged plays per track URI whose local play date falls in `start..=end`.
pub fn top_track_counts_in(
    plays: &[PlayHistory],
    start: jiff::civil::Date,
    end: jiff::civil::Date,
) -> HashMap<String, usize> {
    let tz = jiff::tz::TimeZone::system();
    let mut counts = HashMap::new();
    for play in plays {
        let uri = play.track.uri.as_str();
        if uri.is_empty() {
            continue;
        }
        if play_local_date(play, &tz).is_some_and(|day| (start..=end).contains(&day)) {
            *counts.entry(uri.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub fn listening_streak_days_in(plays: &[PlayHistory], today: jiff::civil::Date) -> usize {
    listening_streak_days_with_tz(plays, today, &jiff::tz::TimeZone::system())
}

fn listening_streak_days_with_tz(
    plays: &[PlayHistory],
    today: jiff::civil::Date,
    tz: &jiff::tz::TimeZone,
) -> usize {
    use std::collections::HashSet;
    let days: HashSet<jiff::civil::Date> = plays
        .iter()
        .filter_map(|play| play_local_date(play, tz))
        .collect();
    if days.is_empty() {
        return 0;
    }
    let mut cursor = if days.contains(&today) {
        today
    } else if let Some(yesterday) = today.yesterday().ok().filter(|d| days.contains(d)) {
        yesterday
    } else {
        return 0;
    };
    let mut streak = 0usize;
    while days.contains(&cursor) {
        streak += 1;
        let Ok(prev) = cursor.yesterday() else {
            break;
        };
        cursor = prev;
    }
    streak
}

pub fn listening_summary_in(
    plays: &[PlayHistory],
    period: StatsPeriod,
    today: jiff::civil::Date,
) -> ListeningSummary {
    listening_summary_with_tz(plays, period, today, &jiff::tz::TimeZone::system())
}

fn listening_summary_with_tz(
    plays: &[PlayHistory],
    period: StatsPeriod,
    today: jiff::civil::Date,
    tz: &jiff::tz::TimeZone,
) -> ListeningSummary {
    use std::collections::HashSet;
    let range = period.date_range(today);
    let prev_range = period.previous_range(today);
    let mut count = 0usize;
    let mut total_ms = 0u64;
    let mut prev_ms = 0u64;
    let mut unique_tracks: HashSet<&str> = HashSet::new();
    let mut unique_artists: HashSet<String> = HashSet::new();
    let mut hour_counts = [0usize; 24];
    let mut time_of_day_plays = [0usize; 4];

    for play in plays {
        let Some((day, hour)) = play_local_datetime(play, tz) else {
            if range.is_none() {
                count += 1;
                total_ms += play_listened_ms(play);
                if !play.track.uri.is_empty() {
                    unique_tracks.insert(play.track.uri.as_str());
                }
                for artist in &play.track.artists {
                    if !artist.name.is_empty() {
                        unique_artists.insert(
                            artist
                                .id
                                .as_deref()
                                .unwrap_or(&artist.name)
                                .to_ascii_lowercase(),
                        );
                    }
                }
            }
            continue;
        };
        if date_in_opt_range(day, range) {
            count += 1;
            total_ms += play_listened_ms(play);
            if !play.track.uri.is_empty() {
                unique_tracks.insert(play.track.uri.as_str());
            }
            for artist in &play.track.artists {
                if !artist.name.is_empty() {
                    unique_artists.insert(
                        artist
                            .id
                            .as_deref()
                            .unwrap_or(&artist.name)
                            .to_ascii_lowercase(),
                    );
                }
            }
            if let Some(h) = hour.filter(|&h| h < 24) {
                hour_counts[usize::from(h)] += 1;
                let bucket = match h {
                    6..=11 => 0,
                    12..=17 => 1,
                    18..=23 => 2,
                    _ => 3,
                };
                time_of_day_plays[bucket] += 1;
            }
        }
        if let Some(prev) = prev_range
            && date_in_opt_range(day, Some(prev))
        {
            prev_ms += play_listened_ms(play);
        }
    }

    let peak_hour = hour_counts
        .iter()
        .enumerate()
        .filter(|(_, c)| **c > 0)
        .max_by(|(ha, ca), (hb, cb)| ca.cmp(cb).then_with(|| hb.cmp(ha)))
        .map(|(h, _)| h as u8);

    ListeningSummary {
        plays: count,
        total_ms,
        prev_total_ms: prev_range.map(|_| prev_ms),
        unique_tracks: unique_tracks.len(),
        unique_artists: unique_artists.len(),
        streak_days: listening_streak_days_with_tz(plays, today, tz),
        peak_hour,
        time_of_day_plays,
    }
}

pub fn daily_breakdown_week_in(plays: &[PlayHistory], week_monday: jiff::civil::Date) -> [DayBucket; 7] {
    daily_breakdown_week_with_tz(plays, week_monday, &jiff::tz::TimeZone::system())
}

fn daily_breakdown_week_with_tz(
    plays: &[PlayHistory],
    week_monday: jiff::civil::Date,
    tz: &jiff::tz::TimeZone,
) -> [DayBucket; 7] {
    let monday = week_start_monday(week_monday);
    let mut buckets: [DayBucket; 7] = std::array::from_fn(|i| DayBucket {
        date: monday
            .checked_add(jiff::Span::new().days(i as i64))
            .unwrap_or(monday),
        weekday_idx: i as u8,
        plays: 0,
        duration_ms: 0,
    });
    let sunday = buckets[6].date;
    for play in plays {
        if let Some(day) = play_local_date(play, tz)
            && (monday..=sunday).contains(&day)
        {
            let idx = day.weekday().to_monday_zero_offset() as usize;
            if let Some(bucket) = buckets.get_mut(idx) {
                bucket.plays += 1;
                bucket.duration_ms += play_listened_ms(play);
            }
        }
    }
    buckets
}

pub fn top_tracks_with_counts_in(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
) -> Vec<RankedTrack> {
    top_tracks_with_counts_with_tz(plays, range, limit, &jiff::tz::TimeZone::system())
}

fn top_tracks_with_counts_with_tz(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
    tz: &jiff::tz::TimeZone,
) -> Vec<RankedTrack> {
    if limit == 0 {
        return Vec::new();
    }
    struct Entry<'a> {
        track: &'a Track,
        count: usize,
        duration_ms: u64,
        first_index: usize,
    }
    let mut by_uri: HashMap<&str, Entry<'_>> = HashMap::new();
    for (index, play) in plays.iter().enumerate() {
        let uri = play.track.uri.as_str();
        if uri.is_empty() {
            continue;
        }
        match play_local_date(play, tz) {
            Some(day) if date_in_opt_range(day, range) => {}
            None if range.is_none() => {}
            _ => continue,
        }
        match by_uri.get_mut(uri) {
            Some(entry) => {
                entry.count += 1;
                entry.duration_ms += play_listened_ms(play);
                if track_richness(&play.track) > track_richness(entry.track) {
                    entry.track = &play.track;
                }
            }
            None => {
                by_uri.insert(
                    uri,
                    Entry {
                        track: &play.track,
                        count: 1,
                        duration_ms: play_listened_ms(play),
                        first_index: index,
                    },
                );
            }
        }
    }
    let mut ranked: Vec<Entry<'_>> = by_uri.into_values().collect();
    ranked.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.first_index.cmp(&b.first_index))
    });
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|entry| RankedTrack {
            track: entry.track.clone(),
            count: entry.count,
            duration_ms: entry.duration_ms,
        })
        .collect()
}

pub fn top_artists_in(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
) -> Vec<RankedArtist> {
    top_artists_with_tz(plays, range, limit, &jiff::tz::TimeZone::system())
}

fn top_artists_with_tz(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
    tz: &jiff::tz::TimeZone,
) -> Vec<RankedArtist> {
    if limit == 0 {
        return Vec::new();
    }
    struct Entry {
        name: String,
        id: Option<String>,
        uri: Option<String>,
        image_url: Option<String>,
        count: usize,
        duration_ms: u64,
        first_index: usize,
    }
    let mut by_key: HashMap<String, Entry> = HashMap::new();
    for (index, play) in plays.iter().enumerate() {
        match play_local_date(play, tz) {
            Some(day) if date_in_opt_range(day, range) => {}
            None if range.is_none() => {}
            _ => continue,
        }
        let Some(artist) = play.track.artists.first() else {
            continue;
        };
        if artist.name.is_empty() {
            continue;
        }
        let key = artist
            .id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| artist.name.to_ascii_lowercase());
        let cover = play
            .track
            .album
            .as_ref()
            .and_then(|album| album.images.first())
            .map(|img| img.url.clone());
        match by_key.get_mut(&key) {
            Some(entry) => {
                entry.count += 1;
                entry.duration_ms += play_listened_ms(play);
                if entry.id.is_none() {
                    entry.id = artist.id.clone();
                }
                if entry.uri.is_none() {
                    entry.uri = artist.uri.clone();
                }
                if entry.image_url.is_none() {
                    entry.image_url = cover;
                }
            }
            None => {
                by_key.insert(
                    key,
                    Entry {
                        name: artist.name.clone(),
                        id: artist.id.clone(),
                        uri: artist.uri.clone(),
                        image_url: cover,
                        count: 1,
                        duration_ms: play_listened_ms(play),
                        first_index: index,
                    },
                );
            }
        }
    }
    let mut ranked: Vec<Entry> = by_key.into_values().collect();
    ranked.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.duration_ms.cmp(&a.duration_ms))
            .then_with(|| a.first_index.cmp(&b.first_index))
    });
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|entry| RankedArtist {
            name: entry.name,
            id: entry.id,
            uri: entry.uri,
            image_url: entry.image_url,
            count: entry.count,
            duration_ms: entry.duration_ms,
        })
        .collect()
}

pub fn top_albums_in(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
) -> Vec<RankedAlbum> {
    top_albums_with_tz(plays, range, limit, &jiff::tz::TimeZone::system())
}

fn top_albums_with_tz(
    plays: &[PlayHistory],
    range: Option<(jiff::civil::Date, jiff::civil::Date)>,
    limit: usize,
    tz: &jiff::tz::TimeZone,
) -> Vec<RankedAlbum> {
    if limit == 0 {
        return Vec::new();
    }
    struct Entry<'a> {
        album: &'a Album,
        artist_name: String,
        count: usize,
        duration_ms: u64,
        first_index: usize,
    }
    let mut by_key: HashMap<String, Entry<'_>> = HashMap::new();
    for (index, play) in plays.iter().enumerate() {
        match play_local_date(play, tz) {
            Some(day) if date_in_opt_range(day, range) => {}
            None if range.is_none() => {}
            _ => continue,
        }
        let Some(album) = play.track.album.as_ref() else {
            continue;
        };
        if album.name.is_empty() {
            continue;
        }
        let key = if !album.id.is_empty() {
            album.id.clone()
        } else {
            album.name.to_ascii_lowercase()
        };
        let artist_name = play.track.artist_names();
        match by_key.get_mut(&key) {
            Some(entry) => {
                entry.count += 1;
                entry.duration_ms += play_listened_ms(play);
                if entry.album.images.is_empty() && !album.images.is_empty() {
                    entry.album = album;
                }
            }
            None => {
                by_key.insert(
                    key,
                    Entry {
                        album,
                        artist_name,
                        count: 1,
                        duration_ms: play_listened_ms(play),
                        first_index: index,
                    },
                );
            }
        }
    }
    let mut ranked: Vec<Entry<'_>> = by_key.into_values().collect();
    ranked.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.duration_ms.cmp(&a.duration_ms))
            .then_with(|| a.first_index.cmp(&b.first_index))
    });
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|entry| RankedAlbum {
            album: entry.album.clone(),
            artist_name: entry.artist_name,
            count: entry.count,
            duration_ms: entry.duration_ms,
        })
        .collect()
}

/// Converts the playing track into a history record.
pub fn played_track(now: &crate::app::NowPlaying) -> Track {
    Track {
        id: now.id.clone(),
        name: now.title.clone(),
        uri: now.uri.clone(),
        duration_ms: now.duration_ms,
        artists: now.artists.clone(),
        album: Some(Album {
            id: now.album_id.clone().unwrap_or_default(),
            name: now.album_name.clone(),
            images: now
                .art_url
                .as_deref()
                .or(now.art_small.as_deref())
                .map(|url| {
                    vec![Image {
                        url: url.to_string(),
                        width: None,
                        height: None,
                    }]
                })
                .unwrap_or_default(),
            ..Album::default()
        }),
        ..Track::default()
    }
}

fn played_at(play: &PlayHistory) -> Option<jiff::Timestamp> {
    play.played_at.as_deref()?.parse().ok()
}

/// A play Spotify reports that was not made here.
struct Report<'a> {
    at: Option<jiff::Timestamp>,
    /// When the report before this one is dated, whichever device made it.
    previous: Option<jiff::Timestamp>,
    play: &'a PlayHistory,
}

/// The plays Spotify reports that match none made here, oldest first.
fn unmatched_reports<'a>(local: &[PlayHistory], remote: &'a [PlayHistory]) -> Vec<Report<'a>> {
    // The plays made here that no report from Spotify has matched yet.
    let mut unmatched: HashMap<&str, Vec<i64>> = HashMap::new();
    for play in local {
        if let Some(at) = played_at(play) {
            unmatched
                .entry(play.track.uri.as_str())
                .or_default()
                .push(at.as_second());
        }
    }
    // Each play made here stands for at most one report. Taken oldest
    // first, a report goes to the earliest play made here it can be, so a
    // song played back to back pairs up in order.
    let mut reports: Vec<_> = remote.iter().map(|play| (played_at(play), play)).collect();
    reports.sort_by_key(|&(at, _)| at.map(jiff::Timestamp::as_second));
    let mut out = Vec::new();
    let mut before = None;
    for (at, play) in reports {
        let previous = before;
        before = at;
        // Spotify dates a play when it ends, Spotifast when it counts, so a
        // report can follow the play made here by up to the song's length.
        let lag = i64::from(play.track.duration_ms / 1000) + SAME_PLAY;
        if let Some(at) = at
            && let Some(times) = unmatched.get_mut(play.track.uri.as_str())
            && let Some(earliest) = times
                .iter()
                .enumerate()
                .filter(|&(_, &held)| (-SAME_PLAY..=lag).contains(&(at.as_second() - held)))
                .min_by_key(|&(_, &held)| held)
                .map(|(index, _)| index)
        {
            times.swap_remove(earliest);
            continue;
        }
        out.push(Report { at, previous, play });
    }
    out
}

/// Orders rows by when they were played, newest first and undated last.
fn newest_first<T>(rows: &mut [T], at: impl Fn(&T) -> Option<jiff::Timestamp>) {
    // `None` sorts below every time, so it comes last in reverse.
    rows.sort_by_key(|row| std::cmp::Reverse(at(row).map(jiff::Timestamp::as_second)));
}

/// Merges local and Spotify history, newest first.
///
/// A play Spotify reports within the duplicate window of one made here is
/// that same play, and is shown once. Plays from one source are never
/// merged with each other: each is its own listen, however close together
/// they start. Entries without a timestamp sort to the end.
pub fn merged(local: &[PlayHistory], remote: &[PlayHistory]) -> Vec<PlayHistory> {
    let mut out = local.to_vec();
    out.extend(
        unmatched_reports(local, remote)
            .into_iter()
            .map(|report| report.play.clone()),
    );
    newest_first(&mut out, played_at);
    out
}

/// The plays that count for statistics, newest first, undated ones last.
///
/// Spotify reports skipped songs too, so this is not [`merged`], which lists
/// everything. Every play made here counts. A report no play made here
/// matches counts only when enough time passed since the report before it
/// for the song to have counted here: both are dated at their end, so the
/// song cannot have been heard for longer than that. The oldest report and
/// undated ones have nothing to be measured against, and count.
pub fn counted(local: &[PlayHistory], remote: &[PlayHistory]) -> Vec<PlayHistory> {
    let mut out = local.to_vec();
    out.extend(
        unmatched_reports(local, remote)
            .into_iter()
            .filter(|report| match (report.previous, report.at) {
                (Some(previous), Some(at)) => {
                    let threshold = counts_after(report.play.track.duration_ms);
                    at.duration_since(previous).as_millis() >= threshold.as_millis() as i128
                }
                _ => true,
            })
            .map(|report| report.play.clone()),
    );
    newest_first(&mut out, played_at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastframe_file::Writer;
    use std::time::Duration;

    fn play(uri: &str, at: &str) -> PlayHistory {
        PlayHistory {
            track: Track {
                uri: uri.to_string(),
                ..Track::default()
            },
            played_at: Some(at.to_string()),
            listened_ms: None,
            context: None,
        }
    }

    #[test]
    fn earliest_play_date_skips_undated_plays_and_ignores_order() {
        let mut undated = play("first", "");
        undated.played_at = None;
        let plays = [
            play("new", "2026-02-02"),
            undated,
            play("old", "2025-12-31"),
            play("invalid", "?"),
        ];
        assert_eq!(
            earliest_play_date_in(&plays),
            Some(jiff::civil::date(2025, 12, 31))
        );
        assert_eq!(earliest_play_date_in(&[]), None);
    }

    fn song(uri: &str, at: &str, seconds: u32) -> PlayHistory {
        let mut heard = play(uri, at);
        heard.track.duration_ms = seconds * 1000;
        heard
    }

    #[test]
    fn legacy_plays_fall_back_to_track_duration() {
        let json = r#"[{"track":{"uri":"a","duration_ms":240000},"played_at":"2026-12-21"}]"#;
        let plays: Vec<PlayHistory> = serde_json::from_str(json).unwrap();
        assert_eq!(plays[0].listened_ms, None);
        assert_eq!(play_listened_ms(&plays[0]), 240_000);
        let saved = serde_json::to_value(&plays).unwrap();
        assert!(saved[0].get("listened_ms").is_none());
    }

    #[test]
    fn a_partial_play_counts_once_with_only_the_time_heard() {
        let at: jiff::Timestamp = "2026-12-21T12:00:00Z".parse().unwrap();
        let date = at.to_zoned_datetime(jiff::tz::TimeZone::system()).date();
        let track = Track {
            uri: "a".into(),
            duration_ms: 240_000,
            artists: vec![crate::api::models::ArtistRef {
                name: "Artist".into(),
                ..Default::default()
            }],
            album: Some(Album {
                name: "Album".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut history = History::default();
        history.record_with_listened(track, at, Some(35_000));
        assert_eq!(history.stats_for_date(date), (1, 35_000));
        assert_eq!(history.stats_for_week(date), (1, 35_000));

        let remote = [song("a", "2026-12-21T12:00:05Z", 240)];
        for plays in [
            merged(history.plays(), &remote),
            counted(history.plays(), &remote),
        ] {
            assert_eq!(plays.len(), 1);
            assert_eq!(plays[0].listened_ms, Some(35_000));
        }

        let plays = history.plays();
        let saved = serde_json::to_string(plays).unwrap();
        let restored: Vec<PlayHistory> = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored[0].listened_ms, Some(35_000));
        let summary = listening_summary_in(plays, StatsPeriod::Today, date);
        assert_eq!((summary.plays, summary.total_ms), (1, 35_000));
        let tomorrow = date.tomorrow().unwrap();
        let next = listening_summary_in(plays, StatsPeriod::Today, tomorrow);
        assert_eq!(next.prev_total_ms, Some(35_000));
        let week = daily_breakdown_week_in(plays, date);
        let day = week[date.weekday().to_monday_zero_offset() as usize];
        assert_eq!((day.plays, day.duration_ms), (1, 35_000));

        let range = Some((date, date));
        let artists = top_artists_in(plays, range, 1);
        let albums = top_albums_in(plays, range, 1);
        let tracks = top_tracks_with_counts_in(plays, range, 1);
        assert_eq!((artists[0].count, artists[0].duration_ms), (1, 35_000));
        assert_eq!((albums[0].count, albums[0].duration_ms), (1, 35_000));
        assert_eq!((tracks[0].count, tracks[0].duration_ms), (1, 35_000));
        assert_eq!(tracks[0].track.duration_ms, 240_000);
    }

    #[test]
    fn repeated_plays_sum_individual_measurements_even_without_dates() {
        let mut first = song("a", "", 240);
        first.listened_ms = Some(35_000);
        let mut second = first.clone();
        second.listened_ms = Some(300_000);
        let plays = [first, second];
        let summary = listening_summary_in(
            &plays,
            StatsPeriod::AllTime,
            jiff::civil::date(2026, 12, 21),
        );
        assert_eq!((summary.plays, summary.total_ms), (2, 275_000));
        let tracks = top_tracks_with_counts_in(&plays, None, 1);
        assert_eq!((tracks[0].count, tracks[0].duration_ms), (2, 275_000));
    }

    #[test]
    fn only_progress_on_the_latest_play_changes_history() {
        let mut history = History::default();
        let at: jiff::Timestamp = "2026-12-21T12:00:00Z".parse().unwrap();
        assert!(!history.update_latest_listened("a", 35_000));
        history.record(song("a", "", 0).track, at);
        assert!(history.update_latest_listened("a", 35_000));
        assert_eq!(play_listened_ms(&history.plays()[0]), 35_000);

        history.record_with_listened(song("b", "", 240).track, at, Some(30_000));
        history.dirty = false;
        let revision = history.revision();
        assert!(!history.update_latest_listened("a", 40_000));
        assert!(!history.update_latest_listened("b", 30_000));
        assert!(!history.update_latest_listened("b", 29_000));
        assert_eq!(history.revision(), revision);
        assert!(!history.needs_save());

        assert!(history.update_latest_listened("b", 35_000));
        assert_eq!(history.plays()[0].listened_ms, Some(35_000));
        assert_eq!(history.revision(), revision + 1);
        assert!(history.needs_save());
        assert!(history.update_latest_listened("b", 250_000));
        assert_eq!(history.plays()[0].listened_ms, Some(240_000));
        assert!(!history.update_latest_listened("b", 260_000));
        assert_eq!(history.revision(), revision + 2);
        assert_eq!(history.play_count("b"), 1);
    }

    /// A play counts after 30 seconds or halfway through a shorter track.
    #[test]
    fn a_song_counts_after_half_a_minute_or_half_of_it() {
        assert_eq!(counts_after(240_000).as_secs(), 30, "a four minute song");
        assert_eq!(counts_after(40_000).as_secs(), 20, "a forty second song");
        // Always require at least one second.
        assert!(counts_after(0) >= std::time::Duration::from_secs(1));
    }

    /// A counted play is not added again on later frames.
    #[test]
    fn counting_never_overflows_however_long_a_song_runs() {
        let threshold = counts_after(240_000);
        let mut listened = std::time::Duration::ZERO;
        let mut recorded = 0;
        // Continue for an hour after crossing the threshold.
        for _ in 0..3_600 {
            listened += std::time::Duration::from_secs(1);
            if recorded == 0 && listened >= threshold {
                recorded += 1;
            }
        }
        assert_eq!(recorded, 1, "written down once, and it did not panic");
    }

    /// Both sources are sorted together, newest first.
    #[test]
    fn the_two_histories_interleave_by_time() {
        let local = vec![
            play("spotify:track:here-late", "2026-09-01T15:00:00Z"),
            play("spotify:track:here-early", "2026-09-01T09:00:00Z"),
        ];
        let remote = vec![play("spotify:track:phone", "2026-09-01T12:00:00Z")];
        let rows = merged(&local, &remote);
        let uris: Vec<&str> = rows.iter().map(|play| play.track.uri.as_str()).collect();
        assert_eq!(
            uris,
            vec![
                "spotify:track:here-late",
                "spotify:track:phone",
                "spotify:track:here-early"
            ]
        );
    }

    /// Separate plays of the same track remain separate rows.
    #[test]
    fn the_same_song_played_twice_is_two_rows() {
        let local = vec![
            play("spotify:track:a", "2026-09-01T15:00:00Z"),
            play("spotify:track:a", "2026-09-01T09:00:00Z"),
        ];
        assert_eq!(merged(&local, &[]).len(), 2);
    }

    /// A play reported by both sources appears once.
    #[test]
    fn one_play_seen_twice_is_one_row() {
        let local = vec![play("spotify:track:a", "2026-09-01T15:00:00Z")];
        let remote = vec![play("spotify:track:a", "2026-09-01T15:00:20Z")];
        assert_eq!(merged(&local, &remote).len(), 1, "twenty seconds apart");
        let distant = vec![play("spotify:track:a", "2026-09-01T15:05:00Z")];
        assert_eq!(merged(&local, &distant).len(), 2, "five minutes apart");
    }

    /// Spotify dates a play when it ends, Spotifast half a minute in, when
    /// it counts. A play both report is one row, minutes apart.
    #[test]
    fn a_play_spotify_dates_at_its_end_is_one_row() {
        // Two songs heard on a Sonos, recorded here as they counted.
        let local = vec![
            song("spotify:track:caramelle", "2026-11-02T01:46:09Z", 191),
            song("spotify:track:limitless", "2026-11-02T01:43:42Z", 146),
        ];
        // Spotify reports each as it ended.
        let remote = vec![
            song("spotify:track:caramelle", "2026-11-02T01:48:51Z", 191),
            song("spotify:track:limitless", "2026-11-02T01:45:40Z", 146),
        ];
        assert_eq!(merged(&local, &remote).len(), 2);
        // A song played back to back: the first report is nearer the
        // second play made here, yet belongs to the first.
        let local = vec![
            song("spotify:track:a", "2026-11-02T01:03:50Z", 200),
            song("spotify:track:a", "2026-11-02T01:00:30Z", 200),
        ];
        let remote = vec![
            song("spotify:track:a", "2026-11-02T01:06:40Z", 200),
            song("spotify:track:a", "2026-11-02T01:03:20Z", 200),
        ];
        assert_eq!(merged(&local, &remote).len(), 2, "two plays, each once");
        // Reported long after the song ended, it is another play.
        let later = vec![song("spotify:track:a", "2026-11-02T01:15:00Z", 200)];
        assert_eq!(merged(&local[1..], &later).len(), 2);
    }

    /// Each source reports every play it heard: a short song played twice
    /// in a row is two plays, however close together they start. Only a
    /// play that both sources report becomes one row.
    #[test]
    fn a_short_song_played_twice_by_one_source_is_two_rows() {
        // A forty-second interlude played twice, on another device.
        let remote = vec![
            play("spotify:track:short", "2026-09-01T15:00:40Z"),
            play("spotify:track:short", "2026-09-01T15:00:00Z"),
        ];
        assert_eq!(merged(&[], &remote).len(), 2, "two plays on another device");
        // The same two plays, made here.
        assert_eq!(merged(&remote, &[]).len(), 2, "two plays on this computer");
        // Made here and reported by Spotify as well: two plays, each once.
        let reported = vec![
            play("spotify:track:short", "2026-09-01T15:00:45Z"),
            play("spotify:track:short", "2026-09-01T15:00:05Z"),
        ];
        assert_eq!(merged(&remote, &reported).len(), 2, "each play once");
    }

    /// A play without a timestamp sorts to the end.
    #[test]
    fn a_play_with_no_time_sinks_to_the_end() {
        let mut timeless = play("spotify:track:timeless", "");
        timeless.played_at = None;
        let local = vec![timeless, play("spotify:track:a", "2026-09-01T09:00:00Z")];
        let rows = merged(&local, &[]);
        let uris: Vec<&str> = rows.iter().map(|play| play.track.uri.as_str()).collect();
        assert_eq!(uris, vec!["spotify:track:a", "spotify:track:timeless"]);
    }

    fn uris(plays: &[PlayHistory]) -> Vec<&str> {
        plays.iter().map(|play| play.track.uri.as_str()).collect()
    }

    /// Spotify lists skipped songs. They stay in Recents, but only the ones
    /// heard long enough count.
    #[test]
    fn songs_skipped_elsewhere_do_not_count() {
        let remote = vec![
            song("heard", "2026-12-24T10:07:42Z", 200),
            song("skipped-2", "2026-12-24T10:04:22Z", 180),
            song("skipped-1", "2026-12-24T10:03:57Z", 240),
            song("part", "2026-12-24T10:03:50Z", 240),
            song("oldest", "2026-12-24T10:03:00Z", 210),
        ];
        assert_eq!(uris(&counted(&[], &remote)), ["heard", "part", "oldest"]);
        assert_eq!(merged(&[], &remote).len(), 5, "Recents still lists all");
    }

    /// The threshold is reached at 30 seconds, not after it.
    #[test]
    fn a_report_counts_from_the_threshold_on() {
        let after = |at: &str| {
            let remote = [
                song("next", at, 200),
                song("oldest", "2026-12-24T10:00:00.500Z", 200),
            ];
            counted(&[], &remote).len()
        };
        assert_eq!(after("2026-12-24T10:00:30.499Z"), 1);
        assert_eq!(after("2026-12-24T10:00:30.500Z"), 2);
    }

    /// A song looped on another device is reported once per round, and
    /// every round was heard whole.
    #[test]
    fn a_loop_missed_here_counts_every_round() {
        let remote = vec![
            song("loop", "2026-12-24T10:11:54Z", 238),
            song("loop", "2026-12-24T10:07:56Z", 238),
            song("loop", "2026-12-24T10:03:58Z", 238),
        ];
        assert_eq!(counted(&[], &remote).len(), 3);
    }

    /// A play both sources report counts once, and its report still dates
    /// the start of the one after it.
    #[test]
    fn a_play_reported_by_both_counts_once() {
        let local = vec![song("here", "2026-12-24T10:00:30Z", 200)];
        let remote = vec![
            song("phone", "2026-12-24T10:06:20Z", 180),
            song("skipped", "2026-12-24T10:03:30Z", 180),
            song("here", "2026-12-24T10:03:20Z", 200),
        ];
        assert_eq!(uris(&counted(&local, &remote)), ["phone", "here"]);
    }

    /// Plays made here counted when they were written down, however close
    /// together they are.
    #[test]
    fn every_play_made_here_counts() {
        let local = vec![
            song("b", "2026-12-24T10:00:10Z", 200),
            song("a", "2026-12-24T10:00:00Z", 200),
        ];
        assert_eq!(uris(&counted(&local, &[])), ["b", "a"]);
    }

    /// Short tracks count after half their length.
    #[test]
    fn short_reports_count_after_half_their_length() {
        let remote = vec![
            song("half", "2026-12-24T10:00:50Z", 40),
            song("skipped", "2026-12-24T10:00:30Z", 40),
            song("oldest", "2026-12-24T10:00:11Z", 40),
        ];
        assert_eq!(uris(&counted(&[], &remote)), ["half", "oldest"]);
    }

    /// Undated plays from either source count and sort to the end.
    #[test]
    fn undated_plays_count() {
        let undated = |uri: &str| {
            let mut undated = play(uri, "");
            undated.played_at = None;
            undated
        };
        let local = vec![undated("here"), song("a", "2026-12-24T10:00:00Z", 100)];
        let remote = vec![undated("there"), song("b", "2026-12-24T09:00:00Z", 100)];
        assert_eq!(
            uris(&counted(&local, &remote)),
            ["a", "b", "here", "there"]
        );
    }

    /// The newest play comes first and the list is capped.
    #[test]
    fn the_newest_play_is_first_and_the_list_is_capped() {
        let mut history = History::default();
        let at: jiff::Timestamp = "2026-09-01T09:00:00Z".parse().unwrap();
        for index in 0..KEPT + 10 {
            history.record(
                Track {
                    uri: format!("spotify:track:{index}"),
                    ..Track::default()
                },
                at,
            );
        }
        assert_eq!(history.plays().len(), KEPT, "the oldest fall off the end");
        assert_eq!(
            history.plays()[0].track.uri,
            format!("spotify:track:{}", KEPT + 9),
            "the newest is first"
        );
    }

    /// A save replaces the whole file and leaves no temporary behind, and a
    /// second save over it reads back the newer history.
    #[test]
    fn a_saved_history_reads_back_whole() {
        let dir =
            std::env::temp_dir().join(format!("spotifast-history-{:016x}", rand::random::<u64>()));
        let path = dir.join("history.json");
        let at: jiff::Timestamp = "2026-09-01T09:00:00Z".parse().unwrap();
        let files = Writer::new();
        let mut history = History::default();
        for uri in ["spotify:track:a", "spotify:track:b"] {
            history.record(
                Track {
                    uri: uri.into(),
                    ..Track::default()
                },
                at,
            );
            history.save(&files, &path);
        }
        assert!(files.flush(Duration::from_secs(10)));
        let read = History::load(&path);
        let uris: Vec<_> = read
            .plays()
            .iter()
            .map(|play| play.track.uri.as_str())
            .collect();
        assert_eq!(uris, ["spotify:track:b", "spotify:track:a"]);
        assert!(crate::util::temporary_files(path.parent().unwrap()).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A save that cannot write keeps the plays to write, so the next save
    /// still has them rather than losing the song just recorded.
    #[test]
    fn a_failed_save_keeps_the_history_to_write() {
        let dir =
            std::env::temp_dir().join(format!("spotifast-history-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        // A file where the history's folder should be: nothing can be
        // written under it.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, "").unwrap();
        let mut history = History::default();
        history.record(
            Track {
                uri: "spotify:track:a".into(),
                ..Track::default()
            },
            "2026-09-01T09:00:00Z".parse().unwrap(),
        );
        let files = Writer::new();
        history.save(&files, &blocked.join("history.json"));
        assert!(files.flush(Duration::from_secs(10)));
        assert!(history.needs_save(), "the failed write is still to be done");

        let path = dir.join("history.json");
        history.save(&files, &path);
        assert!(files.flush(Duration::from_secs(10)));
        assert!(!history.needs_save());
        assert_eq!(History::load(&path).plays().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The history is readable by its owner only, even when it replaces a
    /// file others could read.
    #[cfg(unix)]
    #[test]
    fn the_history_is_kept_from_other_accounts() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("spotifast-history-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        std::fs::write(&path, "[]").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut history = History::default();
        history.record(
            Track {
                uri: "spotify:track:a".into(),
                ..Track::default()
            },
            "2026-09-01T09:00:00Z".parse().unwrap(),
        );
        let files = Writer::new();
        history.save(&files, &path);
        assert!(files.flush(Duration::from_secs(10)));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stats_for_date_in_sums_duration_for_local_date() {
        let now = jiff::Timestamp::now();
        let local_today = now.to_zoned_datetime(jiff::tz::TimeZone::system()).date();
        let yesterday = local_today.yesterday().unwrap();
        let plays = vec![
            PlayHistory {
                track: Track {
                    uri: "spotify:track:a".into(),
                    duration_ms: 120_000,
                    ..Track::default()
                },
                played_at: Some(now.to_string()),
                listened_ms: None,
                context: None,
            },
            PlayHistory {
                track: Track {
                    uri: "spotify:track:a".into(),
                    duration_ms: 180_000,
                    ..Track::default()
                },
                played_at: Some(now.to_string()),
                listened_ms: None,
                context: None,
            },
        ];
        assert_eq!(stats_for_date_in(&plays, local_today), (2, 300_000));
        assert_eq!(stats_for_date_in(&plays, yesterday), (0, 0));
    }

    #[test]
    fn week_start_monday_and_weekly_stats_reset_on_monday() {
        let monday = jiff::civil::date(2026, 11, 16);
        let sunday_before = jiff::civil::date(2026, 11, 15);
        let wednesday = jiff::civil::date(2026, 11, 18);
        let sunday_end = jiff::civil::date(2026, 11, 22);
        let next_monday = jiff::civil::date(2026, 11, 23);

        assert_eq!(week_start_monday(monday), monday);
        assert_eq!(week_start_monday(wednesday), monday);
        assert_eq!(week_start_monday(sunday_end), monday);
        assert_eq!(week_start_monday(next_monday), next_monday);

        let plays = vec![
            song("spotify:track:prev-sun", "2026-11-15", 100),
            song("spotify:track:mon", "2026-11-16", 120),
            song("spotify:track:wed", "2026-11-18", 180),
            song("spotify:track:sun", "2026-11-22", 200),
        ];
        assert_eq!(
            stats_for_range_in(&plays, week_start_monday(sunday_before), sunday_before),
            (1, 100_000)
        );
        assert_eq!(
            stats_for_range_in(&plays, week_start_monday(sunday_end), sunday_end),
            (3, 500_000)
        );
        assert_eq!(
            stats_for_range_in(&plays, week_start_monday(next_monday), next_monday),
            (0, 0)
        );
    }

    #[test]
    fn top_tracks_in_ranks_last_seven_days_by_count_then_recency() {
        let end = jiff::civil::date(2026, 11, 17);
        let start = end.checked_sub(jiff::Span::new().days(6)).unwrap();
        let plays = vec![
            song("spotify:track:b", "2026-11-17", 120),
            song("spotify:track:a", "2026-11-16", 120),
            song("spotify:track:c", "2026-11-15", 120),
            song("spotify:track:b", "2026-11-14", 120),
            song("spotify:track:c", "2026-11-11", 120),
            // 8 days old: outside the inclusive 7-day window [Nov 11..Nov 17].
            song("spotify:track:a", "2026-11-10", 120),
            song("spotify:track:a", "2026-11-09", 120),
        ];
        let ranked = top_tracks_in(&plays, start, end, 10);
        let uris: Vec<&str> = ranked.iter().map(|track| track.uri.as_str()).collect();
        // `b` (2) and `c` (2) outrank `a` (1 within range); `b` comes before `c` as more recent.
        assert_eq!(
            uris,
            vec!["spotify:track:b", "spotify:track:c", "spotify:track:a"]
        );
    }

    #[test]
    fn stats_analytics_cover_week_bounds_streaks_hours_and_rankings() {
        let tz = jiff::tz::TimeZone::UTC;
        let wed = jiff::civil::date(2026, 11, 18); // Wednesday
        assert_eq!(
            week_bounds_monday(wed),
            (jiff::civil::date(2026, 11, 16), jiff::civil::date(2026, 11, 22))
        );
        assert_eq!(
            previous_week_bounds(wed),
            (jiff::civil::date(2026, 11, 9), jiff::civil::date(2026, 11, 15))
        );
        assert_eq!(
            StatsPeriod::ThisWeek.date_range(wed),
            Some((jiff::civil::date(2026, 11, 16), wed))
        );
        assert_eq!(
            StatsPeriod::ThisWeek.previous_range(wed),
            Some((jiff::civil::date(2026, 11, 9), jiff::civil::date(2026, 11, 11)))
        );

        let make = |id: &str, artist: &str, album: &str, at: &str, secs: u32| PlayHistory {
            track: Track {
                id: Some(id.into()),
                uri: format!("spotify:track:{id}"),
                name: id.into(),
                duration_ms: secs * 1000,
                artists: vec![crate::api::models::ArtistRef {
                    id: Some(format!("a-{artist}")),
                    name: artist.into(),
                    uri: Some(format!("spotify:artist:a-{artist}")),
                }],
                album: Some(Album {
                    id: format!("alb-{album}"),
                    uri: format!("spotify:album:alb-{album}"),
                    name: album.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            played_at: Some(at.into()),
            listened_ms: None,
            context: None,
        };

        let plays = vec![
            make("t1", "Alpha", "One", "2026-11-18T20:15:00Z", 180),
            make("t1", "Alpha", "One", "2026-11-18T20:05:00Z", 180),
            make("t2", "Beta", "Two", "2026-11-17T09:00:00Z", 120),
            make("t3", "Alpha", "One", "2026-11-16T14:00:00Z", 240),
            // Previous week Monday (included in previous_range)
            make("t4", "Gamma", "Three", "2026-11-09T21:00:00Z", 300),
        ];

        let summary = listening_summary_with_tz(&plays, StatsPeriod::ThisWeek, wed, &tz);
        assert_eq!(summary.plays, 4);
        assert_eq!(summary.total_ms, 720_000);
        assert_eq!(summary.prev_total_ms, Some(300_000));
        assert_eq!(summary.unique_tracks, 3);
        assert_eq!(summary.unique_artists, 2);
        assert_eq!(summary.streak_days, 3);
        assert_eq!(summary.peak_hour, Some(20));
        assert_eq!(summary.time_of_day_plays, [1, 1, 2, 0]);

        let week = daily_breakdown_week_with_tz(&plays, wed, &tz);
        assert_eq!(week[0].plays, 1);
        assert_eq!(week[1].plays, 1);
        assert_eq!(week[2].plays, 2);
        assert_eq!(week[3].plays, 0);

        let range = StatsPeriod::ThisWeek.date_range(wed);
        let artists = top_artists_with_tz(&plays, range, 5, &tz);
        assert_eq!(artists[0].name, "Alpha");
        assert_eq!(artists[0].count, 3);
        let albums = top_albums_with_tz(&plays, range, 5, &tz);
        assert_eq!(albums[0].album.name, "One");
        assert_eq!(albums[0].count, 3);
        let ranked = top_tracks_with_counts_with_tz(&plays, range, 5, &tz);
        assert_eq!(ranked[0].track.uri, "spotify:track:t1");
        assert_eq!(ranked[0].count, 2);
    }

    #[test]
    fn history_revision_increments_on_load_record_and_clear() {
        let default_history = History::default();
        assert_eq!(default_history.revision(), 0);

        let dir =
            std::env::temp_dir().join(format!("spotifast-history-rev-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("history.json");
        let _ = std::fs::remove_file(&path);

        let mut history = History::load(&path);
        assert_eq!(history.revision(), 1);

        let ts: jiff::Timestamp = "2026-12-23T10:00:00Z".parse().unwrap();
        let track = Track {
            uri: "spotify:track:rev1".into(),
            name: "Rev 1".into(),
            duration_ms: 180_000,
            ..Default::default()
        };
        history.record(track, ts);
        assert_eq!(history.revision(), 2);

        history.clear();
        assert_eq!(history.revision(), 3);

        // Clearing an already-empty history is a no-op and does not bump revision.
        history.clear();
        assert_eq!(history.revision(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
