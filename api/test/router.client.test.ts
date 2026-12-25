import { describe, expect, it } from "vitest";
import {
  createRouterClient,
  ROUTER_TIMEOUT_MS,
  RouterTimeoutError,
  RouterUnavailableError,
  type RouterRouteRequest,
} from "../src/clients/router.client.js";

const TRACEPARENT = /^00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]$/;

const REQUEST: RouterRouteRequest = {
  version: 1,
  requestId: "req-1",
  stops: [
    { mapId: 9001, x: 1, y: 2, z: null },
    { mapId: 9001, x: 3, y: 4, z: null },
  ],
  options: { variants: ["fastest"], avoidSteep: false, useHearthstone: true, densifyYd: 4 },
  profile: {
    faction: "horde",
    level: 10,
    movementMode: "walk",
    speedBonusPct: 0,
    lockedTaxiNodeIds: [],
    hearthstone: { enabled: false, npcId: null, bind: null },
    enemyHubWarnings: true,
  },
};

/** One call the fake fetch saw. */
interface Seen {
  url: string;
  init: RequestInit;
}

/**
 * Build a fake fetch that records its calls and answers with `respond`.
 *
 * @param respond - Produces the response or throws.
 * @returns The fake and the list of calls it saw.
 */
function fakeFetch(respond: (seen: Seen) => Response | Promise<Response>): { fetch: typeof fetch; seen: Seen[] } {
  const seen: Seen[] = [];
  const fake = ((input: string | URL, init?: RequestInit) => {
    const call = { url: String(input), init: init ?? {} };
    seen.push(call);
    return Promise.resolve(respond(call));
  }) as typeof fetch;
  return { fetch: fake, seen };
}

/**
 * Read the string body of a recorded call.
 *
 * @param call - The recorded call.
 * @returns The body, or an empty string when it is not a string.
 */
function bodyText(call: Seen | undefined): string {
  const body = call?.init.body;
  return typeof body === "string" ? body : "";
}

/**
 * Build a JSON response.
 *
 * @param status - HTTP status.
 * @param body - Value to serialize.
 * @returns The response.
 */
function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

describe("router client route()", () => {
  it("posts the I1 body to /v1/route with a traceparent and returns status and body", async () => {
    const { fetch: fake, seen } = fakeFetch(() => json(200, { ok: true }));
    const client = createRouterClient({ baseUrl: "http://router.example.test:3103/", fetch: fake });
    const reply = await client.route(REQUEST);
    expect(reply).toEqual({ status: 200, body: { ok: true } });
    expect(seen).toHaveLength(1);
    expect(seen[0]?.url).toBe("http://router.example.test:3103/v1/route");
    expect(seen[0]?.init.method).toBe("POST");
    expect(JSON.parse(bodyText(seen[0]))).toEqual(REQUEST);
    const headers = new Headers(seen[0]?.init.headers);
    expect(headers.get("traceparent")).toMatch(TRACEPARENT);
    expect(headers.get("content-type")).toBe("application/json");
  });

  it("sends a different traceparent on each call when no span is active", async () => {
    const { fetch: fake, seen } = fakeFetch(() => json(200, {}));
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    await client.route(REQUEST);
    await client.route(REQUEST);
    const first = new Headers(seen[0]?.init.headers).get("traceparent");
    const second = new Headers(seen[1]?.init.headers).get("traceparent");
    expect(first).not.toBe(second);
  });

  it("returns a router error status with its body instead of throwing", async () => {
    const { fetch: fake } = fakeFetch(() => json(422, { error: "unreachable" }));
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    expect(await client.route(REQUEST)).toEqual({ status: 422, body: { error: "unreachable" } });
  });

  it("passes an abort signal to fetch", async () => {
    const { fetch: fake, seen } = fakeFetch(() => json(200, {}));
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    await client.route(REQUEST);
    expect(seen[0]?.init.signal).toBeInstanceOf(AbortSignal);
  });

  it("throws RouterTimeoutError when fetch fails with a TimeoutError", async () => {
    const { fetch: fake } = fakeFetch(() => {
      throw new DOMException("The operation timed out.", "TimeoutError");
    });
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    await expect(client.route(REQUEST)).rejects.toBeInstanceOf(RouterTimeoutError);
  });

  it("throws RouterUnavailableError unreachable when the connection is refused", async () => {
    const { fetch: fake } = fakeFetch(() => {
      throw new TypeError("fetch failed");
    });
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    const failure = await client.route(REQUEST).catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(RouterUnavailableError);
    expect((failure as RouterUnavailableError).reason).toBe("unreachable");
  });

  it("throws RouterUnavailableError bad_reply when the body is not JSON", async () => {
    const { fetch: fake } = fakeFetch(() => new Response("<html>bad gateway</html>", { status: 502 }));
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    const failure = await client.route(REQUEST).catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(RouterUnavailableError);
    expect((failure as RouterUnavailableError).reason).toBe("bad_reply");
  });
});

describe("router client health()", () => {
  /**
   * Probe a router that answers `response`.
   *
   * @param response - The fake answer, or a function that throws.
   * @returns The probe result.
   */
  async function probe(response: () => Response) {
    const { fetch: fake, seen } = fakeFetch(response);
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    const result = await client.health();
    return { result, seen };
  }

  it("is ok for 200 with status ok and reports the route data generation", async () => {
    const { result, seen } = await probe(() => json(200, { status: "ok", routeData: { generation: "abc123" } }));
    expect(result).toEqual({ router: "ok", routeDataGeneration: "abc123" });
    expect(seen[0]?.url).toBe("http://router.example.test/health");
    expect(seen[0]?.init.method).toBe("GET");
  });

  it("is degraded for 200 with another status", async () => {
    const { result } = await probe(() => json(200, { status: "degraded" }));
    expect(result).toEqual({ router: "degraded", routeDataGeneration: null });
  });

  it("is degraded for 503 with a JSON body", async () => {
    const { result } = await probe(() => json(503, { status: "degraded", routeData: { generation: 5 } }));
    expect(result).toEqual({ router: "degraded", routeDataGeneration: null });
  });

  it("is down for another status", async () => {
    const { result } = await probe(() => json(500, { status: "ok" }));
    expect(result.router).toBe("down");
  });

  it("is down for a body that is not JSON", async () => {
    const { result } = await probe(() => new Response("nope", { status: 200 }));
    expect(result).toEqual({ router: "down", routeDataGeneration: null });
  });

  it("is down, and does not throw, when the connection is refused", async () => {
    const { result } = await probe(() => {
      throw new TypeError("fetch failed");
    });
    expect(result).toEqual({ router: "down", routeDataGeneration: null });
  });

  it("is down, and does not throw, on a timeout", async () => {
    const { result } = await probe(() => {
      throw new DOMException("timed out", "TimeoutError");
    });
    expect(result.router).toBe("down");
  });
});

describe("router client timeouts", () => {
  /**
   * Build a fetch that never answers and rejects with the signal's reason when it aborts.
   *
   * @returns The fake and the list of calls it saw.
   */
  function hangingFetch(): { fetch: typeof fetch; seen: Seen[] } {
    const seen: Seen[] = [];
    const fake = ((input: string | URL, init?: RequestInit) => {
      seen.push({ url: String(input), init: init ?? {} });
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(new DOMException("The operation timed out.", "TimeoutError"));
        });
      });
    }) as typeof fetch;
    return { fetch: fake, seen };
  }

  it("gives up on a route call that hangs after about routeTimeoutMs ms", async () => {
    expect(ROUTER_TIMEOUT_MS).toBe(10_000);
    const { fetch: fake } = hangingFetch();
    const timeoutMs = 500;
    const client = createRouterClient({
      baseUrl: "http://router.example.test",
      fetch: fake,
      routeTimeoutMs: timeoutMs,
    });
    const started = performance.now();
    const failure = await client.route(REQUEST).catch((error: unknown) => error);
    const elapsed = performance.now() - started;
    expect(failure).toBeInstanceOf(RouterTimeoutError);
    expect(elapsed).toBeGreaterThanOrEqual(timeoutMs - 100);
    expect(elapsed).toBeLessThan(2_000);
  }, 5_000);

  it("gives up on a health probe that hangs after about 500 ms and reports down", async () => {
    const { fetch: fake } = hangingFetch();
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    const started = performance.now();
    const result = await client.health();
    const elapsed = performance.now() - started;
    expect(result).toEqual({ router: "down", routeDataGeneration: null });
    expect(elapsed).toBeGreaterThanOrEqual(400);
    expect(elapsed).toBeLessThan(1200);
  }, 10_000);
});

describe("router client health() response body", () => {
  it("cancels the body of a status it does not read", async () => {
    let cancelled = false;
    const stream = new ReadableStream<Uint8Array>({
      cancel() {
        cancelled = true;
      },
    });
    const { fetch: fake } = fakeFetch(() => new Response(stream, { status: 500 }));
    const client = createRouterClient({ baseUrl: "http://router.example.test", fetch: fake });
    const result = await client.health();
    expect(result.router).toBe("down");
    expect(cancelled).toBe(true);
  });
});
