import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { describe, expect, it } from "vitest";
import {
  agreement,
  detailStretches,
  evaluateLiveGates,
  formatSummary,
  parseCorridors,
  runLiveRouteCheck,
  samplePixels,
} from "./live-route-check.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const EXAMPLE_CORRIDORS_PATH = resolve(HERE, "live-corridors.example.json");
const EXAMPLE_CORRIDORS_RAW = readFileSync(EXAMPLE_CORRIDORS_PATH, "utf8");
const EXAMPLE_CORRIDORS = parseCorridors(EXAMPLE_CORRIDORS_RAW);

/**
 * Builds a synthetic `RouteFlushRow` with the given count and excess p95.
 *
 * @param {number} count - Sample count.
 * @param {number} excessP95Yd - 95th percentile excess in displayed yards.
 * @returns {Record<string, number>} Synthetic flush row.
 */
function makeFlushRow(count, excessP95Yd) {
  return {
    count,
    gapP50Yd: excessP95Yd,
    gapP95Yd: excessP95Yd,
    gapMaxYd: excessP95Yd,
    excessP50Yd: excessP95Yd,
    excessP95Yd,
    excessMaxYd: excessP95Yd,
  };
}

/**
 * Builds a complete synthetic passing live run aligned with {@link EXAMPLE_CORRIDORS}.
 *
 * @returns {Record<string, unknown>} Synthetic passing run object.
 */
function makePassingRun() {
  const passingSamples = Array.from({ length: 500 }, () => ({
    layer: "terrain",
    drawn: "walkable",
    expected: "walkable",
  }));
  const ag = agreement(passingSamples);

  return {
    corridors: [
      {
        id: "example-ridge-docks",
        name: "Example Ridge to Example Docks",
        legModes: ["walk", "elevator"],
        flushReport: {
          terrain: makeFlushRow(120, 0.02),
          terrainClamped: makeFlushRow(0, 0),
          structure: makeFlushRow(40, 0.1),
          detail: makeFlushRow(2, 0.4),
          skipped: 0,
          air: 0,
          samples: [
            {
              leg: 0,
              index: 0,
              kind: "terrain",
              sourceKind: "none",
              clamped: false,
              pickedLayer: "terrain",
              gapYd: 0.01,
              excessYd: 0.01,
            },
            {
              leg: 0,
              index: 1,
              kind: "structure",
              sourceKind: "wmo",
              clamped: false,
              pickedLayer: "buildings",
              gapYd: 0.08,
              excessYd: 0.05,
            },
            {
              leg: 1,
              index: 2,
              kind: "structure",
              sourceKind: "doodad",
              clamped: false,
              pickedLayer: "terrain",
              gapYd: 0.35,
              excessYd: 0.3,
            },
            {
              leg: 1,
              index: 3,
              kind: "structure",
              sourceKind: "doodad",
              clamped: false,
              pickedLayer: "terrain",
              gapYd: 0.45,
              excessYd: 0.4,
            },
          ],
        },
        detailStretches: [{ leg: 1, startIndex: 2, endIndex: 3, count: 2, gapP95Yd: 0.445, gapMaxYd: 0.45 }],
        agreement: ag,
        counters: {
          "route.legs": 2,
          "route.structureWithoutPlacement": 0,
          "walkability.thrash": 0,
          "walkability.evictedWhileDesired": 0,
        },
        reload: { panelOpen: true, stopsMatch: true, stopCount: 2 },
      },
      {
        id: "example-tower-harbor",
        name: "Example Tower to Example Harbor",
        legModes: ["walk", "zeppelin"],
        flushReport: {
          terrain: makeFlushRow(80, 0.03),
          terrainClamped: makeFlushRow(0, 0),
          structure: makeFlushRow(30, 0.15),
          detail: makeFlushRow(0, 0),
          skipped: 0,
          air: 10,
          samples: [
            {
              leg: 0,
              index: 0,
              kind: "terrain",
              sourceKind: "none",
              clamped: false,
              pickedLayer: "terrain",
              gapYd: 0.02,
              excessYd: 0.01,
            },
            {
              leg: 0,
              index: 1,
              kind: "structure",
              sourceKind: "wmo",
              clamped: false,
              pickedLayer: "buildings",
              gapYd: 0.1,
              excessYd: 0.08,
            },
            {
              leg: 0,
              index: 2,
              kind: "structure",
              sourceKind: "wmo",
              clamped: false,
              pickedLayer: "buildings",
              gapYd: -1.5,
              excessYd: 0,
            },
          ],
        },
        detailStretches: [],
        agreement: ag,
        counters: {
          "route.legs": 2,
          "route.structureWithoutPlacement": 0,
          "walkability.thrash": 0,
          "walkability.evictedWhileDesired": 0,
        },
        reload: { panelOpen: true, stopsMatch: true, stopCount: 2 },
      },
    ],
    idle: { seconds: 5, rafFrames: 0, gpuSubmits: 0 },
    consoleErrors: [],
    uncapturedGpuErrors: [],
    lazyClearWarnings: [],
    screenshots: [],
  };
}

describe("parseCorridors", () => {
  it("accepts the committed live-corridors.example.json", () => {
    const parsed = parseCorridors(EXAMPLE_CORRIDORS_RAW);
    expect(parsed).toHaveLength(2);
    expect(parsed[0].stops[0].mapId).toBe(9001);
    expect(parsed[1].stops[1].mapId).toBe(9002);
    expect(parsed[0].checks).toEqual(["elevator", "bridge"]);
    expect(parsed[1].checks).toEqual(["zeppelinBlend", "tunnel"]);
  });

  it("accepts Eastern Kingdoms mapId 0", () => {
    const parsed = parseCorridors({
      version: 1,
      corridors: [
        {
          id: "ek-ground",
          name: "Eastern Kingdoms Ground",
          stops: [
            { mapId: 0, x: -0.06, y: -859.91, z: 58.83, label: "Tarren Mill" },
            { mapId: 0, x: -711.48, y: -515.48, z: 26.11, label: "Southshore" },
          ],
          expectModes: ["walk"],
          checks: [],
        },
      ],
    });
    expect(parsed).toHaveLength(1);
    expect(parsed[0].stops[0].mapId).toBe(0);
    expect(parsed[0].stops[1].mapId).toBe(0);
  });

  it("reports every error of a bad body at once (aggregated fail-fast)", () => {
    const bad = {
      version: 2,
      corridors: [
        {
          id: "",
          name: "",
          stops: [{ mapId: -1, x: Number.NaN, y: Number.POSITIVE_INFINITY, z: "bad" }],
          expectModes: ["walk", "teleport"],
          checks: ["bridge", "unknownCheck"],
        },
        {
          id: "too-many",
          name: "Nine stops",
          stops: Array.from({ length: 9 }, (_, i) => ({ mapId: 9001, x: i, y: i, z: 0 })),
          expectModes: [],
          checks: [],
        },
      ],
    };

    let caught = null;
    try {
      parseCorridors(bad);
    } catch (err) {
      caught = err;
    }

    expect(caught).toBeInstanceOf(Error);
    expect(caught.message).toContain("version: expected 1");
    expect(caught.message).toContain("corridors[0].id");
    expect(caught.message).toContain("corridors[0].name");
    expect(caught.message).toContain("between 2 and 8 stops, got 1");
    expect(caught.message).toContain("corridors[0].stops[0].mapId");
    expect(caught.message).toContain("corridors[0].stops[0].x");
    expect(caught.message).toContain("corridors[0].stops[0].y");
    expect(caught.message).toContain("corridors[0].stops[0].z");
    expect(caught.message).toContain("unknown mode 'teleport'");
    expect(caught.message).toContain("unknown check 'unknownCheck'");
    expect(caught.message).toContain("between 2 and 8 stops, got 9");
  });

  it("rejects malformed JSON strings and non-object roots without crashing", () => {
    const fuzzInputs = ["", "{", "[]", "null", "123", '"hello"', '{"version":1,"corridors":[]}'];
    for (const input of fuzzInputs) {
      expect(() => parseCorridors(input)).toThrow(Error);
    }
  });
});

describe("samplePixels", () => {
  it("is deterministic per seed, stays in bounds, has no duplicates, and returns count points", () => {
    const first = samplePixels(1600, 900, 500, 42);
    const second = samplePixels(1600, 900, 500, 42);
    const otherSeed = samplePixels(1600, 900, 500, 99);

    expect(first).toEqual(second);
    expect(first).not.toEqual(otherSeed);
    expect(first).toHaveLength(500);

    const unique = new Set();
    for (const pt of first) {
      expect(Number.isInteger(pt.x)).toBe(true);
      expect(Number.isInteger(pt.y)).toBe(true);
      expect(pt.x).toBeGreaterThanOrEqual(0);
      expect(pt.x).toBeLessThan(1600);
      expect(pt.y).toBeGreaterThanOrEqual(0);
      expect(pt.y).toBeLessThan(900);
      unique.add(`${String(pt.x)},${String(pt.y)}`);
    }
    expect(unique.size).toBe(500);
  });

  it("handles 0 samples and full-canvas dense samples without duplicates", () => {
    expect(samplePixels(10, 10, 0, 1)).toEqual([]);
    const all = samplePixels(4, 3, 12, 7);
    expect(all).toHaveLength(12);
    const unique = new Set(all.map((p) => `${String(p.x)},${String(p.y)}`));
    expect(unique.size).toBe(12);
  });

  it("throws RangeError when count > width * height or dimensions are invalid", () => {
    expect(() => samplePixels(4, 3, 13, 1)).toThrow(RangeError);
    expect(() => samplePixels(0, 10, 1, 1)).toThrow(RangeError);
    expect(() => samplePixels(10, -1, 1, 1)).toThrow(RangeError);
    expect(() => samplePixels(10, 10, -1, 1)).toThrow(RangeError);
    expect(() => samplePixels(10, 10, 1, Number.NaN)).toThrow(RangeError);
  });

  it("stays in bounds and duplicate-free across seeded random sizes (property loop)", () => {
    let state = 0x12345678;
    const nextInt = (min, max) => {
      state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
      return min + (state % (max - min + 1));
    };

    for (let trial = 0; trial < 40; trial += 1) {
      const w = nextInt(1, 64);
      const h = nextInt(1, 64);
      const count = nextInt(0, Math.min(w * h, 120));
      const pts = samplePixels(w, h, count, trial + 1);
      expect(pts).toHaveLength(count);
      const seen = new Set();
      for (const pt of pts) {
        expect(pt.x).toBeGreaterThanOrEqual(0);
        expect(pt.x).toBeLessThan(w);
        expect(pt.y).toBeGreaterThanOrEqual(0);
        expect(pt.y).toBeLessThan(h);
        const key = pt.y * w + pt.x;
        expect(seen.has(key)).toBe(false);
        seen.add(key);
      }
    }
  });
});

describe("agreement", () => {
  it("passes at exactly 99.0% (5 mismatches in 500) and fails at 6 mismatches", () => {
    const fiveWrong = Array.from({ length: 500 }, (_, i) => ({
      layer: i % 2 === 0 ? "terrain" : "buildings",
      drawn: i < 5 ? "blocked" : "walkable",
      expected: "walkable",
    }));
    const passRes = agreement(fiveWrong);
    expect(passRes.scored).toBe(500);
    expect(passRes.matched).toBe(495);
    expect(passRes.mismatched).toBe(5);
    expect(passRes.excluded).toBe(0);
    expect(passRes.pct).toBe(99);
    expect(passRes.passed).toBe(true);

    const sixWrong = Array.from({ length: 500 }, (_, i) => ({
      layer: "terrain",
      drawn: i < 6 ? "blocked" : "walkable",
      expected: "walkable",
    }));
    const failRes = agreement(sixWrong);
    expect(failRes.matched).toBe(494);
    expect(failRes.mismatched).toBe(6);
    expect(failRes.pct).toBe(98.8);
    expect(failRes.passed).toBe(false);
  });

  it("excludes non-surface layers and null expected without scoring them, and fails on 0 scored samples", () => {
    const mixed = [
      { layer: "terrain", drawn: "walkable", expected: "walkable" },
      { layer: "buildings", drawn: "steep", expected: "steep" },
      { layer: "icons", drawn: null, expected: "walkable" },
      { layer: null, drawn: null, expected: null },
      { layer: "terrain", drawn: "walkable", expected: null },
    ];
    const res = agreement(mixed);
    expect(res.total).toBe(5);
    expect(res.scored).toBe(2);
    expect(res.matched).toBe(2);
    expect(res.excluded).toBe(3);
    expect(res.pct).toBe(100);
    expect(res.passed).toBe(true);

    const empty = agreement([]);
    expect(empty.scored).toBe(0);
    expect(empty.pct).toBe(0);
    expect(empty.passed).toBe(false);
  });
});

describe("detailStretches", () => {
  it("groups contiguous doodad and undrawn m2 samples per leg and skips wmo/drawn m2/terrain/air", () => {
    const samples = [
      {
        leg: 0,
        index: 0,
        kind: "terrain",
        sourceKind: "none",
        clamped: false,
        pickedLayer: "terrain",
        gapYd: 0.01,
        excessYd: 0,
      },
      {
        leg: 0,
        index: 1,
        kind: "structure",
        sourceKind: "doodad",
        clamped: false,
        pickedLayer: "terrain",
        gapYd: 0.5,
        excessYd: 0.4,
      },
      {
        leg: 0,
        index: 2,
        kind: "structure",
        sourceKind: "m2",
        clamped: false,
        pickedLayer: "terrain",
        gapYd: 1.5,
        excessYd: 1.4,
      },
      {
        leg: 0,
        index: 3,
        kind: "structure",
        sourceKind: "m2",
        clamped: false,
        pickedLayer: "buildings",
        gapYd: 0.1,
        excessYd: 0.05,
      },
      {
        leg: 0,
        index: 4,
        kind: "structure",
        sourceKind: "wmo",
        clamped: false,
        pickedLayer: "buildings",
        gapYd: 0.1,
        excessYd: 0.05,
      },
      {
        leg: 1,
        index: 5,
        kind: "structure",
        sourceKind: "doodad",
        clamped: false,
        pickedLayer: "terrain",
        gapYd: 2.0,
        excessYd: 1.9,
      },
      {
        leg: 1,
        index: 6,
        kind: "air",
        sourceKind: "none",
        clamped: false,
        pickedLayer: null,
        gapYd: null,
        excessYd: null,
      },
    ];

    const stretches = detailStretches(samples);
    expect(stretches).toEqual([
      { leg: 0, startIndex: 1, endIndex: 2, count: 2, gapP95Yd: 1.45, gapMaxYd: 1.5 },
      { leg: 1, startIndex: 5, endIndex: 5, count: 1, gapP95Yd: 2, gapMaxYd: 2 },
    ]);
  });
});

describe("evaluateLiveGates", () => {
  it("passes a synthetic passing run", () => {
    const res = evaluateLiveGates(makePassingRun(), EXAMPLE_CORRIDORS);
    expect(res.passed).toBe(true);
    expect(res.checks).toHaveLength(9);
    expect(res.checks.every((c) => c.passed)).toBe(true);
  });

  it("fails each of the 9 gates individually", () => {
    const cases = [
      {
        gate: "live.terrainExcessP95",
        mutate: (run) => {
          run.corridors[0].flushReport.terrain.excessP95Yd = 0.06;
        },
      },
      {
        gate: "live.structureExcessP95",
        mutate: (run) => {
          run.corridors[0].flushReport.structure.excessP95Yd = 0.26;
        },
      },
      {
        gate: "live.structureWithoutPlacement",
        mutate: (run) => {
          run.corridors[0].counters["route.structureWithoutPlacement"] = 1;
        },
      },
      {
        gate: "live.walkabilityAgreement",
        mutate: (run) => {
          run.corridors[1].agreement = { ...run.corridors[1].agreement, pct: 98.8, passed: false };
        },
      },
      {
        gate: "live.walkabilityResidency",
        mutate: (run) => {
          run.corridors[0].counters["walkability.thrash"] = 1;
        },
      },
      {
        gate: "live.idle",
        mutate: (run) => {
          run.idle.gpuSubmits = 1;
        },
      },
      {
        gate: "live.errors",
        mutate: (run) => {
          run.lazyClearWarnings.push("Dawn lazy-clear warning");
        },
      },
      {
        gate: "live.requiredSamples",
        mutate: (run) => {
          // Remove elevator leg from corridor 0 which lists "elevator" in checks.
          run.corridors[0].legModes = ["walk", "walk"];
        },
      },
      {
        gate: "live.reload",
        mutate: (run) => {
          run.corridors[1].reload.stopsMatch = false;
        },
      },
    ];

    for (const tc of cases) {
      const run = makePassingRun();
      tc.mutate(run);
      const res = evaluateLiveGates(run, EXAMPLE_CORRIDORS);
      expect(res.passed).toBe(false);
      const failedNames = res.checks.filter((c) => !c.passed).map((c) => c.name);
      expect(failedNames).toEqual([tc.gate]);
    }
  });
});

describe("formatSummary", () => {
  it("formats status 0, status 1, and status 2 summaries with detail stretches", () => {
    const passRun = makePassingRun();
    const gates = evaluateLiveGates(passRun, EXAMPLE_CORRIDORS);
    const text = formatSummary({ status: 0, ...passRun, gates });
    expect(text).toContain("LIVE ROUTE CHECK: PASS (status 0)");
    expect(text).toContain("Gates:");
    expect(text).toContain("- [PASS] live.terrainExcessP95:");
    expect(text).toContain("- [PASS] live.idle:");
    expect(text).toContain("Detail stretches (L112): 1");
    expect(text).toContain("example-ridge-docks leg 1 samples 2..3");

    const failRun = makePassingRun();
    failRun.idle = { seconds: 5, rafFrames: 2, gpuSubmits: 1 };
    const failGates = evaluateLiveGates(failRun, EXAMPLE_CORRIDORS);
    const failText = formatSummary({ status: 1, ...failRun, gates: failGates });
    expect(failText).toContain("LIVE ROUTE CHECK: FAIL (status 1)");
    expect(failText).toContain("Gates:");
    expect(failText).toContain("- [FAIL] live.idle:");
    expect(failText).toContain("- [PASS] live.terrainExcessP95:");

    const cannotRunText = formatSummary({ status: 2, reason: "no WebGPU" });
    expect(cannotRunText).toContain("CANNOT RUN (status 2)");
    expect(cannotRunText).toContain("Reason: no WebGPU");
  });
});

/**
 * Creates a fake Playwright page backed by isolated `node:vm` document contexts that reset on every navigation.
 *
 * @param {{ withProbe: boolean; gpuErrorOnCorridorLoad?: string | null }} config - Simulation flags.
 * @returns {{ page: Record<string, unknown>; buttonClicks: number[] }} Fake page and recorded step button clicks.
 */
function makeFakeDocumentPage(config) {
  const storage = new Map();
  const buttonClicks = [];
  let docIndex = 0;
  let currentContext = null;

  /** Minimal fake DOM element for page-boundary tests. */
  class FakeHTMLElement {
    /**
     * Creates a fake element.
     *
     * @param {string} tag - Tag name.
     * @param {Record<string, unknown>} [attrs={}] - Element attributes.
     * @param {FakeHTMLElement[]} [children=[]] - Child elements.
     */
    constructor(tag, attrs = {}, children = []) {
      this.tag = tag;
      this.attrs = attrs;
      this.children = children;
    }

    /**
     * Reads a named attribute.
     *
     * @param {string} name - Attribute name.
     * @returns {unknown} Attribute value or `null`.
     */
    getAttribute(name) {
      return Object.hasOwn(this.attrs, name) ? this.attrs[name] : null;
    }

    /**
     * Finds the first child matching a tag selector.
     *
     * @param {string} selector - Child tag name.
     * @returns {FakeHTMLElement | null} Matching child or `null`.
     */
    querySelector(selector) {
      return this.children.find((child) => child.tag === selector) ?? null;
    }

    /**
     * Dispatches a synthetic event.
     *
     * @returns {boolean} Always `true`.
     */
    dispatchEvent() {
      return true;
    }

    /**
     * Simulates a click on this element.
     */
    click() {
      if (this.tag === "button" && typeof this.attrs._legIndex === "number") {
        buttonClicks.push(this.attrs._legIndex);
      }
    }
  }

  /** Minimal fake MouseEvent for page-boundary tests. */
  class FakeMouseEvent {
    /**
     * Creates a fake mouse event.
     *
     * @param {string} type - Event type.
     * @param {Record<string, unknown>} init - Event options.
     */
    constructor(type, init) {
      this.type = type;
      this.init = init;
    }
  }

  const createDocument = (url) => {
    docIndex += 1;
    const probe = config.withProbe
      ? {
          rafTotal: 0,
          gpuSubmits: 0,
          uncapturedGpuErrors: config.gpuErrorOnCorridorLoad && docIndex === 2 ? [config.gpuErrorOnCorridorLoad] : [],
        }
      : undefined;

    const stepElements = [
      new FakeHTMLElement("li", { "data-route-step": "0", "data-route-mode": "walk" }, [
        new FakeHTMLElement("button", { _legIndex: 0 }),
      ]),
      new FakeHTMLElement("li", { "data-route-step": "1", "data-route-mode": "elevator" }, [
        new FakeHTMLElement("button", { _legIndex: 1 }),
      ]),
    ];

    const stopElements = [
      new FakeHTMLElement("div", { "data-route-stop": "0" }),
      new FakeHTMLElement("div", { "data-route-stop": "1" }),
    ];

    const debugApi = {
      counters: () => ({
        "route.legs": 2,
        "route.structureWithoutPlacement": 0,
        "walkability.thrash": 0,
        "walkability.evictedWhileDesired": 0,
      }),
      probeRouteFlush: async () => ({
        terrain: makeFlushRow(10, 0.02),
        terrainClamped: makeFlushRow(0, 0),
        structure: makeFlushRow(2, 0.1),
        detail: makeFlushRow(0, 0),
        skipped: 0,
        air: 0,
        samples: [
          {
            leg: 0,
            index: 0,
            kind: "structure",
            sourceKind: "wmo",
            clamped: false,
            pickedLayer: "buildings",
            gapYd: 0.05,
            excessYd: 0.05,
          },
        ],
      }),
      walkabilityAt: async () => ({ layer: "terrain", drawn: 1, expected: 1 }),
    };

    const win = {
      __wowmapDebug: url.includes("debug=route") ? debugApi : undefined,
      __wowmapLiveProbe: probe,
    };

    const sandbox = {
      window: win,
      navigator: { gpu: { requestAdapter: async () => ({}) } },
      localStorage: {
        setItem: (k, v) => storage.set(k, v),
        getItem: (k) => storage.get(k) ?? null,
      },
      document: {
        querySelector: (sel) =>
          sel === "canvas"
            ? { width: 100, height: 100, getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }) }
            : null,
        querySelectorAll: (sel) => {
          if (sel === "[data-route-step]") {
            return stepElements;
          }
          if (sel === "[data-route-stop]") {
            return stopElements;
          }
          return [];
        },
      },
      HTMLElement: FakeHTMLElement,
      MouseEvent: FakeMouseEvent,
      setTimeout: (fn) => {
        fn();
        return 0;
      },
    };
    sandbox.globalThis = sandbox;
    currentContext = vm.createContext(sandbox);
  };

  let lastUrl = "http://127.0.0.1:8080/";

  const page = {
    goto: async (url) => {
      lastUrl = url;
      createDocument(url);
    },
    reload: async () => {
      createDocument(lastUrl);
    },
    evaluate: async (fn, arg) => {
      const compiled = vm.runInContext(`(${fn.toString()})`, currentContext);
      return await compiled(arg);
    },
    waitForFunction: async (fn, arg) => {
      const compiled = vm.runInContext(`(${fn.toString()})`, currentContext);
      await compiled(arg);
    },
    screenshot: async () => {},
  };

  return { page, buttonClicks };
}

describe("runLiveRouteCheck", () => {
  it("returns status 2 and takes no screenshot when navigator.gpu is absent", async () => {
    let screenshotCalls = 0;
    const fakePage = {
      goto: async () => {},
      evaluate: async () => ({ available: false }),
      waitForFunction: async () => {},
      screenshot: async () => {
        screenshotCalls += 1;
      },
      reload: async () => {},
    };

    const outcome = await runLiveRouteCheck(fakePage, EXAMPLE_CORRIDORS_RAW, {
      baseUrl: "http://127.0.0.1:8080",
      screenshotDir: ".me/m2-routing/live/test",
    });

    expect(outcome.status).toBe(2);
    expect(outcome.result.status).toBe(2);
    expect(outcome.summary).toContain("CANNOT RUN (status 2)");
    expect(screenshotCalls).toBe(0);
  });

  it("drains uncaptured GPU errors across navigations and clicks inner step buttons", async () => {
    const singleCorridor = {
      version: 1,
      corridors: [EXAMPLE_CORRIDORS[0]],
    };
    const { page, buttonClicks } = makeFakeDocumentPage({
      withProbe: true,
      gpuErrorOnCorridorLoad: "GPUValidationError: corridor probe error",
    });

    const outcome = await runLiveRouteCheck(page, singleCorridor, {
      baseUrl: "http://127.0.0.1:8080",
      samplePixels: 4,
    });

    expect(outcome.status).toBe(1);
    expect(outcome.result.uncapturedGpuErrors).toEqual(["GPUValidationError: corridor probe error"]);
    expect(outcome.result.corridors[0].legModes).toEqual(["walk", "elevator"]);
    expect(buttonClicks).toEqual([0, 1]);
    const errorsGate = outcome.result.gates.checks.find((c) => c.name === "live.errors");
    expect(errorsGate.passed).toBe(false);
  });

  it("fails live.idle when __wowmapLiveProbe is absent instead of passing with 0", async () => {
    const singleCorridor = {
      version: 1,
      corridors: [EXAMPLE_CORRIDORS[0]],
    };
    const { page } = makeFakeDocumentPage({ withProbe: false });

    const outcome = await runLiveRouteCheck(page, singleCorridor, {
      baseUrl: "http://127.0.0.1:8080",
      samplePixels: 4,
    });

    expect(outcome.status).toBe(1);
    expect(outcome.result.idle.rafFrames).toBeNull();
    expect(outcome.result.idle.gpuSubmits).toBeNull();
    const idleGate = outcome.result.gates.checks.find((c) => c.name === "live.idle");
    expect(idleGate.passed).toBe(false);
  });
});
