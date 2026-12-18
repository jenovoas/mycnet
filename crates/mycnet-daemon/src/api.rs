// Autor: Jaime Novoa Sepulveda — Todos los derechos reservados.
// Licencia: Apache 2.0 + Cláusula No Comercial (ver LICENSE).
// Colaboración abierta con atribución. Uso comercial PROHIBIDO sin autorización.
//! # API HTTP + WebSocket del daemon MycNet
//!
//! Endpoints:
//!   GET  /health          — estado básico
//!   GET  /api/v1/kv/:token  — presencia de semilla en ResonantStore (debug)
//!   GET  /api/v1/kv-metadata?key=… — metadatos KV exactos locales, sin payload

use axum::{
    extract::ws::{Message, WebSocket},
    extract::{Query, Request, State, WebSocketUpgrade},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::info;

use crate::state::AppState;

#[derive(Clone)]
struct AuthConfig {
    token: Arc<String>,
}

pub fn router(state: Arc<AppState>, api_token: String) -> Router {
    let auth = AuthConfig {
        token: Arc::new(api_token),
    };

    let protected_routes = Router::new()
        .route("/api/v1/mesh", get(mesh_state))
        .route("/api/v1/adm", get(adm_state))
        .route("/api/v1/kv/:token", get(kv_lookup))
        .route("/api/v1/kv-metadata", get(kv_metadata))
        .route("/api/v1/stream", get(ws_handler))
        .route_layer(middleware::from_fn_with_state(auth, require_api_auth));

    Router::new()
        .route("/health", get(health))
        .merge(protected_routes)
        .with_state(state)
}

async fn require_api_auth(
    State(auth): State<AuthConfig>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    if !is_authorized(&headers, auth.token.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    next.run(request).await
}

fn is_authorized(headers: &HeaderMap, expected_token: &str) -> bool {
    if expected_token.is_empty() {
        return false;
    }

    let expected_bytes = expected_token.as_bytes();

    if let Some(auth_header) = headers.get(header::AUTHORIZATION) {
        let Ok(value) = auth_header.to_str() else {
            return false;
        };
        let Some((scheme, token)) = value.split_once(' ') else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
            return false;
        }
        return constant_time_eq(token.as_bytes(), expected_bytes);
    }

    if let Some(api_key_header) = headers.get("x-api-key") {
        let Ok(api_key) = api_key_header.to_str() else {
            return false;
        };
        if api_key.is_empty() {
            return false;
        }
        return constant_time_eq(api_key.as_bytes(), expected_bytes);
    }

    false
}

fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    if expected.is_empty() {
        return false;
    }
    let mut diff: usize = provided.len() ^ expected.len();
    for (i, &exp_byte) in expected.iter().enumerate() {
        let prov_byte = provided.get(i).copied().unwrap_or(0);
        diff |= (prov_byte ^ exp_byte) as usize;
    }
    std::hint::black_box(diff) == 0
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (tick, nodes) = {
        let adm = state.adm.lock().await;
        (adm.tick_count, adm.nodes.len())
    };
    let fractal_source_connected = state.fractal_bridge.lock().await.is_some();

    Json(json!({
        "status": "OK",
        "tick": tick,
        "nodes": nodes,
        "phase": mycnet_core::yhwh::YhwhPhase::current().name(),
        "fractal_source_connected": fractal_source_connected,
        "fractal_packet_bytes": std::mem::size_of::<mycnet_core::mesh::FractalMeshPacket>(),
        "fractal_metrics_peer": state.metrics_peer.map(|peer| peer.to_string()),
        "fractal_packets_sent": state.fractal_packets_sent.load(Ordering::Relaxed),
        "fractal_packets_sent_to_peer": state.fractal_packets_sent_to_peer.load(Ordering::Relaxed),
        "fractal_seeds_ingested": state.fractal_seeds_ingested.load(Ordering::Relaxed),
        "fractal_seeds_ingested_from_peer": state.fractal_seeds_ingested_from_peer.load(Ordering::Relaxed),
        "fractal_local_polled": state.fractal_local_polled.load(Ordering::Relaxed),
    }))
}

async fn mesh_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mesh = state.get_mesh_state().await;
    Json(serde_json::to_value(mesh).unwrap_or_default())
}

async fn kv_lookup(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<u32>,
) -> impl IntoResponse {
    let key = token.to_le_bytes();
    let store = state.kv_store.lock().await;
    let present = store.get(&key).is_some();
    Json(json!({ "token_id": token, "present": present }))
}

#[derive(Deserialize)]
struct KvQuery {
    key: String,
}

async fn kv_metadata(
    State(state): State<Arc<AppState>>,
    Query(query): Query<KvQuery>,
) -> impl IntoResponse {
    if !mycnet_memory::storage::kv_key_allowed(&query.key) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "clave fuera de whitelist" })),
        );
    }
    let store = state.kv_store.lock().await;
    let metadata = match store.get_kv_seed(&query.key) {
        Some(record) => json!({
            "key": query.key,
            "present": true,
            "timestamp_ns": record.timestamp_ns,
            "seed_bytes": record.seed_bytes,
            "payload_hash": record.payload_hash,
            "payload_available": false,
        }),
        None => json!({
            "key": query.key,
            "present": false,
            "payload_available": false,
        }),
    };
    (StatusCode::OK, Json(metadata))
}

async fn adm_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    let adm = state.adm.lock().await;
    Json(json!({
        "tick":       adm.tick_count,
        "coherence":  adm.coherence().to_string(),
        "nodes":      adm.snapshot(),
    }))
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: Arc<AppState>) {
    let mut rx = state.tx.subscribe();
    info!("Cliente WebSocket conectado");

    loop {
        match rx.recv().await {
            Ok(msg) => {
                if socket.send(Message::Text(msg)).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("WS client lagged {} messages", n);
            }
            Err(_) => break,
        }
    }

    info!("Cliente WebSocket desconectado");
}

#[cfg(test)]
mod tests {
    use super::*;
    use mycnet_core::s60::HolographicSeedBinary;
    use mycnet_memory::storage::KvSeedRecord;

    #[tokio::test]
    async fn metadata_lookup_exposes_only_exact_local_metadata() {
        let (tx, _rx) = broadcast::channel(16);
        let state = Arc::new(AppState::new(tx, None));
        let record = KvSeedRecord {
            timestamp_ns: 123456789,
            payload_hash: [23; 32],
            seed_bytes: HolographicSeedBinary::from_lfm(12, 0, 0, 5).to_bytes(),
        };
        state.ingest_kv_seed("crystal-api", record).await.unwrap();
        let response = kv_metadata(
            State(Arc::clone(&state)),
            Query(KvQuery {
                key: "crystal-api".to_owned(),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["present"], true);
        assert_eq!(value["timestamp_ns"], record.timestamp_ns);
        assert_eq!(value["seed_bytes"], json!(record.seed_bytes));
        assert_eq!(value["payload_hash"], json!(record.payload_hash));
        assert_eq!(value["payload_available"], false);
        assert!(value.get("payload").is_none());

        let missing = kv_metadata(
            State(Arc::clone(&state)),
            Query(KvQuery {
                key: "crystal-missing".to_owned(),
            }),
        )
        .await
        .into_response();
        let bytes = axum::body::to_bytes(missing.into_body(), 4096)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["present"], false);
        assert_eq!(value["payload_available"], false);

        let forbidden = kv_metadata(
            State(state),
            Query(KvQuery {
                key: "security-secret".to_owned(),
            }),
        )
        .await
        .into_response();
        assert_eq!(forbidden.status(), StatusCode::BAD_REQUEST);
    }

    async fn spawn_test_server(api_token: &str) -> std::net::SocketAddr {
        let (tx, _rx) = broadcast::channel(16);
        let state = Arc::new(AppState::new(tx, None));
        let app = router(state, api_token.to_owned());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn send_http_get(
        addr: std::net::SocketAddr,
        path: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", path, addr);
        for (k, v) in extra_headers {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf).to_string();
        let status_line = resp.lines().next().unwrap_or("");
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status_code, resp)
    }

    #[test]
    fn constant_time_eq_behaves_correctly() {
        assert!(constant_time_eq(b"super-secret-token", b"super-secret-token"));
        assert!(!constant_time_eq(b"super-secret-token", b"super-secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"super-secret-token"));
        assert!(!constant_time_eq(b"super-secret-token-longer", b"super-secret-token"));
        assert!(!constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"anything", b""));
    }

    #[tokio::test]
    async fn protected_endpoints_reject_missing_and_invalid_tokens() {
        let addr = spawn_test_server("test-api-token-123").await;

        let protected_paths = [
            "/api/v1/mesh",
            "/api/v1/adm",
            "/api/v1/kv/1",
            "/api/v1/kv-metadata?key=crystal-api",
            "/api/v1/stream",
        ];

        for path in protected_paths {
            let (status, _) = send_http_get(addr, path, &[]).await;
            assert_eq!(status, 401, "expected 401 without token for {path}");

            let (status, _) =
                send_http_get(addr, path, &[("Authorization", "Bearer wrong-token")]).await;
            assert_eq!(status, 401, "expected 401 with wrong bearer token for {path}");

            let (status, _) =
                send_http_get(addr, path, &[("Authorization", "Basic dXNlcjpwYXNz")]).await;
            assert_eq!(status, 401, "expected 401 with Basic auth for {path}");

            let (status, _) = send_http_get(addr, path, &[("x-api-key", "wrong-key")]).await;
            assert_eq!(status, 401, "expected 401 with wrong x-api-key for {path}");
        }
    }

    #[tokio::test]
    async fn protected_endpoints_accept_valid_bearer_or_api_key_and_health_is_public() {
        let token = "test-api-token-123";
        let addr = spawn_test_server(token).await;

        let (health_status, _) = send_http_get(addr, "/health", &[]).await;
        assert_eq!(health_status, 200);

        for path in [
            "/api/v1/mesh",
            "/api/v1/adm",
            "/api/v1/kv/1",
            "/api/v1/kv-metadata?key=crystal-api",
        ] {
            let bearer = format!("Bearer {token}");
            let (status, _) = send_http_get(addr, path, &[("Authorization", &bearer)]).await;
            assert_eq!(status, 200, "expected 200 with valid bearer token for {path}");

            let (status, _) = send_http_get(addr, path, &[("x-api-key", token)]).await;
            assert_eq!(status, 200, "expected 200 with valid x-api-key for {path}");
        }
    }

    #[tokio::test]
    async fn empty_configured_token_never_authenticates() {
        let addr = spawn_test_server("").await;
        let (status, _) = send_http_get(addr, "/api/v1/mesh", &[("Authorization", "Bearer ")]).await;
        assert_eq!(status, 401);
        let (status, _) = send_http_get(addr, "/api/v1/mesh", &[("x-api-key", "anything")]).await;
        assert_eq!(status, 401);
    }
}
