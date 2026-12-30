//! Encrypts the connections between the servers, if the cluster has certificates. Both sides
//! show one, so nobody else can take part, or listen.

use std::fmt::{Debug, Display};
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::http::Uri;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::TokioIo;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::transport;
use crate::config::Certificates;

/// The servers of a cluster always run nearly the same version, so nothing older is needed.
const VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// How long both sides may take to agree on a key. Less than any request waits, so that a
/// request that has certainly not been sent is recognised as such.
const GREETING: Duration = Duration::from_secs(3);

/// Servers try again all the time, so the same problem would fill the log.
const BETWEEN_COMPLAINTS: Duration = Duration::from_secs(10);

/// What this server needs to prove who it is, and to check the others.
#[derive(Clone)]
pub struct Identity {
    connector: TlsConnector,
    acceptor: TlsAcceptor,
}

impl Identity {
    /// Reads the files. If this server has an address, also checks what the other servers will
    /// check, because an explanation now is better than a server that nobody talks to.
    pub fn load(files: &Certificates, address: Option<&str>) -> anyhow::Result<Self> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for certificate in read_certificates(&files.authority)? {
            roots
                .add(certificate)
                .with_context(|| format!("can't use {}", files.authority.display()))?;
        }
        let roots = Arc::new(roots);
        let chain = read_certificates(&files.certificate)?;
        let key = PrivateKeyDer::from_pem_file(&files.key)
            .with_context(|| format!("can't read a key from {}", files.key.display()))?;

        let servers =
            WebPkiServerVerifier::builder_with_provider(Arc::clone(&roots), Arc::clone(&provider))
                .build()?;
        let clients =
            WebPkiClientVerifier::builder_with_provider(roots, Arc::clone(&provider)).build()?;
        if let Some(address) = address {
            let (own, intermediates) = chain.split_first().context("there is no certificate")?;
            let now = UnixTime::now();
            servers
                .verify_server_cert(own, intermediates, &server_name(address)?, &[], now)
                .and_then(|_| clients.verify_client_cert(own, intermediates, now))
                .with_context(|| {
                    let file = files.certificate.display();
                    format!("the other servers wouldn't accept {file} from {address}")
                })?;
        }

        let wrong_key = || {
            let (key, certificate) = (files.key.display(), files.certificate.display());
            format!("can't use the key {key} with {certificate}")
        };
        let client = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(VERSIONS)?
            .with_webpki_verifier(servers)
            .with_client_auth_cert(chain.clone(), key.clone_key())
            .with_context(wrong_key)?;
        let server = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(VERSIONS)?
            .with_client_cert_verifier(clients)
            .with_single_cert(chain, key)
            .with_context(wrong_key)?;
        Ok(Self {
            connector: Arc::new(client).into(),
            acceptor: Arc::new(server).into(),
        })
    }
}

fn read_certificates(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .with_context(|| format!("can't read certificates from {}", path.display()))?;
    anyhow::ensure!(
        !certificates.is_empty(),
        "there is no certificate in {}",
        path.display()
    );
    Ok(certificates)
}

/// The part of an address that has to be in the certificate.
fn server_name(address: &str) -> io::Result<ServerName<'static>> {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(host.to_owned())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// A connection, encrypted or not.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Connection for Box<dyn Stream> {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

/// Logs problems, but not all of them.
#[derive(Clone, Default)]
struct Complaints(Arc<Mutex<Option<Instant>>>);

impl Complaints {
    fn add(&self, who: impl Display, problem: &io::Error) {
        let mut latest = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if latest.is_none_or(|latest| latest.elapsed() > BETWEEN_COMPLAINTS) {
            *latest = Some(Instant::now());
            tracing::warn!("no encrypted connection {who}: {problem}");
        } else {
            tracing::debug!("no encrypted connection {who}: {problem}");
        }
    }
}

async fn greet<T>(greeting: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(GREETING, greeting)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// Connects to other servers. With an identity, everything is encrypted, whatever the URL says.
#[derive(Clone)]
pub struct Connector {
    inner: transport::Connector,
    identity: Option<Identity>,
    complaints: Complaints,
}

impl Connector {
    pub fn new(inner: transport::Connector, identity: Option<Identity>) -> Self {
        Self {
            inner,
            identity,
            complaints: Complaints::default(),
        }
    }
}

impl tower_service::Service<Uri> for Connector {
    type Response = TokioIo<Box<dyn Stream>>;
    type Error = axum::BoxError;
    type Future =
        Pin<Box<dyn Future<Output = Result<TokioIo<Box<dyn Stream>>, axum::BoxError>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), axum::BoxError>> {
        self.inner.poll_ready(context).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let address = uri.authority().map(ToString::to_string).unwrap_or_default();
        let connecting = self.inner.call(uri);
        let identity = self.identity.clone();
        let complaints = self.complaints.clone();
        Box::pin(async move {
            let stream = connecting.await?.into_inner();
            let Some(identity) = identity else {
                return Ok(TokioIo::new(Box::new(stream) as Box<dyn Stream>));
            };
            let greeting = identity.connector.connect(server_name(&address)?, stream);
            match greet(greeting).await {
                Ok(stream) => Ok(TokioIo::new(Box::new(stream) as Box<dyn Stream>)),
                Err(error) => {
                    complaints.add(format_args!("to {address}"), &error);
                    Err(error.into())
                }
            }
        })
    }
}

/// A connection that is ready, and where it comes from.
type Accepted<A> = (Box<dyn Stream>, A);

/// Accepts connections. With an identity, only those of servers with a certificate.
pub struct Listener<L: axum::serve::Listener> {
    inner: L,
    identity: Option<Identity>,
    /// Connections that aren't ready yet. The others don't wait for them.
    greetings: JoinSet<Option<Accepted<L::Addr>>>,
    complaints: Complaints,
}

impl<L: axum::serve::Listener> Listener<L> {
    pub fn new(inner: L, identity: Option<Identity>) -> Self {
        Self {
            inner,
            identity,
            greetings: JoinSet::new(),
            complaints: Complaints::default(),
        }
    }
}

impl<L: axum::serve::Listener<Addr: Debug>> axum::serve::Listener for Listener<L> {
    type Io = Box<dyn Stream>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            tokio::select! {
                (stream, address) = self.inner.accept() => {
                    let Some(identity) = &self.identity else {
                        return (Box::new(stream), address);
                    };
                    let greeting = identity.acceptor.accept(stream);
                    let complaints = self.complaints.clone();
                    self.greetings.spawn(async move {
                        match greet(greeting).await {
                            Ok(stream) => Some((Box::new(stream) as Box<dyn Stream>, address)),
                            Err(error) => {
                                complaints.add(format_args!("from {address:?}"), &error);
                                None
                            }
                        }
                    });
                }
                Some(greeted) = self.greetings.join_next() => {
                    if let Ok(Some(accepted)) = greeted {
                        return accepted;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
#[path = "../../tests/cucumber/authority.rs"]
mod authority;

#[cfg(test)]
mod tests {
    use axum::serve::Listener as _;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::authority::Authority;
    use super::*;

    fn identity(
        authority: &Authority,
        directory: &TempDir,
        host: &str,
    ) -> anyhow::Result<Identity> {
        let [authority, certificate, key] = authority.issue(directory.path(), host, false);
        let files = Certificates {
            authority,
            certificate,
            key,
        };
        Identity::load(&files, Some("127.0.0.1:4000"))
    }

    /// Starts a server that sends back the first five bytes of each connection.
    async fn echo(identity: Identity) -> String {
        let inner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = inner.local_addr().unwrap().to_string();
        let mut listener = Listener::new(inner, Some(identity));
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await;
                let mut data = [0; 5];
                stream.read_exact(&mut data).await.unwrap();
                stream.write_all(&data).await.unwrap();
                stream.flush().await.unwrap();
            }
        });
        address
    }

    async fn ask(identity: &Identity, address: &str) -> io::Result<[u8; 5]> {
        let stream = TcpStream::connect(address).await?;
        let mut stream = identity
            .connector
            .connect(server_name(address)?, stream)
            .await?;
        stream.write_all(b"hello").await?;
        let mut data = [0; 5];
        stream.read_exact(&mut data).await?;
        Ok(data)
    }

    #[tokio::test]
    async fn silent_connections_dont_hold_up_others() {
        let directory = TempDir::new().unwrap();
        let identity = identity(&Authority::new(), &directory, "127.0.0.1").unwrap();
        let address = echo(identity.clone()).await;
        let mut silent = Vec::new();
        for _ in 0..20 {
            silent.push(TcpStream::connect(&address).await.unwrap());
        }
        let answer = timeout(Duration::from_secs(2), ask(&identity, &address)).await;
        assert_eq!(&answer.expect("it had to wait").unwrap(), b"hello");

        // They are closed after a while.
        let end = timeout(GREETING * 2, silent[0].read(&mut [0; 1])).await;
        assert!(matches!(end.expect("it is still open"), Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn both_sides_need_the_same_authority() {
        let (ours, theirs) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let ours = identity(&Authority::new(), &ours, "127.0.0.1").unwrap();
        let theirs = identity(&Authority::new(), &theirs, "127.0.0.1").unwrap();
        let address = echo(ours.clone()).await;
        assert!(ask(&ours, &address).await.is_ok());
        assert!(ask(&theirs, &address).await.is_err());

        // It isn't enough that one side is satisfied.
        let mixed = Identity {
            connector: ours.connector.clone(),
            acceptor: theirs.acceptor.clone(),
        };
        assert!(ask(&ours, &echo(mixed).await).await.is_err());
        let anonymous =
            rustls::ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_protocol_versions(VERSIONS)
                .unwrap()
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth();
        let anonymous = Identity {
            connector: Arc::new(anonymous).into(),
            ..ours
        };
        assert!(ask(&anonymous, &address).await.is_err());
    }

    #[test]
    fn names_are_hosts_without_a_port() {
        for (address, name) in [
            ("10.0.0.1:4000", "10.0.0.1"),
            ("[::1]:4000", "::1"),
            ("example.org:4000", "example.org"),
        ] {
            assert_eq!(server_name(address).unwrap().to_str(), name);
        }
    }
}
