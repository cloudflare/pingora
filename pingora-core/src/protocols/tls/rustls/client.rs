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

//! Rustls TLS client specific implementation

use crate::protocols::tls::rustls::TlsStream;
use crate::protocols::IO;
use pingora_error::ErrorType::{InvalidCert, TLSHandshakeFailure};
use pingora_error::{Error, OrErr, Result};
use pingora_rustls::{RusTlsError, TlsConnector};

// Perform the TLS handshake for the given connection with the given configuration
pub async fn handshake<S: IO>(
    connector: &TlsConnector,
    domain: &str,
    io: S,
) -> Result<TlsStream<S>> {
    let mut stream = TlsStream::from_connector(connector, domain, io)
        .await
        .or_err(TLSHandshakeFailure, "tls stream error")?;

    let handshake_result = stream.connect().await;
    match handshake_result {
        Ok(()) => Ok(stream),
        Err(e) => {
            let context = format!("TLS connect() failed: {e}, SNI: {domain}");
            // As with the other TLS backends, a rejected server certificate has its own type.
            let etype = if cert_rejected(&e) {
                InvalidCert
            } else {
                TLSHandshakeFailure
            };
            Error::e_explain(etype, context)
        }
    }
}

/// Whether the handshake failed because the server certificate was rejected.
fn cert_rejected(e: &Error) -> bool {
    let rustls_error = e
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .and_then(|io| io.get_ref())
        .and_then(|inner| inner.downcast_ref::<RusTlsError>());
    matches!(rustls_error, Some(RusTlsError::InvalidCertificate(_)))
}
