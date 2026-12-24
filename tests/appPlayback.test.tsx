import React from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import { build } from "esbuild";
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm, readFile } from "node:fs/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
import { FakeFrames } from "./fakeFrames";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

test("production App playback, bootstrap and supplement regressions", async (t) => {
  const temporary = await mkdtemp(fileURLToPath(new URL("./.app-test-", import.meta.url)));
  const output = `${temporary}/App.mjs`;
  const originalGlobals = new Map<string, PropertyDescriptor | undefined>();
  const setGlobal = (key: string, value: unknown) => {
    if (!originalGlobals.has(key)) originalGlobals.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  };
  let renderer: ReactTestRenderer | undefined;
  try {
    await build({
      entryPoints: [fileURLToPath(new URL("../src/App.tsx", import.meta.url))],
      outfile: output, bundle: true, format: "esm", platform: "node", jsx: "automatic",
      external: ["react", "react/jsx-runtime"], loader: { ".css": "empty" },
      define: { __APP_VERSION__: '"1.2.5"' },
      plugins: [{ name: "native-test-boundary", setup(builder) {
        builder.onLoad({ filter: /[/\\]src[/\\]App\.tsx$/ }, async (args) => ({
          contents: (await readFile(args.path, "utf8")).replace("function App() {", "function App() { globalThis.__overlayAppRenders++;"),
          loader: "tsx",
        }));
        builder.onResolve({ filter: /^@tauri-apps\// }, (args) => ({ path: args.path, namespace: "native" }));
        builder.onLoad({ filter: /.*/, namespace: "native" }, () => ({ contents: `
          export const listen = (...args) => globalThis.__overlayNativeTest.listen(...args);
          export const invoke = (...args) => globalThis.__overlayNativeTest.invoke(...args);
          export const check = async () => null;
          export const relaunch = async () => {};
          export const openUrl = async () => {};
        ` }));
        builder.onResolve({ filter: /^\.\/(SettingsPanel|SetupWizard)$/ }, (args) => ({ path: args.path, namespace: "settings" }));
        builder.onLoad({ filter: /.*/, namespace: "settings" }, () => ({ contents: "export default function SettingsUI() { return null; }" }));
      } }],
    });
    const App = (await import(pathToFileURL(output).href)).default;
    const frames = new FakeFrames();
    frames.time = performance.now();
    const listeners = new Map<string, Set<(event: { payload: unknown }) => void>>();
    const calls: string[] = [];
    const timers = new Map<number, () => void>();
    const timerDelays = new Map<number, number | undefined>();
    const browserListeners = new Map<string, Set<(event: unknown) => void>>();
    const bootstraps: Promise<unknown>[] = [];
    let timerId = 0;
    const storage = new Map([
      ["overlay-setup-complete", "true"],
      ["overlay-settings-v3", JSON.stringify({ hoverAppearance: "transparent", isLocked: true })],
    ]);
    const browser = {
      location: { search: "?settings=true" },
      addEventListener(name: string, callback: (event: unknown) => void) {
        const stream = browserListeners.get(name) || new Set();
        browserListeners.set(name, stream);
        stream.add(callback);
      },
      removeEventListener(name: string, callback: (event: unknown) => void) {
        browserListeners.get(name)?.delete(callback);
      },
      setTimeout(callback: () => void, delay?: number) {
        timers.set(++timerId, callback);
        timerDelays.set(timerId, delay);
        return timerId;
      },
      clearTimeout(id?: number) {
        if (id === undefined) return;
        timers.delete(id);
        timerDelays.delete(id);
      },
    };
    const native = {
      listen(name: string, callback: (event: { payload: unknown }) => void) {
        calls.push(`listen:${name}`);
        const stream = listeners.get(name) || new Set();
        listeners.set(name, stream);
        stream.add(callback);
        return Promise.resolve(() => stream.delete(callback));
      },
      invoke(name: string) {
        calls.push(`invoke:${name}`);
        return name === "get_latest_payloads"
          ? bootstraps.shift() || Promise.resolve({})
          : Promise.resolve(undefined);
      },
    };
    setGlobal("window", browser);
    setGlobal("navigator", { language: "en", languages: ["en"], platform: "MacIntel" });
    setGlobal("localStorage", { getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value), removeItem: (key: string) => storage.delete(key) });
    setGlobal("requestAnimationFrame", frames.request);
    setGlobal("cancelAnimationFrame", frames.cancel);
    setGlobal("__overlayNativeTest", native);
    setGlobal("__overlayAppRenders", 0);
    await act(async () => { renderer = create(<App />); });
    assert.ok(calls.includes("listen:lock-state-update"), "settings still receives tray lock changes");
    for (const call of ["listen:lyrics-update", "listen:progress-update", "listen:overlay-hover", "listen:unlock-progress", "invoke:get_latest_payloads"]) {
      assert.ok(!calls.includes(call), `settings must skip ${call}`);
    }
    assert.equal(frames.pending.size, 0);
    await act(() => { renderer!.unmount(); renderer = undefined; });

    browser.location.search = "";
    calls.length = 0;
    await act(async () => { renderer = create(<App />); });
    assert.ok(calls.includes("invoke:get_latest_payloads"));
    const emit = (name: string, payload: unknown) => {
      listeners.get(name)?.forEach((callback) => callback({ payload }));
    };
    const progress = (position = 1000, isPlaying = true, trackUri = "spotify:track:one") => emit("progress-update", {
      progressData: { trackUri, position, isPlaying },
    });
    await act(() => {
      progress();
      emit("lyrics-update", { lyricsData: { trackUri: "spotify:track:one", track: { title: "One", artist: "Artist" }, isSynced: true,
        lyrics: [{ startTime: 0, text: "A", syllables: [{ text: "A", startTime: 0, endTime: 10000 }] }] } });
    });
    assert.equal(frames.pending.size, 1);
    const countRenders = () => Reflect.get(globalThis, "__overlayAppRenders") as number;
    const beforeFrames = countRenders();
    assert.ok(beforeFrames > 0, "App render instrumentation must run on every host platform");
    const firstFrame = performance.now();
    for (let frame = 1; frame <= 60; frame++) await act(() => frames.advance(firstFrame + frame * 10));
    assert.equal(countRenders(), beforeFrames, "60 karaoke frames do not render the production App");
    await act(() => emit("overlay-hover", true));
    assert.equal(frames.pending.size, 0, "fully transparent hover stops interpolation");
    await act(() => emit("overlay-hover", false));
    assert.equal(frames.pending.size, 1);
    await act(() => timers.get(timerId)!());
    assert.equal(frames.pending.size, 0, "data timeout stops interpolation");
    await act(() => progress(1500));
    assert.equal(frames.pending.size, 1, "fresh data wakes interpolation");
    await act(() => progress(1600, false));
    assert.equal(frames.pending.size, 0, "paused playback has no animation loop");
    await act(() => {
      emit("lyrics-update", { lyricsData: { trackUri: "spotify:track:two", track: { title: "Two", artist: "Artist" }, isSynced: true,
        lyrics: [{ startTime: 0, text: "B", syllables: [{ text: "B", startTime: 0, endTime: 10000 }] }] } });
    });
    assert.ok(renderer!.root.findByProps({ className: "track-text" }).children.join("").includes("Artist - One"), "future-track lyrics remain pending");
    await act(() => progress(100, true, "spotify:track:two"));
    assert.ok(renderer!.root.findByProps({ className: "track-text" }).children.join("").includes("Artist - Two"), "matching progress applies pending lyrics");
    await act(() => { renderer!.unmount(); renderer = undefined; });
    assert.equal(frames.pending.size, 0);
    assert.ok([...listeners.values()].every((stream) => stream.size === 0));

    const deferred = () => {
      let resolve!: (value: unknown) => void;
      const promise = new Promise((done) => { resolve = done; });
      return { promise, resolve };
    };
    const settings = (extra: Record<string, unknown> = {}) => ({
      lyricsPrevLines: 0, lyricsNextLines: 0, hideWhenPaused: false, ...extra,
    });
    const mount = async (extra: Record<string, unknown> = {}) => {
      storage.set("overlay-settings-v3", JSON.stringify(settings(extra)));
      await act(async () => { renderer = create(<App />); });
    };
    const unmount = async () => {
      await act(() => { renderer!.unmount(); renderer = undefined; });
    };
    t.afterEach(async () => { if (renderer) await unmount(); });
    const updateSettings = async (extra: Record<string, unknown>) => {
      const newValue = JSON.stringify(settings(extra));
      await act(() => browserListeners.get("storage")?.forEach((callback) => callback({
        key: "overlay-settings-v3", newValue,
      })));
    };
    const markup = () => JSON.stringify(renderer!.toJSON());
    const baseLyrics = (trackUri = "spotify:track:one", translated = false) => ({
      trackUri, track: { title: trackUri, artist: "Artist" }, isSynced: true,
      lyrics: [
        { startTime: 0, text: "Before", transText: translated ? "이전 번역" : null },
        { startTime: 1000, text: "Current", transText: translated ? "현재 번역" : null },
      ],
    });
    for (const live of ["lyrics", "progress", "both"] as const) {
      await t.test(`late bootstrap preserves live ${live} and hydrates the other stream`, async () => {
        const bootstrap = deferred();
        bootstraps.push(bootstrap.promise);
        await mount();
        await act(() => {
          if (live !== "progress") emit("lyrics-update", { lyricsData: baseLyrics(undefined, true) });
          if (live !== "lyrics") progress(1500, false);
        });
        await act(async () => bootstrap.resolve({
          progressData: { trackUri: "spotify:track:one", position: live === "lyrics" ? 1500 : 250, isPlaying: false },
          lyricsData: baseLyrics(undefined, live === "progress"),
        }));
        assert.ok(markup().includes("현재 번역"), "current live position and translation must survive hydration");
        assert.ok(!markup().includes("이전 번역"), "the old snapshot must not rewind playback");
        await unmount();
      });
    }
    await t.test("old cached progress cannot clear newer live lyrics for another track", async () => {
      const bootstrap = deferred();
      bootstraps.push(bootstrap.promise);
      await mount();
      await act(() => emit("lyrics-update", { lyricsData: baseLyrics("spotify:track:new", true) }));
      await act(async () => bootstrap.resolve({
        progressData: { trackUri: "spotify:track:old", position: 250, isPlaying: false },
        lyricsData: baseLyrics("spotify:track:old"),
      }));
      await act(() => progress(1500, false, "spotify:track:new"));
      assert.ok(markup().includes("현재 번역"), "new-track lyrics must remain available for its progress");
      await unmount();
    });
    await t.test("late lyrics for the current and a skipped track preserve the next track's queued lyrics", async () => {
      await mount();
      const current = "spotify:track:one";
      const skipped = "spotify:track:two";
      const next = "spotify:track:three";
      const publish = (trackUri: string, text: string) => emit("lyrics-update", {
        lyricsData: { ...baseLyrics(trackUri), lyrics: [{ startTime: 0, text }] },
      });
      await act(() => {
        progress(1500, true, current);
        publish(current, "Current lyrics");
        publish(next, "Waiting for matching progress");
        publish(current, "Updated current lyrics");
        publish(skipped, "Delayed lyrics from a skipped track");
      });
      assert.ok(markup().includes("Updated current lyrics"));
      assert.ok(!markup().includes("Waiting for matching progress"));
      await act(() => progress(1500, true, next));
      assert.ok(markup().includes("Waiting for matching progress"));
      assert.ok(!markup().includes("Delayed lyrics from a skipped track"));
      await unmount();
    });
    await t.test("a source change replaces displayed and pending lyrics with the new sender's state", async () => {
      await mount();
      await act(() => {
        progress(1500, true, "spotify:track:one");
        emit("lyrics-update", { lyricsData: baseLyrics("spotify:track:one", true) });
        emit("lyrics-update", { lyricsData: { ...baseLyrics("spotify:track:next"), lyrics: [{ startTime: 0, text: "Queued" }] } });
      });
      assert.ok(markup().includes("현재 번역"));
      await act(() => emit("source-change", {
        progressData: { source: "player", trackUri: "player:two", position: 1500, isPlaying: true },
        lyricsData: { ...baseLyrics("player:two"), lyrics: [
          { startTime: 0, text: "Other before" },
          { startTime: 1000, text: "Other current", transText: "다른 프로그램 번역" },
        ] },
      }));
      assert.ok(markup().includes("다른 프로그램 번역"), "the new sender's lyrics are shown at once");
      assert.ok(!markup().includes("현재 번역"), "the previous sender's lyrics are gone");
      await act(() => progress(1500, true, "spotify:track:next"));
      assert.ok(!markup().includes("Queued"), "lyrics queued by the previous sender cannot reappear");
      await act(() => emit("source-change", { progressData: { trackUri: "legacy", position: 0, isPlaying: false } }));
      assert.ok(!markup().includes("다른 프로그램 번역"), "a sender without lyrics clears the display");
      await unmount();
    });
    await t.test("progress can carry the lyrics for a new track after the overlay window reloads", async () => {
      bootstraps.push(Promise.resolve({
        progressData: { trackUri: "spotify:track:one", position: 250, isPlaying: false },
        lyricsData: baseLyrics("spotify:track:one", true),
      }));
      await mount();
      assert.ok(markup().includes("이전 번역"));
      const next = "spotify:track:three";
      await act(() => emit("progress-update", {
        progressData: { trackUri: next, position: 1500, isPlaying: false },
        lyricsData: { ...baseLyrics(next), lyrics: [
          { startTime: 0, text: "New track intro" }, { startTime: 1000, text: "New track chorus" },
        ] },
      }));
      assert.ok(markup().includes("New track chorus"));
      assert.ok(!markup().includes("이전 번역"));
      await unmount();
    });
    await t.test("equal progress positions reanchor the clock on replay and track change", async () => {
      await mount({ karaokeEnabled: true, showTranslation: true });
      const trackLyrics = (trackUri: string, label: string) => ({
        ...baseLyrics(trackUri),
        lyrics: [1000, 2000].map((startTime, index) => ({
          startTime,
          text: label,
          transText: `${label} translation ${index + 1}`,
          syllables: [{ text: label, startTime, endTime: startTime + 1000 }],
        })),
      });
      const firstTrack = "spotify:track:one";
      await act(() => emit("progress-update", {
        progressData: { trackUri: firstTrack, position: 1000, isPlaying: true },
        lyricsData: trackLyrics(firstTrack, "First track"),
      }));
      assert.ok(markup().includes("First track translation 1"));
      await act(() => frames.advance(performance.now() + 1200));
      assert.ok(markup().includes("First track translation 2"));

      await act(() => progress(1000, true, firstTrack));
      assert.ok(markup().includes("First track translation 1"), "a repeated anchor seeks back immediately");
      await act(() => frames.advance(performance.now() + 1200));
      assert.ok(markup().includes("First track translation 2"));

      const secondTrack = "spotify:track:two";
      await act(() => emit("progress-update", {
        progressData: { trackUri: secondTrack, position: 1000, isPlaying: true },
        lyricsData: trackLyrics(secondTrack, "Second track"),
      }));
      assert.ok(markup().includes("Second track translation 1"), "the next track starts at its own anchor");
      assert.ok(!markup().includes("Second track translation 2"));
      await unmount();
    });
    await t.test("announced heartbeats set how long the overlay waits before hiding", async () => {
      await mount();
      const lastDelay = () => timerDelays.get(timerId);
      await act(() => progress(1000, false));
      assert.equal(lastDelay(), 5000, "senders without a heartbeat keep the five-second window");
      await act(() => emit("progress-update", { progressData: { trackUri: "spotify:track:one", position: 1000, isPlaying: false, heartbeatMs: 10000 } }));
      assert.equal(lastDelay(), 21000);
      await act(() => emit("progress-update", { progressData: { trackUri: "spotify:track:one", position: 1000, isPlaying: true, heartbeatMs: 2000 } }));
      assert.equal(lastDelay(), 5000);
      await act(() => emit("progress-update", { progressData: { trackUri: "spotify:track:one", position: 1000, isPlaying: false, heartbeatMs: 600000 } }));
      assert.equal(lastDelay(), 60000);
      await unmount();
    });
    await t.test("desktop progress still re-anchors short backward reports without a seek revision", async () => {
      await mount();
      const uri = "spotify:track:one";
      await act(() => {
        progress(1040, true, uri);
        emit("lyrics-update", { lyricsData: baseLyrics(uri, true) });
      });
      assert.ok(markup().includes("현재 번역"));
      await act(() => progress(960, false, uri));
      assert.ok(markup().includes("이전 번역"));
      await unmount();
    });
    await t.test("Linux re-anchors seek revisions, track changes and progress after timeout", async (t) => {
      const desktop = navigator;
      setGlobal("navigator", { language: "en", languages: ["en"], platform: "Linux x86_64" });
      t.after(() => setGlobal("navigator", desktop));
      await mount();
      const firstUri = "spotify:track:one";
      const secondUri = "spotify:track:two";
      const report = (position: number, seekRevision: number, trackUri = firstUri) =>
        emit("progress-update", { progressData: { trackUri, position, isPlaying: true, seekRevision } });
      const lyrics = (trackUri: string) =>
        emit("lyrics-update", { lyricsData: baseLyrics(trackUri, true) });

      await act(() => { report(1040, 0); lyrics(firstUri); });
      await act(() => report(960, 0));
      assert.ok(markup().includes("현재 번역"), "a routine late report keeps the current line");
      await act(() => report(960, 1));
      assert.ok(markup().includes("이전 번역"), "a short seek immediately restores the earlier line");
      await act(() => report(1040, 2));
      await act(() => report(960, 2));
      assert.ok(markup().includes("현재 번역"), "replaying a revision does not bypass jitter filtering");

      await act(() => { lyrics(secondUri); report(960, 2, secondUri); });
      assert.ok(markup().includes(secondUri), "matching progress activates the queued lyrics");
      assert.ok(markup().includes("이전 번역"), "a new track has its own clock anchor");

      await act(() => report(1040, 3, secondUri));
      const timeout = [...timerDelays].find(([, delay]) => delay === 5000)?.[0];
      assert.ok(timeout !== undefined);
      await act(() => timers.get(timeout)!());
      await act(() => report(960, 3, secondUri));
      assert.ok(markup().includes("이전 번역"), "reconnect after timeout accepts the fresh position");
      await unmount();
    });
    await t.test("an explicit live clear and unmount remain authoritative over bootstrap", async () => {
      const bootstrap = deferred();
      bootstraps.push(bootstrap.promise);
      await mount();
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), isSynced: false, lyrics: [] } }));
      await act(async () => bootstrap.resolve({ lyricsData: baseLyrics(undefined, true) }));
      assert.ok(!markup().includes("이전 번역"));
      await unmount();

      const abandoned = deferred();
      bootstraps.push(abandoned.promise);
      await mount();
      await unmount();
      const before = countRenders();
      await act(async () => abandoned.resolve({ lyricsData: baseLyrics(undefined, true) }));
      assert.equal(countRenders(), before);
      assert.equal(frames.pending.size, 0);
    });
    const sublines = (type: string) => renderer!.root.findAll((node) => (
      typeof node.type === "string" && String(node.props.className || "").split(/\s+/).includes(type)
    )).map((node) => node.children.filter((child) => typeof child === "string").join(""));
    await t.test("a hidden original cannot suppress an identical translation", async () => {
      await mount({ showOriginal: false, showPhonetic: false, showTranslation: true });
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [
        { startTime: 0, text: "Hello", pronText: "Hello", transText: "Hello" },
      ] } }));
      assert.deepEqual(sublines("translation"), ["Hello"]);
      await updateSettings({ showOriginal: true, showPhonetic: false, showTranslation: true });
      assert.deepEqual(sublines("translation"), [], "visible original still avoids duplicate text");
      await unmount();
    });
    await t.test("omitting the original element keeps vocal auxiliary text visible", async () => {
      await mount({ elementOrder: ["trackInfo", "translation"], showOriginal: true, showTranslation: true });
      const vocals = {
        lead: { text: "Lead", syllables: [{ text: "Lead", startTime: 0, endTime: 1000 }] },
        background: [{ text: "Back", syllables: [{ text: "Back", startTime: 0, endTime: 1000 }] }],
      };
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [
        { startTime: 0, text: "Lead / Back", transText: "전체 번역", vocals },
      ] } }));
      assert.deepEqual(sublines("translation"), ["전체 번역"]);
      await updateSettings({ elementOrder: ["trackInfo", "original", "translation"], showPhonetic: true, showTranslation: true });
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [
        { startTime: 0, text: "Lead / Back", pronText: "첫째 / 둘째", transText: "첫째 / 둘째", vocals },
      ] } }));
      assert.deepEqual(sublines("phonetic"), [], "omitted phonetics stay hidden inside vocal rows too");
      assert.deepEqual(sublines("translation"), ["첫째", "둘째"]);
      await unmount();
    });
    await t.test("a partial vocal translation cannot discard an unsplit line translation", async () => {
      await mount({ showPhonetic: false, showTranslation: true });
      const vocals = {
        lead: { text: "Lead", translation: "앞부분 번역", syllables: [{ text: "Lead", startTime: 0, endTime: 1000 }] },
        background: [{ text: "Back", syllables: [{ text: "Back", startTime: 0, endTime: 1000 }] }],
      };
      const line = { startTime: 0, text: "Lead / Back", transText: "한 문장으로 합쳐진 전체 번역", vocals };
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [line] } }));
      assert.deepEqual(sublines("translation"), ["앞부분 번역", "한 문장으로 합쳐진 전체 번역"]);
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [{ ...line,
        vocals: { ...vocals, background: [{ ...vocals.background[0], translation: "뒷부분 번역" }] },
      }] } }));
      assert.deepEqual(sublines("translation"), ["앞부분 번역", "뒷부분 번역"], "complete row translations replace the fallback");
      await unmount();
    });
    await t.test("late matching phonetics cannot hide translation when phonetics are not displayed", async () => {
      await mount({ showPhonetic: false, showTranslation: true });
      const data = { ...baseLyrics(), lyrics: [{ startTime: 0, text: "Hello", transText: "안녕" }] };
      await act(() => emit("lyrics-update", { lyricsData: data }));
      assert.deepEqual(sublines("translation"), ["안녕"]);
      await act(() => emit("lyrics-update", { lyricsData: { ...data, lyrics: [{ ...data.lyrics[0], pronText: "안녕" }] } }));
      assert.deepEqual(sublines("translation"), ["안녕"]);
      assert.deepEqual(sublines("phonetic"), []);
      await updateSettings({ showPhonetic: true, showTranslation: true });
      assert.deepEqual(sublines("translation"), []);
      assert.deepEqual(sublines("phonetic"), ["안녕"]);
      await updateSettings({ showPhonetic: true, showTranslation: true, elementOrder: ["trackInfo", "original", "translation"] });
      assert.deepEqual(sublines("translation"), ["안녕"], "an omitted phonetic element is not visible");
      await unmount();
    });
    await t.test("vocal translations compare only with the phonetics actually rendered in their row", async () => {
      await mount({ showPhonetic: false, showTranslation: true });
      const vocals = {
        lead: { text: "Lead", syllables: [{ text: "Lead", startTime: 0, endTime: 1000 }] },
        background: [{ text: "Back", syllables: [{ text: "Back", startTime: 0, endTime: 1000 }] }],
      };
      const line = { startTime: 0, text: "Lead / Back", pronText: "첫째 / 둘째", transText: "첫째 / 둘째", vocals };
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [line] } }));
      assert.deepEqual(sublines("translation"), ["첫째", "둘째"]);
      await updateSettings({ showPhonetic: true, showTranslation: true });
      assert.deepEqual(sublines("translation"), []);
      assert.deepEqual(sublines("phonetic"), ["첫째", "둘째"]);
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [{ ...line, vocals: {
        lead: { ...vocals.lead, phonetic: "다른 첫째 발음" },
        background: [{ ...vocals.background[0], phonetic: "다른 둘째 발음" }],
      } }] } }));
      assert.deepEqual(sublines("translation"), ["첫째", "둘째"], "line-level equality must not discard translations when row phonetics differ");
      const explicit = { ...line, pronText: null, transText: null, vocals: {
        lead: { ...vocals.lead, phonetic: "첫째", translation: "첫째" },
        background: [{ ...vocals.background[0], phonetic: "둘째", translation: "둘째" }],
      } };
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [explicit] } }));
      assert.deepEqual(sublines("translation"), []);
      await updateSettings({ showPhonetic: false, showTranslation: true });
      assert.deepEqual(sublines("translation"), ["첫째", "둘째"]);
      const unsplit = { ...line, pronText: "함께 부르는 번역", transText: "함께 부르는 번역" };
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [unsplit] } }));
      assert.deepEqual(sublines("translation"), ["함께 부르는 번역"]);
      await updateSettings({ showPhonetic: true, showTranslation: true });
      assert.deepEqual(sublines("translation"), []);
      assert.deepEqual(sublines("phonetic"), ["함께 부르는 번역"]);
      await act(() => emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [{ ...unsplit, vocals: {
        ...vocals, lead: { ...vocals.lead, phonetic: "다른 발음" },
      } }] } }));
      assert.deepEqual(sublines("translation"), ["함께 부르는 번역"], "a hidden stack phonetic must not suppress its matching translation");
      await unmount();
    });
    await t.test("container padding is a setting of its own and ignores the value v1.3.4 presets saved", async () => {
      const padding = () => renderer!.root.find((node) => (
        node.type === "div" && String(node.props.className || "").startsWith("overlay-container")
      )).props.style["--padding"];
      await mount({ padding: 16 });
      assert.equal(padding(), "12px", "an old stored value does not move the lyrics");
      await updateSettings({ padding: 16, containerPadding: 0 });
      assert.equal(padding(), "0px");
      await unmount();
    });
    await t.test("karaoke marks only the current line as active and leaves the others to the fade setting", async () => {
      const around = { lyricsPrevLines: 1, lyricsNextLines: 1 };
      await mount({ ...around, fadeNonActiveLyrics: true });
      await act(() => {
        progress(1500, false);
        emit("lyrics-update", { lyricsData: { ...baseLyrics(), lyrics: [0, 1000, 2000].map((startTime) => ({
          startTime, text: "Line", syllables: [{ text: "Line", startTime, endTime: startTime + 900 }],
        })) } });
      });
      const rows = () => renderer!.root.findAll((node) => (
        node.type === "div" && String(node.props.className || "").startsWith("lyric-line original karaoke")
      )).map((row) => [
        row.props.className.split(/\s+/).at(-1),
        row.findAll((node) => node.type === "span" && /^karaoke-line .*is-active/.test(node.props.className)).length,
      ]);
      assert.deepEqual(rows(), [["inactive", 0], ["active", 1], ["inactive", 0]]);
      await updateSettings({ ...around, fadeNonActiveLyrics: false });
      assert.deepEqual(rows(), [["active", 0], ["active", 1], ["active", 0]]);
      assert.ok(!markup().includes("data-karaoke-fill"));
      await updateSettings({ ...around, textStroke: true });
      assert.ok(markup().includes("data-karaoke-fill"), "outlined lyrics overlay the fill");
      await unmount();
    });
  } finally {
    if (renderer) await act(() => renderer!.unmount());
    for (const [key, descriptor] of originalGlobals) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    await rm(temporary, { recursive: true, force: true });
  }
});
