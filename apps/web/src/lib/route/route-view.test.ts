import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { RouteResponseDto, RouteStopDto } from "@wowmap/api-client";
import { describe, expect, it } from "vitest";
import routeEn from "../i18n/route.en.json";
import type { RouteMessageKey } from "./route-i18n.svelte";
import type { MessageContext } from "./route-messages";
import type { RouteStop } from "./route-store.svelte";
import { VARIANT_ORDER, buildSteps, buildStopRows, buildVariantCards, floorOptions } from "./route-view";

/** Directory holding the C5 golden route fixtures. */
const FIXTURES_DIR = resolve(process.cwd(), "../../api/test/fixtures/route");

/**
 * Load a golden route response fixture from `api/test/fixtures/route/`.
 *
 * @param name - Fixture file name.
 * @returns Parsed {@link RouteResponseDto}.
 */
function loadFixture(name: string): RouteResponseDto {
  return JSON.parse(readFileSync(resolve(FIXTURES_DIR, name), "utf8")) as RouteResponseDto;
}

/** Deterministic English message context for pure view-model tests. */
const EN_CTX: MessageContext = {
  tr(key: RouteMessageKey, params: Readonly<Record<string, string | number>> = {}): string {
    const template = routeEn[key];
    return template.replace(/\{(\w+)\}/g, (match, name: string) =>
      Object.hasOwn(params, name) ? String(params[name]) : match,
    );
  },
  mapName(mapId: number): string {
    return `Map ${String(mapId)}`;
  },
};

/**
 * Create a synthetic store stop for `buildStopRows` tests.
 *
 * @param index - Zero-based stop index.
 * @param label - Optional display label.
 * @param z - Optional selected floor Z.
 * @returns Synthetic {@link RouteStop}.
 */
function makeStop(index: number, label: string | null = `Stop ${String(index)}`, z: number | null = null): RouteStop {
  return {
    id: `stop-${String(index)}`,
    point: { mapId: 9001, x: index * 100, y: index * 50, z },
    label,
    source: "map",
  };
}

describe("route-view: buildVariantCards", () => {
  it("orders cards as fastest, safer, cheapest, groundOnly with sameAs summaries and earlier titles", () => {
    const response = loadFixture("danger-safer.json");
    const cards = buildVariantCards(response, EN_CTX, "en");

    expect(VARIANT_ORDER).toEqual(["fastest", "safer", "cheapest", "groundOnly"]);
    expect(cards.map((card) => card.kind)).toEqual(["fastest", "safer", "cheapest", "groundOnly"]);
    expect(cards.every((card) => card.status === "available")).toBe(true);

    const fastest = cards[0];
    const safer = cards[1];
    const cheapest = cards[2];
    const groundOnly = cards[3];
    if (
      fastest?.status !== "available" ||
      safer?.status !== "available" ||
      cheapest?.status !== "available" ||
      groundOnly?.status !== "available"
    ) {
      throw new Error("expected all cards to be available");
    }

    expect(fastest.dangerMessage).toEqual({
      key: "route.variant.danger.one",
      params: { seconds: 36, stops: 1 },
    });
    expect(fastest.warningCodes).toEqual(["high_level_zone", "enemy_hub"]);
    expect(safer.saferNote).toEqual({ key: "route.variant.saferFull", params: {} });
    expect(safer.dangerMessage).toBeNull();
    expect(cheapest.sameAs).toBe("safer");
    expect(cheapest.sameAsMessage).toEqual({ key: "route.variant.sameAs", params: { kind: "Safer" } });
    expect(cheapest.summary.distanceYd).toBe(730.0);
    expect(groundOnly.sameAs).toBe("fastest");
    expect(groundOnly.sameAsMessage).toEqual({ key: "route.variant.sameAs", params: { kind: "Fastest" } });
    expect(groundOnly.summary.durationSec).toBe(120.0);
  });

  it("renders partial danger avoidance note when safer has fullyAvoidsDanger=false", () => {
    const response = loadFixture("danger-safer.json");
    const saferVariant = response.variants.find((variant) => variant.kind === "safer");
    if (saferVariant === undefined) {
      throw new Error("missing safer variant in fixture");
    }
    saferVariant.fullyAvoidsDanger = false;
    saferVariant.summary.dangerSec = 10;
    const cards = buildVariantCards(response, EN_CTX, "en");
    const safer = cards.find((card) => card.kind === "safer");
    expect(safer?.status).toBe("available");
    if (safer?.status === "available") {
      expect(safer.saferNote).toEqual({ key: "route.variant.saferPartial", params: {} });
      expect(safer.dangerMessage).toEqual({ key: "route.variant.danger", params: { seconds: 10, stops: 0 } });
    }
  });

  it("builds greyed unavailable cards for no_safer_route and unreachable_by_ground", () => {
    const response = loadFixture("transports.json");
    const cards = buildVariantCards(response, EN_CTX, "en");

    expect(cards.map((card) => card.kind)).toEqual(["fastest", "safer", "cheapest", "groundOnly"]);
    const safer = cards[1];
    const groundOnly = cards[3];
    expect(safer).toMatchObject({
      status: "unavailable",
      kind: "safer",
      code: "no_safer_route",
      reason: { key: "route.unavailable.no_safer_route", params: {} },
    });
    expect(groundOnly).toMatchObject({
      status: "unavailable",
      kind: "groundOnly",
      code: "unreachable_by_ground",
      reason: { key: "route.unavailable.unreachable_by_ground", params: {} },
    });
  });

  it("hides safer on no_danger_on_fastest and omits not_requested", () => {
    const response = loadFixture("two-stops-walk-elevator.json");
    const cards = buildVariantCards(response, EN_CTX, "en");

    expect(cards.map((card) => card.kind)).toEqual(["fastest", "cheapest"]);
  });
});

describe("route-view: buildSteps", () => {
  it("groups steps by segment with letters, hides distance for points, and shows fare only above 0", () => {
    const response = loadFixture("transports.json");
    const groups = buildSteps(response, "fastest", EN_CTX, { locale: "en" });

    expect(groups).toHaveLength(2);
    expect(groups[0]?.header).toEqual({ key: "route.step.segment", params: { from: "A", to: "B" } });
    expect(groups[1]?.header).toEqual({ key: "route.step.segment", params: { from: "B", to: "C" } });

    const allSteps = groups.flatMap((group) => group.steps);
    expect(allSteps).toHaveLength(8);
    expect(allSteps.map((step) => step.legIndex)).toEqual([0, 1, 2, 3, 4, 5, 6, 7]);

    const flight = allSteps[2];
    const boat = allSteps[3];
    const zeppelin = allSteps[4];
    const portal = allSteps[7];

    expect(flight?.stepText).toEqual({
      key: "route.step.flight",
      params: { from: "Example Landing", to: "Example Spire" },
    });
    expect(flight?.flightNodes).toEqual(["Example Landing", "Example Crossroads", "Example Spire"]);
    expect(flight?.fareText).toBe("12s");
    expect(flight?.distanceText).toBe("527 yd");

    expect(boat?.distanceText).toBeNull();
    expect(boat?.fareText).toBeNull();
    expect(boat?.stepText).toEqual({
      key: "route.step.ride",
      params: { route: "Example Ferry", from: "Example Pier A", to: "Example Pier B" },
    });

    expect(zeppelin?.distanceText).toBe("361 yd");
    expect(portal?.distanceText).toBeNull();
  });

  it("resolves legs through sameAs links and returns empty on missing variant", () => {
    const response = loadFixture("danger-safer.json");
    const cheapestGroups = buildSteps(response, "cheapest", EN_CTX, { locale: "en" });
    expect(cheapestGroups).toHaveLength(1);
    expect(cheapestGroups[0]?.steps).toHaveLength(1);
    expect(cheapestGroups[0]?.steps[0]?.distanceText).toBe("730 yd");

    const missing = buildSteps(loadFixture("hearthstone-guessed-level.json"), "safer", EN_CTX, { locale: "en" });
    expect(missing).toEqual([]);
  });

  it("places moved badge only on the first step of a segment whose start stop has a stub", () => {
    const response = loadFixture("two-stops-walk-elevator.json");
    const groups = buildSteps(response, "fastest", EN_CTX, { locale: "en" });

    expect(groups).toHaveLength(1);
    expect(groups[0]?.steps).toHaveLength(2);
    expect(groups[0]?.steps[0]?.movedBadge).toEqual({ key: "route.badge.moved", params: { yd: 1.7 } });
    expect(groups[0]?.steps[1]?.movedBadge).toBeNull();
    expect(groups[0]?.steps[1]?.stepText).toEqual({ key: "route.step.elevator", params: { target: "Example Lift" } });
  });

  it("sets hearthstone guessed badge, alternatives count, innkeeper name fallback, and unknown mode fallback", () => {
    const response = loadFixture("hearthstone-guessed-level.json");
    const unnamed = buildSteps(response, "fastest", EN_CTX, { locale: "en" });
    const hsUnnamed = unnamed[0]?.steps[0];
    expect(hsUnnamed?.stepText).toEqual({ key: "route.step.hearthUnnamed", params: {} });
    expect(hsUnnamed?.distanceText).toBeNull();
    expect(hsUnnamed?.hearthstoneGuessed).toBe(true);
    expect(hsUnnamed?.hearthstoneAlternativesCount).toBe(1);

    const named = buildSteps(response, "fastest", EN_CTX, {
      locale: "en",
      innkeeperName: (npcId) => (npcId === 4242 ? "Innkeeper Farley" : null),
      skippedLegs: [1],
    });
    expect(named[0]?.steps[0]?.stepText).toEqual({ key: "route.step.hearth", params: { inn: "Innkeeper Farley" } });
    expect(named[0]?.steps[1]?.warnings).toContainEqual({ key: "route.warning.notOnMap", params: {} });

    // Unknown mode falls back cleanly to route.mode.unknown.
    const unknownModeResponse = loadFixture("hearthstone-guessed-level.json");
    const firstLeg = unknownModeResponse.variants[0]?.legs[1];
    if (firstLeg === undefined) {
      throw new Error("missing second leg");
    }
    (firstLeg as { mode: string }).mode = "future_teleport";
    const unknownGroups = buildSteps(unknownModeResponse, "fastest", EN_CTX, { locale: "en" });
    expect(unknownGroups[0]?.steps[1]?.modeKey).toBe("route.mode.unknown");
  });
});

describe("route-view: floorOptions and buildStopRows", () => {
  it("lists current floor first, then signed dz rounded to 1 yd, then automatic top floor", () => {
    const response = loadFixture("hearthstone-guessed-level.json");
    const stop0 = response.stops[0];
    if (stop0 === undefined) {
      throw new Error("missing stop 0");
    }
    const choices = floorOptions(stop0);
    expect(choices).toEqual([
      { kind: "current", z: 11.0, dz: null, message: { key: "route.stops.floorCurrent", params: {} } },
      { kind: "alternative", z: 45.0, dz: 34, message: { key: "route.stops.floorOther", params: { dz: "+34" } } },
      { kind: "auto", z: null, dz: null, message: { key: "route.stops.floorTop", params: {} } },
    ]);

    const negativeAltStop: RouteStopDto = {
      ...stop0,
      alternatives: [
        { mapId: 9001, x: 40, y: 60, z: -1.4 },
        { mapId: 9001, x: 40, y: 60, z: 10.9 },
      ],
    };
    const negChoices = floorOptions(negativeAltStop);
    expect(negChoices[1]?.message).toEqual({ key: "route.stops.floorOther", params: { dz: "-12" } });
    expect(negChoices[2]?.message).toEqual({ key: "route.stops.floorOther", params: { dz: "0" } });
  });

  it("returns empty floorOptions when levelGuessed is false or alternatives is empty", () => {
    const response = loadFixture("hearthstone-guessed-level.json");
    const stop1 = response.stops[1];
    const stop0 = response.stops[0];
    if (stop0 === undefined || stop1 === undefined) {
      throw new Error("missing stops");
    }
    expect(floorOptions(stop1)).toEqual([]);
    expect(floorOptions({ ...stop0, alternatives: [] })).toEqual([]);
  });

  it("builds stop rows for 0, 1, 2 and 8 stops with error flags and snap badges", () => {
    expect(buildStopRows([], null, [])).toEqual([]);

    const single = buildStopRows([makeStop(0, "Northshire")], null, [0]);
    expect(single).toHaveLength(1);
    expect(single[0]?.hasError).toBe(true);
    expect(single[0]?.canMoveUp).toBe(false);
    expect(single[0]?.canMoveDown).toBe(false);

    const response = loadFixture("two-stops-walk-elevator.json");
    const two = buildStopRows([makeStop(0), makeStop(1)], response, [1]);
    expect(two[0]?.movedBadge).toEqual({ key: "route.badge.moved", params: { yd: 1.7 } });
    expect(two[0]?.hasError).toBe(false);
    expect(two[1]?.movedBadge).toBeNull();
    expect(two[1]?.hasError).toBe(true);

    const eight = buildStopRows(
      Array.from({ length: 8 }, (_, index) => makeStop(index)),
      null,
      [],
    );
    expect(eight).toHaveLength(8);
    expect(eight[0]?.letter).toBe("A");
    expect(eight[7]?.letter).toBe("H");
    expect(eight[7]?.canMoveDown).toBe(false);
  });
});
