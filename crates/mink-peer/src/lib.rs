#![forbid(unsafe_code)]
use anyhow::{Context, Result, ensure};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{Ed25519KeyPair, KeyPair},
};
use std::{fs, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsAcceptor, TlsConnector, TlsStream,
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::*,
        server::danger::{ClientCertVerified, ClientCertVerifier},
        *,
    },
};

pub const API: &[u8] = b"mink-api/1";
pub const PAIR: &[u8] = b"mink-pair/1";
pub type PeerId = String;
pub fn random() -> String {
    let mut v = [0; 32];
    SystemRandom::new().fill(&mut v).expect("OS randomness");
    hex::encode(v)
}
pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("missing parent")?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    f.persist(path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
pub fn private(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(!m.is_symlink(), "symlink");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(m.permissions().mode() & 0o077 == 0, "unsafe permissions");
    }
    Ok(())
}

#[derive(Clone)]
pub struct LanTransport {
    pub id: PeerId,
    key: Arc<sign::CertifiedKey>,
}
pub struct AuthenticatedStream {
    pub remote_id: PeerId,
    pub io: TlsStream<TcpStream>,
}
fn peer_id(cert: &CertificateDer<'_>) -> Result<String, rustls::Error> {
    let bytes = cert.as_ref();
    if bytes.len() != 44 || !bytes.starts_with(&[48, 42, 48, 5, 6, 3, 43, 101, 112, 3, 33, 0]) {
        return Err(Error::General("expected Ed25519 SPKI".into()));
    }
    Ok(hex::encode(&bytes[12..]))
}
#[derive(Debug)]
struct Pins(Vec<PeerId>);
impl Pins {
    fn check(&self, c: &CertificateDer<'_>) -> Result<(), Error> {
        let id = peer_id(c)?;
        if self.0.contains(&id) {
            Ok(())
        } else {
            Err(Error::General("unknown peer".into()))
        }
    }
}
macro_rules! signatures {
    () => {
        fn requires_raw_public_keys(&self) -> bool {
            true
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SignatureScheme::ED25519]
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Err(Error::General("TLS 1.3 required".into()))
        }
        fn verify_tls13_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            sig: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            crypto::verify_tls13_signature_with_raw_key(
                msg,
                &SubjectPublicKeyInfoDer::from(cert.as_ref()),
                sig,
                &crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
    };
}
impl ServerCertVerifier for Pins {
    signatures!();
    fn verify_server_cert(
        &self,
        c: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check(c)?;
        Ok(ServerCertVerified::assertion())
    }
}
#[derive(Debug)]
struct Clients(Option<Pins>);
impl ClientCertVerifier for Clients {
    signatures!();
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        c: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        peer_id(c)?;
        if let Some(p) = &self.0 {
            p.check(c)?
        }
        Ok(ClientCertVerified::assertion())
    }
}
impl LanTransport {
    pub fn load(dir: &Path) -> Result<Self> {
        if !dir.try_exists()? {
            let mut b = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(dir)?;
        }
        private(dir)?;
        let p = dir.join("node.key");
        if !p.try_exists()? {
            ensure!(!dir.join("peers.json").try_exists()?, "missing identity");
            let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| anyhow::anyhow!("key generation"))?;
            save(&p, doc.as_ref())?;
        }
        private(&p)?;
        let bytes = fs::read(p)?;
        let kp =
            Ed25519KeyPair::from_pkcs8(&bytes).map_err(|_| anyhow::anyhow!("invalid identity"))?;
        let key = crypto::ring::sign::any_supported_type(&PrivatePkcs8KeyDer::from(bytes).into())?;
        let cert =
            CertificateDer::from(key.public_key().context("no public key")?.as_ref().to_vec());
        Ok(Self {
            id: hex::encode(kp.public_key().as_ref()),
            key: Arc::new(sign::CertifiedKey::new(vec![cert], key)),
        })
    }
    pub async fn dial(
        &self,
        addr: SocketAddr,
        id: &str,
        pair: bool,
    ) -> Result<AuthenticatedStream> {
        let mut c = ClientConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
            .with_protocol_versions(&[&version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pins(vec![id.to_owned()])))
            .with_client_cert_resolver(Arc::new(client::AlwaysResolvesClientRawPublicKeys::new(
                self.key.clone(),
            )));
        let protocol = if pair { PAIR } else { API };
        c.alpn_protocols = vec![protocol.to_vec()];
        c.resumption = client::Resumption::disabled();
        let stream = tokio::time::timeout(Duration::from_secs(5), async {
            TlsConnector::from(Arc::new(c))
                .connect(
                    ServerName::IpAddress(addr.ip().into()),
                    TcpStream::connect(addr).await?,
                )
                .await
        })
        .await??;
        authenticated(stream.into(), protocol)
    }
    pub async fn accept(
        &self,
        stream: TcpStream,
        allowed: Option<Vec<PeerId>>,
    ) -> Result<AuthenticatedStream> {
        let protocol = if allowed.is_none() { PAIR } else { API };
        let mut c = ServerConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
            .with_protocol_versions(&[&version::TLS13])?
            .with_client_cert_verifier(Arc::new(Clients(allowed.map(Pins))))
            .with_cert_resolver(Arc::new(server::AlwaysResolvesServerRawPublicKeys::new(
                self.key.clone(),
            )));
        c.alpn_protocols = vec![protocol.to_vec()];
        c.send_tls13_tickets = 0;
        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            TlsAcceptor::from(Arc::new(c)).accept(stream),
        )
        .await??;
        authenticated(stream.into(), protocol)
    }
}
fn authenticated(io: TlsStream<TcpStream>, protocol: &[u8]) -> Result<AuthenticatedStream> {
    let conn = io.get_ref().1;
    ensure!(conn.alpn_protocol() == Some(protocol), "protocol mismatch");
    let remote_id = peer_id(
        conn.peer_certificates()
            .and_then(|c| c.first())
            .context("missing identity")?,
    )?;
    Ok(AuthenticatedStream { remote_id, io })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pinned_mutual_tls() -> Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let x = LanTransport::load(&a.path().join("peer"))?;
        let y = LanTransport::load(&b.path().join("peer"))?;
        assert_eq!(x.id, LanTransport::load(&a.path().join("peer"))?.id);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        for valid in [true, false] {
            let (client, server) = tokio::join!(
                x.dial(l.local_addr()?, if valid { &y.id } else { &x.id }, false),
                async {
                    y.accept(l.accept().await.unwrap().0, Some(vec![x.id.clone()]))
                        .await
                }
            );
            if valid {
                assert_eq!(client?.remote_id, y.id);
                assert_eq!(server?.remote_id, x.id)
            } else {
                assert!(client.is_err());
                assert!(server.is_err())
            }
        }
        Ok(())
    }
}

mod hub;
pub use hub::*;
