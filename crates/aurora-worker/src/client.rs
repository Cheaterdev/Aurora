//! One JSON request to the server, over https (or plain http where the
//! address allows it). The worker makes few requests, so each has its own
//! connection.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::address::ServerAddress;

/// The longest one request may take, unless the caller says otherwise.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

/// A request that never got an answer: it may or may not have been applied,
/// so it is safe to repeat only with the same request id.
#[derive(Debug)]
pub(crate) struct NoAnswer(pub(crate) String);

fn tls_config() -> Result<&'static Arc<ClientConfig>, NoAnswer> {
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
        .map_err(|err| NoAnswer(format!("TLS is not available: {err}")))
}

/// Sends `body` with `POST` to `path` (under the address's base) and returns
/// the status and the answer's text.
pub(crate) async fn post_json(
    server: &ServerAddress,
    path: &str,
    body: &serde_json::Value,
    request_id: Option<&str>,
) -> Result<(u16, String), NoAnswer> {
    send(server, path, body, request_id, None, TIMEOUT).await
}

/// [`post_json`] with the worker key and a time limit of the caller's.
pub(crate) async fn send(
    server: &ServerAddress,
    path: &str,
    body: &serde_json::Value,
    request_id: Option<&str>,
    key: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), NoAnswer> {
    match tokio::time::timeout(timeout, exchange(server, path, body, request_id, key)).await {
        Ok(result) => result,
        Err(_) => Err(NoAnswer(format!(
            "no answer from {server} within {} seconds",
            timeout.as_secs()
        ))),
    }
}

async fn exchange(
    server: &ServerAddress,
    path: &str,
    body: &serde_json::Value,
    request_id: Option<&str>,
    key: Option<&str>,
) -> Result<(u16, String), NoAnswer> {
    let mut request = hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("{}{path}", server.base))
        .header("host", server.host_header())
        .header("content-type", "application/json")
        .header(
            "user-agent",
            concat!("aurora-worker/", env!("CARGO_PKG_VERSION")),
        )
        .header("connection", "close");
    if let Some(id) = request_id {
        request = request.header("idempotency-key", id);
    }
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let request = request
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(|err| NoAnswer(format!("could not build the request: {err}")))?;
    deliver(server, request).await
}

/// `GET` of `path` (under the address's base), without a key; the status.
pub(crate) async fn get_status(
    server: &ServerAddress,
    path: &str,
    timeout: Duration,
) -> Result<u16, NoAnswer> {
    let request = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(format!("{}{path}", server.base))
        .header("host", server.host_header())
        .header(
            "user-agent",
            concat!("aurora-worker/", env!("CARGO_PKG_VERSION")),
        )
        .header("connection", "close")
        .body(Full::new(Bytes::new()))
        .map_err(|err| NoAnswer(format!("could not build the request: {err}")))?;
    match tokio::time::timeout(timeout, deliver(server, request)).await {
        Ok(result) => result.map(|(status, _)| status),
        Err(_) => Err(NoAnswer(format!(
            "no answer from {server} within {} seconds",
            timeout.as_secs()
        ))),
    }
}

async fn deliver(
    server: &ServerAddress,
    request: hyper::Request<Full<Bytes>>,
) -> Result<(u16, String), NoAnswer> {
    let tcp = TcpStream::connect((server.host.as_str(), server.port))
        .await
        .map_err(|err| NoAnswer(format!("could not connect to {server}: {err}")))?;
    if server.https {
        let name = ServerName::try_from(server.host.clone())
            .map_err(|_| NoAnswer(format!("{} is not a valid TLS server name", server.host)))?;
        let tls = TlsConnector::from(tls_config()?.clone())
            .connect(name, tcp)
            .await
            .map_err(|err| NoAnswer(format!("TLS with {server} failed: {err}")))?;
        round_trip(tls, request).await
    } else {
        round_trip(tcp, request).await
    }
}

async fn round_trip<S>(
    stream: S,
    request: hyper::Request<Full<Bytes>>,
) -> Result<(u16, String), NoAnswer>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| NoAnswer(format!("HTTP handshake failed: {err}")))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let result = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|err| NoAnswer(format!("the request failed: {err}")))?;
        let status = response.status().as_u16();
        let bytes = Limited::new(response.into_body(), MAX_ANSWER_BYTES)
            .collect()
            .await
            .map_err(|err| NoAnswer(format!("the answer could not be read: {err}")))?
            .to_bytes();
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }
    .await;
    driver.abort();
    result
}
