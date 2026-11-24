//! Optional TLS: loads a PEM certificate chain and private key and wraps the
//! listening socket so the server speaks HTTPS on it.
//!
//! The certificate is read once at start-up; a renewed certificate is picked
//! up by restarting the server. Nothing from the key file is ever put in an
//! error message or a log line.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::server::TlsStream;

/// A client that has not finished the handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections that may be mid-handshake at once.
const MAX_HANDSHAKES: usize = 256;

/// Builds the acceptor for `cert` (a PEM chain, server certificate first) and
/// `key` (PEM, PKCS#8, PKCS#1 or SEC1).
pub fn load_acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    let chain = CertificateDer::pem_file_iter(cert)
        .map_err(|err| pem_error("certificate", cert, &err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| pem_error("certificate", cert, &err))?;
    if chain.is_empty() {
        bail!("{} contains no PEM certificate", cert.display());
    }
    let key =
        PrivateKeyDer::from_pem_file(key).map_err(|err| pem_error("private key", key, &err))?;
    let provider = Arc::new(default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("the TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate and the private key do not belong together or are not usable")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// The parser's own message can quote a line of the file, which for a key is
/// key material; only the kind of failure is reported.
fn pem_error(what: &str, path: &Path, err: &rustls_pki_types::pem::Error) -> anyhow::Error {
    match err {
        rustls_pki_types::pem::Error::Io(io) => {
            anyhow::anyhow!(
                "cannot read the TLS {what} file {}: {}",
                path.display(),
                io.kind()
            )
        }
        rustls_pki_types::pem::Error::NoItemsFound => {
            anyhow::anyhow!("{} contains no PEM {what}", path.display())
        }
        _ => anyhow::anyhow!("{} is not a valid PEM {what} file", path.display()),
    }
}

/// A connection that is either plain TCP or TLS.
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Conn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Conn::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Conn::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Conn::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Conn::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Conn::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Conn::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Conn::Tls(stream) => Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Conn::Plain(stream) => stream.is_write_vectored(),
            Conn::Tls(stream) => stream.is_write_vectored(),
        }
    }
}

/// The server's listening socket, with TLS when an acceptor is given. Handshakes
/// run in their own tasks so a slow client cannot hold up the others.
pub struct SecureListener {
    local: SocketAddr,
    inner: Inner,
}

enum Inner {
    Plain(TcpListener),
    Tls {
        ready: mpsc::Receiver<(Conn, SocketAddr)>,
        accepting: JoinHandle<()>,
    },
}

impl Drop for SecureListener {
    fn drop(&mut self) {
        if let Inner::Tls { accepting, .. } = &self.inner {
            accepting.abort();
        }
    }
}

impl SecureListener {
    pub fn new(listener: TcpListener, tls: Option<TlsAcceptor>) -> io::Result<Self> {
        let local = listener.local_addr()?;
        let inner = match tls {
            None => Inner::Plain(listener),
            Some(acceptor) => {
                let (send, ready) = mpsc::channel(MAX_HANDSHAKES);
                let accepting = tokio::spawn(accept_tls(listener, acceptor, send));
                Inner::Tls { ready, accepting }
            }
        };
        Ok(SecureListener { local, inner })
    }
}

/// An error that concerns one connection is skipped; anything else (out of
/// file handles, say) is retried after a pause.
async fn accept_tcp(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(accepted) => return accepted,
            Err(err) => {
                if !matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) {
                    tracing::warn!(error = %err, "accepting a connection failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn accept_tls(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    ready: mpsc::Sender<(Conn, SocketAddr)>,
) {
    let slots = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    loop {
        let (stream, peer) = accept_tcp(&listener).await;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            // Too many half-open handshakes: refuse this one.
            continue;
        };
        let acceptor = acceptor.clone();
        let ready = ready.clone();
        tokio::spawn(async move {
            let shaken = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await;
            drop(slot);
            match shaken {
                Ok(Ok(tls)) => {
                    let _ = ready.send((Conn::Tls(Box::new(tls)), peer)).await;
                }
                Ok(Err(err)) => tracing::debug!(error = %err, "TLS handshake failed"),
                Err(_) => tracing::debug!("TLS handshake timed out"),
            }
        });
    }
}

impl axum::serve::Listener for SecureListener {
    type Io = Conn;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match &mut self.inner {
            Inner::Plain(listener) => {
                let (stream, peer) = accept_tcp(listener).await;
                (Conn::Plain(stream), peer)
            }
            Inner::Tls { ready, .. } => match ready.recv().await {
                Some(accepted) => accepted,
                // The accepting task only ends if it is aborted, which happens on drop.
                None => std::future::pending().await,
            },
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}
