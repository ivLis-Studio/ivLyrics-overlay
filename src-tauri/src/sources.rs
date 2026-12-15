use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::{LyricsData, ProgressData};

/// A sender that does not announce its heartbeat is current for five seconds,
/// the same window after which the overlay hides lyrics without new data.
const DEFAULT_FRESHNESS: Duration = Duration::from_secs(5);
const MAX_FRESHNESS: Duration = Duration::from_secs(60);
/// Senders that stay silent this long are dropped from memory.
const FORGET_AFTER: Duration = Duration::from_secs(10 * 60);
const PENDING_LYRICS_MAX_AGE: Duration = Duration::from_secs(2);
const MAX_PENDING_TRACKS: usize = 8;

fn named_track(track_uri: &Option<String>) -> Option<&str> {
    track_uri.as_deref().filter(|uri| !uri.is_empty())
}

#[derive(Default)]
struct Source {
    lyrics: Option<LyricsData>,
    pending_lyrics: VecDeque<(LyricsData, Instant)>,
    track_uri: Option<String>,
    progress: Option<ProgressData>,
    latest_sample: Option<(u64, Instant)>,
    last_seen: Option<Instant>,
    playing_since: Option<Instant>,
}

impl Source {
    fn receive_lyrics(&mut self, lyrics: LyricsData, now: Instant) -> bool {
        match named_track(&lyrics.track_uri) {
            Some(track_uri) => {
                self.pending_lyrics.retain(|(pending, received_at)| {
                    named_track(&pending.track_uri) != Some(track_uri)
                        && now.saturating_duration_since(*received_at) <= PENDING_LYRICS_MAX_AGE
                });
                if self
                    .track_uri
                    .as_deref()
                    .is_some_and(|uri| uri != track_uri)
                {
                    if self.pending_lyrics.len() == MAX_PENDING_TRACKS {
                        self.pending_lyrics.pop_front();
                    }
                    self.pending_lyrics.push_back((lyrics, now));
                    return false;
                }
            }
            None => self.pending_lyrics.clear(),
        }
        self.lyrics = Some(lyrics);
        true
    }

    fn match_progress_track(&mut self, progress: &ProgressData, now: Instant) -> bool {
        let Some(track_uri) = named_track(&progress.track_uri) else {
            return false;
        };
        if self.track_uri.as_deref() != Some(track_uri) {
            self.track_uri = Some(track_uri.to_owned());
        }
        let matching_index = self
            .pending_lyrics
            .iter()
            .position(|(lyrics, _)| named_track(&lyrics.track_uri) == Some(track_uri));
        // Take a first matching packet before expiring entries for unrelated tracks.
        let pending = matching_index.and_then(|index| self.pending_lyrics.remove(index));
        self.pending_lyrics.retain(|(_, received_at)| {
            now.saturating_duration_since(*received_at) <= PENDING_LYRICS_MAX_AGE
        });
        if let Some((lyrics, _)) = pending {
            self.lyrics = Some(lyrics);
            return true;
        }
        if self
            .lyrics
            .as_ref()
            .and_then(|lyrics| named_track(&lyrics.track_uri))
            .is_some_and(|uri| uri != track_uri)
        {
            self.lyrics = None;
        }
        false
    }

    fn freshness(&self) -> Duration {
        self.progress
            .as_ref()
            .and_then(|progress| progress.heartbeat_ms)
            .map(|ms| {
                (Duration::from_millis(ms) * 2 + Duration::from_secs(1))
                    .clamp(DEFAULT_FRESHNESS, MAX_FRESHNESS)
            })
            .unwrap_or(DEFAULT_FRESHNESS)
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.last_seen
            .is_some_and(|seen| now.saturating_duration_since(seen) <= self.freshness())
    }

    fn is_playing(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|progress| progress.is_playing)
    }
}

/// What the overlay window must receive after a payload.
#[derive(Debug)]
pub enum Update {
    Lyrics(LyricsData),
    Progress {
        progress: ProgressData,
        lyrics: Option<LyricsData>,
    },
    /// Another sender is now shown: replace the displayed state with its own.
    Switch {
        lyrics: Option<LyricsData>,
        progress: Option<ProgressData>,
    },
}

#[derive(Debug)]
pub struct Receipt {
    /// None when the payload belongs to a sender that is not shown.
    pub update: Option<Update>,
    pub active: bool,
    pub has_lyrics: bool,
    pub lyrics_track_uri: Option<String>,
}

/// Several programs may send lyrics to the overlay at once. Each keeps its own
/// state, and one of them is shown:
/// - a sender that is playing replaces one that is paused or has gone silent;
/// - when two are playing, the one that started playing last is shown;
/// - a paused or silent sender never replaces the one that is shown.
#[derive(Default)]
pub struct SourceHub {
    sources: HashMap<String, Source>,
    active: Option<String>,
}

impl SourceHub {
    pub fn receive_lyrics(&mut self, key: &str, lyrics: LyricsData, now: Instant) -> Receipt {
        let show = self.touch(key, now).receive_lyrics(lyrics, now);
        self.deliver(key, now, |source| {
            if show {
                source.lyrics.clone().map(Update::Lyrics)
            } else {
                None
            }
        })
    }

    pub fn receive_progress(&mut self, key: &str, progress: ProgressData, now: Instant) -> Receipt {
        if let Some(source) = self.sources.get(key) {
            if let Some((sampled_at, (previous, received_at))) =
                progress.sampled_at_ms.zip(source.latest_sample)
            {
                // A sender can restart after its wall clock moved backward.
                // Order only the reports from its current heartbeat window.
                if sampled_at <= previous
                    && now.saturating_duration_since(received_at) <= source.freshness()
                {
                    return self.receipt(key, None);
                }
            }
        }
        let source = self.touch(key, now);
        if let Some(sampled_at) = progress.sampled_at_ms {
            source.latest_sample = Some((sampled_at, now));
        }
        if !progress.is_playing {
            source.playing_since = None;
        } else if !source.is_playing() {
            source.playing_since = Some(now);
        }
        let promoted_lyrics = source.match_progress_track(&progress, now);
        source.progress = Some(progress);
        self.deliver(key, now, |source| {
            source.progress.clone().map(|progress| Update::Progress {
                progress,
                lyrics: if promoted_lyrics {
                    source.lyrics.clone()
                } else {
                    None
                },
            })
        })
    }

    /// The state of the sender that is shown, for a reloaded overlay window.
    pub fn shown(&self) -> (Option<LyricsData>, Option<ProgressData>) {
        self.active
            .as_deref()
            .and_then(|key| self.sources.get(key))
            .map(|source| (source.lyrics.clone(), source.progress.clone()))
            .unwrap_or((None, None))
    }

    fn touch(&mut self, key: &str, now: Instant) -> &mut Source {
        let active = self.active.clone();
        self.sources.retain(|name, source| {
            name == key
                || active.as_deref() == Some(name.as_str())
                || source
                    .last_seen
                    .is_some_and(|seen| now.saturating_duration_since(seen) < FORGET_AFTER)
        });
        let source = self.sources.entry(key.to_string()).or_default();
        source.last_seen = Some(now);
        source
    }

    fn deliver(
        &mut self,
        key: &str,
        now: Instant,
        current: impl FnOnce(&Source) -> Option<Update>,
    ) -> Receipt {
        let update = if self.active.as_deref() == Some(key) {
            current(&self.sources[key])
        } else if self.takes_over(key, now) {
            self.active = Some(key.to_string());
            let source = &self.sources[key];
            Some(Update::Switch {
                lyrics: source.lyrics.clone(),
                progress: source.progress.clone(),
            })
        } else {
            None
        };
        self.receipt(key, update)
    }

    fn receipt(&self, key: &str, update: Option<Update>) -> Receipt {
        let source = &self.sources[key];
        Receipt {
            update,
            active: self.active.as_deref() == Some(key),
            has_lyrics: source.lyrics.is_some(),
            lyrics_track_uri: source
                .lyrics
                .as_ref()
                .and_then(|lyrics| lyrics.track_uri.clone()),
        }
    }

    fn takes_over(&self, key: &str, now: Instant) -> bool {
        let Some(shown) = self
            .active
            .as_deref()
            .and_then(|name| self.sources.get(name))
        else {
            return true;
        };
        if !shown.is_fresh(now) {
            return true;
        }
        let candidate = &self.sources[key];
        candidate.is_playing()
            && (!shown.is_playing() || candidate.playing_since > shown.playing_since)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lyrics(uri: &str) -> LyricsData {
        serde_json::from_value(serde_json::json!({
            "trackUri": uri,
            "track": { "title": uri, "artist": "Artist", "album": "Album", "duration": 180000 },
            "lyrics": [{ "startTime": 0, "endTime": 1000, "text": uri }],
            "isSynced": true
        }))
        .unwrap()
    }

    fn progress(uri: &str, playing: bool, heartbeat_ms: Option<u64>) -> ProgressData {
        serde_json::from_value(serde_json::json!({
            "trackUri": uri,
            "position": 1000,
            "isPlaying": playing,
            "heartbeatMs": heartbeat_ms
        }))
        .unwrap()
    }

    fn shown_uri(hub: &SourceHub) -> Option<String> {
        hub.shown().0.and_then(|lyrics| lyrics.track_uri)
    }

    #[test]
    fn a_restarted_sender_can_recover_after_its_sample_clock_moves_backward() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        let mut original = progress("spotify:one", true, Some(2000));
        original.sampled_at_ms = Some(10_000);
        hub.receive_progress("spotify", original, start);

        let mut restarted = progress("spotify:two", true, Some(2000));
        restarted.sampled_at_ms = Some(1000);
        assert!(hub
            .receive_progress("spotify", restarted.clone(), start + Duration::from_secs(1))
            .update
            .is_none());
        hub.receive_lyrics("spotify", lyrics("spotify:two"), start + DEFAULT_FRESHNESS);
        let received = hub.receive_progress(
            "spotify",
            restarted,
            start + DEFAULT_FRESHNESS + Duration::from_millis(1),
        );
        let Some(Update::Progress {
            lyrics: Some(promoted),
            ..
        }) = received.update
        else {
            panic!("restarted progress should promote the pending lyrics");
        };
        assert_eq!(promoted.track_uri.as_deref(), Some("spotify:two"));
        assert_eq!(shown_uri(&hub).as_deref(), Some("spotify:two"));
        assert_eq!(hub.shown().1.unwrap().sampled_at_ms, Some(1000));
    }

    #[test]
    fn a_paused_sender_cannot_replace_another_program_that_is_playing() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        hub.receive_progress("spotify", progress("spotify:one", false, Some(2000)), start);
        hub.receive_lyrics("spotify", lyrics("spotify:one"), start);
        let switch = hub.receive_progress("player", progress("player:two", true, None), start);
        assert!(matches!(
            switch.update,
            Some(Update::Switch {
                progress: Some(_),
                ..
            })
        ));
        hub.receive_lyrics("player", lyrics("player:two"), start);
        assert_eq!(shown_uri(&hub).as_deref(), Some("player:two"));

        for second in 1..30 {
            let now = start + Duration::from_secs(second);
            let paused =
                hub.receive_progress("spotify", progress("spotify:one", false, Some(2000)), now);
            assert!(
                paused.update.is_none(),
                "paused Spotify heartbeats stay hidden"
            );
            assert!(!paused.active);
            hub.receive_progress("player", progress("player:two", true, None), now);
        }
        assert_eq!(shown_uri(&hub).as_deref(), Some("player:two"));
    }

    #[test]
    fn the_sender_that_starts_playing_last_is_shown() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        hub.receive_progress("player", progress("player:two", true, None), start);
        hub.receive_lyrics("player", lyrics("player:two"), start);
        hub.receive_lyrics("spotify", lyrics("spotify:one"), start);
        assert_eq!(
            shown_uri(&hub).as_deref(),
            Some("player:two"),
            "lyrics alone do not take over"
        );

        let resumed = hub.receive_progress(
            "spotify",
            progress("spotify:one", true, Some(2000)),
            start + Duration::from_secs(1),
        );
        match resumed.update {
            Some(Update::Switch {
                lyrics: Some(lyrics),
                progress: Some(progress),
            }) => {
                assert_eq!(lyrics.track_uri.as_deref(), Some("spotify:one"));
                assert!(progress.is_playing);
            }
            other => panic!("Spotify should replace the display with its own state: {other:?}"),
        }
        let older = hub.receive_progress(
            "player",
            progress("player:two", true, None),
            start + Duration::from_secs(2),
        );
        assert!(
            older.update.is_none(),
            "a sender that kept playing does not take the display back"
        );

        let paused = hub.receive_progress(
            "spotify",
            progress("spotify:one", false, Some(2000)),
            start + Duration::from_secs(3),
        );
        assert!(
            matches!(paused.update, Some(Update::Progress { lyrics: None, .. })),
            "the shown sender's pause is delivered"
        );
        let back = hub.receive_progress(
            "player",
            progress("player:two", true, None),
            start + Duration::from_secs(4),
        );
        assert!(
            matches!(back.update, Some(Update::Switch { .. })),
            "a playing sender replaces a paused one"
        );
    }

    #[test]
    fn a_silent_sender_is_replaced_after_its_announced_heartbeat_window() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        hub.receive_progress(
            "spotify",
            progress("spotify:one", false, Some(10_000)),
            start,
        );
        let early = hub.receive_progress(
            "player",
            progress("player:two", false, None),
            start + Duration::from_secs(20),
        );
        assert!(
            early.update.is_none(),
            "a ten-second heartbeat stays current for 21 seconds"
        );
        let late = hub.receive_progress(
            "player",
            progress("player:two", false, None),
            start + Duration::from_secs(22),
        );
        assert!(matches!(
            late.update,
            Some(Update::Switch {
                lyrics: None,
                progress: Some(_)
            })
        ));

        let mut legacy = SourceHub::default();
        legacy.receive_progress("old", progress("old:one", false, None), start);
        let replaced =
            legacy.receive_lyrics("new", lyrics("new:two"), start + Duration::from_secs(6));
        assert!(matches!(
            replaced.update,
            Some(Update::Switch {
                lyrics: Some(_),
                progress: None
            })
        ));
    }

    #[test]
    fn receipts_report_the_lyrics_each_sender_has_delivered() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        let first =
            hub.receive_progress("spotify", progress("spotify:one", true, Some(2000)), start);
        assert!(first.active && !first.has_lyrics && first.lyrics_track_uri.is_none());
        hub.receive_lyrics("spotify", lyrics("spotify:one"), start);
        let next =
            hub.receive_progress("spotify", progress("spotify:two", true, Some(2000)), start);
        assert!(!next.has_lyrics && next.lyrics_track_uri.is_none());
    }

    #[test]
    fn queued_lyrics_survive_late_packets_and_remain_available_after_window_reload() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        let source = "spotify";
        hub.receive_progress(source, progress("spotify:one", true, None), start);
        hub.receive_lyrics(source, lyrics("spotify:one"), start);
        let early = hub.receive_lyrics(source, lyrics("spotify:three"), start);
        assert!(early.update.is_none());
        assert_eq!(early.lyrics_track_uri.as_deref(), Some("spotify:one"));
        hub.receive_lyrics(source, lyrics("spotify:one"), start);
        hub.receive_lyrics(source, lyrics("spotify:two"), start);
        assert_eq!(shown_uri(&hub).as_deref(), Some("spotify:one"));

        let next = hub.receive_progress(source, progress("spotify:three", true, None), start);
        assert!(next.has_lyrics);
        assert_eq!(next.lyrics_track_uri.as_deref(), Some("spotify:three"));
        assert!(
            matches!(next.update, Some(Update::Progress { lyrics: Some(lyrics), progress })
            if lyrics.track_uri == progress.track_uri)
        );
        assert_eq!(shown_uri(&hub).as_deref(), Some("spotify:three"));

        let old = hub.receive_lyrics(source, lyrics("spotify:two"), start);
        assert!(old.update.is_none());
        assert_eq!(old.lyrics_track_uri.as_deref(), Some("spotify:three"));
        assert_eq!(shown_uri(&hub).as_deref(), Some("spotify:three"));
    }

    #[test]
    fn long_silent_senders_are_forgotten_but_the_shown_one_is_kept() {
        let mut hub = SourceHub::default();
        let start = Instant::now();
        hub.receive_lyrics("shown", lyrics("shown:one"), start);
        hub.receive_lyrics("other", lyrics("other:one"), start);
        hub.receive_lyrics(
            "third",
            lyrics("third:one"),
            start + FORGET_AFTER + Duration::from_secs(1),
        );
        assert!(hub.sources.contains_key("shown"));
        assert!(!hub.sources.contains_key("other"));
        assert!(hub.sources.contains_key("third"));
    }
}
