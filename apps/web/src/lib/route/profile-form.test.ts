import type {
  ApiErrorDetail,
  CatalogInnkeeperDto,
  CatalogTaxiNodeDto,
  Faction,
  MovementMode,
  ProfileDto,
} from "@wowmap/api-client";
import { describe, expect, it } from "vitest";
import {
  KNOWN_PROFILE_PATHS,
  clientProblems,
  emptyForm,
  fieldProblems,
  filterInnkeepers,
  formatInnkeeperLabel,
  formFromProfile,
  groupTaxiNodes,
  lockedTaxiNodeProblems,
  toProfileInput,
  withMovementMode,
  type ProfileFormValues,
} from "./profile-form";

/**
 * Create a synthetic {@link ProfileDto} for round-trip tests.
 *
 * @param overrides - Optional field overrides.
 * @returns Synthetic profile DTO.
 */
function makeProfileDto(overrides: Partial<ProfileDto> = {}): ProfileDto {
  return {
    id: 42,
    name: "Example Hero",
    faction: "horde",
    level: 60,
    movementMode: "mount100",
    speedBonusPct: 15,
    lockedTaxiNodeIds: [902, 901, 905],
    hearthstone: { enabled: true, npcId: 7701 },
    enemyHubWarnings: false,
    isDefault: true,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-02T00:00:00.000Z",
    ...overrides,
  };
}

/**
 * Create valid {@link ProfileFormValues} with optional overrides.
 *
 * @param overrides - Partial field overrides.
 * @returns Valid form values.
 */
function makeValidForm(overrides: Partial<ProfileFormValues> = {}): ProfileFormValues {
  return {
    name: "Example Hero",
    faction: "alliance",
    level: 40,
    movementMode: "walk",
    speedBonusPct: 10,
    lockedTaxiNodeIds: new Set([101, 102]),
    hearthstone: { enabled: false, npcId: null },
    enemyHubWarnings: true,
    isDefault: false,
    ...overrides,
  };
}

/**
 * Seeded deterministic PRNG (Mulberry32) for zero-dependency property tests.
 *
 * @param seed - Initial 32-bit seed.
 * @returns Function returning the next pseudo-random number in `[0, 1)`.
 */
function mulberry32(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

describe("formFromProfile and toProfileInput", () => {
  it("preserves every writable field through formFromProfile -> toProfileInput", () => {
    const dto = makeProfileDto();
    const form = formFromProfile(dto);
    const input = toProfileInput(form);

    expect(input).toEqual({
      name: "Example Hero",
      faction: "horde",
      level: 60,
      movementMode: "mount100",
      speedBonusPct: 15,
      lockedTaxiNodeIds: [901, 902, 905],
      hearthstone: { enabled: true, npcId: 7701 },
      enemyHubWarnings: false,
      isDefault: true,
    });
  });

  it("trims the name and sorts lockedTaxiNodeIds ascending on toProfileInput", () => {
    const form = makeValidForm({
      name: "  Example Ranger  ",
      lockedTaxiNodeIds: new Set([300, 10, 55]),
    });

    const input = toProfileInput(form);

    expect(input.name).toBe("Example Ranger");
    expect(input.lockedTaxiNodeIds).toEqual([10, 55, 300]);
  });
});

describe("emptyForm", () => {
  it("holds the schema defaults (part 03 section 7.1)", () => {
    const form = emptyForm();

    expect(form.name).toBe("");
    expect(form.faction).toBe("alliance");
    expect(form.level).toBe(1);
    expect(form.movementMode).toBe("walk");
    expect(form.speedBonusPct).toBe(0);
    expect(form.lockedTaxiNodeIds.size).toBe(0);
    expect(form.hearthstone).toEqual({ enabled: false, npcId: null });
    expect(form.enemyHubWarnings).toBe(true);
    expect(form.isDefault).toBe(false);
  });

  it("supports defaulting isDefault to true for the first profile", () => {
    expect(emptyForm(true).isDefault).toBe(true);
  });
});

describe("clientProblems", () => {
  it("accepts name boundary lengths 1 and 40 after trim and rejects 0 and 41", () => {
    expect(clientProblems(makeValidForm({ name: " a " }))).toEqual([]);
    expect(clientProblems(makeValidForm({ name: `  ${"a".repeat(40)}  ` }))).toEqual([]);

    expect(clientProblems(makeValidForm({ name: "   " }))).toContainEqual({ path: "name", problem: "length" });
    expect(clientProblems(makeValidForm({ name: "a".repeat(41) }))).toContainEqual({
      path: "name",
      problem: "length",
    });
  });

  it("checks level boundaries 1..255 and rejects non-integers", () => {
    expect(clientProblems(makeValidForm({ level: 1 }))).toEqual([]);
    expect(clientProblems(makeValidForm({ level: 255 }))).toEqual([]);

    expect(clientProblems(makeValidForm({ level: 0 }))).toContainEqual({ path: "level", problem: "range" });
    expect(clientProblems(makeValidForm({ level: 256 }))).toContainEqual({ path: "level", problem: "range" });
    expect(clientProblems(makeValidForm({ level: 1.5 }))).toContainEqual({ path: "level", problem: "type" });
    expect(clientProblems(makeValidForm({ level: Number.NaN }))).toContainEqual({ path: "level", problem: "type" });
  });

  it("checks speedBonusPct boundaries 0..100 and rejects non-integers", () => {
    expect(clientProblems(makeValidForm({ speedBonusPct: 0 }))).toEqual([]);
    expect(clientProblems(makeValidForm({ speedBonusPct: 100 }))).toEqual([]);

    expect(clientProblems(makeValidForm({ speedBonusPct: -1 }))).toContainEqual({
      path: "speedBonusPct",
      problem: "range",
    });
    expect(clientProblems(makeValidForm({ speedBonusPct: 101 }))).toContainEqual({
      path: "speedBonusPct",
      problem: "range",
    });
    expect(clientProblems(makeValidForm({ speedBonusPct: 12.5 }))).toContainEqual({
      path: "speedBonusPct",
      problem: "type",
    });
  });

  it("requires hearthstone.npcId when enabled and validates positive integers", () => {
    expect(clientProblems(makeValidForm({ hearthstone: { enabled: true, npcId: null } }))).toContainEqual({
      path: "hearthstone.npcId",
      problem: "hearthstone_npc_required",
    });
    expect(clientProblems(makeValidForm({ hearthstone: { enabled: true, npcId: 1 } }))).toEqual([]);
    expect(clientProblems(makeValidForm({ hearthstone: { enabled: true, npcId: 0 } }))).toContainEqual({
      path: "hearthstone.npcId",
      problem: "range",
    });
    expect(clientProblems(makeValidForm({ hearthstone: { enabled: false, npcId: 1.5 } }))).toContainEqual({
      path: "hearthstone.npcId",
      problem: "type",
    });
  });

  it("allows 500 locked taxi node ids and rejects 501 or invalid ids", () => {
    const fiveHundred = new Set(Array.from({ length: 500 }, (_, index) => index + 1));
    expect(clientProblems(makeValidForm({ lockedTaxiNodeIds: fiveHundred }))).toEqual([]);

    const fiveHundredOne = new Set(Array.from({ length: 501 }, (_, index) => index + 1));
    expect(clientProblems(makeValidForm({ lockedTaxiNodeIds: fiveHundredOne }))).toContainEqual({
      path: "lockedTaxiNodeIds",
      problem: "length",
    });

    expect(clientProblems(makeValidForm({ lockedTaxiNodeIds: new Set([0, 2.5]) }))).toEqual([
      { path: "lockedTaxiNodeIds.0", problem: "range" },
      { path: "lockedTaxiNodeIds.1", problem: "type" },
    ]);
  });

  it("rejects invalid faction and movementMode enum values", () => {
    const invalid = makeValidForm({
      faction: "neutral" as unknown as Faction,
      movementMode: "fly" as unknown as MovementMode,
    });
    const problems = clientProblems(invalid);
    expect(problems).toContainEqual({ path: "faction", problem: "enum" });
    expect(problems).toContainEqual({ path: "movementMode", problem: "enum" });
  });

  it("property loop: never throws and produces no problem only when every field is inside range", () => {
    const rand = mulberry32(20261216);
    const factions: readonly Faction[] = ["alliance", "horde"];
    const modes: readonly MovementMode[] = ["walk", "mount60", "mount100"];

    for (let iteration = 0; iteration < 250; iteration += 1) {
      const nameLen = Math.floor(rand() * 46);
      const name = "x".repeat(nameLen);
      const faction = factions[Math.floor(rand() * factions.length)] ?? "alliance";
      const level = rand() < 0.15 ? 1.5 : Math.floor(rand() * 270) - 5;
      const movementMode = modes[Math.floor(rand() * modes.length)] ?? "walk";
      const speedBonusPct = rand() < 0.1 ? 3.5 : Math.floor(rand() * 115) - 5;
      const lockedCount = rand() < 0.05 ? 501 : Math.floor(rand() * 5);
      const lockedTaxiNodeIds = new Set<number>();
      for (let i = 0; i < lockedCount; i += 1) {
        lockedTaxiNodeIds.add(i === 0 && rand() < 0.1 ? 0 : i + 1);
      }
      const hsEnabled = rand() < 0.5;
      const hsNpcId = rand() < 0.4 ? null : rand() < 0.1 ? 0 : Math.floor(rand() * 100) + 1;

      const values: ProfileFormValues = {
        name,
        faction,
        level,
        movementMode,
        speedBonusPct,
        lockedTaxiNodeIds,
        hearthstone: { enabled: hsEnabled, npcId: hsNpcId },
        enemyHubWarnings: rand() < 0.5,
        isDefault: rand() < 0.5,
      };

      const problems = clientProblems(values);
      const input = toProfileInput(values);

      const expectedValid =
        input.name.length >= 1 &&
        input.name.length <= 40 &&
        Number.isInteger(input.level) &&
        input.level >= 1 &&
        input.level <= 255 &&
        Number.isInteger(input.speedBonusPct) &&
        (input.speedBonusPct ?? -1) >= 0 &&
        (input.speedBonusPct ?? 101) <= 100 &&
        (input.lockedTaxiNodeIds?.length ?? 0) <= 500 &&
        (input.lockedTaxiNodeIds ?? []).every((id) => Number.isInteger(id) && id >= 1) &&
        (!hsEnabled || (hsNpcId !== null && Number.isInteger(hsNpcId) && hsNpcId >= 1)) &&
        (hsNpcId === null || (Number.isInteger(hsNpcId) && hsNpcId >= 1));

      expect(problems.length === 0).toBe(expectedValid);
    }
  });
});

describe("fieldProblems and lockedTaxiNodeProblems", () => {
  it("places known field paths and indexed lockedTaxiNodeIds under byPath and unknown paths in formLevel", () => {
    const details: ApiErrorDetail[] = [
      { path: "name", problem: "length" },
      { path: "level", problem: "range" },
      { path: "hearthstone.npcId", problem: "hearthstone_npc_required" },
      { path: "lockedTaxiNodeIds.3", problem: "unknown_taxi_node" },
      { path: "unknownField", problem: "required" },
      { problem: "type" },
    ];

    const result = fieldProblems(details, KNOWN_PROFILE_PATHS);

    expect(result.byPath.get("name")).toEqual(["length"]);
    expect(result.byPath.get("level")).toEqual(["range"]);
    expect(result.byPath.get("hearthstone.npcId")).toEqual(["hearthstone_npc_required"]);
    expect(result.byPath.get("lockedTaxiNodeIds.3")).toEqual(["unknown_taxi_node"]);
    expect(result.formLevel).toEqual(["required", "type"]);
  });

  it("maps lockedTaxiNodeIds.<i> to the node at index i of the sent sorted list", () => {
    const result = fieldProblems(
      [
        { path: "lockedTaxiNodeIds", problem: "length" },
        { path: "lockedTaxiNodeIds.3", problem: "unknown_taxi_node" },
        { path: "lockedTaxiNodeIds.9", problem: "unknown_taxi_node" },
      ],
      KNOWN_PROFILE_PATHS,
    );

    const mapped = lockedTaxiNodeProblems(result.byPath, [10, 20, 30, 40]);

    expect(mapped.byNodeId.get(40)).toEqual(["unknown_taxi_node"]);
    expect(mapped.sectionLevel).toEqual(["length", "unknown_taxi_node"]);
  });
});

describe("groupTaxiNodes and filterInnkeepers", () => {
  const nodes: readonly CatalogTaxiNodeDto[] = [
    { id: 1, name: "Zeta Post", mapId: 9002, x: 0, y: 0, z: 0, factionMask: 1, onGrid: true },
    { id: 2, name: "Alpha Outpost", mapId: 9002, x: 0, y: 0, z: 0, factionMask: 1, onGrid: false },
    { id: 3, name: "Beta Camp", mapId: 9001, x: 0, y: 0, z: 0, factionMask: 1, onGrid: true },
  ];

  const innkeepers: readonly CatalogInnkeeperDto[] = [
    { npcId: 202, name: "Innkeeper Zeta", faction: "alliance", mapId: 9002, x: 0, y: 0, areaName: "Storm Peaks" },
    { npcId: 201, name: "Innkeeper Alpha", faction: "neutral", mapId: 9001, x: 0, y: 0, areaName: "Tirisfal Glades" },
    { npcId: 203, name: "Innkeeper Gamma", faction: "neutral", mapId: 9002, x: 0, y: 0 },
  ];

  it("groups taxi nodes by mapId ascending, sorts by name, filters case-insensitively, and keeps onGrid: false", () => {
    const mapName = (mapId: number): string => `Map ${String(mapId)}`;

    const allGroups = groupTaxiNodes(nodes, "", mapName);
    expect(allGroups.map((group) => group.mapId)).toEqual([9001, 9002]);
    expect(allGroups[0]?.mapName).toBe("Map 9001");
    expect(allGroups[1]?.nodes.map((node) => node.name)).toEqual(["Alpha Outpost", "Zeta Post"]);
    expect(allGroups[1]?.nodes[0]?.onGrid).toBe(false);

    const filtered = groupTaxiNodes(nodes, "ALPHA", mapName);
    expect(filtered).toHaveLength(1);
    expect(filtered[0]?.nodes.map((node) => node.id)).toEqual([2]);

    expect(groupTaxiNodes([], "", mapName)).toEqual([]);
  });

  it("filters innkeepers case-insensitively by name, areaName, and map name and formats labels", () => {
    const mapName = (mapId: number): string => (mapId === 9001 ? "Eastern Kingdoms" : "Kalimdor");
    expect(filterInnkeepers(innkeepers, "").map((inn) => inn.npcId)).toEqual([201, 203, 202]);
    expect(filterInnkeepers(innkeepers, "zeta").map((inn) => inn.npcId)).toEqual([202]);
    expect(filterInnkeepers(innkeepers, "tirisfal").map((inn) => inn.npcId)).toEqual([201]);
    expect(filterInnkeepers(innkeepers, "kalimdor", mapName).map((inn) => inn.npcId)).toEqual([203, 202]);
    expect(filterInnkeepers([], "alpha")).toEqual([]);
    const alpha = innkeepers[1];
    const gamma = innkeepers[2];
    if (alpha === undefined || gamma === undefined) {
      throw new Error("expected synthetic innkeepers");
    }
    expect(formatInnkeeperLabel(alpha, mapName)).toBe("Innkeeper Alpha - Tirisfal Glades (Eastern Kingdoms)");
    expect(formatInnkeeperLabel(gamma, mapName)).toBe("Innkeeper Gamma (Kalimdor)");
  });
});

describe("withMovementMode", () => {
  it("resets an invalid speedBonusPct to 0 when leaving walk mode and preserves valid bonuses", () => {
    const base = { ...emptyForm(), name: "Example Hero", movementMode: "walk" as const };

    const clearedNaN = withMovementMode({ ...base, speedBonusPct: Number.NaN }, "mount60");
    expect(clearedNaN.movementMode).toBe("mount60");
    expect(clearedNaN.speedBonusPct).toBe(0);
    expect(clientProblems(clearedNaN)).toEqual([]);

    const clearedOutOfRange = withMovementMode({ ...base, speedBonusPct: 150 }, "mount100");
    expect(clearedOutOfRange.speedBonusPct).toBe(0);
    expect(clientProblems(clearedOutOfRange)).toEqual([]);

    const preserved = withMovementMode({ ...base, speedBonusPct: 15 }, "mount60");
    expect(preserved.speedBonusPct).toBe(15);

    const stillWalk = withMovementMode({ ...base, speedBonusPct: 150 }, "walk");
    expect(stillWalk.speedBonusPct).toBe(150);
  });
});
