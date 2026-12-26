/**
 * `@wowmap/api-client`: the typed client for the wow-map HTTP API (`/api`).
 *
 * The public entry point. Import only from here (`apps/web` and the engine boundary rules in design.md section 2).
 * Every request carries a W3C `traceparent` header; every failure is an `ApiError` or a `NetworkError`; an
 * `AbortSignal` passed to a method cancels that request.
 */
import { ApiError, NetworkError, isAbortError, type ApiErrorDetail } from "./errors.js";
import { newTraceparent, traceIdOf } from "./traceparent.js";
import type {
  AnnotationDto,
  AnnotationReplyDto,
  AnnotationStatus,
  AnnotationsListResponse,
  CreateAnnotationInput,
  CreateAnnotationReplyInput,
  Faction,
  HealthDto,
  LayerFeatureCollection,
  LayerName,
  ListAnnotationsQuery,
  MapsResponse,
  ProfileDto,
  ProfileInput,
  RouteCatalogDto,
  RouteRequestDto,
  RouteResponseDto,
  SearchLang,
  SearchResponse,
  UpdateAnnotationInput,
} from "./dto.js";

export { ApiError, NetworkError, isAbortError } from "./errors.js";
export type { ApiErrorDetail } from "./errors.js";
export { newTraceparent, traceIdOf } from "./traceparent.js";
export type * from "./dto.js";

/** Options of one call. `signal` cancels the request; the promise then rejects with the abort `DOMException`. */
export interface RequestOptions {
  /** Cancels the request when aborted. */
  readonly signal?: AbortSignal;
}

/** Options of {@link ApiClient.getRouteCatalog}. */
export interface RouteCatalogOptions extends RequestOptions {
  /** Optional display language for flight node names (`"en"` or `"es"`). */
  readonly lang?: SearchLang;
}

/** Options of `createApiClient`. Every field is optional. */
export interface ApiClientOptions {
  /**
   * Origin and path prefix of the API, without a trailing slash. The default `""` is the page's own origin, which is the
   * production setup (Caddy proxies `/api/*`). Use an absolute URL only when the page is served from another origin.
   */
  readonly baseUrl?: string;
  /** Fetch implementation. Defaults to `globalThis.fetch`. Tests pass a fake here. */
  readonly fetch?: typeof fetch;
  /**
   * Supplies the `traceparent` header for each request, for example from the OpenTelemetry context of the caller.
   * When it returns nothing or a malformed value, the client starts a new sampled trace for that request.
   */
  readonly traceparent?: () => string | undefined;
}

/** The typed API surface matching the Hono routes in `api/src/http/routes/`. */
export interface ApiClient {
  /**
   * `GET /api/health`. A `503` (database down) is returned as a report with `db: "down"`, not thrown.
   *
   * @param options - Cancellation.
   * @returns The health report: database, router and route data.
   * @throws ApiError when the status is neither 200 nor 503, or the body is not JSON.
   * @throws NetworkError when no response arrives.
   */
  health(options?: RequestOptions): Promise<HealthDto>;

  /**
   * `GET /api/maps`.
   *
   * @param options - Cancellation.
   * @returns The world description and the imported maps.
   * @throws ApiError on a non-success response.
   * @throws NetworkError when no response arrives.
   */
  listMaps(options?: RequestOptions): Promise<MapsResponse>;

  /**
   * `GET /api/layers/:layer?map=:mapId`: the points of one layer on one map, as GeoJSON.
   *
   * @param layer - Layer name.
   * @param mapId - Integer map id.
   * @param options - Cancellation.
   * @returns The feature collection.
   * @throws ApiError with `code` `invalid_map` or the layer error code on a 400.
   * @throws NetworkError when no response arrives.
   */
  listLayerPoints(layer: LayerName, mapId: number, options?: RequestOptions): Promise<LayerFeatureCollection>;

  /**
   * `GET /api/route-data/catalog?faction=&lang=`: flight nodes and innkeepers the profile editor offers for one faction.
   *
   * @param faction - Player faction.
   * @param options - Optional cancellation signal and display language (`"en"` or `"es"`).
   * @returns The catalog of the current route-data generation.
   * @throws ApiError with `code` `invalid_faction` or `invalid_lang` on a 400, or `route_data_unavailable` on a 503.
   * @throws NetworkError when no response arrives.
   */
  getRouteCatalog(faction: Faction, options?: RouteCatalogOptions): Promise<RouteCatalogDto>;

  /**
   * `GET /api/search?q=&lang=es|en&limit=`: full-text and fuzzy search across map points and NPCs.
   *
   * @param query - Search query text.
   * @param lang - Text search language (`es` or `en`).
   * @param limit - Optional maximum number of results (`1..100`, defaults to `20` on the server).
   * @param options - Cancellation.
   * @returns The search response envelope with ranked results.
   * @throws ApiError with `code` `invalid_lang` or `invalid_limit` on a 400.
   * @throws NetworkError when no response arrives.
   */
  search(query: string, lang: SearchLang, limit?: number, options?: RequestOptions): Promise<SearchResponse>;

  /**
   * `GET /api/annotations`, newest first.
   *
   * @param query - Optional `status` (default `open` on the server), `kind` and `mapId` filters.
   * @param options - Cancellation.
   * @returns The envelope with the matching annotations and their replies.
   * @throws ApiError with `code` `validation_error` on a 400.
   * @throws NetworkError when no response arrives.
   */
  listAnnotations(query?: ListAnnotationsQuery, options?: RequestOptions): Promise<AnnotationsListResponse>;

  /**
   * `GET /api/annotations/:id`.
   *
   * @param id - Annotation id.
   * @param options - Cancellation.
   * @returns The annotation.
   * @throws ApiError with status 404 when it does not exist.
   * @throws NetworkError when no response arrives.
   */
  getAnnotation(id: string, options?: RequestOptions): Promise<AnnotationDto>;

  /**
   * URL of the PNG snapshot of an annotation, for use in an `<img>` or a download link. Use `getAnnotationSnapshot`
   * when the bytes are needed, so the request carries `traceparent`.
   *
   * @param id - Annotation id.
   * @returns Path of the snapshot relative to `baseUrl`, with the id encoded.
   */
  annotationSnapshotPath(id: string): string;

  /**
   * `GET /api/annotations/:id/snapshot.png`.
   *
   * @param id - Annotation id.
   * @param options - Cancellation.
   * @returns The PNG as a `Blob` of type `image/png`.
   * @throws ApiError with status 404 when the annotation or its snapshot is missing.
   * @throws NetworkError when no response arrives.
   */
  getAnnotationSnapshot(id: string, options?: RequestOptions): Promise<Blob>;

  /**
   * `POST /api/annotations`. With a snapshot, the request is `multipart/form-data` (part `data` holds the JSON, part
   * `snapshot` the PNG); without one, it is JSON.
   *
   * @param input - The annotation body.
   * @param snapshot - Optional PNG (at most 10 MiB, checked by the server).
   * @param options - Cancellation.
   * @returns The created annotation.
   * @throws ApiError with `code` `validation_error` on a 400.
   * @throws NetworkError when no response arrives.
   */
  createAnnotation(input: CreateAnnotationInput, snapshot?: Blob, options?: RequestOptions): Promise<AnnotationDto>;

  /**
   * `PATCH /api/annotations/:id`. Sends only the fields present in `patch`.
   *
   * @param id - Annotation id.
   * @param patch - Fields to change.
   * @param options - Cancellation.
   * @returns The updated annotation.
   * @throws ApiError with status 400 or 404.
   * @throws NetworkError when no response arrives.
   */
  updateAnnotation(id: string, patch: UpdateAnnotationInput, options?: RequestOptions): Promise<AnnotationDto>;

  /**
   * `PATCH /api/annotations/:id/status`.
   *
   * @param id - Annotation id.
   * @param status - `open` or `resolved`.
   * @param options - Cancellation.
   * @returns The updated annotation.
   * @throws ApiError with status 400 or 404.
   * @throws NetworkError when no response arrives.
   */
  setAnnotationStatus(id: string, status: AnnotationStatus, options?: RequestOptions): Promise<AnnotationDto>;

  /**
   * `POST /api/annotations/:id/replies`.
   *
   * @param id - Parent annotation id.
   * @param reply - Author and body.
   * @param options - Cancellation.
   * @returns The created reply.
   * @throws ApiError with status 400 or 404.
   * @throws NetworkError when no response arrives.
   */
  createAnnotationReply(
    id: string,
    reply: CreateAnnotationReplyInput,
    options?: RequestOptions,
  ): Promise<AnnotationReplyDto>;

  /**
   * `DELETE /api/annotations/:id`.
   *
   * @param id - Annotation id.
   * @param options - Cancellation.
   * @returns Nothing; the server answers 204.
   * @throws ApiError with status 404 when it does not exist.
   * @throws NetworkError when no response arrives.
   */
  deleteAnnotation(id: string, options?: RequestOptions): Promise<void>;

  /**
   * `GET /api/profiles`: every character profile.
   *
   * @param options - Cancellation.
   * @returns The profiles ordered by id.
   * @throws ApiError on a non-200 response.
   * @throws NetworkError when no response arrives.
   */
  listProfiles(options?: RequestOptions): Promise<ProfileDto[]>;

  /**
   * `GET /api/profiles/:id`.
   *
   * @param id - Profile id.
   * @param options - Cancellation.
   * @returns The profile.
   * @throws ApiError with `code` `invalid_id` on a 400 or `profile_not_found` on a 404.
   * @throws NetworkError when no response arrives.
   */
  getProfile(id: number, options?: RequestOptions): Promise<ProfileDto>;

  /**
   * `POST /api/profiles`.
   *
   * @param input - Profile fields; optional fields take their defaults.
   * @param options - Cancellation.
   * @returns The stored profile; the server answers 201.
   * @throws ApiError with `code` `invalid_profile` on a 400, with the problems in `details`.
   * @throws NetworkError when no response arrives.
   */
  createProfile(input: ProfileInput, options?: RequestOptions): Promise<ProfileDto>;

  /**
   * `PUT /api/profiles/:id`: full replace; an omitted optional field takes its default.
   *
   * @param id - Profile id.
   * @param input - Profile fields.
   * @param options - Cancellation.
   * @returns The stored profile.
   * @throws ApiError with `code` `invalid_id`, `invalid_profile` or `profile_not_found`.
   * @throws NetworkError when no response arrives.
   */
  updateProfile(id: number, input: ProfileInput, options?: RequestOptions): Promise<ProfileDto>;

  /**
   * `DELETE /api/profiles/:id`.
   *
   * @param id - Profile id.
   * @param options - Cancellation.
   * @returns Nothing; the server answers 204.
   * @throws ApiError with `code` `invalid_id`, `profile_not_found` or `profile_is_default`.
   * @throws NetworkError when no response arrives.
   */
  deleteProfile(id: number, options?: RequestOptions): Promise<void>;

  /**
   * `POST /api/route`: plans a route between 2 to 8 stops.
   *
   * @param body - The route request.
   * @param opts - Cancellation.
   * @returns The 200 body.
   * @throws ApiError for any other status; `code` is the body's `error`, `details` its typed details and
   *   `requestId` its request id.
   * @throws NetworkError when no response arrives.
   */
  route(body: RouteRequestDto, opts?: RequestOptions): Promise<RouteResponseDto>;
}

/** Resolved client configuration, with defaults applied. */
interface ResolvedConfig {
  /** API origin and path prefix, without a trailing slash. */
  readonly baseUrl: string;
  /** Fetch implementation. */
  readonly fetch: typeof fetch;
  /** Optional source of the caller's `traceparent`. */
  readonly traceparent: (() => string | undefined) | undefined;
}

/** One request, before it is sent. */
interface RequestSpec {
  /** HTTP method. */
  readonly method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  /** Path below `baseUrl`, starting with `/api/`. Ids are already encoded. */
  readonly path: string;
  /** Optional query string parameters. */
  readonly query?: URLSearchParams | undefined;
  /** JSON body, sent with `content-type: application/json`. */
  readonly json?: unknown;
  /** Multipart body. The browser sets the content type and boundary. */
  readonly form?: FormData | undefined;
  /** Cancellation signal. */
  readonly signal?: AbortSignal | undefined;
}

/** A request that was sent, with the trace it belongs to. */
interface SentRequest {
  /** The response, whatever its status. */
  readonly response: Response;
  /** Trace id of the request, for errors. */
  readonly traceId: string;
}

/**
 * Create a typed client for the wow-map API.
 *
 * @param options - Base URL, fetch implementation and traceparent source; every field is optional.
 * @returns The client. It holds no state between calls and can be shared.
 */
export function createApiClient(options: ApiClientOptions = {}): ApiClient {
  const config: ResolvedConfig = {
    baseUrl: (options.baseUrl ?? "").replace(/\/+$/, ""),
    fetch: options.fetch ?? ((input: RequestInfo | URL, init?: RequestInit) => globalThis.fetch(input, init)),
    traceparent: options.traceparent,
  };

  return {
    async health(request) {
      const spec: RequestSpec = { method: "GET", path: "/api/health", signal: request?.signal };
      return readJson<HealthDto>(await send(config, spec), spec, [200, 503]);
    },

    async listMaps(request) {
      const spec: RequestSpec = { method: "GET", path: "/api/maps", signal: request?.signal };
      return readJson<MapsResponse>(await send(config, spec), spec);
    },

    async listLayerPoints(layer, mapId, request) {
      const spec: RequestSpec = {
        method: "GET",
        path: `/api/layers/${encodeURIComponent(layer)}`,
        query: new URLSearchParams({ map: String(mapId) }),
        signal: request?.signal,
      };
      return readJson<LayerFeatureCollection>(await send(config, spec), spec);
    },

    async search(query, lang, limit, request) {
      const params = new URLSearchParams({ q: query, lang });
      if (limit !== undefined) {
        params.set("limit", String(limit));
      }
      const spec: RequestSpec = {
        method: "GET",
        path: "/api/search",
        query: params,
        signal: request?.signal,
      };
      return readJson<SearchResponse>(await send(config, spec), spec);
    },

    async getRouteCatalog(faction, request) {
      const params = new URLSearchParams({ faction });
      if (request?.lang !== undefined) {
        params.set("lang", request.lang);
      }
      const spec: RequestSpec = {
        method: "GET",
        path: "/api/route-data/catalog",
        query: params,
        signal: request?.signal,
      };
      return readJson<RouteCatalogDto>(await send(config, spec), spec);
    },

    async listAnnotations(query = {}, request) {
      const params = new URLSearchParams();
      if (query.status !== undefined) params.set("status", query.status);
      if (query.kind !== undefined) params.set("kind", query.kind);
      if (query.mapId !== undefined) params.set("mapId", String(query.mapId));
      const spec: RequestSpec = { method: "GET", path: "/api/annotations", query: params, signal: request?.signal };
      return readJson<AnnotationsListResponse>(await send(config, spec), spec);
    },

    async getAnnotation(id, request) {
      const spec: RequestSpec = { method: "GET", path: annotationPath(id), signal: request?.signal };
      return readJson<AnnotationDto>(await send(config, spec), spec);
    },

    annotationSnapshotPath(id) {
      return `${annotationPath(id)}/snapshot.png`;
    },

    async getAnnotationSnapshot(id, request) {
      const spec: RequestSpec = { method: "GET", path: `${annotationPath(id)}/snapshot.png`, signal: request?.signal };
      const sent = await send(config, spec, "image/png");
      if (!sent.response.ok) {
        throw await errorFrom(sent, spec);
      }
      return sent.response.blob();
    },

    async createAnnotation(input, snapshot, request) {
      const spec: RequestSpec =
        snapshot === undefined
          ? { method: "POST", path: "/api/annotations", json: input, signal: request?.signal }
          : {
              method: "POST",
              path: "/api/annotations",
              form: buildMultipart(input, snapshot),
              signal: request?.signal,
            };
      return readJson<AnnotationDto>(await send(config, spec), spec, [201]);
    },

    async updateAnnotation(id, patch, request) {
      const spec: RequestSpec = { method: "PATCH", path: annotationPath(id), json: patch, signal: request?.signal };
      return readJson<AnnotationDto>(await send(config, spec), spec);
    },

    async setAnnotationStatus(id, status, request) {
      const spec: RequestSpec = {
        method: "PATCH",
        path: `${annotationPath(id)}/status`,
        json: { status },
        signal: request?.signal,
      };
      return readJson<AnnotationDto>(await send(config, spec), spec);
    },

    async createAnnotationReply(id, reply, request) {
      const spec: RequestSpec = {
        method: "POST",
        path: `${annotationPath(id)}/replies`,
        json: reply,
        signal: request?.signal,
      };
      return readJson<AnnotationReplyDto>(await send(config, spec), spec, [201]);
    },

    async deleteAnnotation(id, request) {
      const spec: RequestSpec = { method: "DELETE", path: annotationPath(id), signal: request?.signal };
      const sent = await send(config, spec);
      if (!sent.response.ok) {
        throw await errorFrom(sent, spec);
      }
    },

    async listProfiles(request) {
      const spec: RequestSpec = { method: "GET", path: "/api/profiles", signal: request?.signal };
      return readJson<ProfileDto[]>(await send(config, spec), spec);
    },

    async getProfile(id, request) {
      const spec: RequestSpec = { method: "GET", path: profilePath(id), signal: request?.signal };
      return readJson<ProfileDto>(await send(config, spec), spec);
    },

    async createProfile(input, request) {
      const spec: RequestSpec = { method: "POST", path: "/api/profiles", json: input, signal: request?.signal };
      return readJson<ProfileDto>(await send(config, spec), spec, [201]);
    },

    async updateProfile(id, input, request) {
      const spec: RequestSpec = { method: "PUT", path: profilePath(id), json: input, signal: request?.signal };
      return readJson<ProfileDto>(await send(config, spec), spec);
    },

    async deleteProfile(id, request) {
      const spec: RequestSpec = { method: "DELETE", path: profilePath(id), signal: request?.signal };
      const sent = await send(config, spec);
      if (sent.response.status !== 204) {
        throw await errorFrom(sent, spec);
      }
    },

    async route(body, request) {
      const spec: RequestSpec = { method: "POST", path: "/api/route", json: body, signal: request?.signal };
      return readJson<RouteResponseDto>(await send(config, spec), spec);
    },
  };
}

/**
 * Build the path of one profile, with the id encoded as a path segment.
 *
 * @param id - Profile id.
 * @returns `/api/profiles/<id>`.
 */
function profilePath(id: number): string {
  return `/api/profiles/${encodeURIComponent(String(id))}`;
}

/**
 * Build the path of one annotation, with the id encoded as a path segment.
 *
 * @param id - Annotation id as the API gives it (a decimal string).
 * @returns `/api/annotations/<encoded id>`.
 */
function annotationPath(id: string): string {
  return `/api/annotations/${encodeURIComponent(id)}`;
}

/**
 * Build the multipart body of an annotation with a snapshot.
 *
 * @param input - Annotation JSON, sent as the `data` part.
 * @param snapshot - PNG, sent as the `snapshot` part with a file name.
 * @returns The form data.
 */
function buildMultipart(input: CreateAnnotationInput, snapshot: Blob): FormData {
  const form = new FormData();
  form.append("data", JSON.stringify(input));
  form.append("snapshot", snapshot, "snapshot.png");
  return form;
}

/**
 * Pick the `traceparent` for one request: the caller's value when it is valid, otherwise a new trace.
 *
 * @param source - Optional source from the client options.
 * @returns The header value and its trace id.
 */
function resolveTraceparent(source: (() => string | undefined) | undefined): { header: string; traceId: string } {
  const supplied = source?.();
  if (supplied !== undefined) {
    const traceId = traceIdOf(supplied);
    if (traceId !== undefined) {
      return { header: supplied, traceId };
    }
  }
  const header = newTraceparent();
  return { header, traceId: traceIdOf(header) ?? "" };
}

/**
 * Send one request and return the response, whatever its status.
 *
 * @param config - Resolved client configuration.
 * @param spec - The request.
 * @param accept - Value of the `accept` header; defaults to JSON.
 * @returns The response and the trace id.
 * @throws NetworkError when the request produces no response.
 * @throws DOMException with name `AbortError` when the caller's signal aborts the request (rethrown unwrapped).
 */
async function send(config: ResolvedConfig, spec: RequestSpec, accept = "application/json"): Promise<SentRequest> {
  const { header, traceId } = resolveTraceparent(config.traceparent);
  const headers: Record<string, string> = { accept, traceparent: header };
  let body: string | FormData | undefined;
  if (spec.json !== undefined) {
    headers["content-type"] = "application/json";
    body = JSON.stringify(spec.json);
  } else if (spec.form !== undefined) {
    body = spec.form;
  }
  const query = spec.query?.toString() ?? "";
  const url = `${config.baseUrl}${spec.path}${query ? `?${query}` : ""}`;
  try {
    const init: RequestInit = {
      method: spec.method,
      headers,
      ...(body === undefined ? {} : { body }),
      ...(spec.signal === undefined ? {} : { signal: spec.signal }),
    };
    const response = await config.fetch(url, init);
    return { response, traceId };
  } catch (error) {
    if (isAbortError(error)) {
      throw error;
    }
    throw new NetworkError({ method: spec.method, path: spec.path, traceId, cause: error });
  }
}

/**
 * Read a JSON response body, or throw the typed error for the status.
 *
 * @param sent - The sent request and its response.
 * @param spec - The request, for error context.
 * @param successStatuses - Statuses whose body is the success value. Defaults to `200`.
 * @returns The parsed body.
 * @throws ApiError when the status is not a success status, or when the body is not valid JSON.
 */
async function readJson<T>(sent: SentRequest, spec: RequestSpec, successStatuses: number[] = [200]): Promise<T> {
  const { response } = sent;
  if (!successStatuses.includes(response.status)) {
    throw await errorFrom(sent, spec);
  }
  const text = await response.text();
  try {
    return JSON.parse(text) as T;
  } catch (error) {
    throw new ApiError({
      status: response.status,
      code: "invalid_json",
      method: spec.method,
      path: spec.path,
      traceId: sent.traceId,
      message: `${spec.method} ${spec.path} returned a body that is not JSON`,
      cause: error,
    });
  }
}

/**
 * Build the `ApiError` for a non-success response, reading the API's `{ error, message }` body when present.
 *
 * @param sent - The sent request and its response.
 * @param spec - The request, for error context.
 * @returns The typed error. Never throws: an unreadable body gives `http_error`.
 */
async function errorFrom(sent: SentRequest, spec: RequestSpec): Promise<ApiError> {
  const { response } = sent;
  let code = "http_error";
  let message = `${spec.method} ${spec.path} failed with status ${String(response.status)}`;
  let details: ApiErrorDetail[] = [];
  let requestId: string | null = null;
  try {
    const parsed: unknown = JSON.parse(await response.text());
    if (typeof parsed === "object" && parsed !== null) {
      const record = parsed as Record<string, unknown>;
      if (typeof record.error === "string") code = record.error;
      if (typeof record.message === "string") message = record.message;
      if (typeof record.requestId === "string") requestId = record.requestId;
      if (Array.isArray(record.details)) {
        details = record.details.filter(
          (entry: unknown): entry is ApiErrorDetail => typeof entry === "object" && entry !== null,
        );
      }
    }
  } catch {
    // Not JSON (for example a proxy page): keep the generic code and message.
  }
  return new ApiError({
    status: response.status,
    code,
    method: spec.method,
    path: spec.path,
    traceId: sent.traceId,
    message,
    details,
    requestId,
  });
}

/** Session-scoped cache for normalized search queries backed by an {@link ApiClient}. */
export interface SearchCache {
  /**
   * Execute a search with session-scoped caching keyed by normalized query, language and limit.
   *
   * @param query - Raw search query text.
   * @param lang - Text search language (`es` or `en`).
   * @param limit - Optional maximum number of results (`1..100`).
   * @param options - Cancellation.
   * @returns Cached or fetched search response.
   * @throws ApiError when the server rejects the request.
   * @throws NetworkError when no response arrives.
   * @throws DOMException with name `AbortError` when the caller's signal aborts.
   */
  search(query: string, lang: SearchLang, limit?: number, options?: RequestOptions): Promise<SearchResponse>;

  /** Clear all cached search responses for the current session. */
  clear(): void;

  /**
   * Return the number of completed search responses currently stored in the session cache.
   *
   * @returns Cached entry count.
   */
  size(): number;
}

/** Shared in-flight search request tracked by {@link createSearchCache}. */
interface InFlightSearch {
  readonly promise: Promise<SearchResponse>;
  readonly controller: AbortController;
  waiters: number;
}

/**
 * Normalize a search query for session-cache keying: trim, collapse whitespace, strip diacritics and lowercase.
 *
 * @param query - Raw search query text.
 * @returns Normalized cache key component.
 */
export function normalizeSearchQuery(query: string): string {
  const collapsed = query.trim().replace(/\s+/g, " ");
  const normalized = collapsed
    .normalize("NFD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase();
  return normalized;
}

/**
 * Build a standard `AbortError` DOMException for cancelled cached searches.
 *
 * @returns Abort `DOMException`.
 */
function createAbortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

/**
 * Create a session-scoped normalized-query cache over `client.search`.
 *
 * Ensures at most one network request per normalized `(query, lang, limit)` tuple while preserving `traceparent`
 * propagation through `client` and per-caller `AbortSignal` cancellation.
 *
 * @param client - API client exposing `search`.
 * @returns Session-scoped {@link SearchCache}.
 */
export function createSearchCache(client: Pick<ApiClient, "search">): SearchCache {
  const completed = new Map<string, SearchResponse>();
  const inFlight = new Map<string, InFlightSearch>();
  let generation = 0;

  return {
    async search(query, lang, limit, options) {
      const signal = options?.signal;
      if (signal?.aborted) {
        throw createAbortError();
      }

      const normalized = normalizeSearchQuery(query);
      if (normalized.length === 0) {
        return { query: "", lang, results: [] };
      }

      const key = `${lang}:${limit === undefined ? "" : String(limit)}:${normalized}`;
      const cached = completed.get(key);
      if (cached !== undefined) {
        return cached;
      }

      let entry = inFlight.get(key);
      if (entry === undefined) {
        const controller = new AbortController();
        const requestGeneration = generation;
        const requestPromise = client
          .search(query.trim(), lang, limit, { signal: controller.signal })
          .then((response) => {
            if (requestGeneration === generation) {
              completed.set(key, response);
            }
            return response;
          })
          .finally(() => {
            if (inFlight.get(key) === entry) {
              inFlight.delete(key);
            }
          });
        entry = { promise: requestPromise, controller, waiters: 0 };
        inFlight.set(key, entry);
      }

      const activeEntry = entry;
      activeEntry.waiters += 1;

      if (signal === undefined) {
        try {
          return await activeEntry.promise;
        } finally {
          activeEntry.waiters -= 1;
        }
      }

      return new Promise<SearchResponse>((resolve, reject) => {
        let settled = false;

        const onAbort = (): void => {
          if (settled) {
            return;
          }
          settled = true;
          activeEntry.waiters -= 1;
          if (activeEntry.waiters <= 0) {
            inFlight.delete(key);
            activeEntry.controller.abort();
          }
          reject(createAbortError());
        };

        signal.addEventListener("abort", onAbort, { once: true });
        activeEntry.promise.then(
          (response) => {
            if (settled) {
              return;
            }
            settled = true;
            signal.removeEventListener("abort", onAbort);
            activeEntry.waiters -= 1;
            resolve(response);
          },
          (error: unknown) => {
            if (settled) {
              return;
            }
            settled = true;
            signal.removeEventListener("abort", onAbort);
            activeEntry.waiters -= 1;
            reject(error instanceof Error ? error : new Error(String(error)));
          },
        );
      });
    },

    clear() {
      generation += 1;
      completed.clear();
    },

    size() {
      return completed.size;
    },
  };
}
