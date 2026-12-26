//! Transport-agnostic HTTP dispatch and request handlers for `routerd`.
//!
//! All handlers run inside [`std::panic::catch_unwind`] and inside the `route.request` tracing span created from the
//! incoming headers. Every error payload is constructed via [`PlanError::new`] so error messages come solely from
//! [`ErrorCode`].

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use router::api::{ErrorCode, RouteResponseV1, RouterHealthV1, RouterRouteRequestV1};
use router::{PlanError, PlanStats, Router, parse_request};

use crate::telemetry::{elapsed_ms, request_span};
use crate::watch::WatcherHandle;

/// Transport-independent HTTP request passed to [`dispatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method in uppercase (for example `"POST"` or `"GET"`).
    pub method: String,
    /// Request target path (may include a query string).
    pub path: String,
    /// Raw `(name, value)` HTTP headers.
    pub headers: Vec<(String, String)>,
    /// Raw request body bytes.
    pub body: Vec<u8>,
}

/// Transport-independent HTTP response returned by [`dispatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// UTF-8 JSON response body bytes.
    pub body: Vec<u8>,
}

/// Minimal planner interface used by [`dispatch`], allowing tests to inject a panicking planner.
pub trait RoutePlanner: Send + Sync {
    /// Plans a validated route request.
    ///
    /// # Arguments
    ///
    /// * `request` - Validated C5 route request.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError`] on planning or readiness failures.
    fn plan(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), PlanError>;

    /// Plans a validated route request, returning collected [`PlanStats`] on errors too.
    ///
    /// # Arguments
    ///
    /// * `request` - Validated C5 route request.
    ///
    /// # Errors
    ///
    /// Returns `(PlanError, PlanStats)` on planning or readiness failures.
    fn plan_with_stats(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), Box<(PlanError, PlanStats)>> {
        self.plan(request)
            .map_err(|err| Box::new((err, PlanStats::default())))
    }

    /// Returns the current health HTTP status (`200` or `503`) and [`RouterHealthV1`] payload.
    fn health(&self) -> (u16, RouterHealthV1);
}

impl RoutePlanner for Router {
    fn plan(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), PlanError> {
        Router::plan(self, request)
    }

    fn plan_with_stats(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), Box<(PlanError, PlanStats)>> {
        Router::plan_with_stats(self, request)
    }

    fn health(&self) -> (u16, RouterHealthV1) {
        Router::health(self)
    }
}

/// Dispatches one HTTP request against `planner`, catching panics and emitting structured request logs.
///
/// # Arguments
///
/// * `planner` - Route planner implementation (`&Router` in production).
/// * `watcher` - Handle used to trigger a navmesh rebuild when a handler panics.
/// * `req` - Incoming HTTP request.
#[allow(
    clippy::needless_pass_by_value,
    reason = "matches brief contract taking owned HttpRequest"
)]
#[must_use]
pub fn dispatch(
    planner: &dyn RoutePlanner,
    watcher: &WatcherHandle,
    req: HttpRequest,
) -> HttpResponse {
    let (span, had_valid_traceparent) = request_span(&req.headers);
    let _entered = span.enter();
    let started = Instant::now();

    tracing::info!(
        event = "request.start",
        method = req.method.as_str(),
        path = req.path.as_str(),
    );
    let route_path = req.path.split('?').next().unwrap_or(&req.path);
    let is_health_probe = req.method == "GET" && route_path == "/health";
    if !had_valid_traceparent {
        if is_health_probe {
            tracing::debug!(event = "request.traceparent_missing");
        } else {
            tracing::warn!(event = "request.traceparent_missing");
        }
    }

    let response = match catch_unwind(AssertUnwindSafe(|| route_request(planner, &req))) {
        Ok(resp) => resp,
        Err(payload) => {
            let err_text = panic_payload_message(payload.as_ref());
            tracing::error!(event = "router.panic", err = err_text.as_str());
            watcher.request_rebuild();
            error_response(&PlanError::new(ErrorCode::InternalError, None, Vec::new()))
        }
    };

    tracing::info!(
        event = "request.end",
        method = req.method.as_str(),
        path = req.path.as_str(),
        status_code = response.status,
        duration_ms = elapsed_ms(started),
    );
    response
}

/// Serializes a [`PlanError`] into an [`HttpResponse`].
///
/// # Arguments
///
/// * `err` - Error value built from [`ErrorCode`].
#[must_use]
pub fn error_response(err: &PlanError) -> HttpResponse {
    let body = serde_json::to_vec(&err.body).unwrap_or_else(|_| b"{}".to_vec());
    HttpResponse {
        status: err.status,
        body,
    }
}

/// Routes a request by path and method to its handler.
fn route_request(planner: &dyn RoutePlanner, req: &HttpRequest) -> HttpResponse {
    let route_path = req.path.split('?').next().unwrap_or(&req.path);
    match (route_path, req.method.as_str()) {
        ("/v1/route", "POST") => handle_route(planner, &req.body),
        ("/health", "GET") => handle_health(planner),
        ("/v1/route" | "/health", _) => error_response(&PlanError::new(
            ErrorCode::MethodNotAllowed,
            None,
            Vec::new(),
        )),
        _ => error_response(&PlanError::new(ErrorCode::NotFound, None, Vec::new())),
    }
}

/// Handles `POST /v1/route`: validates the JSON body, invokes `planner.plan`, and logs `route.plan`.
fn handle_route(planner: &dyn RoutePlanner, body: &[u8]) -> HttpResponse {
    let started = Instant::now();
    let request = match parse_request(body) {
        Ok(req) => req,
        Err(err) => {
            let req_id = err.body.request_id.as_deref().unwrap_or("");
            log_route_plan_error(
                req_id,
                0,
                elapsed_ms(started),
                &PlanStats::default(),
                &err.body.error,
            );
            return error_response(&err);
        }
    };

    let stops = u32::try_from(request.stops.len()).unwrap_or(u32::MAX);
    match planner.plan_with_stats(&request) {
        Ok((response, stats)) => {
            if stats.snap_truncations > 0 {
                tracing::debug!(
                    event = "route.snap_truncated",
                    count = stats.snap_truncations,
                );
            }
            tracing::info!(
                event = "route.plan",
                request_id = request.request_id.as_str(),
                stops,
                variants_returned = stats.variants_returned,
                edge_evals = stats.edge_evals,
                edges_deferred = stats.edges_deferred,
                cache_hits = stats.cache_hits,
                searches_escalated = stats.searches_escalated,
                chained_fallbacks = stats.chained_fallbacks,
                adts_loaded = stats.adts_loaded,
                adts_evicted = stats.adts_evicted,
                snap_ms = stats.snap_ms,
                search_ms = stats.search_ms,
                legs_ms = stats.legs_ms,
                duration_ms = elapsed_ms(started),
                snap_truncations = stats.snap_truncations,
                queries_created = stats.queries_created,
            );
            let body = serde_json::to_vec(&response).unwrap_or_else(|_| b"{}".to_vec());
            HttpResponse { status: 200, body }
        }
        Err(boxed) => {
            let (err, stats) = *boxed;
            log_route_plan_error(
                request.request_id.as_str(),
                stops,
                elapsed_ms(started),
                &stats,
                &err.body.error,
            );
            error_response(&err)
        }
    }
}

/// Emits `route.plan` for a non-200 route request with collected planner counters and the error code.
fn log_route_plan_error(
    request_id: &str,
    stops: u32,
    duration_ms: f64,
    stats: &PlanStats,
    error: &str,
) {
    tracing::info!(
        event = "route.plan",
        request_id,
        stops,
        variants_returned = 0_u32,
        edge_evals = stats.edge_evals,
        edges_deferred = stats.edges_deferred,
        cache_hits = stats.cache_hits,
        searches_escalated = stats.searches_escalated,
        chained_fallbacks = stats.chained_fallbacks,
        adts_loaded = stats.adts_loaded,
        adts_evicted = stats.adts_evicted,
        snap_ms = stats.snap_ms,
        search_ms = stats.search_ms,
        legs_ms = stats.legs_ms,
        duration_ms,
        snap_truncations = stats.snap_truncations,
        queries_created = stats.queries_created,
        error,
    );
}

/// Handles `GET /health` by returning the facade's HTTP status and serialized [`RouterHealthV1`].
fn handle_health(planner: &dyn RoutePlanner) -> HttpResponse {
    let (status, health) = planner.health();
    let body = serde_json::to_vec(&health).unwrap_or_else(|_| b"{}".to_vec());
    HttpResponse { status, body }
}

/// Extracts a human-readable message from a caught panic payload.
fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, PoisonError};

    use router::api::{
        ErrorBodyV1, ErrorCode, Generations, HealthStatus, NavGeneration, RouteResponseV1,
        RouterHealthV1, RouterRouteRequestV1, Timing,
    };
    use router::{PlanError, PlanStats, Router, RouterConfig};
    use serde_json::Value;

    use super::{HttpRequest, RoutePlanner, dispatch};
    use crate::loader::FsLoader;
    use crate::settings::{LogFormat, LogLevel};
    use crate::telemetry::test_subscriber;
    use crate::testkit::{TempDir, TestClock};
    use crate::watch::{Watcher, WatcherHandle};

    const REQUEST_I1_FULL: &str =
        include_str!("../../../api/test/fixtures/route/request-i1-full.json");

    fn build_empty_router_and_handle() -> (TempDir, TempDir, Arc<Router>, WatcherHandle) {
        let nav = TempDir::new("handlers-nav");
        let route = TempDir::new("handlers-route");
        let loader = Arc::new(FsLoader::new(nav.path().to_path_buf(), 1));
        let clock = Arc::new(TestClock::new());
        let budget = 384 * 1024 * 1024;
        let router = Arc::new(Router::new(
            RouterConfig {
                tile_budget_bytes: budget,
            },
            loader,
            clock,
        ));
        let watcher = Watcher::new(
            Arc::clone(&router),
            nav.path().to_path_buf(),
            route.path().to_path_buf(),
            2,
            budget,
        );
        let handle = watcher.handle();
        (nav, route, router, handle)
    }

    fn captured_json(buf: &std::sync::Mutex<Vec<u8>>) -> Vec<Value> {
        let guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(guard.clone())
            .expect("utf8 logs")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("json line"))
            .collect()
    }

    fn decode_error(body: &[u8]) -> ErrorBodyV1 {
        serde_json::from_slice::<ErrorBodyV1>(body).expect("error body json")
    }

    #[test]
    fn post_route_fixture_without_route_data_returns_503_e16_with_request_id() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let resp = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "POST".to_owned(),
                path: "/v1/route".to_owned(),
                headers: Vec::new(),
                body: REQUEST_I1_FULL.as_bytes().to_vec(),
            },
        );

        assert_eq!(resp.status, ErrorCode::RouteDataUnavailable.status());
        let err = decode_error(&resp.body);
        assert_eq!(err.version, 1);
        assert_eq!(
            err.request_id.as_deref(),
            Some("6f1c2d3e-0000-4000-8000-000000000001")
        );
        assert_eq!(err.error, ErrorCode::RouteDataUnavailable.as_str());
        assert_eq!(err.message, ErrorCode::RouteDataUnavailable.message());
    }

    #[test]
    fn post_route_non_json_returns_e1_with_null_request_id() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let resp = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "POST".to_owned(),
                path: "/v1/route".to_owned(),
                headers: Vec::new(),
                body: b"not-json".to_vec(),
            },
        );

        assert_eq!(resp.status, ErrorCode::InvalidRequest.status());
        let err = decode_error(&resp.body);
        assert_eq!(err.request_id, None);
        assert_eq!(err.error, ErrorCode::InvalidRequest.as_str());
        assert_eq!(err.message, ErrorCode::InvalidRequest.message());
        assert_eq!(
            err.details,
            vec![serde_json::json!({ "path": "", "problem": "type" })]
        );
    }

    #[test]
    fn post_route_version_2_returns_e2() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let resp = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "POST".to_owned(),
                path: "/v1/route".to_owned(),
                headers: Vec::new(),
                body: br#"{"version": 2, "requestId": "req-v2"}"#.to_vec(),
            },
        );

        assert_eq!(resp.status, ErrorCode::UnsupportedVersion.status());
        let err = decode_error(&resp.body);
        assert_eq!(err.request_id.as_deref(), Some("req-v2"));
        assert_eq!(err.error, ErrorCode::UnsupportedVersion.as_str());
        assert_eq!(err.message, ErrorCode::UnsupportedVersion.message());
        assert!(err.details.is_empty());
    }

    #[test]
    fn method_not_allowed_and_not_found_return_405_and_404_with_canonical_messages() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();

        let get_route = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "GET".to_owned(),
                path: "/v1/route".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            },
        );
        assert_eq!(get_route.status, ErrorCode::MethodNotAllowed.status());
        let err_405 = decode_error(&get_route.body);
        assert_eq!(err_405.request_id, None);
        assert_eq!(err_405.error, ErrorCode::MethodNotAllowed.as_str());
        assert_eq!(err_405.message, ErrorCode::MethodNotAllowed.message());

        let post_health = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "POST".to_owned(),
                path: "/health".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            },
        );
        assert_eq!(post_health.status, ErrorCode::MethodNotAllowed.status());
        let err_health_405 = decode_error(&post_health.body);
        assert_eq!(err_health_405.error, ErrorCode::MethodNotAllowed.as_str());
        assert_eq!(
            err_health_405.message,
            ErrorCode::MethodNotAllowed.message()
        );

        let nope = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "GET".to_owned(),
                path: "/nope".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            },
        );
        assert_eq!(nope.status, ErrorCode::NotFound.status());
        let err_404 = decode_error(&nope.body);
        assert_eq!(err_404.request_id, None);
        assert_eq!(err_404.error, ErrorCode::NotFound.as_str());
        assert_eq!(err_404.message, ErrorCode::NotFound.message());
    }

    #[test]
    fn get_health_returns_facade_status_and_body() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let (expected_status, expected_body) = router.health();
        assert_eq!(expected_status, 503);
        assert_eq!(expected_body.status, HealthStatus::Starting);

        let resp = dispatch(
            router.as_ref(),
            &handle,
            HttpRequest {
                method: "GET".to_owned(),
                path: "/health".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            },
        );
        assert_eq!(resp.status, expected_status);
        let parsed: RouterHealthV1 = serde_json::from_slice(&resp.body).expect("health json");
        assert_eq!(parsed, expected_body);
    }

    /// Test planner that panics once on `plan` and serves normally afterward.
    struct PanicOncePlanner {
        should_panic: AtomicBool,
        inner: Arc<Router>,
    }

    impl RoutePlanner for PanicOncePlanner {
        fn plan(
            &self,
            request: &RouterRouteRequestV1,
        ) -> Result<(RouteResponseV1, PlanStats), PlanError> {
            assert!(
                !self.should_panic.swap(false, Ordering::AcqRel),
                "synthetic planner failure"
            );
            self.inner.plan(request)
        }

        fn health(&self) -> (u16, RouterHealthV1) {
            self.inner.health()
        }
    }

    #[test]
    fn panic_in_plan_returns_500_e17_logs_once_requests_rebuild_and_serves_next() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let observer = handle.clone();
        assert!(!observer.is_rebuild_requested());

        let planner = PanicOncePlanner {
            should_panic: AtomicBool::new(true),
            inner: router,
        };
        let (sub, buf) = test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router");

        let (first, second) = tracing::subscriber::with_default(sub, || {
            tracing::callsite::rebuild_interest_cache();
            let r1 = dispatch(
                &planner,
                &handle,
                HttpRequest {
                    method: "POST".to_owned(),
                    path: "/v1/route".to_owned(),
                    headers: Vec::new(),
                    body: REQUEST_I1_FULL.as_bytes().to_vec(),
                },
            );
            let r2 = dispatch(
                &planner,
                &handle,
                HttpRequest {
                    method: "GET".to_owned(),
                    path: "/health".to_owned(),
                    headers: Vec::new(),
                    body: Vec::new(),
                },
            );
            (r1, r2)
        });

        assert_eq!(first.status, ErrorCode::InternalError.status());
        let err = decode_error(&first.body);
        assert_eq!(err.request_id, None);
        assert_eq!(err.error, ErrorCode::InternalError.as_str());
        assert_eq!(err.message, ErrorCode::InternalError.message());
        assert!(
            observer.is_rebuild_requested(),
            "rebuild flag must be observed via cloned WatcherHandle"
        );

        assert_eq!(second.status, 503);

        let events = captured_json(&buf);
        let panic_events: Vec<&Value> = events
            .iter()
            .filter(|e| e["event"] == "router.panic")
            .collect();
        assert_eq!(panic_events.len(), 1);
        assert_eq!(panic_events[0]["level"], "error");
        assert_eq!(panic_events[0]["err"], "synthetic planner failure");
    }

    #[test]
    fn valid_traceparent_continues_trace_id_and_missing_logs_warning() {
        let (_nav, _route, router, handle) = build_empty_router_and_handle();
        let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
        let (sub, buf) = test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router");

        tracing::subscriber::with_default(sub, || {
            tracing::callsite::rebuild_interest_cache();
            let with_tp = dispatch(
                router.as_ref(),
                &handle,
                HttpRequest {
                    method: "POST".to_owned(),
                    path: "/v1/route".to_owned(),
                    headers: vec![(
                        "traceparent".to_owned(),
                        format!("00-{trace_id}-00f067aa0ba902b7-01"),
                    )],
                    body: REQUEST_I1_FULL.as_bytes().to_vec(),
                },
            );
            assert_eq!(with_tp.status, 503);

            let health_without_tp = dispatch(
                router.as_ref(),
                &handle,
                HttpRequest {
                    method: "GET".to_owned(),
                    path: "/health".to_owned(),
                    headers: Vec::new(),
                    body: Vec::new(),
                },
            );
            assert_eq!(health_without_tp.status, 503);

            let route_without_tp = dispatch(
                router.as_ref(),
                &handle,
                HttpRequest {
                    method: "POST".to_owned(),
                    path: "/v1/route".to_owned(),
                    headers: Vec::new(),
                    body: REQUEST_I1_FULL.as_bytes().to_vec(),
                },
            );
            assert_eq!(route_without_tp.status, 503);
        });

        let events = captured_json(&buf);
        let route_plan = events
            .iter()
            .find(|e| e["event"] == "route.plan")
            .expect("route.plan event");
        assert_eq!(route_plan["trace_id"], trace_id);

        let missing: Vec<&Value> = events
            .iter()
            .filter(|e| e["event"] == "request.traceparent_missing")
            .collect();
        assert_eq!(missing.len(), 1, "events: {events:?}");
        assert_eq!(missing[0]["level"], "warn");
        assert_ne!(missing[0]["trace_id"], trace_id);
        assert_eq!(missing[0]["trace_id"].as_str().map(str::len), Some(32));
    }

    /// Test planner that returns a fixed 200 OK response and synthetic [`PlanStats`].
    struct OkStubPlanner {
        response: RouteResponseV1,
        stats: PlanStats,
    }

    impl RoutePlanner for OkStubPlanner {
        fn plan(
            &self,
            _request: &RouterRouteRequestV1,
        ) -> Result<(RouteResponseV1, PlanStats), PlanError> {
            Ok((self.response.clone(), self.stats.clone()))
        }

        fn health(&self) -> (u16, RouterHealthV1) {
            (
                200,
                RouterHealthV1 {
                    version: 1,
                    status: HealthStatus::Ok,
                    route_data: router::api::RouteDataHealth {
                        status: router::api::RouteDataStatus::Missing,
                        generation: Some("gen-1".to_owned()),
                        build: Some("1".to_owned()),
                    },
                    maps: Vec::new(),
                    tile_budget_bytes: 384 * 1024 * 1024,
                    elevators_stale: 0,
                    elevators_unbaked: 0,
                    terminals_unusable: 0,
                },
            )
        }
    }

    #[test]
    fn post_route_200_serializes_response_and_logs_plan_counters_and_truncations() {
        let (_nav, _route, _router, handle) = build_empty_router_and_handle();
        let expected_response = RouteResponseV1 {
            version: 1,
            request_id: "6f1c2d3e-0000-4000-8000-000000000001".to_owned(),
            generations: Generations {
                route_data: "route-gen-1".to_owned(),
                nav: vec![NavGeneration {
                    map_id: 0,
                    generation: "nav-gen-1".to_owned(),
                }],
            },
            stops: Vec::new(),
            hearthstone: None,
            variants: Vec::new(),
            unavailable: Vec::new(),
            warnings: Vec::new(),
            timing: Timing {
                total_ms: 12.5,
                snap_ms: 1.5,
                search_ms: 8.0,
                legs_ms: 3.0,
                adts_loaded: 4,
                edge_evals: 42,
            },
        };
        let stats = PlanStats {
            variants_returned: 2,
            edge_evals: 42,
            edges_deferred: 3,
            cache_hits: 5,
            searches_escalated: 1,
            chained_fallbacks: 0,
            adts_loaded: 4,
            adts_evicted: 1,
            snap_ms: 1.5,
            search_ms: 8.0,
            legs_ms: 3.0,
            snap_truncations: 2,
            queries_created: 7,
        };
        let planner = OkStubPlanner {
            response: expected_response.clone(),
            stats,
        };
        let (sub, buf) = test_subscriber(LogLevel::Debug, LogFormat::Json, "wowmap-router");

        let resp = tracing::subscriber::with_default(sub, || {
            tracing::callsite::rebuild_interest_cache();
            dispatch(
                &planner,
                &handle,
                HttpRequest {
                    method: "POST".to_owned(),
                    path: "/v1/route".to_owned(),
                    headers: Vec::new(),
                    body: REQUEST_I1_FULL.as_bytes().to_vec(),
                },
            )
        });

        assert_eq!(resp.status, 200);
        let decoded: RouteResponseV1 =
            serde_json::from_slice(&resp.body).expect("valid RouteResponseV1 json");
        assert_eq!(decoded, expected_response);

        let events = captured_json(&buf);
        let plan_event = events
            .iter()
            .find(|e| e["event"] == "route.plan")
            .expect("route.plan event");
        assert_eq!(plan_event["level"], "info");
        assert_eq!(
            plan_event["request_id"],
            "6f1c2d3e-0000-4000-8000-000000000001"
        );
        assert_eq!(plan_event["stops"], 2);
        assert_eq!(plan_event["variants_returned"], 2);
        assert_eq!(plan_event["edge_evals"], 42);
        assert_eq!(plan_event["edges_deferred"], 3);
        assert_eq!(plan_event["cache_hits"], 5);
        assert_eq!(plan_event["searches_escalated"], 1);
        assert_eq!(plan_event["adts_loaded"], 4);
        assert_eq!(plan_event["adts_evicted"], 1);
        assert_eq!(plan_event["snap_truncations"], 2);
        assert_eq!(plan_event["queries_created"], 7);
        assert!(plan_event.get("error").is_none());

        let trunc_events: Vec<&Value> = events
            .iter()
            .filter(|e| e["event"] == "route.snap_truncated")
            .collect();
        assert_eq!(trunc_events.len(), 1);
        assert_eq!(trunc_events[0]["level"], "debug");
        assert_eq!(trunc_events[0]["count"], 2);
    }
}
