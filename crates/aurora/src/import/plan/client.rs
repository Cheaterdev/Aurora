//! The reader's HTTP side: GET requests with the API key, rate limits and size
//! caps. Nothing here prints the key or a response body.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aurora_store::webhooks::{ParsedUrl, parse_url};
use http_body_util::{BodyExt, Empty};
use hyper::header::HeaderValue;
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// The largest single answer accepted.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// The most that all answers of one export may add up to: the bundle is built
/// in memory.
const MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);
/// Tries of one request that keeps being rate limited.
const MAX_TRIES: u32 = 6;
const MAX_WAIT_SECONDS: u64 = 120;

pub struct Client {
    url: ParsedUrl,
    /// The path of the base URL without a trailing slash.
    prefix: String,
    key: HeaderValue,
    received: usize,
    /// Requests that had to wait because of a rate limit.
    pub waited: u64,
}

struct Answer {
    status: u16,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

impl Client {
    pub fn new(base: &str, token: &str, allow_http: bool) -> Result<Self> {
        let url = parse_url(base).map_err(|why| anyhow!("--url: {why}"))?;
        if url.path_and_query.contains('?') {
            bail!("--url may not have a query");
        }
        let loopback = url.host == "localhost"
            || url
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !url.https && !loopback && !allow_http {
            bail!(
                "--url is plain http to another machine, which would send the token \
                 unencrypted; use https or pass --allow-http"
            );
        }
        let mut key = HeaderValue::from_str(token)
            .map_err(|_| anyhow!("the token holds characters an HTTP header cannot carry"))?;
        key.set_sensitive(true);
        Ok(Self {
            prefix: url.path_and_query.trim_end_matches('/').to_string(),
            url,
            key,
            received: 0,
            waited: 0,
        })
    }

    /// Reads `path` (with its query) below the base URL as JSON. A `429`, or a
    /// `503` that says when to come back, is waited out.
    pub async fn get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        let call = format!("GET {path}");
        let mut tries = 0;
        loop {
            tries += 1;
            let answer = tokio::time::timeout(TIMEOUT, self.exchange(path))
                .await
                .map_err(|_| anyhow!("{call}: no answer within {} seconds", TIMEOUT.as_secs()))?
                .with_context(|| call.clone())?;
            match answer.status {
                200 => {
                    self.received += answer.body.len();
                    if self.received > MAX_TOTAL_BYTES {
                        bail!(
                            "{call}: the project is larger than the {} MiB this reader holds",
                            MAX_TOTAL_BYTES >> 20
                        );
                    }
                    // serde's message can quote the value it choked on.
                    return serde_json::from_slice(&answer.body).map_err(|err| {
                        anyhow!(
                            "{call}: the answer is not in the expected shape (line {}, column {})",
                            err.line(),
                            err.column()
                        )
                    });
                }
                status @ (429 | 503) if status == 429 || answer.retry_after.is_some() => {
                    let wait = answer.retry_after.unwrap_or(1 << tries);
                    if tries >= MAX_TRIES || wait > MAX_WAIT_SECONDS {
                        bail!(
                            "{call} answered HTTP {status} {tries} times (asked to wait \
                             {wait} seconds); try again later"
                        );
                    }
                    self.waited += 1;
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                401 => bail!("{call} answered HTTP 401 (unauthorized): check the token"),
                403 => bail!(
                    "{call} answered HTTP 403 (forbidden): the token's user may not read this"
                ),
                404 => bail!(
                    "{call} answered HTTP 404 (not found): check --url and --project, or it \
                     was deleted while being read"
                ),
                status => bail!("{call} answered HTTP {status}"),
            }
        }
    }

    async fn exchange(&self, path: &str) -> Result<Answer> {
        let tcp = TcpStream::connect((self.url.host.as_str(), self.url.port))
            .await
            .context("could not connect")?;
        if self.url.https {
            let name = ServerName::try_from(self.url.host.clone())
                .context("the host is not a valid TLS server name")?;
            let config = crate::webhooks::send::tls_config().map_err(|why| anyhow!(why))?;
            let tls = TlsConnector::from(Arc::clone(config))
                .connect(name, tcp)
                .await
                .context("TLS handshake failed")?;
            self.round_trip(tls, path).await
        } else {
            self.round_trip(tcp, path).await
        }
    }

    async fn round_trip<S>(&self, stream: S, path: &str) -> Result<Answer>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let default_port = if self.url.https { 443 } else { 80 };
        let mut host = if self.url.host.contains(':') {
            format!("[{}]", self.url.host)
        } else {
            self.url.host.clone()
        };
        if self.url.port != default_port {
            host = format!("{host}:{}", self.url.port);
        }
        let request = hyper::Request::builder()
            .uri(format!("{}{path}", self.prefix))
            .header("host", host)
            .header("accept", "application/json")
            .header("user-agent", "Aurora-Import/1")
            .header("connection", "close")
            .header("x-api-key", self.key.clone())
            .body(Empty::<bytes::Bytes>::new())
            .context("could not build the request")?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .context("HTTP handshake failed")?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let _driver = Abort(driver);
        let response = sender
            .send_request(request)
            .await
            .context("the request failed")?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let mut body = Vec::new();
        // Only a successful answer's body is used.
        if status == 200 {
            let mut frames = response.into_body();
            while let Some(frame) = frames.frame().await {
                if let Ok(data) = frame.context("the answer broke off")?.into_data() {
                    if body.len() + data.len() > MAX_RESPONSE_BYTES {
                        bail!("the answer is larger than {} MiB", MAX_RESPONSE_BYTES >> 20);
                    }
                    body.extend_from_slice(&data);
                }
            }
        }
        Ok(Answer {
            status,
            retry_after,
            body,
        })
    }
}

struct Abort(tokio::task::JoinHandle<()>);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}
