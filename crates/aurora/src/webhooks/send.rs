//! One webhook request: resolve the host once, refuse addresses that must not
//! be reached, connect to the address that was checked, send, and read a short
//! piece of the answer.
//!
//! The address check and the connection use the same resolved address, so a
//! name that answers differently the second time (DNS rebinding) cannot send
//! the request somewhere else. Redirects are not followed: a `3xx` is a failed
//! try like any other status outside `2xx`.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aurora_store::webhooks::{
    ParsedUrl, RESPONSE_CAP, Tried, TryOutcome, UrlPolicy, blocked_address, parse_url,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use super::signing;

pub type Resolved = Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>>;
/// Turns a host name and port into addresses; tests swap it.
pub type Resolver = Arc<dyn Fn(String, u16) -> Resolved + Send + Sync>;

/// The operating system's resolver.
pub fn system_resolver() -> Resolver {
    Arc::new(|host, port| {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addrs.map(|addr| addr.ip()).collect())
        })
    })
}

/// What is sent: the same delivery id and body on every try, a new timestamp.
pub struct Outgoing<'a> {
    pub url: &'a str,
    pub event_kind: &'a str,
    pub delivery_id: i64,
    pub secret: &'a str,
    pub body: &'a str,
    /// Unix seconds, taken when this try starts.
    pub timestamp: i64,
}

#[derive(Clone)]
pub struct Client {
    pub policy: UrlPolicy,
    pub timeout: Duration,
    pub resolver: Resolver,
}

enum Failure {
    /// Nothing was sent: the address is not allowed.
    Refused(String),
    Failed(String),
}

fn failed(error: impl Into<String>) -> Failure {
    Failure::Failed(error.into())
}

/// The TLS settings for outbound https: the Mozilla root list, the `ring`
/// provider. Built once; a build error is reported on each try that needs it.
pub(crate) fn tls_config() -> Result<&'static Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            ClientConfig::builder_with_provider(Arc::new(default_provider()))
                .with_safe_default_protocol_versions()
                .map(|builder| {
                    Arc::new(builder.with_root_certificates(roots).with_no_client_auth())
                })
                .map_err(|err| err.to_string())
        })
        .as_ref()
        .map_err(|err| format!("TLS is not available: {err}"))
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Client {
    /// Makes one try. Never panics and never returns an error: every way it
    /// can go wrong is a [`Tried`] the caller records.
    pub async fn send(&self, out: &Outgoing<'_>) -> Tried {
        let started = Instant::now();
        let result = tokio::time::timeout(self.timeout, self.exchange(out)).await;
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let tried = |outcome, status, response: String, error: String| Tried {
            outcome,
            status,
            duration_ms,
            response,
            error,
            permanent: false,
        };
        match result {
            Err(_) => tried(
                TryOutcome::Failed,
                None,
                String::new(),
                format!("no answer within {} seconds", self.timeout.as_secs().max(1)),
            ),
            Ok(Err(Failure::Refused(reason))) => {
                tried(TryOutcome::Refused, None, String::new(), reason)
            }
            Ok(Err(Failure::Failed(reason))) => {
                tried(TryOutcome::Failed, None, String::new(), reason)
            }
            Ok(Ok((status, response))) if (200..300).contains(&status) => {
                tried(TryOutcome::Ok, Some(status), response, String::new())
            }
            Ok(Ok((status, response))) => tried(
                TryOutcome::Failed,
                Some(status),
                response,
                format!("the receiver answered HTTP {status}"),
            ),
        }
    }

    async fn exchange(&self, out: &Outgoing<'_>) -> Result<(u16, String), Failure> {
        let url = parse_url(out.url)
            .map_err(|why| failed(format!("the stored URL is not valid: {why}")))?;
        let addr = self.pick_address(&url).await?;
        if !url.https && !self.policy.plain_http_ok(&url.host) {
            return Err(Failure::Refused(
                "plain http is only allowed for localhost, allowed hosts or with --allow-insecure-webhooks".into(),
            ));
        }
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|err| failed(format!("could not connect: {err}")))?;
        // A failure here only loses a small optimisation.
        let _ = tcp.set_nodelay(true);
        let request = build_request(&url, out)?;
        if url.https {
            let name = ServerName::try_from(url.host.clone())
                .map_err(|_| failed("the host is not a valid TLS server name"))?;
            let tls = TlsConnector::from(tls_config().map_err(failed)?.clone())
                .connect(name, tcp)
                .await
                .map_err(|err| failed(format!("TLS handshake failed: {err}")))?;
            round_trip(tls, request).await
        } else {
            round_trip(tcp, request).await
        }
    }

    /// Resolves the host once and returns the address to connect to. When the
    /// host is not on the allow list, any resolved address that is private,
    /// loopback, link-local, unique-local, multicast or similar refuses the
    /// whole delivery (a name that answers with both a public and a private
    /// address is not trusted).
    async fn pick_address(&self, url: &ParsedUrl) -> Result<SocketAddr, Failure> {
        let ips: Vec<IpAddr> = match url.host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => (self.resolver)(url.host.clone(), url.port)
                .await
                .map_err(|err| failed(format!("could not resolve {}: {err}", url.host)))?,
        };
        let Some(first) = ips.first().copied() else {
            return Err(failed(format!("{} has no address", url.host)));
        };
        if !self.policy.host_allowed(&url.host) {
            for ip in &ips {
                if let Some(why) = blocked_address(*ip) {
                    return Err(Failure::Refused(format!(
                        "{} resolves to {ip}, {why}; webhooks only go to public addresses unless the owner allows the host (--webhook-allow-host)",
                        url.host
                    )));
                }
            }
        }
        Ok(SocketAddr::new(first, url.port))
    }
}

fn build_request(
    url: &ParsedUrl,
    out: &Outgoing<'_>,
) -> Result<hyper::Request<Full<Bytes>>, Failure> {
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
        .header("user-agent", "Aurora-Webhooks/1")
        .header("connection", "close")
        .header("x-aurora-event", out.event_kind)
        .header("x-aurora-delivery", out.delivery_id.to_string())
        .header("x-aurora-timestamp", out.timestamp.to_string())
        .header(
            "x-aurora-signature",
            signing::sign(out.secret, out.timestamp, out.body.as_bytes()),
        )
        .body(Full::new(Bytes::copy_from_slice(out.body.as_bytes())))
        .map_err(|err| failed(format!("could not build the request: {err}")))
}

/// Sends `request` over `stream` and returns the status and the first
/// [`RESPONSE_CAP`] bytes of the body, as text.
async fn round_trip<S>(
    stream: S,
    request: hyper::Request<Full<Bytes>>,
) -> Result<(u16, String), Failure>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| failed(format!("HTTP handshake failed: {err}")))?;
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let response = sender
        .send_request(request)
        .await
        .map_err(|err| failed(format!("the request failed: {err}")))?;
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut kept: Vec<u8> = Vec::new();
    while kept.len() < RESPONSE_CAP {
        match body.frame().await {
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    let room = RESPONSE_CAP - kept.len();
                    kept.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
            // The status is what counts; a broken body only shortens the log.
            Some(Err(_)) | None => break,
        }
    }
    let text: String = String::from_utf8_lossy(&kept)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    Ok((status, text))
}
