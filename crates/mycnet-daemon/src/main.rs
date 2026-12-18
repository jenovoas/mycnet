// Autor: Jaime Novoa Sepulveda — Todos los derechos reservados.
// Licencia: Apache 2.0 + Cláusula No Comercial (ver LICENSE).
// Colaboración abierta con atribución. Uso comercial PROHIBIDO sin autorización.
//! # mycnetd — Daemon principal MycNet
//!
//! - Lee estado batman-adv via `batctl` en tiempo real
//! - Alimenta el ADM con TQ de nodos físicos
//! - Expone API HTTP + WebSocket para consumidores externos

use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::time::{interval, Duration};
use tracing::{info, warn};

mod api;
mod state;
mod mesh_udp;

use state::AppState;

/// Frecuencia del loop isocrono: ~41.77 Hz (resonancia AXION)
const TICK_HZ: u64 = 42;
const TICK_MS: u64 = 1000 / TICK_HZ;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "mycnetd=info".into()))
        .init();

    info!("🍄 MycNet Daemon arrancando...");

    let api_token = resolve_api_token(std::env::var("MYCNET_API_TOKEN").ok().as_deref())?;

    let (tx, _rx) = broadcast::channel::<String>(256);
    // Peer único de métricas; no funciona como filtro de acceso de entrada.
    let metrics_peer = match std::env::var("MYCNET_METRICS_PEER") {
        Ok(peer) => Some(peer.parse::<SocketAddr>()?),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let state = Arc::new(AppState::new(tx.clone(), metrics_peer));

    // Loop isocrono: batctl → ADM → broadcast
    let state_loop = Arc::clone(&state);
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_millis(TICK_MS));
        loop {
            ticker.tick().await;
            if let Err(e) = state_loop.tick().await {
                warn!("Tick error: {}", e);
            }
        }
    });

    let udp_bind = std::env::var("MYCNET_UDP_BIND")
        .unwrap_or_else(|_| "0.0.0.0:4242".into());

    let peers: Vec<SocketAddr> = std::env::var("MYCNET_PEERS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<SocketAddr>().ok())
        .collect();

    let state_udp = Arc::clone(&state);
    let udp_bind_clone = udp_bind.clone();
    tokio::spawn(async move {
        if let Err(e) = mesh_udp::start_mesh_udp(state_udp, &udp_bind_clone, peers).await {
            warn!("Error en transporte Mesh UDP: {}", e);
        }
    });

    // Servidor HTTP + WebSocket
    let bind = resolve_api_bind(std::env::var("MYCNET_BIND").ok().as_deref());

    info!("API escuchando en http://{}", bind);
    let router = api::router(state, api_token);
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    axum::serve(listener, router).await?;

    Ok(())
}

fn resolve_api_bind(env_val: Option<&str>) -> String {
    match env_val {
        Some(val) if !val.trim().is_empty() => val.trim().to_owned(),
        _ => "127.0.0.1:7474".to_owned(),
    }
}

fn resolve_api_token(env_val: Option<&str>) -> Result<String> {
    match env_val {
        Some(val) if !val.trim().is_empty() => Ok(val.trim().to_owned()),
        _ => anyhow::bail!("MYCNET_API_TOKEN es obligatorio y no puede estar vacío"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_api_bind_is_loopback() {
        assert_eq!(resolve_api_bind(None), "127.0.0.1:7474");
        assert_eq!(resolve_api_bind(Some("")), "127.0.0.1:7474");
        assert_eq!(resolve_api_bind(Some("   ")), "127.0.0.1:7474");
        assert_eq!(resolve_api_bind(Some("10.88.0.6:7474")), "10.88.0.6:7474");
    }

    #[test]
    fn api_token_is_required_and_non_empty() {
        assert!(resolve_api_token(None).is_err());
        assert!(resolve_api_token(Some("")).is_err());
        assert!(resolve_api_token(Some("   ")).is_err());
        assert_eq!(resolve_api_token(Some("secret-token")).unwrap(), "secret-token");
    }
}
