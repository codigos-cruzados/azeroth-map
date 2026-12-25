import { randomBytes } from "node:crypto";
import { context, propagation } from "@opentelemetry/api";
import type { RouterProfile } from "../services/router-profile.js";
import type { ValidRouteRequest } from "../services/route-validation.js";

/** Fetch timeout of one route call (part 00 Table 7.3 row E15), leaving headroom over `PLAN_DEADLINE_MS`. */
export const ROUTER_TIMEOUT_MS = 10_000;
/** Timeout of the health probe (part 00 Table 7.4). */
export const ROUTER_HEALTH_TIMEOUT_MS = 500;

/** The router's answer to one route call: any HTTP status with its parsed JSON body. */
export interface RouterReply {
  status: number;
  body: unknown;
}

/** Raised when the router cannot be reached or answers with something that is not JSON (E14). */
export class RouterUnavailableError extends Error {
  /** `unreachable` for a refused connection or DNS failure, `bad_reply` for a body that is not JSON. */
  readonly reason: "unreachable" | "bad_reply";

  /**
   * Create the error.
   *
   * @param reason - Why the router counts as unavailable.
   * @param cause - Underlying failure, when there is one.
   */
  constructor(reason: "unreachable" | "bad_reply", cause?: unknown) {
    super(`The router is not reachable (${reason}).`, { cause });
    this.name = "RouterUnavailableError";
    this.reason = reason;
  }
}

/** Raised when the router does not answer within `ROUTER_TIMEOUT_MS` (E15). */
export class RouterTimeoutError extends Error {
  /**
   * Create the error.
   *
   * @param cause - The timeout error of the fetch, when there is one.
   */
  constructor(cause?: unknown) {
    super("The router did not answer in time.", { cause });
    this.name = "RouterTimeoutError";
  }
}

/** What `GET /health` of the router says, reduced to what `/api/health` reports. */
export interface RouterHealthProbe {
  router: "ok" | "degraded" | "down";
  routeDataGeneration: string | null;
}

/** Body of the internal request I1 (`POST /v1/route`). */
export interface RouterRouteRequest {
  version: 1;
  requestId: string;
  stops: ValidRouteRequest["stops"];
  options: ValidRouteRequest["options"];
  profile: RouterProfile;
}

/** Client of the router daemon (`routerd`). */
export interface RouterClient {
  /**
   * `POST <baseUrl>/v1/route` with `traceparent` and a `ROUTER_TIMEOUT_MS` timeout.
   *
   * @param body - The I1 request.
   * @returns The router's status and parsed JSON body, for any status.
   * @throws RouterUnavailableError when the connection fails or the body is not JSON.
   * @throws RouterTimeoutError when the router does not answer in time.
   */
  route(body: RouterRouteRequest): Promise<RouterReply>;

  /**
   * `GET <baseUrl>/health` with a `ROUTER_HEALTH_TIMEOUT_MS` timeout.
   *
   * @returns The probe result. Never throws: an unreachable router is `down`.
   */
  health(): Promise<RouterHealthProbe>;
}

/**
 * Tell whether a thrown value is the error `AbortSignal.timeout` raises.
 *
 * @param error - Value caught from `fetch` or from reading the body.
 * @returns True for an error named `TimeoutError`.
 */
function isTimeoutError(error: unknown): boolean {
  return typeof error === "object" && error !== null && "name" in error && error.name === "TimeoutError";
}

/**
 * Build the `traceparent` header value: the active context's when a span is active, else a fresh sampled one.
 *
 * @returns A W3C `traceparent` value.
 */
function currentTraceparent(): string {
  const carrier: Record<string, string> = {};
  propagation.inject(context.active(), carrier);
  const injected = carrier["traceparent"];
  if (injected !== undefined && injected !== "") {
    return injected;
  }
  return `00-${randomBytes(16).toString("hex")}-${randomBytes(8).toString("hex")}-01`;
}

/**
 * Create the router client.
 *
 * @param config - Router client settings.
 * @param config.baseUrl - Router origin; a trailing slash is ignored.
 * @param config.fetch - Fetch implementation; defaults to `globalThis.fetch`. Tests pass a fake.
 * @param config.routeTimeoutMs - Timeout in milliseconds for `POST /v1/route`; defaults to {@link ROUTER_TIMEOUT_MS}.
 * @returns The client. It holds no state.
 */
export function createRouterClient(config: {
  baseUrl: string;
  fetch?: typeof fetch;
  routeTimeoutMs?: number;
}): RouterClient {
  const baseUrl = config.baseUrl.replace(/\/+$/, "");
  const doFetch: typeof fetch = config.fetch ?? ((input, init) => globalThis.fetch(input, init));
  const routeTimeoutMs = config.routeTimeoutMs ?? ROUTER_TIMEOUT_MS;

  return {
    async route(body) {
      let status: number;
      let text: string;
      try {
        const response = await doFetch(`${baseUrl}/v1/route`, {
          method: "POST",
          headers: {
            "content-type": "application/json",
            accept: "application/json",
            traceparent: currentTraceparent(),
          },
          body: JSON.stringify(body),
          signal: AbortSignal.timeout(routeTimeoutMs),
        });
        status = response.status;
        text = await response.text();
      } catch (error) {
        if (isTimeoutError(error)) {
          throw new RouterTimeoutError(error);
        }
        throw new RouterUnavailableError("unreachable", error);
      }
      try {
        const parsed: unknown = JSON.parse(text);
        return { status, body: parsed };
      } catch (error) {
        throw new RouterUnavailableError("bad_reply", error);
      }
    },

    async health() {
      const down: RouterHealthProbe = { router: "down", routeDataGeneration: null };
      try {
        const response = await doFetch(`${baseUrl}/health`, {
          method: "GET",
          headers: { accept: "application/json", traceparent: currentTraceparent() },
          signal: AbortSignal.timeout(ROUTER_HEALTH_TIMEOUT_MS),
        });
        if (response.status !== 200 && response.status !== 503) {
          await response.body?.cancel();
          return down;
        }
        const parsed: unknown = JSON.parse(await response.text());
        const record = typeof parsed === "object" && parsed !== null ? (parsed as Record<string, unknown>) : {};
        const routeData = record["routeData"];
        const generation =
          typeof routeData === "object" && routeData !== null
            ? (routeData as Record<string, unknown>)["generation"]
            : undefined;
        const isOk = response.status === 200 && record["status"] === "ok";
        return {
          router: isOk ? "ok" : "degraded",
          routeDataGeneration: typeof generation === "string" ? generation : null,
        };
      } catch {
        return down;
      }
    },
  };
}
