//! The MCP tab's "Check connection": one request from this server to its own
//! MCP endpoint, at the address clients are told to use (the public address,
//! or the listen address when none is set). Nothing else is ever called.
//!
//! The request carries no key, so the endpoint must refuse it with its own
//! "no key" answer; that answer is what tells this endpoint apart from a proxy
//! page or another server. Redirects are not followed.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use aurora_store::webhooks::{ParsedUrl, parse_url};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::settings::ServerFacts;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Enough for the endpoint's error body.
const BODY_CAP: usize = 4096;
const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

/// What the check found, in words for the page.
pub struct Checked {
    pub url: String,
    pub ok: bool,
    pub text: String,
}

/// The address the check calls: the public address plus `/mcp`, or this
/// server's listen address (a wildcard listen address is reached over
/// loopback).
pub fn target(public: Option<&str>, facts: &ServerFacts) -> Option<String> {
    if let Some(public) = public {
        return Some(format!("{}/mcp", public.trim_end_matches('/')));
    }
    let listen = facts.listen?;
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let scheme = if facts.tls { "https" } else { "http" };
    Some(format!(
        "{scheme}://{}/mcp",
        SocketAddr::new(ip, listen.port())
    ))
}

pub async fn check(url: String) -> Checked {
    let result = tokio::time::timeout(TIMEOUT, exchange(&url)).await;
    let (ok, text) = match result {
        Err(_) => (
            false,
            format!("No answer within {} seconds.", TIMEOUT.as_secs()),
        ),
        Ok(Err(why)) => (false, why),
        Ok(Ok((status, body))) => judge(status, &body),
    };
    Checked { url, ok, text }
}

fn judge(status: u16, body: &str) -> (bool, String) {
    let own = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_string))
        .is_some_and(|error| error == crate::mcp::NO_KEY);
    match status {
        401 if own => (
            true,
            "The MCP endpoint answered. It asks clients for an API key, as it should.".into(),
        ),
        401 => (
            false,
            "Something answered (HTTP 401), but not this server's MCP endpoint. A proxy in front of it may ask for its own sign-in.".into(),
        ),
        300..=399 => (
            false,
            format!(
                "The address answered with a redirect (HTTP {status}). MCP clients may not follow it; check the public address, including http or https."
            ),
        ),
        404 | 405 => (
            false,
            format!(
                "Something answered (HTTP {status}), but not an MCP endpoint. A proxy in front of this server may not pass /mcp on, or the address leads to another server."
            ),
        ),
        _ => (
            false,
            format!("The address answered HTTP {status} instead of the MCP endpoint's answer."),
        ),
    }
}

async fn exchange(url: &str) -> Result<(u16, String), String> {
    let parsed = parse_url(url).map_err(|why| format!("The address is not valid: {why}."))?;
    let addr = resolve(&parsed).await?;
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|err| format!("Could not connect to {addr}: {err}."))?;
    let request = request(&parsed)?;
    if parsed.https {
        let name = ServerName::try_from(parsed.host.clone())
            .map_err(|_| "The host is not a valid name for https.".to_string())?;
        let config = crate::webhooks::send::tls_config().map_err(|why| format!("{why}."))?;
        let tls = TlsConnector::from(config.clone())
            .connect(name, tcp)
            .await
            .map_err(|err| format!("The secure connection failed: {err}."))?;
        round_trip(tls, request).await
    } else {
        round_trip(tcp, request).await
    }
}

async fn resolve(url: &ParsedUrl) -> Result<SocketAddr, String> {
    if let Ok(ip) = url.host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, url.port));
    }
    tokio::net::lookup_host((url.host.as_str(), url.port))
        .await
        .map_err(|err| format!("Could not find {}: {err}.", url.host))?
        .next()
        .ok_or_else(|| format!("{} has no address.", url.host))
}

fn request(url: &ParsedUrl) -> Result<hyper::Request<Full<Bytes>>, String> {
    let default_port = if url.https { 443 } else { 80 };
    let host = if url.host.contains(':') {
        format!("[{}]", url.host)
    } else {
        url.host.clone()
    };
    let host = if url.port == default_port {
        host
    } else {
        format!("{host}:{}", url.port)
    };
    hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri(&url.path_and_query)
        .header("host", host)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("user-agent", "Aurora-Settings-Check/1")
        .header("connection", "close")
        .body(Full::new(Bytes::from_static(PING.as_bytes())))
        .map_err(|err| format!("Could not build the request: {err}."))
}

async fn round_trip<S>(
    stream: S,
    request: hyper::Request<Full<Bytes>>,
) -> Result<(u16, String), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| format!("The HTTP exchange failed: {err}."))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let answer = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|err| format!("The request failed: {err}."))?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        let mut kept: Vec<u8> = Vec::new();
        while kept.len() < BODY_CAP {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        let room = BODY_CAP - kept.len();
                        kept.extend_from_slice(&data[..data.len().min(room)]);
                    }
                }
                Some(Err(_)) | None => break,
            }
        }
        Ok((status, String::from_utf8_lossy(&kept).into_owned()))
    }
    .await;
    driver.abort();
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_is_the_public_address_or_the_listen_address() {
        let facts = ServerFacts {
            listen: Some("0.0.0.0:8787".parse().unwrap()),
            tls: false,
            trust_proxy: false,
        };
        assert_eq!(
            target(Some("https://tracker.example.com"), &facts).as_deref(),
            Some("https://tracker.example.com/mcp")
        );
        assert_eq!(
            target(None, &facts).as_deref(),
            Some("http://127.0.0.1:8787/mcp")
        );
        let v6 = ServerFacts {
            listen: Some("[::]:443".parse().unwrap()),
            tls: true,
            trust_proxy: false,
        };
        assert_eq!(target(None, &v6).as_deref(), Some("https://[::1]:443/mcp"));
        assert_eq!(target(None, &ServerFacts::default()), None);
    }

    #[test]
    fn only_the_endpoints_own_refusal_counts_as_success() {
        let own = serde_json::json!({ "error": crate::mcp::NO_KEY }).to_string();
        assert!(judge(401, &own).0);
        assert!(!judge(401, r#"{"error":"sign in"}"#).0);
        assert!(!judge(200, &own).0);
        assert!(!judge(404, "").0);
        assert!(judge(302, "").1.contains("redirect"));
    }
}
