// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::sync::Arc;

use crate::listeners::{SharedTlsAcceptCallbacks, TlsAcceptCallbacks};
use crate::offload::OffloadRuntime;
use crate::protocols::tls::{server::handshake, server::handshake_with_callback, TlsStream};
use crate::server::configuration::ServerConf;
use log::debug;
use pingora_error::ErrorType::{InternalError, InvalidCert};
use pingora_error::{Error, OrErr, Result};
use pingora_rustls::load_certs_and_key_files;
use pingora_rustls::ClientCertVerifier;
use pingora_rustls::ResolvesServerCert;
use pingora_rustls::ServerConfig;
use pingora_rustls::{version, TlsAcceptor as RusTlsAcceptor};

use crate::protocols::{ALPN, IO};

/// The TLS settings of a listening endpoint
pub struct TlsSettings {
    alpn_protocols: Option<Vec<Vec<u8>>>,
    cert_path: String,
    key_path: String,
    cert_resolver: Option<Arc<dyn ResolvesServerCert>>,
    client_cert_verifier: Option<Arc<dyn ClientCertVerifier>>,
    callbacks: Option<TlsAcceptCallbacks>,
    offload_threadpool: Option<(usize, usize)>,
    /// When unset, [`Self::build`] offers TLS 1.2 and TLS 1.3.
    protocol_versions: Option<Vec<&'static pingora_rustls::SupportedProtocolVersion>>,
    /// When unset, [`Self::build`] uses the process-default rustls crypto provider.
    crypto_provider: Option<Arc<pingora_rustls::CryptoProvider>>,
}

pub struct Acceptor {
    pub acceptor: RusTlsAcceptor,
    callbacks: Option<SharedTlsAcceptCallbacks>,
    offload: Option<OffloadRuntime>,
}

impl TlsSettings {
    /// Create a Rustls acceptor based on the current setting for certificates,
    /// keys, and protocols.
    ///
    /// _NOTE_ This function will panic if there is an error in loading
    /// certificate files or constructing the builder
    ///
    /// Todo: Return a result instead of panicking XD
    pub fn build(self) -> Acceptor {
        // rustls 0.23+ requires an explicit CryptoProvider.
        pingora_rustls::install_default_crypto_provider();

        let versions: &[&'static pingora_rustls::SupportedProtocolVersion] =
            match self.protocol_versions.as_deref() {
                Some(versions) => versions,
                None => &[&version::TLS12, &version::TLS13],
            };
        let builder = if let Some(provider) = self.crypto_provider.clone() {
            ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)
                .unwrap_or_else(|e| {
                    panic!("TLS protocol versions are not supported by the crypto provider: {e}")
                })
        } else {
            ServerConfig::builder_with_protocol_versions(versions)
        };
        let builder = if let Some(verifier) = self.client_cert_verifier {
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };

        let mut config = if let Some(resolver) = self.cert_resolver {
            builder.with_cert_resolver(resolver)
        } else {
            assert!(
                !self.cert_path.is_empty() && !self.key_path.is_empty(),
                "Either set_cert_resolver() or both set_certificate_chain_file() and \
                 set_private_key_file() must be called before build()."
            );

            let Ok(Some((certs, key))) = load_certs_and_key_files(&self.cert_path, &self.key_path)
            else {
                panic!(
                    "Failed to load provided certificates \"{}\" or key \"{}\".",
                    self.cert_path, self.key_path
                )
            };

            builder
                .with_single_cert(certs, key)
                .explain_err(InternalError, |e| {
                    format!("Failed to create server listener config: {e}")
                })
                .unwrap()
        };

        if let Some(alpn_protocols) = self.alpn_protocols {
            config.alpn_protocols = alpn_protocols;
        }

        Acceptor {
            acceptor: RusTlsAcceptor::from(Arc::new(config)),
            callbacks: self.callbacks.map(SharedTlsAcceptCallbacks::from),
            offload: self.offload_threadpool.map(|(shards, threads_per_shard)| {
                OffloadRuntime::new("downstream TLS offload", shards, threads_per_shard)
            }),
        }
    }

    /// Choose which TLS protocol versions this listener offers.
    ///
    /// When this is not called, the listener offers TLS 1.2 and TLS 1.3, which
    /// is the existing default.
    ///
    /// Pass `&[&version::TLS13]` to offer TLS 1.3 only.
    pub fn set_protocol_versions(
        &mut self,
        versions: &[&'static pingora_rustls::SupportedProtocolVersion],
    ) {
        self.protocol_versions = Some(versions.to_vec());
    }

    /// Use a specific rustls [`CryptoProvider`](pingora_rustls::CryptoProvider)
    /// for this listener.
    ///
    /// When this is not called, the listener uses the process-default provider.
    /// Pingora installs `ring` as that default, and `ring` does not implement
    /// post-quantum key exchange.
    ///
    /// To offer only a post-quantum key exchange, enable the optional
    /// `rustls-aws-lc-rs` feature (or `aws-lc-rs` on `pingora-rustls`) and pass
    /// a provider whose `kx_groups` contains only `X25519MLKEM768`. The
    /// certificate resolver, ALPN, client-certificate verifier, and handshake
    /// offload settings are unchanged.
    ///
    /// ```ignore
    /// let mut provider = pingora_rustls::crypto::aws_lc_rs::default_provider();
    /// provider.kx_groups = vec![
    ///     pingora_rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
    /// ];
    /// let mut tls = TlsSettings::intermediate(cert_path, key_path)?;
    /// tls.set_protocol_versions(&[&pingora_rustls::version::TLS13]);
    /// tls.set_crypto_provider(std::sync::Arc::new(provider));
    /// ```
    pub fn set_crypto_provider(&mut self, provider: Arc<pingora_rustls::CryptoProvider>) {
        self.crypto_provider = Some(provider);
    }

    /// Enable HTTP/2 support for this endpoint, which is default off.
    /// This effectively sets the ALPN to prefer HTTP/2 with HTTP/1.1 allowed
    pub fn enable_h2(&mut self) {
        self.set_alpn(ALPN::H2H1);
    }

    pub fn set_alpn(&mut self, alpn: ALPN) {
        self.alpn_protocols = Some(alpn.to_wire_protocols());
    }

    /// Configure mTLS by providing a rustls client certificate verifier.
    pub fn set_client_cert_verifier(&mut self, verifier: Arc<dyn ClientCertVerifier>) {
        self.client_cert_verifier = Some(verifier);
    }

    /// Install a user-provided server certificate resolver.
    ///
    /// When set, any certificate/key paths are ignored at `build()`. Useful for
    /// dynamic SNI-based selection, where the cert cannot be chosen ahead of the
    /// handshake.
    pub fn set_cert_resolver(&mut self, resolver: Arc<dyn ResolvesServerCert>) {
        self.cert_resolver = Some(resolver);
    }

    /// Set the path to the certificate chain file (PEM format).
    ///
    /// Returns an error if the file cannot be opened or contains no X.509
    /// certificate, matching the OpenSSL backend's behavior.
    pub fn set_certificate_chain_file(&mut self, path: &str) -> Result<()> {
        let path_str = path.to_string();
        let bytes = pingora_rustls::load_pem_file_ca(&path_str)?;
        if bytes.is_empty() {
            return Error::e_explain(InvalidCert, format!("No X.509 certificate found in {path}"));
        }
        self.cert_path = path_str;
        Ok(())
    }

    /// Set the path to the private key file (PEM format).
    ///
    /// Returns an error if the file cannot be opened or contains no private
    /// key, matching the OpenSSL backend's behavior.
    pub fn set_private_key_file(&mut self, path: &str) -> Result<()> {
        let path_str = path.to_string();
        let bytes = pingora_rustls::load_pem_file_private_key(&path_str)?;
        if bytes.is_empty() {
            return Error::e_explain(InvalidCert, format!("No private key found in {path}"));
        }
        self.key_path = path_str;
        Ok(())
    }

    /// Offload server-side TLS handshakes for this endpoint to dedicated
    /// single-threaded runtime pools.
    ///
    /// `shards` partitions accepted connections by connection id, and
    /// `threads_per_shard` controls how many single-threaded runtimes are
    /// available per shard. Both values must be greater than zero.
    ///
    /// # Panics
    ///
    /// Panics when either `shards` or `threads_per_shard` is zero.
    #[track_caller]
    pub fn set_offload_threadpool(&mut self, shards: usize, threads_per_shard: usize) {
        assert!(shards != 0, "shards must be greater than zero");
        assert!(
            threads_per_shard != 0,
            "threads_per_shard must be greater than zero"
        );
        self.offload_threadpool = Some((shards, threads_per_shard));
    }

    /// Offload server-side TLS handshakes using the downstream TLS offload
    /// settings in [`ServerConf`], when both values are set and non-zero.
    ///
    /// This helper lets callers wire configuration files into per-listener
    /// [`TlsSettings`]. If either configuration value is unset or zero,
    /// this method leaves handshake offload disabled.
    pub fn set_offload_threadpool_from_server_conf(&mut self, server_conf: &ServerConf) {
        if let Some((shards, threads_per_shard)) = server_conf.downstream_tls_offload_threadpool() {
            self.set_offload_threadpool(shards, threads_per_shard);
        }
    }

    pub fn intermediate(cert_path: &str, key_path: &str) -> Result<Self>
    where
        Self: Sized,
    {
        Ok(TlsSettings {
            alpn_protocols: None,
            cert_path: cert_path.to_string(),
            key_path: key_path.to_string(),
            cert_resolver: None,
            client_cert_verifier: None,
            callbacks: None,
            offload_threadpool: None,
            protocol_versions: None,
            crypto_provider: None,
        })
    }

    /// Create a new [`TlsSettings`] with post-handshake callbacks.
    ///
    /// Before calling `build()`, supply either a cert/key pair via
    /// `set_certificate_chain_file` + `set_private_key_file`, or a custom
    /// resolver via `set_cert_resolver`.
    pub fn with_callbacks(callbacks: TlsAcceptCallbacks) -> Result<Self>
    where
        Self: Sized,
    {
        Ok(TlsSettings {
            alpn_protocols: None,
            cert_path: String::new(),
            key_path: String::new(),
            cert_resolver: None,
            client_cert_verifier: None,
            callbacks: Some(callbacks),
            offload_threadpool: None,
            protocol_versions: None,
            crypto_provider: None,
        })
    }
}

impl Acceptor {
    /// Build an `Acceptor` from a runtime-constructed rustls [`ServerConfig`],
    /// rather than from certificate/key files.
    ///
    /// This supports configurations whose key material does not live in files
    /// on disk, e.g. certificates fetched from a secrets manager. The
    /// resulting `Acceptor` accepts TLS connections via
    /// [`Self::tls_handshake`] exactly as one built by [`TlsSettings::build`]
    /// with no handshake offload configured.
    pub fn from_server_config(config: Arc<ServerConfig>) -> Self {
        Self {
            acceptor: RusTlsAcceptor::from(config),
            callbacks: None,
            offload: None,
        }
    }

    pub async fn tls_handshake<S: IO + 'static>(&self, stream: S) -> Result<TlsStream<S>> {
        self.tls_handshake_checked(stream, |_| Ok(())).await
    }

    /// Run [`Self::tls_handshake`]. If a TLS offload thread runs the handshake, `check` runs
    /// first on that thread, and an error from it is returned instead of starting the handshake.
    /// Otherwise `check` is not called.
    pub(crate) async fn tls_handshake_checked<S, E>(
        &self,
        stream: S,
        check: impl FnOnce(&S) -> Result<(), E> + Send + 'static,
    ) -> Result<TlsStream<S>, E>
    where
        S: IO + 'static,
        E: From<Box<Error>> + Send + 'static,
    {
        debug!("new tls session");
        if let Some(offload) = self.offload.as_ref() {
            // Clone without offload to prevent recursive offloading on the worker runtime.
            let acceptor = Acceptor {
                acceptor: self.acceptor.clone(),
                callbacks: None,
                offload: None,
            };
            let callbacks = self.callbacks.clone();
            offload
                .spawn_abort_on_drop(stream.id() as u64, async move {
                    check(&stream)?;
                    let stream = if let Some(cb) = callbacks.as_ref() {
                        handshake_with_callback(&acceptor, stream, cb.as_ref()).await?
                    } else {
                        handshake(&acceptor, stream).await?
                    };
                    Ok::<_, E>(stream)
                })
                .await
                .or_err(InternalError, "TLS offload runtime failure")?
        } else if let Some(cb) = self.callbacks.as_ref() {
            Ok(handshake_with_callback(self, stream, cb.as_ref()).await?)
        } else {
            Ok(handshake(self, stream).await?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::l4::stream::Stream as L4Stream;
    use pingora_rustls::load_certs_and_key_files;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn test_from_server_config_handshake() {
        // Build a rustls ServerConfig by hand, as a server whose key material
        // arrives in memory (e.g. from a secrets manager) would. The fixture
        // files stand in for that material here.
        pingora_rustls::install_default_crypto_provider();
        let cert_path = format!("{}/tests/keys/server.crt", env!("CARGO_MANIFEST_DIR"));
        let key_path = format!("{}/tests/keys/key.pem", env!("CARGO_MANIFEST_DIR"));
        let (certs, key) = load_certs_and_key_files(&cert_path, &key_path)
            .unwrap()
            .unwrap();
        let config =
            ServerConfig::builder_with_protocol_versions(&[&version::TLS12, &version::TLS13])
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap();
        let acceptor = Acceptor::from_server_config(Arc::new(config));

        // Accept a plain TCP connection and drive the TLS handshake directly
        // through the Acceptor, with no TlsSettings (and no cert/key files)
        // involved.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (tcp_stream, _) = listener.accept().await.unwrap();
            let stream: L4Stream = tcp_stream.into();
            let mut tls_stream = acceptor.tls_handshake(stream).await.unwrap();
            let mut buf = [0; 1024];
            let _ = tls_stream.read(&mut buf).await.unwrap();
            tls_stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\na")
                .await
                .unwrap();
            tls_stream.flush().await.unwrap();
        });

        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let res = client.get(format!("https://{addr}")).send().await.unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }

    #[derive(Debug)]
    struct NoVerify;

    impl pingora_rustls::ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _: &pingora_rustls::CertificateDer<'_>,
            _: &[pingora_rustls::CertificateDer<'_>],
            _: &pingora_rustls::ServerName<'_>,
            _: &[u8],
            _: pingora_rustls::UnixTime,
        ) -> Result<pingora_rustls::ServerCertVerified, pingora_rustls::RusTlsError> {
            Ok(pingora_rustls::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &pingora_rustls::CertificateDer<'_>,
            _: &pingora_rustls::DigitallySignedStruct,
        ) -> Result<pingora_rustls::HandshakeSignatureValid, pingora_rustls::RusTlsError> {
            Ok(pingora_rustls::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &pingora_rustls::CertificateDer<'_>,
            _: &pingora_rustls::DigitallySignedStruct,
        ) -> Result<pingora_rustls::HandshakeSignatureValid, pingora_rustls::RusTlsError> {
            Ok(pingora_rustls::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<pingora_rustls::SignatureScheme> {
            pingora_rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    async fn spawn_tls_server(settings: TlsSettings) -> std::net::SocketAddr {
        let acceptor = Arc::new(settings.build());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((tcp_stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = Arc::clone(&acceptor);
                tokio::spawn(async move {
                    let stream: L4Stream = tcp_stream.into();
                    let _ = acceptor.tls_handshake(stream).await;
                });
            }
        });
        addr
    }

    fn settings_from_test_cert() -> TlsSettings {
        let cert_path = format!("{}/tests/keys/server.crt", env!("CARGO_MANIFEST_DIR"));
        let key_path = format!("{}/tests/keys/key.pem", env!("CARGO_MANIFEST_DIR"));
        TlsSettings::intermediate(&cert_path, &key_path).unwrap()
    }

    async fn client_handshake(
        addr: std::net::SocketAddr,
        versions: &[&'static pingora_rustls::SupportedProtocolVersion],
        provider: Option<Arc<pingora_rustls::CryptoProvider>>,
    ) -> Result<(String, String), String> {
        let builder = if let Some(provider) = provider {
            pingora_rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)
                .map_err(|e| e.to_string())?
        } else {
            pingora_rustls::ClientConfig::builder_with_protocol_versions(versions)
        };
        let config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth();
        let connector = pingora_rustls::TlsConnector::from(Arc::new(config));
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| e.to_string())?;
        let server_name = pingora_rustls::ServerName::try_from("localhost").unwrap();
        let stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let (_, conn) = stream.get_ref();
        let version = format!("{:?}", conn.protocol_version());
        let group = conn
            .negotiated_key_exchange_group()
            .map(|g| format!("{:?}", g.name()))
            .unwrap_or_else(|| "none".to_string());
        Ok((version, group))
    }

    #[tokio::test]
    async fn default_listener_still_accepts_tls12_and_tls13() {
        let addr = spawn_tls_server(settings_from_test_cert()).await;

        let (tls12, _) = client_handshake(addr, &[&version::TLS12], None)
            .await
            .expect("default listener should accept TLS 1.2");
        assert!(tls12.contains("TLSv1_2"), "unexpected version {tls12}");

        let (tls13, _) = client_handshake(addr, &[&version::TLS13], None)
            .await
            .expect("default listener should accept TLS 1.3");
        assert!(tls13.contains("TLSv1_3"), "unexpected version {tls13}");
    }

    #[tokio::test]
    async fn tls13_only_rejects_tls12() {
        let mut settings = settings_from_test_cert();
        settings.set_protocol_versions(&[&version::TLS13]);
        let addr = spawn_tls_server(settings).await;

        let tls12 = client_handshake(addr, &[&version::TLS12], None).await;
        assert!(
            tls12.is_err(),
            "TLS 1.3-only listener should reject TLS 1.2: {tls12:?}"
        );

        let (tls13, _) = client_handshake(addr, &[&version::TLS13], None)
            .await
            .expect("TLS 1.3-only listener should accept TLS 1.3");
        assert!(tls13.contains("TLSv1_3"), "unexpected version {tls13}");
    }

    #[cfg(feature = "rustls-aws-lc-rs")]
    #[tokio::test]
    async fn tls13_and_post_quantum_only() {
        let mut provider = pingora_rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups = vec![pingora_rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
        let provider = Arc::new(provider);

        let mut settings = settings_from_test_cert();
        settings.set_protocol_versions(&[&version::TLS13]);
        settings.set_crypto_provider(Arc::clone(&provider));
        let addr = spawn_tls_server(settings).await;

        let (version, group) =
            client_handshake(addr, &[&version::TLS13], Some(Arc::clone(&provider)))
                .await
                .expect("listener should accept TLS 1.3 with X25519MLKEM768");
        assert!(version.contains("TLSv1_3"), "unexpected version {version}");
        assert!(
            group.contains("X25519MLKEM768"),
            "unexpected key exchange group {group}"
        );

        let mut classical = pingora_rustls::crypto::aws_lc_rs::default_provider();
        classical.kx_groups = vec![pingora_rustls::crypto::aws_lc_rs::kx_group::X25519];
        let classical = client_handshake(addr, &[&version::TLS13], Some(Arc::new(classical))).await;
        assert!(
            classical.is_err(),
            "post-quantum-only listener should reject classical X25519: {classical:?}"
        );
    }
}
