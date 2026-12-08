use std::ffi::OsString;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::Router;
use camino::{Utf8Path, Utf8PathBuf};
use http_utils::tls_certs::ReloadingCertificateResolver;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::{RootCertStore, ServerConfig, server::WebPkiClientVerifier};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

const RUNTIME_PREWARM_DIRECTORY: &str = "/neonvm/runtime";
const RUNTIME_PREWARM_LISTENER: &str = "dsga-prewarm-listener.json";
const RUNTIME_PREWARM_GATEWAY_CA: &str = "dsga-prewarm-gateway-ca.crt";
const RUNTIME_PREWARM_PAGESERVER_CA: &str = "dsga-prewarm-page-ca.crt";
const MANAGED_TLS_DIRECTORY: &str = "/run/neon/management";
pub(crate) const PREWARM_PAGESTREAM_CA_ENV: &str = "NEON_DSG_PREWARM_CA_FILE";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimePrewarmListener {
    protocol_version: u32,
    port: u16,
}

fn runtime_listener(directory: &Path) -> Result<Option<RuntimePrewarmListener>> {
    use std::io::Read;

    let file = match std::fs::File::open(directory.join(RUNTIME_PREWARM_LISTENER)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("opening sealed prewarm listener settings"),
    };
    let mut bytes = Vec::new();
    file.take(129).read_to_end(&mut bytes).context("reading sealed prewarm listener settings")?;
    ensure!(bytes.len() <= 128, "sealed prewarm listener settings exceed their bound");
    let listener: RuntimePrewarmListener = serde_json::from_slice(&bytes)
        .context("decoding sealed prewarm listener settings")?;
    ensure!(listener.protocol_version == 1 && listener.port >= 1024, "invalid sealed prewarm listener settings");
    Ok(Some(listener))
}

pub(crate) fn pageserver_ca() -> Result<Option<PathBuf>> {
    let directory = Path::new(RUNTIME_PREWARM_DIRECTORY);
    if runtime_listener(directory)?.is_some() {
        Ok(Some(directory.join(RUNTIME_PREWARM_PAGESERVER_CA)))
    } else {
        Ok(std::env::var_os(PREWARM_PAGESTREAM_CA_ENV).map(PathBuf::from))
    }
}

struct PrivatePrewarmTLS {
    addr: SocketAddr,
    directory: Utf8PathBuf,
    gateway_ca_path: Utf8PathBuf,
    wait_for_managed_cert: bool,
}

impl PrivatePrewarmTLS {
    fn from_runtime(directory: &Utf8Path) -> Result<Option<Self>> {
        let Some(listener) = runtime_listener(directory.as_std_path())? else {
            return Ok(None);
        };
        Ok(Some(Self {
            addr: ([0, 0, 0, 0], listener.port).into(),
            directory: MANAGED_TLS_DIRECTORY.into(),
            gateway_ca_path: directory.join(RUNTIME_PREWARM_GATEWAY_CA),
            wait_for_managed_cert: true,
        }))
    }

    fn from_config(addr: Option<OsString>, directory: Option<OsString>) -> Result<Option<Self>> {
        let (addr, directory) = match (addr, directory) {
            (None, None) => return Ok(None),
            (Some(addr), Some(directory)) => (addr, directory),
            _ => bail!("private Compute prewarm TLS requires a listen address and material directory"),
        };
        let addr: SocketAddr = addr.to_str().context("invalid private prewarm address")?
            .parse().context("invalid private prewarm address")?;
        let directory = Utf8PathBuf::from_path_buf(directory.into())
            .map_err(|_| anyhow::anyhow!("invalid private prewarm TLS directory"))?;
        ensure!(addr.port() != 0 && directory.is_absolute(), "invalid private prewarm TLS configuration");
        Ok(Some(Self {
            addr,
            gateway_ca_path: directory.join("gateway-ca.crt"),
            directory,
            wait_for_managed_cert: false,
        }))
    }

    async fn acceptor(&self) -> Result<TlsAcceptor> {
        let gateway_ca = tokio::fs::File::open(&self.gateway_ca_path).await
            .context("private prewarm Gateway CA unavailable")?;
        let mut ca_pem = Vec::new();
        gateway_ca.take(65537).read_to_end(&mut ca_pem).await
            .context("reading private prewarm Gateway CA")?;
        ensure!(!ca_pem.is_empty() && ca_pem.len() <= 65536, "invalid private prewarm Gateway CA size");
        let mut roots = RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut Cursor::new(ca_pem)) {
            roots.add(cert.context("invalid private prewarm Gateway CA")?)
                .context("invalid private prewarm Gateway CA")?;
        }
        ensure!(!roots.is_empty(), "private prewarm Gateway CA has no certificates");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build().context("initializing private prewarm client authentication")?;
        let resolver = ReloadingCertificateResolver::new(
            "compute_private_prewarm",
            &self.directory.join("tls.key"),
            &self.directory.join("tls.crt"),
            Duration::from_secs(30),
        ).await.context("loading private Compute prewarm server certificate")?;
        let tls = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(resolver);
        Ok(TlsAcceptor::from(Arc::new(tls)))
    }

    async fn await_acceptor(&self) -> Result<TlsAcceptor> {
        let mut waiting = false;
        loop {
            let attempt = timeout(Duration::from_secs(8), self.acceptor()).await
                .context("private prewarm TLS material read timed out")
                .and_then(|result| result);
            match attempt {
                Ok(acceptor) => return Ok(acceptor),
                Err(error) if !self.wait_for_managed_cert => return Err(error),
                Err(error) => {
                    if !waiting {
                        tracing::warn!(%error, "waiting for the original Compute prewarm certificate");
                        waiting = true;
                    }
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    }
}

/// Serve scoped-start after transport authentication and the original operation JWT.
pub(super) async fn serve(router: Router) -> Result<()> {
    let config = match PrivatePrewarmTLS::from_runtime(Utf8Path::new(RUNTIME_PREWARM_DIRECTORY))? {
        Some(config) => Some(config),
        None => PrivatePrewarmTLS::from_config(
            std::env::var_os("NEON_DSG_PREWARM_TLS_ADDR"),
            std::env::var_os("NEON_DSG_PREWARM_TLS_DIRECTORY"),
        )?,
    };
    let Some(config) = config else {
        return Ok(());
    };
    let tls = config.await_acceptor().await?;
    let listener = TcpListener::bind(config.addr).await.context("binding private Compute prewarm listener")?;
    let bound = Arc::new(Semaphore::new(64));
    loop {
        let (socket, _) = listener.accept().await.context("accepting private prewarm TLS")?;
        let Ok(permit) = bound.clone().try_acquire_owned() else {
            continue;
        };
        let tls = tls.clone();
        let router = router.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(stream)) = timeout(Duration::from_secs(5), tls.accept(socket)).await else {
                return;
            };
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(8))
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router));
            let _ = timeout(Duration::from_secs(95), connection).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
    use rustls::ClientConfig;
    use rustls::pki_types::ServerName;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    fn fixture_ca() -> (Certificate, KeyPair) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        (params.self_signed(&key).unwrap(), key)
    }

    fn fixture_leaf(ca: &(Certificate, KeyPair), usage: ExtendedKeyUsagePurpose) -> (Certificate, KeyPair) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        params.extended_key_usages.push(usage);
        (params.signed_by(&key, &ca.0, &ca.1).unwrap(), key)
    }

    #[test]
    fn private_prewarm_tls_requires_explicit_configuration() {
        let valid = PrivatePrewarmTLS::from_config(Some("0.0.0.0:16443".into()), Some("/site/prewarm".into()))
            .unwrap().unwrap();
        assert_eq!(valid.addr.port(), 16443);
        assert!(PrivatePrewarmTLS::from_config(None, None).unwrap().is_none());
        for (addr, directory) in [
            (Some("0.0.0.0:16443".into()), None),
            (None, Some("/site/prewarm".into())),
            (Some("0.0.0.0:0".into()), Some("/site/prewarm".into())),
            (Some("0.0.0.0:16443".into()), Some("site/prewarm".into())),
        ] {
            assert!(PrivatePrewarmTLS::from_config(addr, directory).is_err());
        }
    }

    #[test]
    fn private_prewarm_tls_reads_only_typed_sealed_guest_material() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        assert!(PrivatePrewarmTLS::from_runtime(&dir).unwrap().is_none());
        let config = dir.join(RUNTIME_PREWARM_LISTENER);
        std::fs::write(&config, br#"{"protocol_version":1,"port":18443}"#).unwrap();
        let valid = PrivatePrewarmTLS::from_runtime(&dir).unwrap().unwrap();
        assert_eq!(valid.addr.port(), 18443);
        assert_eq!(valid.directory, Utf8Path::new(MANAGED_TLS_DIRECTORY));
        assert_eq!(valid.gateway_ca_path, dir.join(RUNTIME_PREWARM_GATEWAY_CA));
        assert!(valid.wait_for_managed_cert);
        for malformed in [
            r#"{"protocol_version":1,"port":443}"#.to_owned(),
            r#"{"protocol_version":2,"port":18443}"#.to_owned(),
            r#"{"protocol_version":1,"port":18443,"directory":"/site/private"}"#.to_owned(),
            " ".repeat(129),
        ] {
            std::fs::write(&config, malformed).unwrap();
            assert!(PrivatePrewarmTLS::from_runtime(&dir).is_err());
        }
    }

    #[tokio::test]
    async fn private_prewarm_tls_qualifies_gateway_identity() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let server_ca = fixture_ca();
        let gateway_ca = fixture_ca();
        let (server_cert, server_key) = fixture_leaf(&server_ca, ExtendedKeyUsagePurpose::ServerAuth);
        let (gateway_cert, gateway_key) = fixture_leaf(&gateway_ca, ExtendedKeyUsagePurpose::ClientAuth);
        std::fs::write(dir.join("tls.crt"), server_cert.pem()).unwrap();
        std::fs::write(dir.join("tls.key"), server_key.serialize_pem()).unwrap();
        std::fs::write(dir.join("gateway-ca.crt"), gateway_ca.0.pem()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = PrivatePrewarmTLS {
            addr,
            directory: dir.clone(),
            gateway_ca_path: dir.join("gateway-ca.crt"),
            wait_for_managed_cert: false,
        };
        let acceptor = config.acceptor().await.unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(server_ca.0.der().clone()).unwrap();
        let client_config = || ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions().unwrap()
            .with_root_certificates(roots.clone());
        let key = rustls_pemfile::private_key(&mut Cursor::new(gateway_key.serialize_pem())).unwrap().unwrap();
        let gateway = client_config().with_client_auth_cert(vec![gateway_cert.der().clone()], key).unwrap();
        let observer = client_config().with_no_client_auth();
        for (config, accepted) in [(observer, false), (gateway, true)] {
            let connector = TlsConnector::from(Arc::new(config));
            let client = async {
                let connection = TcpStream::connect(addr).await.unwrap();
                connector.connect(ServerName::try_from("localhost").unwrap(), connection).await
            };
            let server = async {
                let (connection, _) = listener.accept().await.unwrap();
                acceptor.accept(connection).await
            };
            let (client, server) = timeout(Duration::from_secs(5), async { tokio::join!(client, server) }).await.unwrap();
            assert_eq!(server.is_ok(), accepted);
            if accepted {
                assert!(client.is_ok());
            }
        }
    }
}
