use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ipnet::IpNet;
use loco_rs::controller::middleware::remote_ip::RemoteIP;

/// The caller's address as `server.middlewares.remote_ip` resolved it.
#[derive(Clone, Copy)]
struct ClientAddr(std::net::IpAddr);

/// The resolved caller address, or the socket peer when the resolver did not run.
pub(crate) fn client_ip(extensions: &axum::http::Extensions) -> Option<std::net::IpAddr> {
    extensions
        .get::<ClientAddr>()
        .map(|address| address.0)
        .or_else(|| {
            extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(peer)| peer.ip())
        })
}

/// Stores Loco's resolved remote IP once, so the limiter, the allow-list and the audit trail agree on the caller.
/// Must be the outermost layer of this crate's own layers.
///
/// A forwarding header counts only when the socket peer is one of `trusted_proxies`; otherwise the peer itself is the caller.
pub(crate) async fn resolve_client_ip(
    State(trusted): State<Arc<[IpNet]>>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip());
    let address = match RemoteIP::from_request_parts(&mut parts, &()).await {
        Ok(RemoteIP::Forwarded(ip)) => peer
            .filter(|peer| {
                trusted
                    .iter()
                    .any(|net| net.contains(peer) || net.contains(&peer.to_canonical()))
            })
            .map(|_| ip)
            .or(peer),
        Ok(RemoteIP::Socket(ip)) => Some(ip),
        _ => None,
    };
    if let Some(ip) = address {
        parts.extensions.insert(ClientAddr(ip));
    }
    next.run(Request::from_parts(parts, body)).await
}

pub(crate) async fn require_allowed_network(
    State(networks): State<Arc<[IpNet]>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let protected = ["/api", "/mcp", "/docs", "/auth", "/setup"]
        .iter()
        .any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        });
    if protected
        && !client_ip(request.extensions()).is_some_and(|address| {
            networks.iter().any(|network| {
                network.contains(&address) || network.contains(&address.to_canonical())
            })
        })
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}
