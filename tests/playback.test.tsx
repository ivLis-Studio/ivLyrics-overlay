import React, { Profiler, useMemo } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import { renderToStaticMarkup } from "react-dom/server";
import assert from "node:assert/strict";
import { test } from "node:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import KaraokeLyrics from "../src/KaraokeLyrics";
import { PlaybackClock, createLineLookup, createNextLineStart, useActiveLineIndex } from "../src/playbackClock";
import type { LyricLine } from "../src/types";
import { FakeFrames } from "./fakeFrames";
import { fixtures, positions, auxiliary } from "./karaokeFixtures";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });


const freeze = <T,>(value: T): T => {
  if (value && typeof value === "object") {
    Object.values(value).forEach(freeze);
    Object.freeze(value);
  }
  return value;
};

test("392 direct/production-clock snapshots preserve original fill, wrap, joining scripts and vocal auxiliaries", () => {
  // Captured from the v1.3.3 desktop glyph fill and bounce renderer.
  const baseline = JSON.parse(readFileSync(new URL("./karaoke-baseline.json", import.meta.url), "utf8"));
  for (const [name, line] of Object.entries(fixtures)) {
    freeze(line);
    for (const isActive of [false, true]) for (const position of positions) {
      const html = renderToStaticMarkup(<KaraokeLyrics line={line} position={position} isActive={isActive} {...auxiliary} />);
      const hash = createHash("sha256").update(html).digest("hex");
      let baselineHtml = html;
      if (name === "triple") {
        // This fixture has a translation for only one of three vocal rows.
        // The fix restores exactly this full-line fallback; every other byte
        // must still match the old animation/layout snapshots.
        const restored = `<span class="karaoke-part-subline karaoke-stack-subline translation">${auxiliary.translation}</span>`;
        assert.equal(html.split(restored).length, 2, "partial rows retain one full translation");
        baselineHtml = html.replace(restored, "");
      }
      assert.equal(createHash("sha256").update(baselineHtml).digest("hex"), baseline[`${name}/${isActive}/${position}`], `${name}/${isActive}/${position}`);
      const clock = new PlaybackClock(new FakeFrames());
      clock.setPlayback(position, true);
      const clockHtml = renderToStaticMarkup(<KaraokeLyrics line={line} clock={clock} isActive={isActive} {...auxiliary} />);
      assert.equal(createHash("sha256").update(clockHtml).digest("hex"), hash, `production clock ${name}/${isActive}/${position}`);
    }
  }
});

test("line lookup matches reverse scan at duplicates, unsorted boundaries, seeks and empty data", () => {
  const lines = [1000, 1500, 1500, 1200, 9000, NaN, 5000].map((startTime) => ({ startTime, text: "x" }));
  const lookup = createLineLookup(lines);
  for (let position = -1; position < 10000; position += 17) {
    const expected = lines.findLastIndex((line) => position >= line.startTime);
    assert.equal(lookup(position), expected);
  }
  for (const position of [1000, 1200, 1500, 5000, 9000, 0, 5000, 1000, NaN]) {
    assert.equal(lookup(position), lines.findLastIndex((line) => position >= line.startTime));
  }
  assert.equal(createLineLookup([])(1000), -1);
});

test("clock sleeps without visible consumers, reanchors on seek/pause, and resumes elapsed playback", () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  clock.setPlayback(1000, true);
  clock.setEnabled(true);
  assert.equal(frames.pending.size, 0);
  const unsubscribe = clock.subscribe(() => {});
  assert.equal(frames.pending.size, 1);
  frames.advance(100);
  assert.equal(clock.getPosition(), 1100);
  clock.setEnabled(false);
  assert.equal(frames.pending.size, 0);
  frames.advance(5000);
  assert.equal(clock.getPosition(), 1100);
  clock.setEnabled(true);
  assert.equal(clock.getPosition(), 6000);
  clock.setPlayback(250, false);
  assert.equal(clock.getPosition(), 250);
  assert.equal(frames.pending.size, 0);
  clock.setPlayback(300, true);
  frames.advance(5100);
  assert.equal(clock.getPosition(), 400);
  unsubscribe();
  assert.equal(frames.pending.size, 0);
});

test("late progress reports do not rewind a playing clock or jump back on pause", () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  clock.setPlayback(1000, true);
  clock.setEnabled(true);
  const unsubscribe = clock.subscribe(() => {});
  frames.advance(500);
  assert.equal(clock.getPosition(), 1500);
  // A report sent just before this frame arrives late with an older position.
  clock.setPlayback(1400, true);
  assert.equal(clock.getPosition(), 1500);
  // Pausing with a stale position keeps the interpolated endpoint.
  clock.setPlayback(1300, false);
  assert.equal(clock.getPosition(), 1500);
  // A real seek still re-anchors, forwards or backwards.
  clock.setPlayback(300, true);
  assert.equal(clock.getPosition(), 300);
  clock.setPlayback(5000, true);
  assert.equal(clock.getPosition(), 5000);
  unsubscribe();
});

test("short backward seeks re-anchor while playing and when pausing", () => {
  const clock = new PlaybackClock(new FakeFrames());
  clock.setPlayback(3000, true);
  clock.setPlayback(2000, true);
  assert.equal(clock.getPosition(), 2000, "legacy one-second seek");
  clock.setPlayback(1900, true, true);
  assert.equal(clock.getPosition(), 1900, "explicit seek inside the jitter window");
  clock.setPlayback(1800, false, true);
  assert.equal(clock.getPosition(), 1800, "explicit seek in the pause packet");
});

test("60 frames only commit selected rows; App and all inactive rows stay unchanged", async () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  const lines: LyricLine[] = [
    { startTime: 0, text: "past", syllables: [{ text: "past", startTime: 0, endTime: 100 }] },
    { startTime: 800, text: "overlap", syllables: [{ text: "overlap", startTime: 800, endTime: 2400 }] },
    { startTime: 1000, text: "current", syllables: [{ text: "current", startTime: 1000, endTime: 4000 }] },
    { startTime: 5000, text: "future", syllables: [{ text: "future", startTime: 5000, endTime: 6000 }] },
  ];
  clock.setPlayback(1200, true);
  clock.setEnabled(true);
  let appRenders = 0;
  const rowCommits = [0, 0, 0, 0];
  function Harness() {
    appRenders++;
    const lookup = useMemo(() => createLineLookup(lines), []);
    const active = useActiveLineIndex(clock, lookup);
    return <>{lines.map((line, index) => <Profiler key={index} id={String(index)} onRender={() => rowCommits[index]++}>
      <KaraokeLyrics line={line} clock={clock} isActive={active === index} {...auxiliary} />
    </Profiler>)}</>;
  }
  let renderer!: ReactTestRenderer;
  await act(() => { renderer = create(<Harness />); });
  const mounted = [...rowCommits];
  for (let frame = 1; frame <= 60; frame++) await act(() => frames.advance(frame * 10));
  assert.equal(appRenders, 1);
  assert.equal(rowCommits[0], mounted[0]);
  assert.equal(rowCommits[3], mounted[3]);
  assert.equal(rowCommits[1], mounted[1], "inactive overlap preserves the original pending appearance");
  assert.equal(rowCommits[2] - mounted[2], 60);
  await act(() => frames.advance(4000));
  assert.equal(appRenders, 2, "only crossing a line boundary rerenders the parent");
  const finished = rowCommits[1];
  for (let frame = 1; frame <= 10; frame++) await act(() => frames.advance(4000 + frame * 10));
  assert.equal(rowCommits[1], finished, "inactive overlapping row remains idle");
  await act(() => clock.setPlayback(1000, false));
  assert.equal(appRenders, 3, "backward seek updates the active line");
  await act(() => renderer.unmount());
  assert.equal(frames.pending.size, 0);
});

test("the Linux row keeps real glyphs with a fill mask and no automatic bounce", async () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  const line = { startTime: 1000, text: "م", syllables: [{ text: "م", startTime: 1000, endTime: 1100 }] };
  clock.setPlayback(1050, true);
  clock.setEnabled(true);
  let renderer!: ReactTestRenderer;
  await act(() => { renderer = create(<KaraokeLyrics flatGlyphs line={line} clock={clock} isActive={true} {...auxiliary} />); });
  const activeTree = JSON.stringify(renderer.toJSON());
  assert.ok(activeTree.includes("has-flat-glyphs"));
  assert.ok(activeTree.includes('"data-karaoke-fill":"م"'));
  assert.ok(!activeTree.includes("is-bouncing"));
  assert.ok(!activeTree.includes("--karaoke-bounce"));
  await act(() => frames.advance(20));
  const laterTree = JSON.stringify(renderer.toJSON());
  assert.ok(!laterTree.includes("is-bouncing"));
  assert.ok(!laterTree.includes("--karaoke-bounce"));
  await act(() => frames.advance(1000));
  assert.ok(!JSON.stringify(renderer.toJSON()).includes("is-bouncing"));
  await act(() => renderer.unmount());
});

test("an outlined row adds the fill overlay to the desktop markup and changes nothing else", () => {
  for (const [name, line] of Object.entries(fixtures)) for (const position of positions) {
    const render = (outlined: boolean) => renderToStaticMarkup(
      <KaraokeLyrics line={line} position={position} isActive={true} outlined={outlined} {...auxiliary} />
    );
    const outlined = render(true);
    assert.ok(outlined.includes(" has-flat-glyphs") && outlined.includes(" data-karaoke-fill="), `${name}/${position}`);
    assert.equal(outlined.replace(/ has-flat-glyphs| data-karaoke-fill="[^"]*"/g, ""), render(false), `${name}/${position}`);
  }
});

test("karaoke styles keep the line box, weight and colours of ordinary lyrics", () => {
  const css = readFileSync(new URL("../src/App.css", import.meta.url), "utf8").replace(/\/\*[^]*?\*\//g, "");
  // Everything declared by the rules that list exactly this selector.
  const declared = (selector: string) => [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)]
    .filter(([, selectors]) => selectors.split(",").some((entry) => entry.trim() === selector))
    .map(([, , body]) => body).join("\n");

  assert.doesNotMatch(declared(".karaoke-line"), /line-height/, "the line height setting is inherited");
  for (const selector of [".karaoke-stack", ".karaoke-part"]) {
    assert.doesNotMatch(declared(selector), /padding/, `${selector} does not move the first row`);
  }
  assert.match(declared(".karaoke-line:not(.is-active)"), /--lyrics-color-inactive: var\(--lyrics-color-active/,
    "only the current line has an unsung colour");
  for (const selector of [".karaoke-char", ".karaoke-text-run-segment"]) {
    assert.match(declared(`${selector}--done`), /[^-]color: var\(--lyrics-color-active/);
    assert.doesNotMatch(declared(`${selector}--done`), /transparent/, "sung glyphs are painted as ordinary text");
    for (const axis of ["inline", "block"]) {
      const bleed = declared(selector).match(new RegExp(`padding-${axis}: (.+);`))?.[1];
      assert.ok(bleed && declared(selector).includes(`margin-${axis}: calc(${bleed} * -1);`), `${axis} bleed takes no space`);
    }
  }
  assert.match(declared(".karaoke-line"), /contain: layout/, "the bleed cannot make the window scrollable");
  assert.match(declared(".overlay-container"), /padding: var\(--padding/);
});

test("selected duet background keeps filling after the lead finishes its release", async () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  const line: LyricLine = { startTime: 1000, text: "A B", vocals: {
    lead: { syllables: [{ text: "A", startTime: 1000, endTime: 1100 }] },
    background: [{ syllables: [{ text: "B", startTime: 1400, endTime: 4000 }] }],
  } };
  clock.setPlayback(1800, true);
  clock.setEnabled(true);
  let renderer!: ReactTestRenderer;
  await act(() => { renderer = create(<KaraokeLyrics line={line} clock={clock} isActive={true} {...auxiliary} />); });
  const rowState = (role: string) => {
    const part = renderer.root.find((node) => node.type === "span" && node.props.className?.startsWith(`karaoke-part ${role} `));
    return JSON.stringify(part.findAllByType("span").map((node) => ({ className: node.props.className, style: node.props.style })));
  };
  const leadBefore = rowState("lead");
  const backgroundBefore = rowState("background");
  for (let frame = 1; frame <= 60; frame++) await act(() => frames.advance(frame * 10));
  assert.equal(rowState("lead"), leadBefore);
  assert.notEqual(rowState("background"), backgroundBefore, "background keeps its independent timed window");
  await act(() => renderer.unmount());
});

test("1–21 visible lyric rows notify only selected vocals and preserve output through seeks and selection changes", async () => {
  for (const visibleRows of Array.from({ length: 21 }, (_, index) => index + 1)) {
    const frames = new FakeFrames();
    const clock = new PlaybackClock(frames);
    const subscribe = clock.subscribe;
    let subscribers = 0;
    let notifications = 0;
    clock.subscribe = (listener) => {
      subscribers++;
      const unsubscribe = subscribe(() => { notifications++; listener(); });
      return () => { subscribers--; unsubscribe(); };
    };
    // The production App always retains this line-index consumer, including
    // while the visible window contains only pending rows before the first line.
    const releaseParent = clock.subscribe(() => {});
    const line = fixtures.triple;
    const lines = Array.from({ length: visibleRows }, () => line);
    let selected = Math.floor(visibleRows / 2);
    let showPhonetic = true;
    let showTranslation = true;
    const view = (useClock: boolean) => <>{lines.map((item, index) => (
      <KaraokeLyrics key={index} line={item} clock={useClock ? clock : undefined}
        position={useClock ? undefined : clock.getPosition()} isActive={selected === index}
        {...auxiliary} showPhonetic={showPhonetic} showTranslation={showTranslation} />
    ))}</>;
    clock.setPlayback(1200, true);
    clock.setEnabled(true);
    let actual!: ReactTestRenderer;
    let reference!: ReactTestRenderer;
    await act(() => { actual = create(view(true)); reference = create(view(false)); });
    try {
      assert.equal(subscribers, 4, `${visibleRows} rows: parent + three selected vocals`);
      const initialNotifications = notifications;
      for (let frame = 1; frame <= 60; frame++) {
        await act(() => frames.advance(frame * 10));
        await act(() => reference.update(view(false)));
        assert.deepEqual(actual.toJSON(), reference.toJSON(), `${visibleRows} rows frame ${frame}`);
      }
      assert.equal(notifications - initialNotifications, 60 * 4,
        `${visibleRows} rows: inactive vocals receive no frame callbacks`);
      for (const step of [
        { position: 5000, selected: -1, playing: false, phonetic: false, translation: true },
        { position: 990, selected: 0, playing: false, phonetic: true, translation: false },
        { position: 1800, selected: visibleRows - 1, playing: true, phonetic: true, translation: true },
        { position: 1450, selected: Math.floor(visibleRows / 2), playing: false, phonetic: false, translation: false },
      ]) {
        selected = step.selected;
        showPhonetic = step.phonetic;
        showTranslation = step.translation;
        await act(() => {
          clock.setPlayback(step.position, step.playing);
          actual.update(view(true)); reference.update(view(false));
        });
        assert.equal(subscribers, selected < 0 ? 1 : 4, `${visibleRows} rows after selection ${selected}`);
        assert.deepEqual(actual.toJSON(), reference.toJSON(), `${visibleRows} rows seek ${step.position}`);
        assert.equal(frames.pending.size, step.playing ? 1 : 0, "pause/resume keeps the existing shared clock schedule");
      }
      await act(() => { clock.setEnabled(false); });
      assert.equal(frames.pending.size, 0);
      frames.advance(5000);
      await act(() => { clock.setPlayback(1750, true); clock.setEnabled(true); });
      await act(() => reference.update(view(false)));
      assert.deepEqual(actual.toJSON(), reference.toJSON(), "reconnection uses the latest source position immediately");
    } finally {
      await act(() => { actual.unmount(); reference.unmount(); });
      releaseParent();
    }
    assert.equal(subscribers, 0);
    assert.equal(frames.pending.size, 0);
  }
});

test("pending glyph rows need no subscription and subscribe to a replacement clock only when selected", async () => {
  const frames = new FakeFrames();
  const clocks = [new PlaybackClock(frames), new PlaybackClock(frames)];
  const listeners = [0, 0];
  const releases = clocks.map((clock, index) => {
    const subscribe = clock.subscribe;
    clock.subscribe = (listener) => {
      listeners[index]++;
      const unsubscribe = subscribe(listener);
      return () => { listeners[index]--; unsubscribe(); };
    };
    clock.setPlayback(index ? 1750 : 1000, false);
    return clock.subscribe(() => {});
  });
  let clock = clocks[0];
  let line = fixtures.joining;
  let selected = false;
  let showPhonetic = false;
  const view = (useClock: boolean) => <KaraokeLyrics line={line} isActive={selected}
    clock={useClock ? clock : undefined} position={useClock ? undefined : clock.getPosition()}
    {...auxiliary} showPhonetic={showPhonetic} />;
  let actual!: ReactTestRenderer;
  let reference!: ReactTestRenderer;
  await act(() => { actual = create(view(true)); reference = create(view(false)); });
  try {
    assert.deepEqual(listeners, [1, 1]);
    for (const fixture of Object.values(fixtures)) {
      line = fixture;
      clock = clocks[1];
      selected = false;
      showPhonetic = !showPhonetic;
      await act(() => { actual.update(view(true)); reference.update(view(false)); });
      assert.deepEqual(listeners, [1, 1], "source/clock/settings replacement leaves a pending row unsubscribed");
      assert.deepEqual(actual.toJSON(), reference.toJSON());
      selected = true;
      await act(() => { actual.update(view(true)); reference.update(view(false)); });
      assert.deepEqual(actual.toJSON(), reference.toJSON(), "selecting reads the replacement clock synchronously");
      const expectedVocals = fixture.vocals?.background?.length ? fixture.vocals.background.length + 1 : 1;
      assert.deepEqual(listeners, [1, expectedVocals + 1]);
    }
  } finally {
    await act(() => { actual.unmount(); reference.unmount(); });
    releases.forEach((release) => release());
  }
  assert.deepEqual(listeners, [0, 0]);
  assert.equal(frames.pending.size, 0);
});

test("line-timed lyrics move at each line start between the sender's progress reports", async () => {
  const frames = new FakeFrames();
  const clock = new PlaybackClock(frames);
  const lines: LyricLine[] = [
    { startTime: 1000, text: "one" }, { startTime: 1600, text: "two" },
    { startTime: 2100, text: "three" }, { startTime: 5000, text: "four" },
  ];
  // The sender reports progress every two seconds; only this anchor arrives here.
  clock.setNextChange(createNextLineStart(lines));
  clock.setPlayback(900, true);
  clock.setEnabled(true, false);
  const seen: number[] = [];
  function Harness() {
    const lookup = useMemo(() => createLineLookup(lines), []);
    const active = useActiveLineIndex(clock, lookup);
    if (seen.at(-1) !== active) seen.push(active);
    return null;
  }
  let renderer!: ReactTestRenderer;
  await act(() => { renderer = create(<Harness />); });
  assert.equal(frames.pending.size, 0, "no frame loop for line-timed lyrics");
  assert.equal(frames.delays.size, 1, "one wake-up at the next line start");
  await act(() => frames.advance(150));
  await act(() => frames.advance(1000));
  await act(() => frames.advance(1250));
  assert.deepEqual(seen, [-1, 0, 1, 2], "each line on time, none skipped");
  assert.ok(Math.abs(clock.getPosition() - 2104) < 1e-9, "woken just past the start");
  // A report (here a seek) re-aims the wake-up.
  await act(() => clock.setPlayback(4950, true));
  assert.equal(frames.delays.size, 1);
  await act(() => frames.advance(1310));
  assert.deepEqual(seen, [-1, 0, 1, 2, 3]);
  assert.equal(frames.delays.size, 0, "nothing to wake for after the last line");
  await act(() => clock.setPlayback(1200, true));
  await act(() => clock.setPlayback(1200, false));
  assert.equal(frames.delays.size, 0, "paused, the clock sleeps");
  await act(() => clock.setPlayback(1200, true));
  assert.equal(frames.delays.size, 1);
  // Word timing switches the same clock back to frames.
  clock.setEnabled(true, true);
  assert.equal(frames.delays.size, 0);
  assert.equal(frames.pending.size, 1);
  await act(() => renderer.unmount());
  assert.equal(frames.pending.size + frames.delays.size, 0);
  assert.equal(createNextLineStart([])(0), Infinity);
  assert.equal(createNextLineStart(lines)(1600), 2100, "a line starting exactly now is not the next one");
});

test("the setup wizard does not hide lyrics with the sparkle effect", () => {
  const css = readFileSync(new URL("../src/SetupWizard.css", import.meta.url), "utf8").replace(/\/\*[^]*?\*\//g, "");
  assert.doesNotMatch(css, /\.sparkle(?![-\w])/, "lyrics use this class too");
  assert.match(css, /\.sparkle-1,/);
});
