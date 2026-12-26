/**
 * `@wowmap/engine` public API. This is the only entry point the application may import (map-renderer, Public API;
 * boundary rule B1). Everything else in the package is internal.
 *
 * Typical use: call {@link requestGpuDevice} early in the boot sequence, then {@link createEngine} once the canvas is in
 * the page. Add layers with `engine.addLayer`, and drive the camera through `engine.camera`.
 */
export { parseWwlk, type WwlkExpected, type WwlkRasterClass, type WwlkTile } from "./formats/wwlk.js";
export { parseWalkIndex, type WalkIndex, type WalkIndexCell } from "./tiles/walk-index.js";
export {
  WALK_CLASSES,
  WALK_LEGEND,
  overlayClassOf,
  type WalkLegendKey,
  type WalkOverlayClass,
} from "./tiles/walk-classes.js";
export { createEngine } from "./core/compose.js";
export { requestGpuDevice, type DeviceRequestOptions } from "./device/request-device.js";

export type { Engine, EngineOptions, TelemetryOptions } from "./core/engine.js";
export type {
  BudgetExceededEvent,
  CameraChangedEvent,
  DeviceLostEvent,
  DeviceRestoredEvent,
  EngineEvent,
  ErrorEvent,
  ReadyEvent,
} from "./core/events.js";
export { EngineError, isEngineError, type EngineErrorCode, type ErrorDetails } from "./core/errors.js";

export type { Camera, CameraIntent, CameraPose, CameraState, EasingName } from "./core/camera.js";
export type { EngineClock } from "./core/clock.js";
export type { FrameBudgets, FrameBudgetView } from "./core/budgets.js";
export { DEFAULT_FRAME_BUDGETS } from "./core/budgets.js";

export type {
  LayerActivity,
  LayerContext,
  LayerLifecycle,
  LayerPassContext,
  PassPhase,
  FrameInfo,
  Layer,
  RenderContext,
} from "./core/layer.js";
export { IDLE_LAYER_ACTIVITY } from "./core/layer.js";
export type { AnimationRegistry } from "./clock/animation-registry.js";

export type {
  AdapterIdentity,
  CompressedFamily,
  GpuCapabilities,
  GpuDeviceHandle,
  GpuLimitsUsed,
} from "./core/device.js";
export type { EngineStats, FrameTimeSummary } from "./core/stats.js";
export type { PickEntry, PickRegistry, PickResult } from "./core/picking.js";
export type { OpaqueDepthSource } from "./core/opaque-depth.js";
export type { TerrainSurfaceSource } from "./core/terrain-surface.js";
export { screenToWorld, type WorldPoint2D } from "./camera/projection.js";
export {
  FrameError,
  HALF_MAP_YD,
  MapFrameTable,
  TILE_YD,
  adtOffsetToEnginePlane,
  clientToEnginePlane,
  clientZToEngineZ,
  enginePlaneToClient,
  type ClientPoint,
  type EnginePlanePoint,
  type MapFrame,
} from "./tiles/client-frame.js";
export type { ResourceClass } from "./core/resources.js";
export type { LogFields, LogLevel, LogRecord, LogSink } from "./core/logger.js";

export {
  ROUTE_MODES,
  RouteInputError,
  createBuildingsLayer,
  createGridLayer,
  createIconsLayer,
  createImageryLayer,
  createLabelsLayer,
  createLoadingChunksLayer,
  createRouteLayer,
  createTerrainLayer,
  createWalkabilityLayer,
  createWaterLayer,
  type BuildingsLayer,
  type BuildingsLayerOptions,
  type ChunkEntry,
  type ChunkSource,
  type ChunkState,
  type CoastLoader,
  type GridLayer,
  type GridLayerOptions,
  type IconPin,
  type IconsLayer,
  type IconsLayerOptions,
  type ImageryAtlas,
  type ImageryChunk,
  type ImageryChunks,
  type ImageryLayer,
  type ImageryLayerOptions,
  type ImagerySample,
  type LabelsLayer,
  type LabelsLayerOptions,
  type LoadingChunksLayer,
  type LoadingChunksLayerOptions,
  type MapLabel,
  type RouteGeometry,
  type RouteLayer,
  type RouteLayerOptions,
  type RouteMode,
  type RouteOverlayInput,
  type RouteOverlayLeg,
  type RouteOverlayPiece,
  type RouteOverlayStop,
  type RouteProbeSample,
  type RouteSetResult,
  type RouteStyle,
  type TerrainChunk,
  type TerrainChunks,
  type TerrainImagerySource,
  type TerrainLayer,
  type TerrainLayerOptions,
  type WalkabilityLayer,
  type WalkabilityLayerOptions,
  type WalkabilityLegendEntry,
  type WaterLayer,
  type WaterLayerOptions,
} from "./layers/index.js";
