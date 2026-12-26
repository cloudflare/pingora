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

#![cfg(feature = "rustls")]

use pingora_core::protocols::tls::CaType;
use pingora_core::upstreams::peer::{HttpPeer, Peer};
use pingora_core::utils::tls::WrappedX509;
use std::sync::Arc;

fn load_ca(name: &str) -> WrappedX509 {
    let path = format!("{}/tests/certs/{name}", env!("CARGO_MANIFEST_DIR"));
    let der = pingora_rustls::load_pem_file_ca(&path).expect("failed to load test CA PEM");
    WrappedX509::parse(der).expect("failed to parse test CA DER")
}

fn peer_with_cas(cas: Option<Vec<WrappedX509>>) -> HttpPeer {
    let mut peer = HttpPeer::new(("127.0.0.1", 443), true, "example.com".to_string()).unwrap();
    peer.options.ca = cas.map(|c| Arc::from(c.into_boxed_slice()) as Arc<CaType>);
    peer
}

#[test]
fn different_per_peer_cas_have_different_reuse_hash() {
    let peer_a = peer_with_cas(Some(vec![load_ca("ca.crt")]));
    let peer_b = peer_with_cas(Some(vec![load_ca("alt-ca.crt")]));
    assert_ne!(peer_a.reuse_hash(), peer_b.reuse_hash());
}

#[test]
fn per_peer_ca_differs_from_default_ca_reuse_hash() {
    let peer_default = peer_with_cas(None);
    let peer_custom = peer_with_cas(Some(vec![load_ca("ca.crt")]));
    assert_ne!(peer_default.reuse_hash(), peer_custom.reuse_hash());
}

#[test]
fn identical_per_peer_cas_share_reuse_hash() {
    let peer_a1 = peer_with_cas(Some(vec![load_ca("ca.crt")]));
    let peer_a2 = peer_with_cas(Some(vec![load_ca("ca.crt")]));
    assert_eq!(peer_a1.reuse_hash(), peer_a2.reuse_hash());
}

#[test]
fn different_ca_sets_have_different_reuse_hash() {
    let peer_one = peer_with_cas(Some(vec![load_ca("ca.crt")]));
    let peer_two = peer_with_cas(Some(vec![load_ca("ca.crt"), load_ca("alt-ca.crt")]));
    assert_ne!(peer_one.reuse_hash(), peer_two.reuse_hash());
}
