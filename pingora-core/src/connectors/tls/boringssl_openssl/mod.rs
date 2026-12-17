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

use log::debug;
use pingora_error::{Error, ErrorType::*, OrErr, Result};
use std::sync::{Arc, Once};

use crate::connectors::tls::replace_leftmost_underscore;
use crate::connectors::ConnectorOptions;
use crate::protocols::tls::client::handshake;
use crate::protocols::tls::SslStream;
use crate::protocols::IO;
use crate::tls::ext::{
    add_host, clear_error_stack, ssl_add_chain_cert, ssl_set_groups_list,
    ssl_set_renegotiate_mode_freely, ssl_set_sigalgs_list, ssl_set_verify_cert_store,
    ssl_use_certificate, ssl_use_private_key, ssl_use_second_key_share,
};
use crate::tls::ssl::{
    SslConnector, SslConnectorBuilder, SslFiletype, SslMethod, SslVerifyMode, SslVersion,
};
use crate::tls::x509::store::X509StoreBuilder;
use crate::upstreams::peer::{Peer, ALPN};

pub type TlsConnector = SslConnector;

const CIPHER_LIST: &str = "AES-128-GCM-SHA256\
    :AES-256-GCM-SHA384\
    :CHACHA20-POLY1305-SHA256\
    :ECDHE-ECDSA-AES128-GCM-SHA256\
    :ECDHE-ECDSA-AES256-GCM-SHA384\
    :ECDHE-RSA-AES128-GCM-SHA256\
    :ECDHE-RSA-AES256-GCM-SHA384\
    :ECDHE-RSA-AES128-SHA\
    :ECDHE-RSA-AES256-SHA384\
    :AES128-GCM-SHA256\
    :AES256-GCM-SHA384\
    :AES128-SHA\
    :AES256-SHA\
    :DES-CBC3-SHA";

/**
 * Enabled signature algorithms for signing/verification (ECDSA).
 * As of 4/10/2023, the only addition to boringssl's defaults is ECDSA_SECP521R1_SHA512.
 *
 * N.B. BoringSSL 5.x uses case-sensitive parsing for signature algorithm names,
 * so these must be in lowercase wire format.
 */
const SIGALG_LIST: &str = "ecdsa_secp256r1_sha256\
    :rsa_pss_rsae_sha256\
    :rsa_pkcs1_sha256\
    :ecdsa_secp384r1_sha384\
    :rsa_pss_rsae_sha384\
    :rsa_pkcs1_sha384\
    :rsa_pss_rsae_sha512\
    :rsa_pkcs1_sha512\
    :rsa_pkcs1_sha1\
    :ecdsa_secp521r1_sha512";

/**
 * Enabled curves for ECDHE (signature key exchange).
 * As of 4/10/2023, the only addition to boringssl's defaults is SECP521R1.
 *
 * N.B. The ordering of these curves is important. The boringssl library will select the first one
 * as a guess when negotiating a handshake with a server using TLSv1.3. We should opt for curves
 * that are both computationally cheaper and more supported.
 */
#[cfg(feature = "boringssl")]
const BORINGSSL_CURVES_LIST: &str = "X25519:P-256:P-384:P-521";

static INIT_CA_ENV: Once = Once::new();
fn init_ssl_cert_env_vars() {
    // this sets env vars to pick up the root certs
    // it is universal across openssl and boringssl
    // safety: although impossible to prove safe we assume it's safe since the call is
    // wrapped in a call_once and it's unlikely other threads are reading these vars
    INIT_CA_ENV.call_once(|| unsafe { openssl_probe::init_openssl_env_vars() });
}

#[derive(Clone)]
pub struct Connector {
    pub(crate) ctx: Arc<SslConnector>, // Arc to support clone
}

impl Connector {
    pub fn new(options: Option<ConnectorOptions>) -> Self {
        #[allow(unused_mut)]
        let mut builder = builder(options);
        #[cfg(feature = "boringssl")]
        cert_verify::install(&mut builder);
        Connector {
            ctx: Arc::new(builder.build()),
        }
    }
}

/// Returns a connector builder with this crate's TLS defaults and `options` applied.
fn builder(options: Option<ConnectorOptions>) -> SslConnectorBuilder {
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    // TODO: make these conf
    // Set supported ciphers.
    builder.set_cipher_list(CIPHER_LIST).unwrap();
    // Set supported signature algorithms and ECDH (key exchange) curves.
    builder.set_sigalgs_list(SIGALG_LIST).unwrap();
    #[cfg(feature = "boringssl")]
    builder.set_curves_list(BORINGSSL_CURVES_LIST).unwrap();
    builder
        .set_max_proto_version(Some(SslVersion::TLS1_3))
        .unwrap();
    builder
        .set_min_proto_version(Some(SslVersion::TLS1))
        .unwrap();
    if let Some(conf) = options.as_ref() {
        if let Some(ca_file_path) = conf.ca_file.as_ref() {
            builder.set_ca_file(ca_file_path).unwrap();
        } else {
            init_ssl_cert_env_vars();
            // load from default system wide trust location. (the name is misleading)
            builder.set_default_verify_paths().unwrap();
        }
        if let Some((cert, key)) = conf.cert_key_file.as_ref() {
            builder.set_certificate_chain_file(cert).unwrap();

            builder.set_private_key_file(key, SslFiletype::PEM).unwrap();
        }
        if conf.debug_ssl_keylog {
            // write TLS keys to file specified by SSLKEYLOGFILE if it exists
            if let Some(keylog) = std::env::var_os("SSLKEYLOGFILE").and_then(|path| {
                std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(path)
                    .ok()
            }) {
                use std::io::Write;
                builder.set_keylog_callback(move |_, line| {
                    let _ = writeln!(&keylog, "{}", line);
                });
            }
        }
    } else {
        init_ssl_cert_env_vars();
        builder.set_default_verify_paths().unwrap();
    }

    builder
}

/// Runs [`PeerOptions::upstream_tls_cert_verify_hook`] from a context-wide
/// `SSL_CTX_set_cert_verify_callback`.
///
/// BoringSSL only has a context-wide version of that callback, and every upstream connection
/// shares one context, so the callback here is a trampoline: it verifies the chain exactly as
/// BoringSSL does without it, then looks the connection's hook up in the `Ssl`'s `ex_data`.
///
/// [`PeerOptions::upstream_tls_cert_verify_hook`]: crate::upstreams::peer::PeerOptions::upstream_tls_cert_verify_hook
#[cfg(feature = "boringssl")]
mod cert_verify {
    use crate::protocols::tls::CertVerifyHook;
    use crate::tls::ex_data::Index;
    use crate::tls::ssl::{Ssl, SslContext, SslContextBuilder, SslContextRef, SslRef};
    use crate::tls::x509::{X509StoreContext, X509StoreContextRef, X509VerifyError};
    use std::sync::OnceLock;

    /// The `Ssl` slot holding the connection's hook.
    fn hook_index() -> Index<Ssl, CertVerifyHook> {
        static IDX: OnceLock<Index<Ssl, CertVerifyHook>> = OnceLock::new();
        *IDX.get_or_init(|| Ssl::new_ex_index().expect("alloc ssl ex_index for cert verify hook"))
    }

    /// The `SslContext` slot marking a context with the trampoline installed.
    fn installed_index() -> Index<SslContext, ()> {
        static IDX: OnceLock<Index<SslContext, ()>> = OnceLock::new();
        *IDX.get_or_init(|| {
            SslContext::new_ex_index().expect("alloc ssl_ctx ex_index for cert verify trampoline")
        })
    }

    /// Installs the trampoline on `builder`.
    pub(super) fn install(builder: &mut SslContextBuilder) {
        // Allocate the `Ssl` slot now. The trampoline runs inside BoringSSL's C code, where a
        // panic from a failed first allocation would abort the process.
        let _ = hook_index();
        builder.set_cert_verify_callback(trampoline);
        builder.set_ex_data(installed_index(), ());
    }

    /// Returns whether `ctx` has the trampoline installed.
    pub(super) fn is_installed(ctx: &SslContextRef) -> bool {
        ctx.ex_data(installed_index()).is_some()
    }

    /// Stores `hook` on `ssl` for the trampoline to run, and returns whether it was stored.
    ///
    /// `SSL_set_ex_data` can fail to allocate, and `boring` ignores that. The trampoline cannot
    /// tell a hook that was not stored from a connection that has none, so the caller must fail
    /// the connection instead of connecting without the hook.
    pub(super) fn set_hook(ssl: &mut SslRef, hook: CertVerifyHook) -> bool {
        ssl.set_ex_data(hook_index(), hook);
        ssl.ex_data(hook_index()).is_some()
    }

    fn trampoline(ctx: &mut X509StoreContextRef) -> bool {
        // Without a cert_verify callback BoringSSL calls `X509_verify_cert` and nothing else.
        // An internal error (-1) fails the handshake the same way as 0.
        let verified = ctx.verify_cert().unwrap_or(false);
        let hook = X509StoreContext::ssl_idx()
            .ok()
            .and_then(|idx| ctx.ex_data(idx))
            .and_then(|ssl| ssl.ex_data(hook_index()))
            .cloned();
        let Some(hook) = hook else {
            return verified;
        };
        // A panic must not unwind into BoringSSL's C code, which would abort the process. Treat
        // it as a rejection instead.
        let accepted =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(verified, ctx)))
                .unwrap_or_else(|_| {
                    log::error!(
                        "upstream_tls_cert_verify_hook panicked, rejecting the certificate chain"
                    );
                    false
                });
        if verified && !accepted {
            // If the hook deems the certificate invalid but does not set an error, set a default
            // one.
            if ctx.verify_result().is_ok() {
                ctx.set_error(Err(X509VerifyError::APPLICATION_VERIFICATION));
            }
            return false;
        }
        verified
    }
}

pub(crate) async fn connect<T, P>(
    stream: T,
    peer: &P,
    alpn_override: Option<ALPN>,
    tls_ctx: &SslConnector,
) -> Result<SslStream<T>>
where
    T: IO,
    P: Peer + Send + Sync,
{
    let mut ssl_conf = tls_ctx.configure().unwrap();

    ssl_set_renegotiate_mode_freely(&mut ssl_conf);

    // Set up CA/verify cert store
    // TODO: store X509Store in the peer directly
    if let Some(ca_list) = peer.get_ca() {
        let mut store_builder = X509StoreBuilder::new().unwrap();
        for ca in &***ca_list {
            store_builder.add_cert(ca.clone()).unwrap();
        }
        ssl_set_verify_cert_store(&mut ssl_conf, &store_builder.build())
            .or_err(InternalError, "failed to load cert store")?;
    }

    // Set up client cert/key
    if let Some(key_pair) = peer.get_client_cert_key() {
        debug!("setting client cert and key");
        ssl_use_certificate(&mut ssl_conf, key_pair.leaf())
            .or_err(InternalError, "invalid client cert")?;
        ssl_use_private_key(&mut ssl_conf, key_pair.key())
            .or_err(InternalError, "invalid client key")?;

        let intermediates = key_pair.intermediates();
        if !intermediates.is_empty() {
            debug!("adding intermediate certificates for mTLS chain");
            for int in intermediates {
                ssl_add_chain_cert(&mut ssl_conf, int)
                    .or_err(InternalError, "invalid intermediate client cert")?;
            }
        }
    }

    if let Some(curve) = peer.get_peer_options().and_then(|o| o.curves.as_deref()) {
        ssl_set_groups_list(&mut ssl_conf, curve).or_err(InternalError, "invalid curves")?;
    }

    if let Some(sigalgs) = peer.get_peer_options().and_then(|o| o.sigalgs.as_deref()) {
        ssl_set_sigalgs_list(&mut ssl_conf, sigalgs)
            .or_err(InternalError, "invalid signature algorithms")?;
    }

    // second_keyshare is default true
    if !peer.get_peer_options().is_none_or(|o| o.second_keyshare) {
        ssl_use_second_key_share(&mut ssl_conf, false);
    }

    // disable verification if sni does not exist
    // XXX: verify on empty string cause null string seg fault
    let verify_mode = if peer.sni().is_empty() {
        ssl_conf.set_use_server_name_indication(false);
        /* NOTE: technically we can still verify who signs the cert but turn it off to be
        consistent with nginx's behavior */
        SslVerifyMode::NONE
    } else if peer.verify_cert() {
        if peer.verify_hostname() {
            let verify_param = ssl_conf.param_mut();
            add_host(verify_param, peer.sni()).or_err(InternalError, "failed to add host")?;
            // if sni had underscores in leftmost label replace and add
            if let Some(sni_s) = replace_leftmost_underscore(peer.sni()) {
                add_host(verify_param, sni_s.as_ref()).unwrap();
            }
            if let Some(alt_cn) = peer.alternative_cn() {
                if !alt_cn.is_empty() {
                    add_host(verify_param, alt_cn).unwrap();
                    // if alt_cn had underscores in leftmost label replace and add
                    if let Some(alt_cn_s) = replace_leftmost_underscore(alt_cn) {
                        add_host(verify_param, alt_cn_s.as_ref()).unwrap();
                    }
                }
            }
        }
        SslVerifyMode::PEER
    } else {
        SslVerifyMode::NONE
    };
    ssl_conf.set_verify(verify_mode);
    #[cfg(feature = "boringssl")]
    if let Some(hook) = peer.upstream_tls_cert_verify_hook() {
        if !cert_verify::is_installed(tls_ctx.context()) {
            return Error::e_explain(
                InternalError,
                "upstream_tls_cert_verify_hook needs a connector built by pingora",
            );
        }
        if !cert_verify::set_hook(&mut ssl_conf, hook.clone()) {
            return Error::e_explain(
                InternalError,
                "failed to store upstream_tls_cert_verify_hook on the connection",
            );
        }
    }

    /*
       We always set set_verify_hostname(false) here because:
        - verify case.)  otherwise ssl.connect calls X509_VERIFY_PARAM_set1_host
                         which overrides the names added by add_host. Verify is
                         essentially on as long as the names are added.
        - off case.)    the non verify hostname case should have it disabled
    */
    ssl_conf.set_verify_hostname(false);

    if let Some(alpn) = alpn_override.as_ref().or(peer.get_alpn()) {
        ssl_conf.set_alpn_protos(alpn.to_wire_preference()).unwrap();
    }

    clear_error_stack();

    let complete_hook = peer
        .get_peer_options()
        .and_then(|o| o.upstream_tls_handshake_complete_hook.clone());
    let connect_future = handshake(ssl_conf, peer.sni(), stream, complete_hook);

    let mut stream = match peer.connection_timeout() {
        Some(t) => match pingora_timeout::timeout(t, connect_future).await {
            Ok(res) => res,
            Err(_) => Error::e_explain(
                ConnectTimedout,
                format!("connecting to server {}, timeout {:?}", peer, t),
            ),
        },
        None => connect_future.await,
    }?;
    if peer
        .get_peer_options()
        .is_some_and(|o| o.tls_write_coalescing)
    {
        stream.enable_write_coalescing();
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::tls::server::handshake as accept;
    use crate::tls::ssl::SslAcceptor;
    use crate::upstreams::peer::HttpPeer;
    use tokio::io::DuplexStream;

    #[cfg(feature = "boringssl")]
    use crate::tls::{pkey::PKey, x509::X509};
    #[cfg(feature = "boringssl")]
    use crate::upstreams::peer::BasicPeer;
    #[cfg(feature = "boringssl")]
    use std::sync::Mutex;

    // `verify-leaf.crt` is issued to `verify.test` by `verify-ca.crt`; both expire in 2126.
    #[cfg(feature = "boringssl")]
    const SNI: &str = "verify.test";

    #[cfg(feature = "boringssl")]
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/certs/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[cfg(feature = "boringssl")]
    fn base_peer(trust_ca: bool) -> BasicPeer {
        let mut peer = BasicPeer::new("127.0.0.1:443");
        peer.sni = SNI.to_string();
        if trust_ca {
            let ca = X509::from_pem(&fixture("verify-ca.crt")).unwrap();
            peer.options.ca = Some(Arc::new(vec![ca].into_boxed_slice()));
        }
        peer
    }

    /// Runs a TLS handshake from `connect` against a server presenting the fixture leaf.
    #[cfg(feature = "boringssl")]
    async fn handshake_with_fixture_server(peer: &BasicPeer) -> Result<()> {
        let connector = super::Connector::new(None);
        handshake_through(peer, &connector.ctx).await.0
    }

    /// Runs a TLS handshake from `connect` through `ctx` against a server presenting the fixture
    /// leaf, and returns the client's result and the server's handshake error, if any.
    #[cfg(feature = "boringssl")]
    async fn handshake_through(
        peer: &BasicPeer,
        ctx: &SslConnector,
    ) -> (Result<()>, Option<String>) {
        handshake_through_leaf(peer, ctx, "verify-leaf.crt").await
    }

    /// Like [`handshake_through`], with the server presenting the fixture certificate `leaf`,
    /// which must be for the `verify-leaf.key` key.
    #[cfg(feature = "boringssl")]
    async fn handshake_through_leaf(
        peer: &BasicPeer,
        ctx: &SslConnector,
        leaf: &str,
    ) -> (Result<()>, Option<String>) {
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        builder
            .set_certificate(&X509::from_pem(&fixture(leaf)).unwrap())
            .unwrap();
        builder
            .set_private_key(&PKey::private_key_from_pem(&fixture("verify-leaf.key")).unwrap())
            .unwrap();
        let acceptor = builder.build();
        let (client, server) = tokio::io::duplex(16 * 1024);
        let server =
            tokio::spawn(
                async move { accept(&acceptor, server).await.err().map(|e| e.to_string()) },
            );
        let timeout = std::time::Duration::from_secs(5);
        // the client's end of the duplex is dropped here, so the server cannot wait forever
        let result = tokio::time::timeout(timeout, connect(client, peer, None, ctx))
            .await
            .expect("client handshake finished")
            .map(|_| ());
        let server_err = tokio::time::timeout(timeout, server)
            .await
            .expect("server handshake finished")
            .unwrap();
        (result, server_err)
    }

    #[cfg(feature = "boringssl")]
    mod cert_verify_hook {
        use super::*;
        use crate::protocols::tls::CertVerifyHook;
        use crate::tls::x509::{X509StoreContextRef, X509VerifyError};

        /// `(verified, chain length, verify error)` for each call of a cert verify hook.
        type HookCalls = Arc<Mutex<Vec<(bool, usize, Option<i32>)>>>;

        /// Returns a cert verify hook that records each call and returns `verdict(verified, ctx)`.
        fn recording_hook(
            verdict: impl Fn(bool, &mut X509StoreContextRef) -> bool + Send + Sync + 'static,
        ) -> (CertVerifyHook, HookCalls) {
            let calls = HookCalls::default();
            let recorded = calls.clone();
            let hook: CertVerifyHook = Arc::new(move |verified, ctx| {
                let chain_len = ctx.chain().map_or(0, |c| c.len());
                let error = ctx.verify_result().err().map(|e| e.as_raw());
                recorded.lock().unwrap().push((verified, chain_len, error));
                verdict(verified, ctx)
            });
            (hook, calls)
        }

        fn hook_peer(trust_ca: bool, hook: CertVerifyHook) -> BasicPeer {
            let mut peer = base_peer(trust_ca);
            peer.options.upstream_tls_cert_verify_hook = Some(hook);
            peer
        }

        const NO_LOCAL_ISSUER: i32 =
            crate::tls::ssl_sys::X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY;
        const HOSTNAME_MISMATCH: i32 = crate::tls::ssl_sys::X509_V_ERR_HOSTNAME_MISMATCH;
        const PERMITTED_VIOLATION: i32 = crate::tls::ssl_sys::X509_V_ERR_PERMITTED_VIOLATION;

        #[tokio::test]
        async fn cert_verify_hook_runs_once_with_the_whole_verified_chain() {
            let chain = Arc::new(Mutex::new(Vec::new()));
            let seen = chain.clone();
            let (hook, calls) = recording_hook(move |_, ctx| {
                let ders = ctx.chain().unwrap().iter().map(|c| c.to_der().unwrap());
                seen.lock().unwrap().extend(ders);
                true
            });
            handshake_with_fixture_server(&hook_peer(true, hook))
                .await
                .unwrap();

            assert_eq!(*calls.lock().unwrap(), [(true, 2, None)]);
            // leaf first, then its issuer, as needed to look the leaf up by its issuer's SPKI
            let leaf = X509::from_pem(&fixture("verify-leaf.crt")).unwrap();
            let ca = X509::from_pem(&fixture("verify-ca.crt")).unwrap();
            assert_eq!(
                *chain.lock().unwrap(),
                [leaf.to_der().unwrap(), ca.to_der().unwrap()]
            );
        }

        #[tokio::test]
        async fn cert_verify_hook_sees_a_late_name_constraint_failure_as_unverified() {
            // BoringSSL checks name constraints after the verify callback has run for the leaf, so
            // a per-certificate callback first sees the leaf as verified. The hook runs once, with
            // the final verdict. The leaf is for `verify.test`, but its CA permits only
            // `permitted.test`.
            let (hook, calls) = recording_hook(|_, _| true);
            let mut peer = hook_peer(false, hook);
            let ca = X509::from_pem(&fixture("name-constraint-ca.crt")).unwrap();
            peer.options.ca = Some(Arc::new(vec![ca].into_boxed_slice()));
            let connector = super::super::Connector::new(None);

            let (result, _) =
                handshake_through_leaf(&peer, &connector.ctx, "name-constraint-leaf.crt").await;

            assert!(result.is_err(), "the handshake must fail verification");
            // a hook returning `true` cannot accept a chain that failed
            assert_eq!(
                *calls.lock().unwrap(),
                [(false, 2, Some(PERMITTED_VIOLATION))]
            );
        }

        #[tokio::test]
        async fn cert_verify_hook_can_check_a_crlset() {
            use crate::tls::hash::{hash, MessageDigest};
            use crate::tls::x509::X509Ref;
            use std::collections::{HashMap, HashSet};

            /// Revoked serials by the SHA-256 of their issuer's SPKI, as in a CRLSet.
            type CrlSet = HashMap<Vec<u8>, HashSet<Vec<u8>>>;

            fn spki_sha256(cert: &X509Ref) -> Vec<u8> {
                let spki = cert.public_key().unwrap().public_key_to_der().unwrap();
                hash(MessageDigest::sha256(), &spki).unwrap().to_vec()
            }

            fn serial(cert: &X509Ref) -> Vec<u8> {
                cert.serial_number().to_bn().unwrap().to_vec()
            }

            fn crlset_hook(crlset: CrlSet) -> CertVerifyHook {
                Arc::new(move |verified, ctx| {
                    if !verified {
                        return false;
                    }
                    let chain = ctx.chain().unwrap();
                    let revoked = chain
                        .iter()
                        .zip(chain.iter().skip(1))
                        .any(|(cert, issuer)| {
                            crlset
                                .get(&spki_sha256(issuer))
                                .is_some_and(|serials| serials.contains(&serial(cert)))
                        });
                    if revoked {
                        ctx.set_error(Err(X509VerifyError::CERT_REVOKED));
                    }
                    !revoked
                })
            }

            let leaf = X509::from_pem(&fixture("verify-leaf.crt")).unwrap();
            let ca = X509::from_pem(&fixture("verify-ca.crt")).unwrap();
            // the leaf's serial is revoked under its issuer's key
            let revoked = CrlSet::from([(spki_sha256(&ca), HashSet::from([serial(&leaf)]))]);
            // the same serial under another key does not match
            let other_issuer = CrlSet::from([(spki_sha256(&leaf), HashSet::from([serial(&leaf)]))]);

            let connector = Connector::new(None);
            let peer = hook_peer(true, crlset_hook(revoked));
            let (result, server_err) = handshake_through(&peer, &connector.ctx).await;
            let err = result.unwrap_err();
            assert_eq!(err.etype(), &InvalidCert, "{err}");
            let server_err = server_err.unwrap();
            assert!(server_err.contains("CERTIFICATE_REVOKED"), "{server_err}");

            let peer = hook_peer(true, crlset_hook(other_issuer));
            handshake_through(&peer, &connector.ctx).await.0.unwrap();
        }

        #[tokio::test]
        async fn cert_verify_hook_rejection_reports_its_error() {
            let (hook, calls) = recording_hook(|_, ctx| {
                ctx.set_error(Err(X509VerifyError::CERT_REVOKED));
                false
            });
            let connector = Connector::new(None);
            let (result, server_err) =
                handshake_through(&hook_peer(true, hook), &connector.ctx).await;
            let err = result.unwrap_err();

            assert_eq!(*calls.lock().unwrap(), [(true, 2, None)]);
            assert_eq!(err.etype(), &InvalidCert, "{err}");
            // the server got the alert for X509_V_ERR_CERT_REVOKED
            let server_err = server_err.unwrap();
            assert!(server_err.contains("CERTIFICATE_REVOKED"), "{server_err}");
        }

        #[tokio::test]
        async fn cert_verify_hook_rejection_without_an_error_reports_application_verification() {
            let (hook, calls) = recording_hook(|_, _| false);
            let connector = Connector::new(None);
            let (result, server_err) =
                handshake_through(&hook_peer(true, hook), &connector.ctx).await;
            let err = result.unwrap_err();

            assert_eq!(*calls.lock().unwrap(), [(true, 2, None)]);
            // an error was recorded, so this is not reported as a generic handshake failure
            assert_eq!(err.etype(), &InvalidCert, "{err}");
            // X509_V_ERR_APPLICATION_VERIFICATION is sent as handshake_failure
            let server_err = server_err.unwrap();
            assert!(server_err.contains("HANDSHAKE_FAILURE"), "{server_err}");
        }

        #[tokio::test]
        async fn cert_verify_hook_panic_rejects_the_chain() {
            let (hook, calls) = recording_hook(|_, _| panic!("hook panicked"));
            let connector = Connector::new(None);
            let (result, server_err) =
                handshake_through(&hook_peer(true, hook.clone()), &connector.ctx).await;
            let err = result.unwrap_err();

            assert_eq!(*calls.lock().unwrap(), [(true, 2, None)]);
            assert_eq!(err.etype(), &InvalidCert, "{err}");
            let server_err = server_err.unwrap();
            assert!(server_err.contains("HANDSHAKE_FAILURE"), "{server_err}");

            // an untrusted chain still fails on its own error when the hook panics
            let (result, server_err) =
                handshake_through(&hook_peer(false, hook), &connector.ctx).await;
            let err = result.unwrap_err();
            assert_eq!(err.etype(), &InvalidCert, "{err}");
            // the alert is for the chain's own error, not X509_V_ERR_APPLICATION_VERIFICATION
            let server_err = server_err.unwrap();
            assert!(server_err.contains("UNKNOWN_CA"), "{server_err}");
            assert_eq!(
                calls.lock().unwrap().last(),
                Some(&(false, 1, Some(NO_LOCAL_ISSUER)))
            );

            // the context is still usable, with and without a hook
            handshake_through(&base_peer(true), &connector.ctx)
                .await
                .0
                .unwrap();
            let (hook, _) = recording_hook(|_, _| true);
            handshake_through(&hook_peer(true, hook), &connector.ctx)
                .await
                .0
                .unwrap();
        }

        #[tokio::test]
        async fn cert_verify_hook_cannot_accept_a_failed_chain() {
            let (hook, calls) = recording_hook(|_, _| true);
            let err = handshake_with_fixture_server(&hook_peer(false, hook))
                .await
                .unwrap_err();

            assert_eq!(*calls.lock().unwrap(), [(false, 1, Some(NO_LOCAL_ISSUER))]);
            assert_eq!(err.etype(), &InvalidCert, "{err}");
        }

        #[tokio::test]
        async fn cert_verify_hook_sees_hostname_mismatch() {
            let (hook, calls) = recording_hook(|_, _| true);
            let mut peer = hook_peer(true, hook);
            peer.sni = "other.test".to_string();
            handshake_with_fixture_server(&peer).await.unwrap_err();

            assert_eq!(
                *calls.lock().unwrap(),
                [(false, 2, Some(HOSTNAME_MISMATCH))]
            );
        }

        #[tokio::test]
        async fn cert_verify_hook_cannot_fail_the_handshake_when_verification_is_off() {
            // (trust the CA, disable verify_cert, clear the SNI) -> expected hook call
            let cases = [
                (false, true, false, (false, 1, Some(NO_LOCAL_ISSUER))),
                (true, true, false, (true, 2, None)),
                (true, false, true, (true, 2, None)),
            ];
            for (trust_ca, verify_off, no_sni, expected) in cases {
                let (hook, calls) = recording_hook(|_, ctx| {
                    ctx.set_error(Err(X509VerifyError::CERT_REVOKED));
                    false
                });
                let mut peer = hook_peer(trust_ca, hook);
                peer.options.verify_cert = !verify_off;
                if no_sni {
                    peer.sni.clear();
                }
                handshake_with_fixture_server(&peer).await.unwrap();
                assert_eq!(
                    *calls.lock().unwrap(),
                    [expected],
                    "{trust_ca} {verify_off} {no_sni}"
                );
            }
        }

        #[tokio::test]
        async fn cert_verify_hook_is_per_connection() {
            let connector = Connector::new(None);
            let (rejecting, rejected) = recording_hook(|_, _| false);
            let (accepting, accepted) = recording_hook(|_, _| true);

            let (result, _) =
                handshake_through(&hook_peer(true, rejecting.clone()), &connector.ctx).await;
            result.unwrap_err();
            let (result, _) = handshake_through(&base_peer(true), &connector.ctx).await;
            result.unwrap();
            let (result, _) =
                handshake_through(&hook_peer(true, accepting.clone()), &connector.ctx).await;
            result.unwrap();
            assert_eq!(rejected.lock().unwrap().len(), 1);
            assert_eq!(accepted.lock().unwrap().len(), 1);

            // interleaved on one context: each connection sees only its own hook
            let tasks: Vec<_> = (0..48)
                .map(|i| {
                    let ctx = connector.ctx.clone();
                    let peer = match i % 3 {
                        0 => hook_peer(true, rejecting.clone()),
                        1 => base_peer(true),
                        _ => hook_peer(true, accepting.clone()),
                    };
                    tokio::spawn(
                        async move { (i % 3, handshake_through(&peer, &ctx).await.0.is_ok()) },
                    )
                })
                .collect();
            for task in tasks {
                let (kind, ok) = task.await.unwrap();
                assert_eq!(ok, kind != 0, "connection kind {kind}");
            }
            assert_eq!(rejected.lock().unwrap().len(), 1 + 16);
            assert_eq!(accepted.lock().unwrap().len(), 1 + 16);
        }

        #[tokio::test]
        async fn cert_verify_hook_needs_the_trampoline() {
            // a context built without `Connector::new`
            let ctx = builder(None).build();
            let (hook, calls) = recording_hook(|_, _| false);
            let (result, _) = handshake_through(&hook_peer(true, hook), &ctx).await;
            let err = result.unwrap_err();

            assert_eq!(err.etype(), &InternalError, "{err}");
            assert!(calls.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn cert_verify_trampoline_without_a_hook_changes_nothing() {
            #[derive(Clone, Copy, Debug)]
            enum Case {
                Trusted,
                Untrusted,
                UntrustedVerifyOff,
                HostnameMismatch,
                NoSni,
            }
            let with_trampoline = Connector::new(None);
            let without_trampoline = builder(None).build();
            assert!(cert_verify::is_installed(with_trampoline.ctx.context()));
            assert!(!cert_verify::is_installed(without_trampoline.context()));

            for case in [
                Case::Trusted,
                Case::Untrusted,
                Case::UntrustedVerifyOff,
                Case::HostnameMismatch,
                Case::NoSni,
            ] {
                let mut outcomes = Vec::new();
                for ctx in [&*with_trampoline.ctx, &without_trampoline] {
                    let mut peer =
                        base_peer(!matches!(case, Case::Untrusted | Case::UntrustedVerifyOff));
                    match case {
                        Case::UntrustedVerifyOff => peer.options.verify_cert = false,
                        Case::HostnameMismatch => peer.sni = "other.test".to_string(),
                        Case::NoSni => peer.sni.clear(),
                        _ => {}
                    }
                    let (result, server_err) = handshake_through(&peer, ctx).await;
                    outcomes.push((result.map_err(|e| e.to_string()), server_err));
                }
                assert_eq!(outcomes[0], outcomes[1], "{case:?}");
            }
        }
    }

    /// Connects to a local TLS server with an ECDSA certificate over a duplex.
    async fn connect_locally(
        peer: &HttpPeer,
        connector: &Connector,
    ) -> Result<SslStream<DuplexStream>> {
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        let dir = env!("CARGO_MANIFEST_DIR");
        acceptor
            .set_certificate_chain_file(format!("{dir}/tests/keys/server.crt"))
            .unwrap();
        acceptor
            .set_private_key_file(format!("{dir}/tests/keys/key.pem"), SslFiletype::PEM)
            .unwrap();
        let acceptor = acceptor.build();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client, server) = tokio::join!(
            connect(client_io, peer, None, &connector.ctx),
            accept(&acceptor, server_io),
        );
        let stream = client?;
        server?;
        Ok(stream)
    }

    #[tokio::test]
    async fn sigalgs_are_per_connection() {
        let connector = Connector::new(None);
        let mut peer = HttpPeer::new("127.0.0.1:443", true, "pingora.org".into()).unwrap();
        peer.options.verify_cert = false;

        // An RSA-only list cannot authenticate the ECDSA server.
        peer.options.sigalgs = Some("rsa_pss_rsae_sha256".into());
        let err = connect_locally(&peer, &connector).await.unwrap_err();
        assert_eq!(err.etype(), &TLSHandshakeFailure);

        // The override must not change the shared connector's defaults.
        peer.options.sigalgs = None;
        connect_locally(&peer, &connector).await.unwrap();
        peer.options.sigalgs = Some("ecdsa_secp256r1_sha256".into());
        connect_locally(&peer, &connector).await.unwrap();

        for invalid in ["unknown_algorithm", "rsa_pss_rsae_sha256\0"] {
            peer.options.sigalgs = Some(invalid.into());
            let err = connect_locally(&peer, &connector).await.unwrap_err();
            assert_eq!(err.etype(), &InternalError);
        }
    }

    #[tokio::test]
    async fn upstream_streams_coalesce_writes_only_when_the_peer_enables_it() {
        let mut peer = HttpPeer::new("127.0.0.1:443", true, "pingora.org".into()).unwrap();
        peer.options.verify_cert = false;
        let connector = Connector::new(None);
        assert!(!connect_locally(&peer, &connector)
            .await
            .unwrap()
            .write_coalescing());

        peer.options.tls_write_coalescing = true;
        assert!(connect_locally(&peer, &connector)
            .await
            .unwrap()
            .write_coalescing());
    }
}
