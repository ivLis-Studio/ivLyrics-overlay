import type { LyricsData } from "./types";

const PENDING_LYRICS_MAX_AGE_MS = 2_000;
const MAX_PENDING_TRACKS = 8;

export type TrackLyricsUpdate =
  | { type: "show"; lyrics: LyricsData }
  | { type: "clear" }
  | null;

export function createOverlayTrackLyrics(now = Date.now) {
  let progressTrack: string | null = null;
  let displayedTrack: string | null = null;
  const pending = new Map<string, { lyrics: LyricsData; receivedAt: number }>();

  function forgetExpired(time: number) {
    for (const [trackUri, entry] of pending) {
      if (time - entry.receivedAt > PENDING_LYRICS_MAX_AGE_MS) pending.delete(trackUri);
    }
  }

  function show(lyrics: LyricsData): TrackLyricsUpdate {
    displayedTrack = lyrics.trackUri || null;
    return { type: "show", lyrics };
  }

  return {
    receiveLyrics(lyrics: LyricsData): TrackLyricsUpdate {
      const trackUri = lyrics.trackUri || null;
      if (trackUri && progressTrack && trackUri !== progressTrack) {
        const receivedAt = now();
        forgetExpired(receivedAt);
        // Refresh insertion order so each URI keeps only its latest payload.
        pending.delete(trackUri);
        pending.set(trackUri, { lyrics, receivedAt });
        const oldest = pending.keys().next().value;
        if (pending.size > MAX_PENDING_TRACKS && oldest !== undefined) pending.delete(oldest);
        return null;
      }
      if (trackUri) pending.delete(trackUri);
      else pending.clear(); // An unnamed legacy packet has no later track to match.
      return show(lyrics);
    },

    receiveProgress(trackUri?: string | null): TrackLyricsUpdate {
      if (!trackUri) return null;
      progressTrack = trackUri;
      const next = pending.get(trackUri);
      pending.delete(trackUri);
      forgetExpired(now());
      if (next) {
        return show(next.lyrics);
      }
      if (!displayedTrack || displayedTrack === trackUri) return null;
      displayedTrack = null;
      return { type: "clear" };
    },

    reset() {
      progressTrack = null;
      displayedTrack = null;
      pending.clear();
    },
  };
}
