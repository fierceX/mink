use crate::transport::DialError;
use anyhow::{Context, Result, ensure};
use aws_lc_rs::{
    rand::{SecureRandom, SystemRandom},
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use std::{
    fs,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};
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
pub const API_MUX: &[u8] = b"mink-api-mux/1";
pub const PAIR: &[u8] = b"mink-pair/1";

pub type PeerId = String;

pub fn random() -> String {
    let mut v = [0; 32];
    SystemRandom::new().fill(&mut v).expect("OS randomness");
    hex::encode(v)
}

pub fn is_valid_peer_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn format_fingerprint(id: &str) -> String {
    let upper = id.to_ascii_uppercase();
    upper
        .as_bytes()
        .chunks(4)
        .filter_map(|c| std::str::from_utf8(c).ok())
        .collect::<Vec<_>>()
        .join(" ")
}

fn stage(dir: &Path, data: &[u8]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    Ok(f)
}

#[cfg(unix)]
fn tolerate_unsupported_dir_sync(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        other => other.map_err(anyhow::Error::from),
    }
}

fn sync_parent(_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir = fs::File::open(_dir)?;
        tolerate_unsupported_dir_sync(dir.sync_all())?;
    }
    Ok(())
}

pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing parent")?;
    stage(dir, data)?.persist(path)?;
    sync_parent(dir)
}

pub(crate) fn save_pairing(path: &Path, data: &[u8]) -> Result<()> {
    replace_pairing(path, data, sync_parent)
}

fn replace_pairing(path: &Path, data: &[u8], sync: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("missing parent")?;
    // An enabled hub has already persisted its settings. Prepare rollback
    // before replacing them so even a full volume needs no new file data.
    let previous = stage(dir, &fs::read(path)?)?;
    stage(dir, data)?.persist(path)?;
    if let Err(error) = sync(dir) {
        previous
            .persist(path)
            .context("could not restore previous peer settings")?;
        sync_parent(dir).context("peer settings rollback sync unconfirmed")?;
        return Err(error);
    }
    Ok(())
}

#[test]
fn pairing_sync_failure_restores_previous_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("peers.json");
    save(&path, b"previous")?;
    let result = replace_pairing(&path, b"candidate", |_| {
        assert_eq!(fs::read(&path)?, b"candidate");
        anyhow::bail!("injected directory sync failure")
    });
    assert!(result.is_err());
    assert_eq!(fs::read(path)?, b"previous");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unsupported_dir_sync_is_tolerated() {
    for kind in [
        std::io::ErrorKind::InvalidInput,
        std::io::ErrorKind::Unsupported,
    ] {
        assert!(
            tolerate_unsupported_dir_sync(Err(std::io::Error::new(kind, "unsupported"))).is_ok()
        );
    }
    assert!(tolerate_unsupported_dir_sync(Err(std::io::Error::other("real io failure"))).is_err());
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

fn peer_id_from_cert(cert: &CertificateDer<'_>) -> Result<String, rustls::Error> {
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
        let id = peer_id_from_cert(c)?;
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
                &crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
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
        peer_id_from_cert(c)?;
        if let Some(p) = &self.0 {
            p.check(c)?
        }
        Ok(ClientCertVerified::assertion())
    }
}

#[derive(Clone)]
pub struct PeerIdentity {
    pub id: PeerId,
    key: Arc<sign::CertifiedKey>,
    keypair: Arc<Ed25519KeyPair>,
}

impl PeerIdentity {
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
        let key =
            crypto::aws_lc_rs::sign::any_supported_type(&PrivatePkcs8KeyDer::from(bytes).into())?;
        let cert =
            CertificateDer::from(key.public_key().context("no public key")?.as_ref().to_vec());
        Ok(Self {
            id: hex::encode(kp.public_key().as_ref()),
            key: Arc::new(sign::CertifiedKey::new(vec![cert], key)),
            keypair: Arc::new(kp),
        })
    }

    pub fn id(&self) -> &PeerId {
        &self.id
    }

    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.keypair.sign(msg).as_ref().to_vec()
    }

    pub fn verify(peer_id: &str, msg: &[u8], sig: &[u8]) -> Result<()> {
        ensure!(is_valid_peer_id(peer_id), "invalid peer id");
        let pk = hex::decode(peer_id)?;
        UnparsedPublicKey::new(&ED25519, &pk)
            .verify(msg, sig)
            .map_err(|_| anyhow::anyhow!("invalid signature"))
    }

    pub async fn client_handshake<S>(
        &self,
        io: S,
        expected_peer: &str,
        alpn: &[u8],
        timeout: Duration,
    ) -> std::result::Result<(PeerId, TlsStream<S>), DialError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut c =
            ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
                .with_protocol_versions(&[&version::TLS13])
                .map_err(|e| DialError::Protocol(e.to_string()))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Pins(vec![expected_peer.to_owned()])))
                .with_client_cert_resolver(Arc::new(
                    client::AlwaysResolvesClientRawPublicKeys::new(self.key.clone()),
                ));
        c.alpn_protocols = vec![alpn.to_vec()];
        c.resumption = client::Resumption::disabled();
        let server_name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::UNSPECIFIED).into());
        let stream = tokio::time::timeout(
            timeout,
            TlsConnector::from(Arc::new(c)).connect(server_name, io),
        )
        .await
        .map_err(|e| DialError::Unreachable(format!("TLS handshake timeout: {e}")))?
        .map_err(classify_tls_io_error)?;
        let stream: TlsStream<S> = stream.into();
        let remote_id = extract_authenticated(&stream, &[alpn])?;
        Ok((remote_id, stream))
    }

    pub async fn server_handshake<S>(
        &self,
        io: S,
        allowed: Option<Vec<PeerId>>,
        alpn: &[u8],
        timeout: Duration,
    ) -> std::result::Result<(PeerId, TlsStream<S>), DialError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.server_handshake_multi_alpn(io, allowed, &[alpn], timeout)
            .await
            .map(|(id, _, stream)| (id, stream))
    }

    pub async fn server_handshake_multi_alpn<S>(
        &self,
        io: S,
        allowed: Option<Vec<PeerId>>,
        alpns: &[&[u8]],
        timeout: Duration,
    ) -> std::result::Result<(PeerId, Vec<u8>, TlsStream<S>), DialError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut c =
            ServerConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
                .with_protocol_versions(&[&version::TLS13])
                .map_err(|e| DialError::Protocol(e.to_string()))?
                .with_client_cert_verifier(Arc::new(Clients(allowed.map(Pins))))
                .with_cert_resolver(Arc::new(server::AlwaysResolvesServerRawPublicKeys::new(
                    self.key.clone(),
                )));
        c.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();
        c.send_tls13_tickets = 0;
        let stream = tokio::time::timeout(timeout, TlsAcceptor::from(Arc::new(c)).accept(io))
            .await
            .map_err(|e| DialError::Unreachable(format!("TLS accept timeout: {e}")))?
            .map_err(classify_tls_io_error)?;
        let stream: TlsStream<S> = stream.into();
        let remote_id = extract_authenticated(&stream, alpns)?;
        let negotiated = stream
            .get_ref()
            .1
            .alpn_protocol()
            .ok_or_else(|| DialError::Protocol("missing ALPN".into()))?
            .to_vec();
        Ok((remote_id, negotiated, stream))
    }

    pub fn export_keying_material<S>(
        io: &TlsStream<S>,
        label: &[u8],
        context: Option<&[u8]>,
    ) -> Result<[u8; 8]> {
        match io {
            TlsStream::Client(c) => c
                .get_ref()
                .1
                .export_keying_material([0u8; 8], label, context),
            TlsStream::Server(s) => s
                .get_ref()
                .1
                .export_keying_material([0u8; 8], label, context),
        }
        .map_err(Into::into)
    }
}

fn classify_tls_io_error(err: std::io::Error) -> DialError {
    if let Some(tls_err) = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        return match tls_err {
            rustls::Error::InvalidCertificate(_)
            | rustls::Error::DecryptError
            | rustls::Error::General(_) => DialError::IdentityMismatch(tls_err.to_string()),
            rustls::Error::NoApplicationProtocol
            | rustls::Error::InappropriateHandshakeMessage { .. }
            | rustls::Error::InappropriateMessage { .. }
            | rustls::Error::InvalidMessage(_)
            | rustls::Error::PeerMisbehaved(_) => DialError::Protocol(tls_err.to_string()),
            other => DialError::Protocol(other.to_string()),
        };
    }
    DialError::Protocol(err.to_string())
}

fn extract_authenticated<S>(
    stream: &TlsStream<S>,
    expected_alpns: &[&[u8]],
) -> Result<PeerId, DialError> {
    let (_, conn) = stream.get_ref();
    let negotiated = conn.alpn_protocol();
    if !negotiated.is_some_and(|proto| expected_alpns.contains(&proto)) {
        return Err(DialError::Protocol("protocol mismatch".into()));
    }
    let cert = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| DialError::IdentityMismatch("missing identity".into()))?;
    peer_id_from_cert(cert).map_err(|e| DialError::IdentityMismatch(e.to_string()))
}
