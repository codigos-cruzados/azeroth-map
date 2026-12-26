import { describe, expect, it } from "vitest";
import { createCamera } from "../../camera/index.js";
import { WORLD_CELLS_PER_AXIS, WORLD_EXTENT_YARDS } from "../../tiles/world-grid.js";
import {
  CONTINENT_OUTLINE_FULL_ZOOM,
  CONTINENT_OUTLINE_MAX_ZOOM,
  MAELSTROM_CENTER_ADT,
  MAELSTROM_RADIUS_ADT,
  WATER_UNIFORM_BYTES,
  WATER_UNIFORM_FLOATS,
  classifyLiquidCategory,
  continentOutlineStrength,
  decodeRiverFlow,
  effectiveWaterTime,
  evaluateWaterActivity,
  invertMatrix4,
  isMaelstromVisible,
  packWaterUniform,
} from "./planner.js";

describe("classifyLiquidCategory", () => {
  it("maps the 7 canonical importer category codes", () => {
    expect(classifyLiquidCategory(0)).toBe("ocean");
    expect(classifyLiquidCategory(42)).toBe("lake");
    expect(classifyLiquidCategory(85)).toBe("river");
    expect(classifyLiquidCategory(128)).toBe("swamp");
    expect(classifyLiquidCategory(170)).toBe("magma");
    expect(classifyLiquidCategory(212)).toBe("slime");
    expect(classifyLiquidCategory(255)).toBe("tar");
  });

  it("clamps out-of-range byte inputs", () => {
    expect(classifyLiquidCategory(-10)).toBe("ocean");
    expect(classifyLiquidCategory(300)).toBe("tar");
  });
});

describe("decodeRiverFlow", () => {
  it("falls back to south [0, 1] for neutral (128, 128) or near-zero flow", () => {
    expect(decodeRiverFlow(128, 128)).toEqual([0, 1]);
    expect(decodeRiverFlow(127, 128)).toEqual([0, 1]);
  });

  it("decodes cardinal and diagonal flow vectors to unit length", () => {
    const east = decodeRiverFlow(255, 128);
    expect(east[0]).toBeCloseTo(1, 2);
    expect(Math.abs(east[1])).toBeLessThan(0.02);

    const north = decodeRiverFlow(128, 0);
    expect(Math.abs(north[0])).toBeLessThan(0.02);
    expect(north[1]).toBeCloseTo(-1, 2);

    const diag = decodeRiverFlow(255, 255);
    expect(Math.hypot(diag[0], diag[1])).toBeCloseTo(1, 5);
    expect(diag[0]).toBeCloseTo(Math.SQRT1_2, 2);
    expect(diag[1]).toBeCloseTo(Math.SQRT1_2, 2);
  });
});

describe("continentOutlineStrength", () => {
  it("returns 0 at or above zoom 5.5 and 1 at or below 4.0", () => {
    expect(continentOutlineStrength(CONTINENT_OUTLINE_MAX_ZOOM)).toBe(0);
    expect(continentOutlineStrength(7.0)).toBe(0);
    expect(continentOutlineStrength(Number.NaN)).toBe(0);
    expect(continentOutlineStrength(CONTINENT_OUTLINE_FULL_ZOOM)).toBe(1);
    expect(continentOutlineStrength(1.0)).toBe(1);
  });

  it("fades smoothly between 4.0 and 5.5", () => {
    const mid = continentOutlineStrength(4.75);
    expect(mid).toBeCloseTo(0.5, 4);
    expect(continentOutlineStrength(5.0)).toBeLessThan(mid);
    expect(continentOutlineStrength(4.5)).toBeGreaterThan(mid);
  });
});

describe("animation & idle activity", () => {
  it("freezes shader time at 0 and reports idle when reducedMotion or !animated", () => {
    expect(effectiveWaterTime(12.5, true, false)).toBe(12.5);
    expect(effectiveWaterTime(12.5, false, false)).toBe(0);
    expect(effectiveWaterTime(12.5, true, true)).toBe(0);
    expect(effectiveWaterTime(12.5, false, true)).toBe(0);

    expect(evaluateWaterActivity(true, false)).toEqual({ needsFrame: false, activeAnimation: true });
    expect(evaluateWaterActivity(false, false)).toEqual({ needsFrame: false, activeAnimation: false });
    expect(evaluateWaterActivity(true, true)).toEqual({ needsFrame: false, activeAnimation: false });
    expect(evaluateWaterActivity(false, true)).toEqual({ needsFrame: false, activeAnimation: false });
  });
});

describe("invertMatrix4 & packWaterUniform", () => {
  it("inverts a camera view-projection matrix accurately into a reusable scratch buffer", () => {
    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 34133, centerY: 34133, zoom: 3, bearingDeg: 0, pitchDeg: 35 },
      now: () => 0,
      durationSec: (ms) => ms / 1000,
      wake: () => undefined,
    });
    const vp = camera.relativeMatrix(camera.state.centerX, camera.state.centerY);
    const scratch = new Float64Array(16);
    const inv = invertMatrix4(vp, scratch);
    expect(inv).toBe(scratch);

    // Multiply vp * inv and check identity diagonal.
    for (let row = 0; row < 4; row += 1) {
      for (let col = 0; col < 4; col += 1) {
        let sum = 0;
        for (let k = 0; k < 4; k += 1) {
          sum += (vp[k * 4 + row] ?? 0) * (inv[col * 4 + k] ?? 0);
        }
        expect(sum).toBeCloseTo(row === col ? 1 : 0, 4);
      }
    }
  });

  it("rejects wrong matrix lengths, small output buffers, and singular matrices", () => {
    expect(() => invertMatrix4(new Float64Array(12))).toThrow(RangeError);
    expect(() => invertMatrix4(new Float64Array(16), new Float64Array(8))).toThrow(RangeError);
    expect(() => invertMatrix4(new Float64Array(16))).toThrow(RangeError);
  });

  it("packs all 32 uniform floats with Maelstrom defaults and frozen time", () => {
    expect(WATER_UNIFORM_BYTES).toBe(128);
    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 34133, centerY: 34133, zoom: 4.5, bearingDeg: 0, pitchDeg: 0 },
      now: () => 0,
      durationSec: (ms) => ms / 1000,
      wake: () => undefined,
    });
    const vp = camera.relativeMatrix(camera.state.centerX, camera.state.centerY);
    const out = new Float32Array(WATER_UNIFORM_FLOATS);
    const invScratch = new Float64Array(16);

    const packed = packWaterUniform(
      {
        viewProjection: vp,
        originX: camera.state.centerX,
        originY: camera.state.centerY,
        zoom: 4.5,
        timeSeconds: 9.25,
        animated: true,
        reducedMotion: false,
        calm: false,
        hasCoast: true,
        liquidsTexSize: 2048,
        maelstromCenter: MAELSTROM_CENTER_ADT,
        maelstromRadius: MAELSTROM_RADIUS_ADT,
      },
      out,
      invScratch,
    );

    expect(packed).toBe(out);
    expect(packed[16]).toBeCloseTo(camera.state.centerX, 2);
    expect(packed[17]).toBeCloseTo(camera.state.centerY, 2);
    expect(packed[18]).toBeCloseTo(WORLD_EXTENT_YARDS, 1);
    expect(packed[19]).toBe(WORLD_CELLS_PER_AXIS);
    expect(packed[20]).toBeCloseTo(9.25, 5);
    expect(packed[21]).toBe(1);
    expect(packed[22]).toBe(4.5);
    expect(packed[23]).toBe(1);
    expect(packed[24]).toBe(65.5);
    expect(packed[25]).toBe(63.0);
    expect(packed[26]).toBe(8.5);
    expect(packed[27]).toBe(2048);
    expect(packed[28]).toBeGreaterThan(0);
    expect(packed[29]).toBe(CONTINENT_OUTLINE_MAX_ZOOM);
    expect(packed[30]).toBe(0);
    expect(packed[31]).toBe(0);

    const textured = packWaterUniform(
      {
        viewProjection: vp,
        originX: camera.state.centerX,
        originY: camera.state.centerY,
        zoom: 4.5,
        timeSeconds: 9.25,
        animated: true,
        reducedMotion: false,
        calm: false,
        hasCoast: true,
        liquidsTexSize: 2048,
        hasMaelstromTex: true,
        maelstromCenter: MAELSTROM_CENTER_ADT,
        maelstromRadius: MAELSTROM_RADIUS_ADT,
      },
      out,
      invScratch,
    );
    expect(textured[26]).toBe(0);
    expect(textured[30]).toBe(8.5);
    expect(textured[31]).toBe(0);

    // Non-finite origin or undersized output throws RangeError.
    expect(() =>
      packWaterUniform({
        viewProjection: vp,
        originX: Number.NaN,
        originY: 0,
        zoom: 4,
        timeSeconds: 0,
        animated: false,
        reducedMotion: false,
        calm: true,
        hasCoast: false,
        liquidsTexSize: 1,
        maelstromCenter: MAELSTROM_CENTER_ADT,
        maelstromRadius: MAELSTROM_RADIUS_ADT,
      }),
    ).toThrow(RangeError);
    expect(() =>
      packWaterUniform(
        {
          viewProjection: vp,
          originX: 0,
          originY: 0,
          zoom: 4,
          timeSeconds: 0,
          animated: false,
          reducedMotion: false,
          calm: true,
          hasCoast: false,
          liquidsTexSize: 1,
          maelstromCenter: MAELSTROM_CENTER_ADT,
          maelstromRadius: MAELSTROM_RADIUS_ADT,
        },
        new Float32Array(10),
      ),
    ).toThrow(RangeError);
  });
});

describe("isMaelstromVisible", () => {
  it("returns true when centered on the Maelstrom and false when zoomed far away or radius is non-positive", () => {
    const yardsPerAdt = WORLD_EXTENT_YARDS / WORLD_CELLS_PER_AXIS;
    const maelstromCam = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: {
        centerX: MAELSTROM_CENTER_ADT[0] * yardsPerAdt,
        centerY: MAELSTROM_CENTER_ADT[1] * yardsPerAdt,
        zoom: 4,
        bearingDeg: 0,
        pitchDeg: 0,
      },
      now: () => 0,
      durationSec: (ms) => ms / 1000,
      wake: () => undefined,
    });
    const maelstromVp = maelstromCam.relativeMatrix(maelstromCam.state.centerX, maelstromCam.state.centerY);
    expect(
      isMaelstromVisible(
        maelstromVp,
        maelstromCam.state.centerX,
        maelstromCam.state.centerY,
        MAELSTROM_CENTER_ADT,
        MAELSTROM_RADIUS_ADT,
      ),
    ).toBe(true);
    expect(
      isMaelstromVisible(maelstromVp, maelstromCam.state.centerX, maelstromCam.state.centerY, MAELSTROM_CENTER_ADT, 0),
    ).toBe(false);
    expect(
      isMaelstromVisible(maelstromVp, maelstromCam.state.centerX, maelstromCam.state.centerY, MAELSTROM_CENTER_ADT, -5),
    ).toBe(false);
    expect(
      isMaelstromVisible(
        maelstromVp,
        maelstromCam.state.centerX,
        maelstromCam.state.centerY,
        MAELSTROM_CENTER_ADT,
        Number.NaN,
      ),
    ).toBe(false);

    const elwynnCam = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: {
        centerX: 89 * yardsPerAdt,
        centerY: 69.5 * yardsPerAdt,
        zoom: 8,
        bearingDeg: 0,
        pitchDeg: 50,
      },
      now: () => 0,
      durationSec: (ms) => ms / 1000,
      wake: () => undefined,
    });
    const elwynnVp = elwynnCam.relativeMatrix(elwynnCam.state.centerX, elwynnCam.state.centerY);
    expect(
      isMaelstromVisible(
        elwynnVp,
        elwynnCam.state.centerX,
        elwynnCam.state.centerY,
        MAELSTROM_CENTER_ADT,
        MAELSTROM_RADIUS_ADT,
      ),
    ).toBe(false);

    // Partial overlap: camera east of the Maelstrom edge straddles x = 74.0 while all 4 bounding corners lie outside.
    const straddleCam = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: {
        centerX: (MAELSTROM_CENTER_ADT[0] + MAELSTROM_RADIUS_ADT + 1.0) * yardsPerAdt,
        centerY: MAELSTROM_CENTER_ADT[1] * yardsPerAdt,
        zoom: 6,
        bearingDeg: 0,
        pitchDeg: 0,
      },
      now: () => 0,
      durationSec: (ms) => ms / 1000,
      wake: () => undefined,
    });
    const straddleVp = straddleCam.relativeMatrix(straddleCam.state.centerX, straddleCam.state.centerY);
    expect(
      isMaelstromVisible(
        straddleVp,
        straddleCam.state.centerX,
        straddleCam.state.centerY,
        MAELSTROM_CENTER_ADT,
        MAELSTROM_RADIUS_ADT,
      ),
    ).toBe(true);
  });
});
