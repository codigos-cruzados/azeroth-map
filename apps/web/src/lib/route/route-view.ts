/**
 * Pure view-model builders for the route planner panel: comparison cards, grouped step rows, stop rows, and floor
 * picker options. Components render these structures directly without duplicating response-interpretation rules.
 */
import type {
  LegDto,
  RouteResponseDto,
  RouteStopDto,
  RouteSummaryDto,
  RouteVariantDto,
  UnavailableCode,
  VariantKind,
} from "@wowmap/api-client";
import type { Locale } from "../i18n/i18n.svelte";
import { formatCopper, formatDuration, formatYards } from "./format";
import type { RouteMessageKey } from "./route-i18n.svelte";
import {
  modeMessageKey,
  stopLetter,
  unavailableMessage,
  warningMessage,
  type MessageContext,
  type RouteMessage,
} from "./route-messages";
import type { RouteStop } from "./route-store.svelte";

/** Display order of the four route variant comparison cards. */
export const VARIANT_ORDER: readonly VariantKind[] = Object.freeze(["fastest", "safer", "cheapest", "groundOnly"]);

/** Map from variant kind to its title translation key in the route catalogue. */
const VARIANT_TITLE_KEYS: Readonly<Record<VariantKind, RouteMessageKey>> = {
  fastest: "route.variant.fastest",
  safer: "route.variant.safer",
  cheapest: "route.variant.cheapest",
  groundOnly: "route.variant.groundOnly",
};

/** View model for one available (selectable) variant card. */
export interface AvailableVariantCard {
  /** Discriminant for an available variant card. */
  readonly status: "available";
  /** Variant kind represented by this card. */
  readonly kind: VariantKind;
  /** Translation key of the card title. */
  readonly titleKey: RouteMessageKey;
  /** Translated card title. */
  readonly title: string;
  /** Earlier variant kind when this variant is identical, or `null`. */
  readonly sameAs: VariantKind | null;
  /** `"Same route as {kind}"` message when `sameAs` is set, or `null`. */
  readonly sameAsMessage: RouteMessage | null;
  /** Raw variant summary totals from the response. */
  readonly summary: RouteSummaryDto;
  /** Formatted total duration. */
  readonly durationText: string;
  /** Formatted total fare. */
  readonly fareText: string;
  /** Formatted total distance. */
  readonly distanceText: string;
  /** Danger avoidance note on the `safer` card, or `null`. */
  readonly saferNote: RouteMessage | null;
  /** Danger exposure line shown on `fastest` and `safer` when danger is above zero, or `null`. */
  readonly dangerMessage: RouteMessage | null;
  /** Whether the variant summary is estimated. */
  readonly isEstimated: boolean;
  /** Distinct warning codes carried by the variant's legs. */
  readonly warningCodes: readonly string[];
}

/** View model for one unavailable (greyed, non-selectable) variant card. */
export interface UnavailableVariantCard {
  /** Discriminant for an unavailable variant card. */
  readonly status: "unavailable";
  /** Variant kind represented by this card. */
  readonly kind: VariantKind;
  /** Translation key of the card title. */
  readonly titleKey: RouteMessageKey;
  /** Translated card title. */
  readonly title: string;
  /** Absence code from the response. */
  readonly code: UnavailableCode;
  /** Translated reason shown inside the greyed card. */
  readonly reason: RouteMessage;
}

/** One entry in the variant comparison card list. */
export type VariantCardView = AvailableVariantCard | UnavailableVariantCard;

/** One choice in a stop's floor menu when `levelGuessed` is true and alternatives exist. */
export interface FloorOption {
  /** Whether this option represents the snapped floor, an alternative floor, or automatic top floor. */
  readonly kind: "current" | "alternative" | "auto";
  /** Target Z coordinate in yards, or `null` for automatic top floor. */
  readonly z: number | null;
  /** Signed height difference in yards relative to the snapped point (`null` for `current` and `auto`). */
  readonly dz: number | null;
  /** Message descriptor rendered as the option label. */
  readonly message: RouteMessage;
}

/** View model for one stop row in the stop list. */
export interface StopRowView {
  /** Local stop id. */
  readonly id: string;
  /** Zero-based stop index. */
  readonly index: number;
  /** Display letter (`A`..`H`). */
  readonly letter: string;
  /** Pin or search label, or `null` for a map click. */
  readonly label: string | null;
  /** Whether the latest error highlighted this stop. */
  readonly hasError: boolean;
  /** Snapped coordinates from the latest response (for tooltip), or `null`. */
  readonly snapped: { readonly mapId: number; readonly x: number; readonly y: number; readonly z: number } | null;
  /** `"Moved {yd} yd"` badge when the stop has a stub, or `null`. */
  readonly movedBadge: RouteMessage | null;
  /** Whether the router guessed the stop's vertical level. */
  readonly levelGuessed: boolean;
  /** Floor menu options when `levelGuessed` is true and alternatives are present; empty otherwise. */
  readonly floorChoices: readonly FloorOption[];
  /** Currently selected floor Z on the stop (`null` for automatic). */
  readonly selectedZ: number | null;
  /** Whether the stop can be moved up in the list. */
  readonly canMoveUp: boolean;
  /** Whether the stop can be moved down in the list. */
  readonly canMoveDown: boolean;
}

/** View model for one step row in the step list. */
export interface StepView {
  /** Zero-based leg index in the resolved variant (used for hover, selection, and `data-route-step`). */
  readonly legIndex: number;
  /** Zero-based segment index (`0` = stop A to stop B). */
  readonly segment: number;
  /** Travel mode string from the leg. */
  readonly mode: string;
  /** Translation key of the travel mode label. */
  readonly modeKey: RouteMessageKey;
  /** Step instruction text message descriptor. */
  readonly stepText: RouteMessage;
  /** Formatted leg duration. */
  readonly durationText: string;
  /** Formatted leg distance, or `null` when `geometry === "points"`. */
  readonly distanceText: string | null;
  /** Formatted leg fare, or `null` when `fareCopper <= 0`. */
  readonly fareText: string | null;
  /** Whether the leg duration or path is estimated. */
  readonly isEstimated: boolean;
  /** `"Moved {yd} yd"` badge on the first step of a segment whose start stop has a stub, or `null`. */
  readonly movedBadge: RouteMessage | null;
  /** Flight node names when the leg is a flight; empty otherwise. */
  readonly flightNodes: readonly string[];
  /** Whether this hearthstone leg has a guessed inn floor. */
  readonly hearthstoneGuessed: boolean;
  /** Count of alternative floors on the hearthstone bind when `hearthstoneGuessed` is true, else `0`. */
  readonly hearthstoneAlternativesCount: number;
  /** Translated warning descriptors for this leg (including `route.warning.notOnMap` when skipped by the overlay). */
  readonly warnings: readonly RouteMessage[];
}

/** Group of consecutive steps belonging to one stop-to-stop segment. */
export interface StepSegmentGroup {
  /** Zero-based segment index. */
  readonly segment: number;
  /** Start stop letter. */
  readonly fromLetter: string;
  /** End stop letter. */
  readonly toLetter: string;
  /** Segment header message (`"A to B"`). */
  readonly header: RouteMessage;
  /** Ordered steps within this segment. */
  readonly steps: readonly StepView[];
}

/** Optional extra inputs for {@link buildSteps}. */
export interface BuildStepsOptions {
  /** Active UI locale used for localised transport names and number formatting. Defaults to `"en"`. */
  readonly locale?: Locale;
  /** Optional display labels per stop index (from the store's stops) used as fallback targets. */
  readonly stopLabels?: readonly (string | null)[];
  /** Optional resolver turning a hearthstone innkeeper `npcId` into its display name. */
  readonly innkeeperName?: (npcId: number) => string | null;
  /** Zero-based leg indexes skipped by the map overlay because their map is not shown. */
  readonly skippedLegs?: readonly number[];
}

/**
 * Format a stub offset distance in yards for `route.badge.moved`, rounding to one decimal place without trailing `.0`.
 *
 * @param yd - Moved distance in yards.
 * @returns Rounded number for placeholder interpolation.
 */
function formatMovedYd(yd: number): number {
  return Number(yd.toFixed(1));
}

/**
 * Resolve a requested variant kind in `response.variants`, following `sameAs` links while guarding against cycles.
 *
 * @param variants - Variants returned by `POST /api/route`.
 * @param kind - Desired variant kind.
 * @returns Concrete variant holding `legs`, or `null` when absent or cyclic.
 */
function resolveVariant(variants: readonly RouteVariantDto[], kind: VariantKind): RouteVariantDto | null {
  const visited = new Set<VariantKind>();
  let currentKind: VariantKind = kind;
  for (;;) {
    if (visited.has(currentKind)) {
      return null;
    }
    visited.add(currentKind);
    const found = variants.find((variant) => variant.kind === currentKind);
    if (found === undefined) {
      return null;
    }
    if (found.sameAs === null) {
      return found;
    }
    currentKind = found.sameAs;
  }
}

/**
 * Return the display name of a leg's transport entry point, if any, used as the target of a preceding walk/swim/steep leg.
 *
 * @param leg - Next leg in the same segment.
 * @param locale - Active UI locale.
 * @returns Transport name, or `null` when the leg has no named transport.
 */
function nextTransportName(leg: LegDto | undefined, locale: Locale): string | null {
  if (leg === undefined || leg.transport === null) {
    return null;
  }
  switch (leg.transport.kind) {
    case "flight":
      return leg.transport.nodes[0]?.name ?? null;
    case "route":
      return leg.transport.from.names[locale] || leg.transport.names[locale] || null;
    case "elevator":
      return leg.transport.names[locale] || null;
    case "hearthstone":
      return null;
  }
}

/**
 * Build the variant comparison cards for a 200 route response in canonical order (`fastest`, `safer`, `cheapest`,
 * `groundOnly`).
 *
 * Hides `safer` when unavailable with `no_danger_on_fastest`, omits `not_requested`, and preserves each `sameAs`
 * variant's own summary alongside the earlier variant's title.
 *
 * @param response - 200 response body from `POST /api/route`.
 * @param ctx - Translation and map-name context.
 * @param locale - Active locale for duration, fare, and distance formatting. Defaults to `"en"`.
 * @returns Ordered list of variant cards to display.
 */
export function buildVariantCards(
  response: RouteResponseDto,
  ctx: MessageContext,
  locale: Locale = "en",
): VariantCardView[] {
  const cards: VariantCardView[] = [];
  for (const kind of VARIANT_ORDER) {
    const titleKey = VARIANT_TITLE_KEYS[kind];
    const title = ctx.tr(titleKey);
    const variant = response.variants.find((candidate) => candidate.kind === kind);
    if (variant !== undefined) {
      const sameAsMessage: RouteMessage | null =
        variant.sameAs !== null
          ? { key: "route.variant.sameAs", params: { kind: ctx.tr(VARIANT_TITLE_KEYS[variant.sameAs]) } }
          : null;
      const saferNote: RouteMessage | null =
        kind === "safer" && variant.fullyAvoidsDanger !== null
          ? {
              key: variant.fullyAvoidsDanger ? "route.variant.saferFull" : "route.variant.saferPartial",
              params: {},
            }
          : null;
      const hasDanger = variant.summary.dangerSec > 0 || variant.summary.dangerStops > 0;
      const dangerKey: RouteMessageKey =
        variant.summary.dangerStops === 1 ? "route.variant.danger.one" : "route.variant.danger";
      const dangerMessage: RouteMessage | null =
        (kind === "fastest" || kind === "safer") && hasDanger
          ? {
              key: dangerKey,
              params: {
                seconds: Math.round(variant.summary.dangerSec),
                stops: variant.summary.dangerStops,
              },
            }
          : null;
      cards.push({
        status: "available",
        kind,
        titleKey,
        title,
        sameAs: variant.sameAs,
        sameAsMessage,
        summary: variant.summary,
        durationText: formatDuration(variant.summary.durationSec, locale),
        fareText: formatCopper(variant.summary.fareCopper),
        distanceText: formatYards(variant.summary.distanceYd, locale),
        saferNote,
        dangerMessage,
        isEstimated: variant.summary.isEstimated,
        warningCodes: variant.summary.warningCodes,
      });
      continue;
    }

    const unavailable = response.unavailable.find((candidate) => candidate.kind === kind);
    if (unavailable === undefined) {
      continue;
    }
    if (unavailable.code === "not_requested") {
      continue;
    }
    if (kind === "safer" && unavailable.code === "no_danger_on_fastest") {
      continue;
    }
    const reason = unavailableMessage(unavailable.code);
    if (reason === null) {
      continue;
    }
    cards.push({
      status: "unavailable",
      kind,
      titleKey,
      title,
      code: unavailable.code,
      reason,
    });
  }
  return cards;
}

/**
 * Build the floor picker choices for a stop whose level was guessed by the router.
 *
 * Lists the snapped floor first (`"Current"`), then each alternative by its signed height difference rounded to 1 yd,
 * followed by `"Top floor (automatic)"` (`z: null`). Returns an empty array when `levelGuessed` is `false` or
 * `alternatives` is empty.
 *
 * @param stop - Snapped stop from `RouteResponseDto.stops`.
 * @returns Ordered floor choices, or an empty array when no floor menu should be shown.
 */
export function floorOptions(stop: RouteStopDto): FloorOption[] {
  if (!stop.levelGuessed || stop.alternatives.length === 0) {
    return [];
  }
  const choices: FloorOption[] = [
    {
      kind: "current",
      z: stop.snapped.z,
      dz: null,
      message: { key: "route.stops.floorCurrent", params: {} },
    },
  ];
  for (const alternative of stop.alternatives) {
    const rawRounded = Math.round(alternative.z - stop.snapped.z);
    const dz = Object.is(rawRounded, -0) ? 0 : rawRounded;
    const signedDz = dz > 0 ? `+${String(dz)}` : String(dz);
    choices.push({
      kind: "alternative",
      z: alternative.z,
      dz,
      message: { key: "route.stops.floorOther", params: { dz: signedDz } },
    });
  }
  choices.push({
    kind: "auto",
    z: null,
    dz: null,
    message: { key: "route.stops.floorTop", params: {} },
  });
  return choices;
}

/**
 * Build the view model for each stop row by combining the store's stops with the latest response snap metadata and
 * error highlights.
 *
 * @param stops - Current stops from `RouteStore.stops`.
 * @param response - Latest 200 route response, or `null`.
 * @param errorStops - Zero-based stop indexes highlighted by the latest error.
 * @returns Ordered stop row view models.
 */
export function buildStopRows(
  stops: readonly RouteStop[],
  response: RouteResponseDto | null,
  errorStops: readonly number[],
): StopRowView[] {
  const errorSet = new Set<number>(errorStops);
  const rows: StopRowView[] = [];
  for (let index = 0; index < stops.length; index += 1) {
    const stop = stops[index];
    if (stop === undefined) {
      continue;
    }
    const responseStop = response?.stops[index];
    const stub = responseStop?.stub ?? null;
    const movedBadge: RouteMessage | null =
      stub !== null ? { key: "route.badge.moved", params: { yd: formatMovedYd(stub.movedYd) } } : null;
    const levelGuessed = responseStop?.levelGuessed ?? false;
    rows.push({
      id: stop.id,
      index,
      letter: stopLetter(index),
      label: stop.label,
      hasError: errorSet.has(index),
      snapped: responseStop?.snapped ?? null,
      movedBadge,
      levelGuessed,
      floorChoices: responseStop !== undefined ? floorOptions(responseStop) : [],
      selectedZ: stop.point.z,
      canMoveUp: index > 0,
      canMoveDown: index < stops.length - 1,
    });
  }
  return rows;
}

/**
 * Build the grouped step list for a selected route variant, following `sameAs` links to obtain the concrete legs.
 *
 * @param response - Latest 200 route response.
 * @param kind - Selected variant kind.
 * @param ctx - Translation and map-name context.
 * @param options - Optional locale, stop labels, innkeeper name lookup, and skipped leg indexes.
 * @returns Steps grouped by stop-to-stop segment, or an empty array when the variant cannot be resolved.
 */
export function buildSteps(
  response: RouteResponseDto,
  kind: VariantKind,
  ctx: MessageContext,
  options: BuildStepsOptions = {},
): StepSegmentGroup[] {
  const resolved = resolveVariant(response.variants, kind);
  if (resolved === null) {
    return [];
  }
  const locale: Locale = options.locale ?? "en";
  const stopLabels = options.stopLabels ?? [];
  const innkeeperName = options.innkeeperName ?? (() => null);
  const skippedSet = new Set<number>(options.skippedLegs ?? []);

  const groups: StepSegmentGroup[] = [];
  const groupBySegment = new Map<number, StepView[]>();

  for (let legIndex = 0; legIndex < resolved.legs.length; legIndex += 1) {
    const leg = resolved.legs[legIndex];
    if (leg === undefined) {
      continue;
    }
    let bucket = groupBySegment.get(leg.segment);
    const isFirstInSegment = bucket === undefined;
    if (bucket === undefined) {
      bucket = [];
      groupBySegment.set(leg.segment, bucket);
      const fromLetter = stopLetter(leg.segment);
      const toLetter = stopLetter(leg.segment + 1);
      groups.push({
        segment: leg.segment,
        fromLetter,
        toLetter,
        header: { key: "route.step.segment", params: { from: fromLetter, to: toLetter } },
        steps: bucket,
      });
    }

    const endStopLabel =
      stopLabels[leg.segment + 1] ?? ctx.tr("route.stops.letter", { letter: stopLetter(leg.segment + 1) });
    const nextLeg = resolved.legs[legIndex + 1];
    const sameSegmentNext = nextLeg !== undefined && nextLeg.segment === leg.segment ? nextLeg : undefined;

    let stepText: RouteMessage;
    let flightNodes: string[] = [];
    if (leg.mode === "flight" && leg.transport?.kind === "flight" && leg.transport.nodes.length > 0) {
      const firstNode = leg.transport.nodes[0];
      const lastNode = leg.transport.nodes[leg.transport.nodes.length - 1];
      flightNodes = leg.transport.nodes.map((node) => node.name);
      stepText = {
        key: "route.step.flight",
        params: {
          from: firstNode?.name ?? endStopLabel,
          to: lastNode?.name ?? endStopLabel,
        },
      };
    } else if (
      (leg.mode === "boat" ||
        leg.mode === "zeppelin" ||
        leg.mode === "tram" ||
        leg.mode === "portal" ||
        leg.mode === "crossing") &&
      leg.transport?.kind === "route"
    ) {
      stepText = {
        key: "route.step.ride",
        params: {
          route: leg.transport.names[locale],
          from: leg.transport.from.names[locale],
          to: leg.transport.to.names[locale],
        },
      };
    } else if (leg.mode === "hearthstone") {
      const inn = leg.transport?.kind === "hearthstone" ? innkeeperName(leg.transport.npcId) : null;
      stepText =
        inn !== null && inn.length > 0
          ? { key: "route.step.hearth", params: { inn } }
          : { key: "route.step.hearthUnnamed", params: {} };
    } else if (leg.mode === "elevator" && leg.transport?.kind === "elevator" && leg.transport.names[locale]) {
      stepText = {
        key: "route.step.elevator",
        params: { target: leg.transport.names[locale] },
      };
    } else {
      const target = nextTransportName(sameSegmentNext, locale) ?? endStopLabel;
      stepText = {
        key: "route.step.towards",
        params: { target },
      };
    }

    const startStop = response.stops[leg.segment];
    const movedBadge: RouteMessage | null =
      isFirstInSegment && startStop?.stub !== null && startStop?.stub !== undefined
        ? { key: "route.badge.moved", params: { yd: formatMovedYd(startStop.stub.movedYd) } }
        : null;

    const warnings: RouteMessage[] = leg.warnings.map((warning) => warningMessage(warning, ctx));
    if (skippedSet.has(legIndex)) {
      warnings.push({ key: "route.warning.notOnMap", params: {} });
    }

    const isHearthstoneGuessed = leg.mode === "hearthstone" && response.hearthstone?.levelGuessed === true;
    const hearthstoneAlternativesCount = isHearthstoneGuessed ? (response.hearthstone?.alternatives.length ?? 0) : 0;

    bucket.push({
      legIndex,
      segment: leg.segment,
      mode: leg.mode,
      modeKey: modeMessageKey(leg.mode),
      stepText,
      durationText: formatDuration(leg.durationSec, locale),
      distanceText: leg.geometry === "points" ? null : formatYards(leg.distanceYd, locale),
      fareText: leg.fareCopper > 0 ? formatCopper(leg.fareCopper) : null,
      isEstimated: leg.isEstimated,
      movedBadge,
      flightNodes,
      hearthstoneGuessed: isHearthstoneGuessed,
      hearthstoneAlternativesCount,
      warnings,
    });
  }

  return groups;
}
