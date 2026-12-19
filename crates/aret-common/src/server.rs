//! HTTP server plumbing shared by every service.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::config::ServiceConfig;

/// Body of `GET /health`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Health {
    /// Always `"ok"` when the service answers.
    pub status: &'static str,
    /// Service name, e.g. `"tracks"`.
    pub service: &'static str,
    /// Service version, e.g. `"0.1.0"`.
    pub version: &'static str,
}

/// The router every service starts from, with `GET /health`. Add routes with `.route(...)`.
pub fn base_router(config: &ServiceConfig) -> Router {
    let health = Health {
        status: "ok",
        service: config.name,
        version: config.version,
    };
    Router::new().route("/health", get(move || async move { Json(health) }))
}

/// The argument that makes a service binary check its own health instead of starting.
pub const HEALTH_ARG: &str = "health";

/// Docker's health check for images with no shell or curl: when the binary was started as
/// `<binary> health`, asks the running service's `GET /health` (on `ARET_HTTP_ADDR`) and exits 0 if
/// it answers 200, 1 otherwise. Returns at once otherwise. Call it first thing in `main`, right after
/// reading the configuration.
pub async fn exit_if_health_check(config: &ServiceConfig) {
    if std::env::args().nth(1).as_deref() != Some(HEALTH_ARG) {
        return;
    }
    let healthy: bool = tokio::time::timeout(Duration::from_secs(3), answers_ok(config.http_addr))
        .await
        .is_ok_and(|answer| answer.unwrap_or(false));
    std::process::exit(if healthy { 0 } else { 1 });
}

/// Whether the service listening on `address` answers `GET /health` with 200. A server bound to
/// every address (0.0.0.0, ::) is asked on loopback.
async fn answers_ok(address: SocketAddr) -> std::io::Result<bool> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut target: SocketAddr = address;
    if target.ip().is_unspecified() {
        let loopback: IpAddr = match target.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        };
        target.set_ip(loopback);
    }
    let mut stream = TcpStream::connect(target).await?;
    stream
        .write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    // The status line starts "HTTP/1.x 200"
    let mut start = [0u8; 12];
    stream.read_exact(&mut start).await?;
    Ok(start.ends_with(b" 200"))
}

/// Serves `router` on the configured address, logging each request, until Ctrl-C or SIGTERM
/// (the signal Docker and Kubernetes send to stop a container).
pub async fn serve(router: Router, config: &ServiceConfig) -> std::io::Result<()> {
    let app: Router = router.layer(
        TraceLayer::new_for_http()
            .make_span_with(DefaultMakeSpan::new().level(Level::INFO))
            .on_response(DefaultOnResponse::new().level(Level::INFO)),
    );

    let listener = TcpListener::bind(config.http_addr).await?;
    tracing::info!(
        service = config.name,
        version = config.version,
        address = %config.http_addr,
        "listening"
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

/// Completes on Ctrl-C or, on Unix, SIGTERM.
async fn shutdown_signal() {
    let ctrl_c = async {
        // If the handler can't be installed, keep serving; SIGTERM still stops the server.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let kind = tokio::signal::unix::SignalKind::terminate();
        match tokio::signal::unix::signal(kind) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};

    #[tokio::test]
    async fn health_reports_service_and_version() {
        use tower::ServiceExt;

        let config = ServiceConfig::try_new("tracks", "1.2.3", 8082, None).unwrap();
        let request = Request::get("/health").body(Body::empty()).unwrap();

        let response = base_router(&config).oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "status": "ok", "service": "tracks", "version": "1.2.3" })
        );
    }

    #[tokio::test]
    async fn the_health_check_sees_a_running_service_and_a_missing_one() {
        let config = ServiceConfig::try_new("tracks", "1.2.3", 8082, None).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let running: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, base_router(&config)).into_future());
        assert!(answers_ok(running).await.unwrap());
        // Bound to every address, it's asked on loopback
        let everywhere = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), running.port());
        assert!(answers_ok(everywhere).await.unwrap());

        // Nothing listening: an error, which the check reports as unhealthy
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let missing: SocketAddr = free.local_addr().unwrap();
        drop(free);
        assert!(answers_ok(missing).await.is_err());
    }

    #[tokio::test]
    async fn the_health_check_rejects_an_error_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let failing = Router::new().route(
            "/health",
            get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        );
        tokio::spawn(axum::serve(listener, failing).into_future());
        assert!(!answers_ok(address).await.unwrap());
    }
}
