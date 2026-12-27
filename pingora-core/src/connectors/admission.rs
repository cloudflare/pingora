// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Connection admission: queue for a connection instead of dialing on every pool miss.
//!
//! A peer opts in with [`PeerOptions::connect_admission`]. Without it, the connector reuses an
//! idle connection or dials immediately, as before.
//!
//! With it, a request that finds no idle connection waits in a FIFO queue for whichever comes
//! first: a connection another request releases, or a new connection. A request that stops
//! waiting does not abort the dial; the connection goes to the next waiter or the idle pool.
//!
//! Waiters queue per reuse group, the peers with one [`Peer::reuse_hash`], because only those
//! connections can serve them. Dials are limited per [scope](ConnectAdmission::scope), which can
//! span several reuse groups:
//!
//! - A group gets a new dial only while its waiters outnumber its dials in flight.
//! - A scope has at most [`ConnectAdmission::max_connects_in_flight`] dials in flight, its
//!   fixed dial window, and none during a backoff. A free dial goes to the group whose oldest
//!   waiter not yet covered by a dial is the oldest.
//! - A request that finds [`ConnectAdmission::max_waiters`] requests already waiting in its scope
//!   fails at once with [`CONNECT_ADMISSION_OVERFLOW`], without dialing. A request that queues
//!   again, after a connection it was handed turned out unusable, is not held to that bound.
//!
//! The state is per connector, unless connectors share a [`SharedAdmission`]. Either way it is
//! split into 16 shards by scope, each with its own lock. All of a scope's state is in one shard,
//! so requests whose scopes are in different shards do not wait for each other's lock, and a
//! release for a `reuse_hash` locks only the shards where requests for it might wait.
//!
//! Requests can carry different settings for one scope:
//!
//! - A request without [`PeerOptions::connect_admission`] never waits, but a connection it
//!   releases goes to the oldest waiter for the same `reuse_hash` before the idle pool.
//! - A request's own settings decide its waiter bound and the dials started when it queues. A
//!   dial keeps the settings it started with, and they decide the dials started when it
//!   finishes. When a backoff ends, the settings of the request that queued in the scope most
//!   recently apply.
//! - A reuse group stays in the scope of the request that created it until it has no waiters and
//!   no dials. Give the peers with one `reuse_hash` one scope: a request whose scope differs from
//!   its group's joins the group only if the two scopes share a shard, and otherwise queues apart,
//!   in its own scope. A connection released for the `reuse_hash` then goes to the oldest waiter
//!   of one of the groups, picked at random.
//! - A dial uses the peer of the waiter it covers, the oldest one not yet covered, and runs on
//!   the runtime that waiter queued on. Its connection still goes to the oldest waiter of the
//!   group, so a peer's tracer and hooks may see a connection that serves another request.
//!
//! [`PeerOptions::total_connection_timeout`] bounds the wait, or
//! [`ConnectAdmission::handshake_timeout`] when it is not set. When it expires the request fails
//! with [`ConnectTimedout`], like a connect timeout without admission.
//!
//! Admission cannot see that the client a request serves has gone. Connections go to the oldest
//! waiters first, and those are the most likely to have lost their client, so a caller should
//! drop a waiting request once its client has gone. Otherwise a server that slows down spends the
//! connections it has on requests nobody waits for, and can serve fewer requests than if every
//! request dialed. Dropping is safe: a waiter that is dropped leaves the queue at once and passes
//! on anything handed to it, to the next waiter or the idle pool, and the dials run in their own
//! tasks, so they go on for the other waiters. For a request that has no cache fill to complete,
//! pingora-proxy drops the connect to an admitted HTTP/1-only peer once the downstream session's
//! `wait_downstream_gone` finds the client gone.
//!
//! When a dial finishes:
//!
//! - On success the connection goes to the oldest waiter of its group, or to the idle pool if
//!   none is left, and the backoff shortens.
//! - On any failure every waiter keeps waiting, and the backoff starts or extends. A server that
//!   is overloaded times out, resets or closes new connections, and backing off lets the
//!   connections it already has serve the waiters. A refused or unroutable dial costs the server
//!   nothing, so it does not back off: the breaker below stops dialing a server that keeps
//!   refusing. It still backs off when [`SharedAdmission::set_max_down`] keeps the breaker from
//!   tripping.
//!
//! A breaker stops dialing a server that is gone. It counts two kinds of failed dials, each in a
//! row with no successful dial between them; other failures neither count nor reset the counts:
//!
//! - Refused or unroutable dials ([`ConnectRefused`], [`ConnectNoRoute`]) count per scope.
//! - Dials whose server certificate was rejected ([`InvalidCert`]) count per `reuse_hash`,
//!   because they come from the settings of the peers with that hash rather than from the server.
//!   Such a count is forgotten once no request with that `reuse_hash` waits and no dial for one
//!   is in flight, unless it tripped.
//!
//! When a count reaches [`ConnectAdmission::breaker_failures`], the scope, or the peers with that
//! `reuse_hash` in it, are down for [`ConnectAdmission::breaker_down_time`]. While down, no dial
//! starts, the waiters fail at once with the last dial's error type, and so does a request that
//! finds no idle connection; one that finds an idle connection still uses it. After the down time
//! one dial at a time probes the server, for the next requests that queue, and one successful
//! dial ends it. A probe that fails the same way makes it down again. A probe that fails another
//! way only backs off. With no probe within another down time, the breaker forgets the trip.
//!
//! [`SharedAdmission::set_max_down`] caps the scopes that may be down at once. A scope that would
//! go down beyond the cap only backs off, and its waiters keep waiting.
//!
//! The state of a scope, including its backoff and failure counts, is dropped once it has no
//! waiters, no dials, no pause, no down time and no trip waiting for a probe or to be forgotten.
//!
//! Each request that queues reports [`AdmissionEvent::Queued`] and then exactly one of
//! [`AdmissionEvent::Served`], [`AdmissionEvent::WaitTimedOut`], [`AdmissionEvent::WaitFailed`]
//! and [`AdmissionEvent::WaitCancelled`]. A request that fails
//! without queueing reports [`AdmissionEvent::Overflow`] or [`AdmissionEvent::RejectedWhileDown`]
//! instead. A dial reports its events before the waiters it fails report theirs; otherwise
//! events from different requests and dials come in no guaranteed order.
//!
//! A dial's task runs on the runtime of the request it covers; with an offload runtime
//! configured on the connector, its connect and handshake run on the offload runtime instead, and
//! hold the dial's place in the window until they end, even if the request's runtime shuts down
//! first. A scope's timer runs on the runtime of the task of the dial that armed it, never on
//! the offload runtime. A connection's idle watch runs on the runtime of the request that
//! released it, of the waiting request that passed it on, or of the dial's task. Connectors that
//! share a [`SharedAdmission`] across
//! runtimes should keep those runtimes alive together: a dial or timer dropped at runtime
//! shutdown is given back, but a waiting request on another runtime then waits for the next
//! request, dial or its deadline.
//!
//! Admission applies to [`TransportConnector::get_stream`], the path HTTP/1 sessions use;
//! [`TransportConnector::new_stream`] and the HTTP/2 connector always dial.
//!
//! [`PeerOptions::connect_admission`]: crate::upstreams::peer::PeerOptions::connect_admission
//! [`PeerOptions::total_connection_timeout`]: crate::upstreams::peer::PeerOptions::total_connection_timeout
//! [`Peer::reuse_hash`]: crate::upstreams::peer::Peer::reuse_hash
//! [`TransportConnector::get_stream`]: super::TransportConnector::get_stream
//! [`TransportConnector::new_stream`]: super::TransportConnector::new_stream

use super::{
    admission_dial, idle_expired, l4, l4::BindTo, pool_put, pool_stream, stream_matches_peer,
    test_reusable_stream, tls, tls::TlsConnector, usable_for, IdleWatch, PoolCallback,
    PooledStream, PreferredHttpVersion,
};
use crate::offload::OffloadRuntime;
use crate::protocols::Stream;
use crate::upstreams::peer::{Peer, ALPN};
use futures::FutureExt;
use parking_lot::{Mutex, MutexGuard};
use pingora_error::{Error, ErrorSource, ErrorType, ErrorType::*, Result, RetryType};
use pingora_pool::ConnectionPool;
use rand::Rng;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::Instant;

// A request's wait and a scope's timer use pingora's fast timers, like the connector's other
// timeouts. This module's tests use tokio's instead, whose clock they pause.
#[cfg(not(test))]
use pingora_timeout as time;
#[cfg(test)]
use tokio::time;

/// Per-peer settings for connection admission. See the [module docs](self).
///
/// With admission on, [`PeerOptions::total_connection_timeout`] bounds how long a request waits
/// for any connection, released or dialed, rather than the request's own dial.
/// [`PeerOptions::connection_timeout`] still bounds the TCP connect of each dial, and
/// [`Self::handshake_timeout`] bounds its TLS handshake.
///
/// [`PeerOptions::total_connection_timeout`]: crate::upstreams::peer::PeerOptions::total_connection_timeout
/// [`PeerOptions::connection_timeout`]: crate::upstreams::peer::PeerOptions::connection_timeout
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectAdmission {
    /// The dial window of a [scope](Self::scope): the most dials it may have in flight, per
    /// connector, or per [`SharedAdmission`] for connectors that share one. The window is fixed:
    /// dial times and outcomes do not change it. Default: 2.
    ///
    /// A dial is started only for a waiter that no dial in flight covers, so a scope whose
    /// requests are served by released connections dials less than this.
    pub max_connects_in_flight: NonZeroU16,
    /// The number of refused or unroutable dials in a row in a scope, or of dials in a row whose
    /// server certificate was rejected for one `reuse_hash`, with no successful dial between
    /// them, that make the scope, or the peers with that `reuse_hash`, down for
    /// [`Self::breaker_down_time`]. See the [module docs](self). Default: 4.
    ///
    /// It should exceed [`Self::max_connects_in_flight`]: when a whole window of dials is
    /// refused at once, a breaker no larger than the window trips on that single batch, while a
    /// larger one lets the dials that follow confirm the failure first.
    pub breaker_failures: NonZeroU16,
    /// How long a scope, or the peers with one `reuse_hash`, stay down once
    /// [`Self::breaker_failures`] dials in a row failed. It does not grow with further trips.
    /// Down times never exceed an hour. Default: 2 s.
    pub breaker_down_time: Duration,
    /// The pause before new dials after a failed dial, except a refused or unroutable one (see
    /// the [module docs](self)). It doubles on each further failed dial, up to
    /// [`Self::backoff_max`], and each pause adds [`Self::backoff_jitter`]. Each successful dial
    /// halves it, to none once it is below this value; a pause already in progress still runs to
    /// its end. The doubling is forgotten once a scope has no waiters, no dials and no pause
    /// left. Default: 50 ms.
    pub backoff_initial: Duration,
    /// The longest pause before jitter. Pauses, jitter included, never exceed an hour.
    /// Default: 2 s.
    pub backoff_max: Duration,
    /// The most added at random to each pause, so that processes that back off from one server
    /// together do not all dial it again at once. Zero turns jitter off. Default: 100 ms.
    pub backoff_jitter: Duration,
    /// Bound on the TLS handshake of a dial. It is independent of how long any request waits,
    /// so a request that gives up does not abort a handshake the server has already started.
    ///
    /// For peers that cannot change their options in place (whose
    /// [`Peer::get_mut_peer_options`] returns `None`), the handshake is still bounded by
    /// [`PeerOptions::connection_timeout`] as well, and the shorter of the two applies.
    ///
    /// It also bounds a dial's TCP connect when [`PeerOptions::connection_timeout`] is not set,
    /// a custom L4 connect when it is not, and the wait when
    /// [`PeerOptions::total_connection_timeout`] is not set. Default: 10 s.
    ///
    /// With s2n, a failed handshake, such as a rejected server certificate, is reported only
    /// after the peer's `max_blinding_delay`, 30 s by default. A dial whose handshake timeout
    /// ends first counts as timed out, not as rejected, so the breaker does not see it.
    ///
    /// [`Peer::get_mut_peer_options`]: crate::upstreams::peer::Peer::get_mut_peer_options
    /// [`PeerOptions::connection_timeout`]: crate::upstreams::peer::PeerOptions::connection_timeout
    /// [`PeerOptions::total_connection_timeout`]: crate::upstreams::peer::PeerOptions::total_connection_timeout
    pub handshake_timeout: Duration,
    /// The peers that share one dial window ([`Self::max_connects_in_flight`]), failure count
    /// ([`Self::breaker_failures`]), backoff and waiter bound ([`Self::max_waiters`]). `None`, the
    /// default, uses the peer's [`Peer::reuse_hash`].
    ///
    /// A waiter is still served only by connections with its own `reuse_hash`. Give peers that
    /// reach the same server but differ in `reuse_hash` the same scope, for example a hash of
    /// the server address, so that their dials count against one window.
    ///
    /// [`Peer::reuse_hash`]: crate::upstreams::peer::Peer::reuse_hash
    pub scope: Option<u64>,
    /// The most requests that may wait in one scope. A request that finds this many already
    /// waiting fails at once with [`CONNECT_ADMISSION_OVERFLOW`]. Default: 1024.
    pub max_waiters: usize,
}

// Evaluated at compile time, so these cannot panic.
const DEFAULT_MAX_CONNECTS_IN_FLIGHT: NonZeroU16 = NonZeroU16::new(2).unwrap();
const DEFAULT_BREAKER_FAILURES: NonZeroU16 = NonZeroU16::new(4).unwrap();

impl Default for ConnectAdmission {
    fn default() -> Self {
        ConnectAdmission {
            max_connects_in_flight: DEFAULT_MAX_CONNECTS_IN_FLIGHT,
            breaker_failures: DEFAULT_BREAKER_FAILURES,
            breaker_down_time: Duration::from_secs(2),
            backoff_initial: Duration::from_millis(50),
            backoff_max: Duration::from_secs(2),
            backoff_jitter: Duration::from_millis(100),
            handshake_timeout: Duration::from_secs(10),
            scope: None,
            max_waiters: 1024,
        }
    }
}

/// The error type of a request that finds [`ConnectAdmission::max_waiters`] requests already
/// waiting.
///
/// Such a request fails before any dial, so the server never saw it, and retrying it on another
/// server is safe. A custom type lets callers tell it apart from a failed dial, but a caller that
/// picks the connect failures to retry by error type does not match it unless it lists it.
pub const CONNECT_ADMISSION_OVERFLOW: ErrorType = ErrorType::Custom("ConnectAdmissionOverflow");

/// Where a waiting request's connection came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServedFrom {
    /// The idle pool, found when the request started waiting.
    Pool,
    /// Released by another request while this one waited.
    Released,
    /// A new connection.
    Dialed,
}

/// How a dial ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DialOutcome {
    /// Connected.
    Ok,
    /// The TCP connect or TLS handshake timed out.
    TimedOut,
    /// Refused or unroutable ([`ConnectRefused`] or [`ConnectNoRoute`]). Counts toward the
    /// breaker of the scope. It starts no backoff, unless [`SharedAdmission::set_max_down`]
    /// keeps the breaker from tripping.
    Unreachable,
    /// The server certificate was rejected ([`InvalidCert`]). Counts toward the breaker of the
    /// peers with the dial's `reuse_hash`.
    CertRejected,
    /// Any other failure, such as a reset or closed connection or another TLS error.
    Failed,
}

impl DialOutcome {
    fn of(res: &Result<Stream>) -> Self {
        match res {
            Ok(_) => DialOutcome::Ok,
            Err(e) => match e.etype() {
                ConnectTimedout => DialOutcome::TimedOut,
                ConnectRefused | ConnectNoRoute => DialOutcome::Unreachable,
                InvalidCert => DialOutcome::CertRejected,
                _ => DialOutcome::Failed,
            },
        }
    }
}

/// What tripped a breaker: see the [module docs](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TripCause {
    /// Refused or unroutable dials, which make the whole scope down.
    Unreachable,
    /// Rejected server certificates, which make the peers with one `reuse_hash` down.
    CertRejected,
}

/// Events reported to an [`AdmissionCallback`]. Only peers with admission on report them.
///
/// Each `Queued` is followed by exactly one of `Served`, `WaitTimedOut`, `WaitFailed` and
/// `WaitCancelled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdmissionEvent {
    /// A request found no idle connection and started waiting.
    Queued,
    /// A waiting request got a connection.
    Served {
        /// Where the connection came from.
        from: ServedFrom,
        /// How long the request waited.
        waited: Duration,
    },
    /// A waiting request reached its deadline without a connection.
    WaitTimedOut {
        /// How long the request waited.
        waited: Duration,
    },
    /// A waiting request failed: a breaker tripped, or admission dropped the waiter without
    /// handing it anything, for example after a panic, and it failed with `InternalError`.
    WaitFailed {
        /// How long the request waited.
        waited: Duration,
    },
    /// A waiting request was dropped, for example because its caller gave up or its client left,
    /// before it got a connection.
    WaitCancelled {
        /// How long the request waited.
        waited: Duration,
    },
    /// A dial finished.
    DialDone {
        /// How long the TCP connect and TLS handshake took, excluding any wait for an offload
        /// thread.
        elapsed: Duration,
        /// How it ended.
        outcome: DialOutcome,
    },
    /// A failed dial paused new dials in a scope.
    BackoffEntered {
        /// The pause this failure asked for, from now. Dials resume at the later of its end and
        /// the end of a pause already running.
        pause: Duration,
    },
    /// A request found no idle connection and [`ConnectAdmission::max_waiters`] requests already
    /// waiting, so it failed at once.
    Overflow,
    /// A breaker tripped: the scope, or the peers with one `reuse_hash`, are down.
    Tripped {
        /// Which breaker tripped.
        cause: TripCause,
    },
    /// A breaker would have tripped a scope, but [`SharedAdmission::set_max_down`] scopes are
    /// already down, so it only backed off.
    TripCapped,
    /// A successful dial ended a trip.
    Recovered {
        /// Which breaker had tripped.
        cause: TripCause,
    },
    /// No probe started within [`ConnectAdmission::breaker_down_time`] of a trip's down time
    /// ending, or of its last probe failing another way, so the breaker forgot the trip and its
    /// failure count.
    TripForgotten {
        /// Which breaker had tripped.
        cause: TripCause,
    },
    /// A request found no idle connection while its scope, or its `reuse_hash`, was down, so it
    /// failed at once.
    RejectedWhileDown,
}

/// Callback for observing connection admission, set in
/// [`ConnectorOptions::admission_callback`](super::ConnectorOptions::admission_callback).
///
/// It runs inline on the connect and release paths, so it should only update counters.
pub type AdmissionCallback = Arc<dyn Fn(&AdmissionEvent) + Send + Sync>;

/// Connection admission state that several connectors share, set in
/// [`ConnectorOptions::shared_admission`](super::ConnectorOptions::shared_admission).
///
/// Connectors that share it share each scope's dial window, failure counts, backoff, down time
/// and waiter bound. Each keeps its own idle pool and waiters: a connection that one connector
/// releases serves only its own waiters. See the [module docs](self) for sharing it across
/// runtimes.
#[derive(Clone, Default)]
pub struct SharedAdmission(Arc<AdmissionCore>);

impl SharedAdmission {
    /// Create admission state to share between connectors.
    pub fn new() -> Self {
        Self::default()
    }

    /// Caps the scopes that refused or unroutable dials may make down at once, across the
    /// connectors that share this state. A scope counts from its trip until a successful dial
    /// ends it or the breaker forgets it. A scope that would go down beyond the cap only backs
    /// off, and its waiters keep waiting. Breakers per `reuse_hash` do not count. Default: no
    /// cap.
    ///
    /// Set it from the number of servers the connectors reach, for example a tenth of them, and
    /// update it as servers come and go.
    pub fn set_max_down(&self, max: usize) {
        self.0.max_down.store(max, Ordering::Relaxed);
    }
}

impl fmt::Debug for SharedAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedAdmission").finish_non_exhaustive()
    }
}

/// log2 of the number of shards of admission state.
const SHARD_BITS: u32 = 4;

/// The number of shards of admission state, each with its own lock, as in the idle pool's LRU.
const SHARDS: usize = 1 << SHARD_BITS;

// A `ShardSet` holds one bit per shard.
const _: () = assert!(SHARDS <= u32::BITS as usize);

/// The waiters, dials and backoff of the connectors that share a [`SharedAdmission`], split into
/// [`SHARDS`] shards by scope. All of a scope's state, its reuse groups included, is in one shard,
/// so every critical section takes one shard's lock, and none takes two.
struct AdmissionCore {
    shards: [Mutex<State>; SHARDS],
    next_connector: AtomicU64,
    /// Waiter ids, in queueing order.
    next_waiter: AtomicU64,
    /// See [`SharedAdmission::set_max_down`].
    max_down: AtomicUsize,
    /// The scopes whose refused or unroutable dials tripped them, in every shard, until a
    /// successful dial ends the trip, it is forgotten, or the scope is removed. See
    /// [`SharedAdmission::set_max_down`].
    down: Arc<AtomicUsize>,
}

impl Default for AdmissionCore {
    fn default() -> Self {
        let down = Arc::new(AtomicUsize::new(0));
        AdmissionCore {
            shards: std::array::from_fn(|shard| Mutex::new(State::new(shard, down.clone()))),
            next_connector: AtomicU64::new(0),
            next_waiter: AtomicU64::new(0),
            max_down: AtomicUsize::new(usize::MAX),
            down,
        }
    }
}

impl AdmissionCore {
    fn shard(&self, scope: ScopeKey) -> MutexGuard<'_, State> {
        self.shards[scope.shard()].lock()
    }

    /// Counts one more scope as down, unless [`SharedAdmission::set_max_down`] scopes already
    /// are. Returns whether it did.
    fn reserve_down(&self) -> bool {
        let max = self.max_down.load(Ordering::Relaxed);
        let mut down = self.down.load(Ordering::Relaxed);
        while down < max {
            match self.down.compare_exchange_weak(
                down,
                down + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => down = now,
            }
        }
        false
    }
}

/// The index of `hash` among `1 << bits` slots, by Fibonacci hashing: multiply by 2^64 divided by
/// the golden ratio and keep the top bits. Every bit of the hash affects the slot, so a custom
/// `reuse_hash` or scope with poor low bits (small or sequential values, say) still spreads
/// across slots. See Knuth, The Art of Computer Programming, vol. 3, section 6.4, and
/// <https://en.wikipedia.org/wiki/Hash_function#Fibonacci_hashing>.
fn fibonacci_index(hash: u64, bits: u32) -> usize {
    (hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize
}

/// A set of shards, by index.
#[derive(Clone, Copy, Default)]
struct ShardSet(u32);

impl ShardSet {
    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn without(self, shard: Option<usize>) -> Self {
        ShardSet(shard.map_or(self.0, |shard| self.0 & !(1 << shard)))
    }

    /// The shards in order from one of them picked at random, wrapping around, so that when
    /// requests for one `reuse_hash` wait in several shards, none is always visited first.
    fn starting_at_random(self) -> impl Iterator<Item = usize> {
        let count = self.0.count_ones() as usize;
        // Most sets hold one shard: skip the random draw for them.
        let start = if count > 1 {
            let mut set = self;
            set.nth(rand::thread_rng().gen_range(0..count)).unwrap_or(0)
        } else {
            0
        };
        let from_start = u32::MAX << start;
        ShardSet(self.0 & from_start).chain(ShardSet(self.0 & !from_start))
    }
}

impl Iterator for ShardSet {
    type Item = usize;

    /// The lowest shard left.
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let shard = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(shard)
    }
}

/// A reuse group: a connector and a `reuse_hash`. A shard has at most one group per key, but
/// requests whose scopes are in different shards make one each.
type GroupKey = (u64, u64);

/// A scope: a `reuse_hash`, or one set in [`ConnectAdmission::scope`], kept apart so that the two
/// cannot collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ScopeKey {
    Reuse(u64),
    Custom(u64),
}

impl ScopeKey {
    fn of(adm: &ConnectAdmission, reuse_hash: u64) -> Self {
        adm.scope
            .map_or(ScopeKey::Reuse(reuse_hash), ScopeKey::Custom)
    }

    /// The shard that holds this scope's state.
    fn shard(self) -> usize {
        let (ScopeKey::Reuse(hash) | ScopeKey::Custom(hash)) = self;
        fibonacci_index(hash, SHARD_BITS)
    }
}

/// One shard of admission state: some scopes, and the reuse groups in them.
struct State {
    /// This shard's index, which picks its waiter counters.
    shard: usize,
    groups: HashMap<GroupKey, Group>,
    scopes: HashMap<ScopeKey, Scope>,
    /// [`AdmissionCore::down`].
    down: Arc<AtomicUsize>,
}

/// The waiters in one shard that only connections of one connector and `reuse_hash` can serve.
struct Group {
    scope: ScopeKey,
    /// In id order, so oldest first.
    waiters: VecDeque<Waiter>,
    /// Dials started for this group and not finished. Each covers one waiter.
    dials_in_flight: usize,
    /// The waiter counters of the group's connector, kept in step with `waiters`.
    counters: Arc<WaitingCounters>,
}

/// The dials, failure counts, backoff and waiter bound that the groups of one scope share.
struct Scope {
    groups: Vec<GroupKey>,
    waiters: usize,
    dials_in_flight: usize,
    backoff: Backoff,
    /// Counts refused or unroutable dials.
    breaker: Breaker,
    /// Count rejected server certificates, per `reuse_hash`. An entry exists only while it is
    /// tripped, or its count is not zero and a group of its `reuse_hash` is in the scope.
    cert_breakers: HashMap<u64, Breaker>,
    /// When the earliest pending timer task fires. It hands out free dials when the backoff
    /// ends, and moves the breakers on when their down time ends or their trip is to be
    /// forgotten. A timer is pending whenever one of those is due, so that the scope is kept
    /// until then and eventually removed. A later timer task may still be pending as well; its
    /// firing only recomputes what is due.
    timer_at: Option<Instant>,
    /// The settings of the request that queued here most recently, for the scope's timer.
    adm: ConnectAdmission,
}

struct Waiter {
    id: u64,
    tx: oneshot::Sender<Handoff>,
    /// Dials with this request's peer, on its runtime, when a dial covers it.
    dialer: Arc<dyn Dialer>,
}

/// What a waiter receives. Whoever sends it has already removed the waiter from its queue.
enum Handoff {
    /// A released or dialed stream, with the idle deadline it keeps if this waiter is cancelled
    /// before it takes the stream.
    Stream(Stream, ServedFrom, Option<Instant>),
    Failed(Box<Error>),
    /// A connection that went into the idle pool while this waiter waited, taken out for it.
    Pooled(PooledStream),
}

enum Registered {
    /// The idle pool had a connection after all.
    Pooled(PooledStream),
    /// Queued, with the dials to start.
    Waiting(WaitGuard, Vec<Grant>),
    /// The scope already has this many waiters.
    Overflow(usize),
    /// The scope, or the request's `reuse_hash`, is down.
    Down(DownError),
}

/// Starts a dial with a waiting request's peer.
trait Dialer: Send + Sync {
    /// Spawns a dial already counted in `group` and `scope`. The dial gives its count back when
    /// it finishes, or when its task is dropped.
    fn spawn(&self, adm: ConnectAdmission, group: GroupKey, scope: ScopeKey);

    /// The waiting request's runtime, which runs its dials and the tasks it starts.
    fn runtime(&self) -> &Handle;
}

struct PeerDialer<P> {
    admission: Arc<Admission>,
    peer: P,
    runtime: Handle,
}

impl<P: Peer + Send + Sync + 'static> Dialer for PeerDialer<P> {
    fn runtime(&self) -> &Handle {
        &self.runtime
    }

    fn spawn(&self, adm: ConnectAdmission, group: GroupKey, scope: ScopeKey) {
        let pending = PendingDial {
            admission: self.admission.clone(),
            group,
            scope,
            runtime: self.runtime.clone(),
            armed: true,
        };
        let peer = self.peer.clone();
        self.runtime.spawn(async move {
            let admission = pending.admission.clone();
            admission.run_dial(peer, adm, pending).await;
        });
    }
}

/// A dial counted in its group and scope, to start once the lock is released.
struct Grant {
    dialer: Arc<dyn Dialer>,
    adm: ConnectAdmission,
    group: GroupKey,
    scope: ScopeKey,
}

fn start_dials(grants: Vec<Grant>) {
    for grant in grants {
        grant.dialer.spawn(grant.adm, grant.group, grant.scope);
    }
}

/// A started dial that has not given back its count. Dropping it armed, when the dial task is
/// dropped at runtime shutdown, gives the count back.
struct PendingDial {
    admission: Arc<Admission>,
    group: GroupKey,
    scope: ScopeKey,
    /// The runtime of the dial's task, which also runs the scope timer the dial arms. Never the
    /// offload runtime, even when the dial finishes there.
    runtime: Handle,
    armed: bool,
}

impl Drop for PendingDial {
    fn drop(&mut self) {
        if self.armed {
            self.admission.dial_dropped(self.group, self.scope);
        }
    }
}

thread_local! {
    /// Set while a dropped dial gives back its count.
    static GIVING_BACK: Cell<bool> = const { Cell::new(false) };
}

/// The longest pause, so that the end of a pause is always representable.
const MAX_PAUSE: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct Backoff {
    /// The current pause before jitter, zero when there is none.
    pause: Duration,
    until: Option<Instant>,
}

impl Backoff {
    fn end(&self, now: Instant) -> Option<Instant> {
        self.until.filter(|until| *until > now)
    }

    /// Double the pause and pause new dials for it, plus jitter.
    fn extend(&mut self, adm: &ConnectAdmission, now: Instant) -> Duration {
        self.pause = if self.pause.is_zero() {
            adm.backoff_initial
        } else {
            self.pause.saturating_mul(2)
        }
        .min(adm.backoff_max)
        .min(MAX_PAUSE);
        let jitter = adm.backoff_jitter.min(MAX_PAUSE);
        let jitter = if jitter.is_zero() {
            jitter
        } else {
            jitter.mul_f64(rand::thread_rng().gen_range(0.0..=1.0))
        };
        let pause = (self.pause + jitter).min(MAX_PAUSE);
        let until = now.checked_add(pause).unwrap_or(now);
        self.until = Some(self.until.map_or(until, |u| u.max(until)));
        pause
    }

    /// After a successful dial: halve the pause. A pause in progress still runs to its end, so
    /// that successful dials interleaved with failed ones cannot keep cutting it short.
    fn recover(&mut self, adm: &ConnectAdmission) {
        self.pause /= 2;
        if self.pause < adm.backoff_initial {
            self.pause = Duration::ZERO;
        }
    }
}

/// Counts the failed dials of one kind that make a scope, or one `reuse_hash` in it, look down,
/// and holds it down once they trip it. See the [module docs](self).
#[derive(Default)]
struct Breaker {
    /// Failed dials of this breaker's kind since the last successful dial.
    failures: usize,
    tripped: Option<Tripped>,
}

struct Tripped {
    /// Down until then. Afterwards, one dial at a time probes.
    until: Instant,
    /// When to forget the trip if no probe has started by then.
    forget_at: Instant,
    /// For the requests that fail while it is down.
    error: DownError,
}

/// Whether a failed dial tripped a breaker.
#[derive(PartialEq, Eq)]
enum Trip {
    No,
    Tripped,
    /// It would have tripped, but too many scopes are already down.
    Capped,
}

impl Breaker {
    fn is_down(&self, now: Instant) -> bool {
        self.tripped.as_ref().is_some_and(|t| t.until > now)
    }

    fn is_probing(&self, now: Instant) -> bool {
        self.tripped.as_ref().is_some_and(|t| t.until <= now)
    }

    /// When the timer should next move this breaker on: at the end of its down time, then when
    /// its trip is to be forgotten, unless a probe is in flight, whose end decides instead.
    fn deadline(&self, now: Instant, probe_in_flight: bool) -> Option<Instant> {
        let tripped = self.tripped.as_ref()?;
        if tripped.until > now {
            Some(tripped.until)
        } else if probe_in_flight {
            None
        } else {
            Some(tripped.forget_at)
        }
    }

    /// Forgets a trip whose probe never came. Returns whether it did.
    fn forget_if_due(&mut self, now: Instant, probe_in_flight: bool) -> bool {
        if probe_in_flight || self.tripped.as_ref().is_none_or(|t| t.forget_at > now) {
            return false;
        }
        self.tripped = None;
        self.failures = 0;
        true
    }

    /// After a successful dial. Returns whether that ended a trip.
    fn succeed(&mut self) -> bool {
        self.failures = 0;
        self.tripped.take().is_some()
    }

    /// Counts a failed dial of this breaker's kind. A closed breaker trips only if `may_trip`,
    /// called only then, returns true. `error` gets the count including this dial.
    fn fail(
        &mut self,
        adm: &ConnectAdmission,
        now: Instant,
        may_trip: impl FnOnce() -> bool,
        error: impl FnOnce(usize) -> DownError,
    ) -> Trip {
        self.failures += 1;
        if self.is_down(now) {
            // A dial started before the trip.
            return Trip::No;
        }
        let probing = self.is_probing(now);
        if !probing && self.failures < usize::from(adm.breaker_failures.get()) {
            return Trip::No;
        }
        if !probing && !may_trip() {
            return Trip::Capped;
        }
        let down_time = adm.breaker_down_time.min(MAX_PAUSE);
        let until = now.checked_add(down_time).unwrap_or(now);
        self.tripped = Some(Tripped {
            until,
            forget_at: until.checked_add(down_time).unwrap_or(until),
            error: error(self.failures),
        });
        Trip::Tripped
    }

    /// After a probe that failed in a way this breaker does not count: probe again, and give
    /// the next probe another down time before forgetting the trip.
    fn keep_probing(&mut self, adm: &ConnectAdmission, now: Instant) {
        if let Some(tripped) = self.tripped.as_mut().filter(|t| t.until <= now) {
            let down_time = adm.breaker_down_time.min(MAX_PAUSE);
            tripped.forget_at = now.checked_add(down_time).unwrap_or(now);
        }
    }
}

/// The error of the dial that tripped a breaker, for the requests that fail while it is down.
/// Each gets its own copy of the error type, source, retry decision and description.
#[derive(Clone)]
struct DownError {
    etype: ErrorType,
    esource: ErrorSource,
    retry: RetryType,
    description: String,
}

impl DownError {
    fn new<P: Peer>(dial_error: &Error, peer: &P, failures: usize, cause: TripCause) -> Self {
        let what = match cause {
            TripCause::Unreachable => "were refused or unroutable",
            TripCause::CertRejected => "had their server certificate rejected",
        };
        DownError {
            etype: dial_error.etype().clone(),
            esource: dial_error.esource().clone(),
            retry: dial_error.retry,
            description: format!(
                "{failures} dials in a row {what} in the admission scope of {peer}, the last with: {dial_error}"
            ),
        }
    }

    fn error(&self, context: impl fmt::Display) -> Box<Error> {
        let mut e = Error::explain(
            self.etype.clone(),
            format!("{context}: {}", self.description),
        );
        e.esource = self.esource.clone();
        e.retry = self.retry;
        e
    }
}

impl Scope {
    fn new(adm: &ConnectAdmission) -> Self {
        Scope {
            groups: Vec::new(),
            waiters: 0,
            dials_in_flight: 0,
            backoff: Backoff::default(),
            breaker: Breaker::default(),
            cert_breakers: HashMap::new(),
            timer_at: None,
            adm: adm.clone(),
        }
    }

    /// Dials in flight for the peers with `reuse_hash`, across the scope's groups.
    fn dials_for(&self, groups: &HashMap<GroupKey, Group>, reuse_hash: u64) -> usize {
        self.groups
            .iter()
            .filter(|key| key.1 == reuse_hash)
            .filter_map(|key| groups.get(key))
            .map(|group| group.dials_in_flight)
            .sum()
    }

    /// The error for a request with `reuse_hash` that finds no idle connection, if the scope or
    /// that `reuse_hash` is down.
    fn down_error(&self, reuse_hash: u64, now: Instant) -> Option<&DownError> {
        [Some(&self.breaker), self.cert_breakers.get(&reuse_hash)]
            .into_iter()
            .flatten()
            .find(|breaker| breaker.is_down(now))
            .and_then(|breaker| breaker.tripped.as_ref())
            .map(|tripped| &tripped.error)
    }

    /// Forgets the trips whose probe never came, and returns their causes.
    fn forget_stale_trips(
        &mut self,
        groups: &HashMap<GroupKey, Group>,
        now: Instant,
    ) -> Vec<TripCause> {
        let mut forgotten = Vec::new();
        let probing = self.dials_in_flight != 0;
        if self.breaker.forget_if_due(now, probing) {
            forgotten.push(TripCause::Unreachable);
        }
        let in_flight: Vec<(u64, bool)> = self
            .cert_breakers
            .keys()
            .map(|&hash| (hash, self.dials_for(groups, hash) != 0))
            .collect();
        for (hash, probing) in in_flight {
            if let Some(breaker) = self.cert_breakers.get_mut(&hash) {
                if breaker.forget_if_due(now, probing) {
                    self.cert_breakers.remove(&hash);
                    forgotten.push(TripCause::CertRejected);
                }
            }
        }
        forgotten
    }

    /// Returns when a new timer task should fire, if something is due before any pending timer.
    fn arm_timer(&mut self, groups: &HashMap<GroupKey, Group>, now: Instant) -> Option<Instant> {
        let breakers = self.cert_breakers.iter().filter_map(|(&hash, breaker)| {
            breaker.deadline(now, self.dials_for(groups, hash) != 0)
        });
        let end = [
            self.backoff.end(now),
            self.breaker.deadline(now, self.dials_in_flight != 0),
        ]
        .into_iter()
        .flatten()
        .chain(breakers)
        .min()?;
        if self.timer_at.is_some_and(|pending| pending <= end) {
            return None;
        }
        self.timer_at = Some(end);
        Some(end)
    }
}

impl State {
    fn new(shard: usize, down: Arc<AtomicUsize>) -> Self {
        State {
            shard,
            groups: HashMap::new(),
            scopes: HashMap::new(),
            down,
        }
    }

    /// Starts dials in a scope while its window, backoff and breakers allow, each for the group
    /// whose oldest uncovered waiter is the oldest, with that waiter's dialer.
    fn fill_window(
        &mut self,
        scope_id: ScopeKey,
        adm: &ConnectAdmission,
        now: Instant,
    ) -> Vec<Grant> {
        let State { groups, scopes, .. } = self;
        let mut grants = Vec::new();
        let Some(scope) = scopes.get_mut(&scope_id) else {
            return grants;
        };
        if scope.backoff.end(now).is_some() || scope.breaker.is_down(now) {
            return grants;
        }
        // One probe at a time after a down time.
        let window = if scope.breaker.is_probing(now) {
            1
        } else {
            usize::from(adm.max_connects_in_flight.get())
        };
        while scope.dials_in_flight < window {
            // A group needs a dial while its waiters outnumber its dials in flight. The rule is
            // inspired by Envoy's connection pools, which dial while pending streams exceed the
            // capacity of the connections still connecting:
            // https://github.com/envoyproxy/envoy/blob/b2d89e0ae53916f28770771fbdd49c5c99c5c5a2/source/common/conn_pool/conn_pool_base.cc#L164-L172
            let neediest = scope
                .groups
                .iter()
                .filter_map(|key| {
                    let group = groups.get(key)?;
                    let uncovered = group.waiters.get(group.dials_in_flight)?;
                    if let Some(breaker) = scope.cert_breakers.get(&key.1) {
                        if breaker.is_down(now)
                            || (breaker.is_probing(now) && scope.dials_for(groups, key.1) != 0)
                        {
                            return None;
                        }
                    }
                    Some((uncovered.id, *key))
                })
                .min();
            let Some((key, group)) =
                neediest.and_then(|(_, key)| groups.get_mut(&key).map(|group| (key, group)))
            else {
                break;
            };
            let dialer = group.waiters[group.dials_in_flight].dialer.clone();
            group.dials_in_flight += 1;
            scope.dials_in_flight += 1;
            grants.push(Grant {
                dialer,
                adm: adm.clone(),
                group: key,
                scope: scope_id,
            });
        }
        grants
    }

    /// Uncounts a finished or dropped dial and returns its scope.
    fn release_dial(&mut self, group: GroupKey, scope: ScopeKey) -> ScopeKey {
        // A dial in flight keeps its group, and the group its scope.
        let scope = match self.groups.get_mut(&group) {
            Some(group) => {
                group.dials_in_flight = group.dials_in_flight.saturating_sub(1);
                group.scope
            }
            None => scope,
        };
        if let Some(s) = self.scopes.get_mut(&scope) {
            s.dials_in_flight = s.dials_in_flight.saturating_sub(1);
        }
        scope
    }

    fn pop_waiter(&mut self, key: GroupKey) -> Option<Waiter> {
        let group = self.groups.get_mut(&key)?;
        let waiter = group.waiters.pop_front()?;
        group
            .counters
            .counter(key.1, self.shard)
            .fetch_sub(1, Ordering::Relaxed);
        if let Some(scope) = self.scopes.get_mut(&group.scope) {
            scope.waiters -= 1;
        }
        Some(waiter)
    }

    fn remove_waiter(&mut self, key: GroupKey, id: u64) -> bool {
        let Some(group) = self.groups.get_mut(&key) else {
            return false;
        };
        let Ok(index) = group.waiters.binary_search_by_key(&id, |w| w.id) else {
            return false;
        };
        group.waiters.remove(index);
        group
            .counters
            .counter(key.1, self.shard)
            .fetch_sub(1, Ordering::Relaxed);
        if let Some(scope) = self.scopes.get_mut(&group.scope) {
            scope.waiters -= 1;
        }
        true
    }

    /// Takes every waiter in a scope off its queue, or only those of the peers with `only` as
    /// their `reuse_hash`. Returns them and the groups they came from.
    fn take_scope_waiters(
        &mut self,
        scope_id: ScopeKey,
        only: Option<u64>,
    ) -> (Vec<Waiter>, Vec<GroupKey>) {
        let Some(scope) = self.scopes.get_mut(&scope_id) else {
            return (Vec::new(), Vec::new());
        };
        let keys: Vec<GroupKey> = scope
            .groups
            .iter()
            .filter(|key| only.is_none_or(|hash| key.1 == hash))
            .copied()
            .collect();
        let mut waiters = Vec::new();
        for key in &keys {
            if let Some(group) = self.groups.get_mut(key) {
                let n = group.waiters.len();
                // At most `max_waiters` per scope, so the count fits.
                group
                    .counters
                    .counter(key.1, self.shard)
                    .fetch_sub(n as u32, Ordering::Relaxed);
                scope.waiters -= n;
                waiters.extend(group.waiters.drain(..));
            }
        }
        (waiters, keys)
    }

    /// Hands `pooled` to the oldest waiter of a group whose request still waits, or returns it.
    fn offer_pooled(&mut self, key: GroupKey, pooled: PooledStream) -> Option<PooledStream> {
        match self.send_oldest(key, Handoff::Pooled(pooled)) {
            Some(Handoff::Pooled(pooled)) => Some(pooled),
            _ => None,
        }
    }

    /// Hands `stream` to the oldest waiter of a group whose request still waits, or returns it.
    fn serve_oldest(
        &mut self,
        key: GroupKey,
        stream: Stream,
        from: ServedFrom,
        deadline: Option<Instant>,
    ) -> Option<Stream> {
        match self.send_oldest(key, Handoff::Stream(stream, from, deadline)) {
            Some(Handoff::Stream(stream, ..)) => Some(stream),
            _ => None,
        }
    }

    /// Sends `handoff` to the oldest waiter of a group whose request still waits, or returns it.
    fn send_oldest(&mut self, key: GroupKey, mut handoff: Handoff) -> Option<Handoff> {
        while let Some(waiter) = self.pop_waiter(key) {
            match waiter.tx.send(handoff) {
                Ok(()) => return None,
                Err(unsent) => handoff = unsent,
            }
        }
        Some(handoff)
    }

    /// Removes the group once it has no waiters and no dials, then its scope if nothing else
    /// keeps it.
    fn tidy(&mut self, key: GroupKey) {
        let Some(group) = self.groups.get(&key) else {
            return;
        };
        if !group.waiters.is_empty() || group.dials_in_flight != 0 {
            return;
        }
        let scope = group.scope;
        self.groups.remove(&key);
        if let Some(s) = self.scopes.get_mut(&scope) {
            s.groups.retain(|k| *k != key);
            // An untripped count of rejected certificates goes with the last group of its
            // `reuse_hash`, so that a long-lived scope does not collect them.
            let hash = key.1;
            if !s.groups.iter().any(|k| k.1 == hash)
                && s.cert_breakers
                    .get(&hash)
                    .is_some_and(|b| b.tripped.is_none())
            {
                s.cert_breakers.remove(&hash);
            }
        }
        self.tidy_scope(scope);
    }

    fn tidy_scope(&mut self, scope: ScopeKey) {
        if !self
            .scopes
            .get(&scope)
            .is_some_and(|s| s.groups.is_empty() && s.dials_in_flight == 0 && s.timer_at.is_none())
        {
            return;
        }
        // A tripped scope keeps a timer pending, unless its timer was dropped at runtime
        // shutdown.
        if self
            .scopes
            .remove(&scope)
            .is_some_and(|s| s.breaker.tripped.is_some())
        {
            self.down.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// log2 of the number of waiter counter slots per connector.
const COUNTER_BITS: u32 = 12;

/// One slot's waiter counters, one per shard, in one cache line.
#[repr(align(64))]
struct CounterSlot([AtomicU32; SHARDS]);

/// A connector's queued waiters, counted per slot of hashed `reuse_hash` and per shard. Readable
/// without a lock; each counter changes only under the lock of its shard.
///
/// Releasing a connection for a `reuse_hash` whose slot is all zero takes no lock, and otherwise
/// a release locks only the shards whose counters are not zero. With 4096 slots, a release for a
/// peer nobody waits for still finds its slot zero unless one of the groups with waiters hashes
/// to the same slot. The counters take 256 KiB per connector whose requests queue.
struct WaitingCounters(Box<[CounterSlot]>);

impl WaitingCounters {
    fn new() -> Arc<Self> {
        Arc::new(WaitingCounters(
            (0..1 << COUNTER_BITS)
                .map(|_| CounterSlot(std::array::from_fn(|_| AtomicU32::new(0))))
                .collect(),
        ))
    }

    fn slot(&self, reuse_hash: u64) -> &CounterSlot {
        &self.0[fibonacci_index(reuse_hash, COUNTER_BITS)]
    }

    /// The counter of the slot of `reuse_hash` for `shard`.
    fn counter(&self, reuse_hash: u64, shard: usize) -> &AtomicU32 {
        &self.slot(reuse_hash).0[shard]
    }

    /// The shards whose counter in the slot of `reuse_hash` is not zero.
    fn waiting(&self, reuse_hash: u64, order: Ordering) -> ShardSet {
        let slot = self.slot(reuse_hash);
        let mut set = 0;
        for (shard, counter) in slot.0.iter().enumerate() {
            if counter.load(order) != 0 {
                set |= 1 << shard;
            }
        }
        ShardSet(set)
    }
}

/// What a dial needs from its connector.
pub(super) struct DialContext {
    pub(super) tls_ctx: tls::Connector,
    pub(super) offload: Option<Arc<OffloadRuntime>>,
    pub(super) bind_to_v4: Vec<SocketAddr>,
    pub(super) bind_to_v6: Vec<SocketAddr>,
    pub(super) preferred_http_version: Arc<PreferredHttpVersion>,
}

/// Dials `peer` with [`admission_dial`], and turns a panic into an error. Returns how long the
/// connect took.
async fn dial<P: Peer + Send + Sync + 'static>(
    peer: &P,
    bind_to: Option<BindTo>,
    alpn_override: Option<ALPN>,
    tls_ctx: &TlsConnector,
    offload_wait: Option<Duration>,
    handshake_timeout: Duration,
) -> (Result<Stream>, Duration) {
    let start = Instant::now();
    let dial = admission_dial(
        peer,
        bind_to,
        alpn_override,
        tls_ctx,
        offload_wait,
        handshake_timeout,
    );
    let res = AssertUnwindSafe(dial)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Error::e_explain(InternalError, format!("dial to {peer} panicked")));
    (res, start.elapsed())
}

/// The connection admission of one [`TransportConnector`](super::TransportConnector).
pub(super) struct Admission {
    core: Arc<AdmissionCore>,
    /// Identifies this connector's groups in a shared core.
    connector: u64,
    /// This connector's waiter counters, created when a request first queues, so that a
    /// connector whose requests never queue pays two reads of this cell per release and no
    /// memory.
    ///
    /// A waiter increments its shard's counter before it looks in the idle pool, and a release
    /// reads the counters after putting the connection in the pool ([`Self::after_pooled`]).
    /// [`ConnectionPool::put`] inserts under the write lock of the pool's map shard for the key
    /// and [`ConnectionPool::get`] looks up under the read lock of the same shard, so either the
    /// waiter finds the connection or the release sees the waiter, and the counters, and hands
    /// the connection over. If the pool stops taking that lock on both paths, each side needs a
    /// `SeqCst` fence between its write and its read.
    counters: OnceLock<Arc<WaitingCounters>>,
    dial: DialContext,
    pool: Arc<ConnectionPool<PooledStream>>,
    unexpected_data_conn_count: Arc<AtomicU64>,
    keepalive_pool_callback: Option<PoolCallback>,
    callback: Option<AdmissionCallback>,
}

impl Admission {
    pub(super) fn new(
        shared: Option<SharedAdmission>,
        dial: DialContext,
        pool: Arc<ConnectionPool<PooledStream>>,
        unexpected_data_conn_count: Arc<AtomicU64>,
        keepalive_pool_callback: Option<PoolCallback>,
        callback: Option<AdmissionCallback>,
    ) -> Self {
        let core = shared.unwrap_or_default().0;
        let connector = core.next_connector.fetch_add(1, Ordering::Relaxed);
        Admission {
            core,
            connector,
            counters: OnceLock::new(),
            dial,
            pool,
            unexpected_data_conn_count,
            keepalive_pool_callback,
            callback,
        }
    }

    fn emit(&self, event: AdmissionEvent) {
        if let Some(callback) = &self.callback {
            callback(&event);
        }
    }

    /// Hands a released `stream` to the oldest waiter for `key`, or puts it in the idle pool
    /// until its idle `deadline`. The caller closes a stream whose deadline has passed instead.
    #[inline]
    pub(super) fn release(
        self: &Arc<Self>,
        runtime: &Handle,
        key: u64,
        stream: Stream,
        deadline: Option<Instant>,
    ) {
        // A stale zero only sends the stream through the pool, where `after_pooled` finds the
        // waiter.
        let shards = self.waiting_shards(key, Ordering::Relaxed);
        if !shards.is_empty() {
            return self.hand_off(runtime, key, stream, ServedFrom::Released, deadline, shards);
        }
        pool_stream(
            &self.pool,
            runtime,
            stream,
            key,
            deadline,
            &self.keepalive_pool_callback,
        );
        self.after_pooled(runtime, key, None);
    }

    /// The shards with waiters counted in the slot of `key`, if any request of this connector
    /// ever queued.
    #[inline]
    fn waiting_shards(&self, key: u64, order: Ordering) -> ShardSet {
        self.counters
            .get()
            .map_or_else(ShardSet::default, |counters| counters.waiting(key, order))
    }

    /// Hands a connection back to a waiter for `key` after one for `key` went into the idle pool.
    /// A connection put in the pool under the lock of shard `pooled_in` needs no hand-off there:
    /// a request that queues in that shard later looks in the pool first.
    #[inline]
    fn after_pooled(self: &Arc<Self>, runtime: &Handle, key: u64, pooled_in: Option<usize>) {
        // See `counters` for why this read cannot miss a waiter.
        let shards = self
            .waiting_shards(key, Ordering::SeqCst)
            .without(pooled_in);
        if !shards.is_empty() {
            self.nudge(runtime, key, shards);
        }
    }

    /// Hands `stream` to the oldest waiter for `key` in the first of `shards`, from a random one
    /// on, that has one, or puts it in the idle pool.
    #[cold]
    fn hand_off(
        self: &Arc<Self>,
        runtime: &Handle,
        key: u64,
        mut stream: Stream,
        from: ServedFrom,
        deadline: Option<Instant>,
        shards: ShardSet,
    ) {
        let group = (self.connector, key);
        let mut shards = shards.starting_at_random().peekable();
        let (watch, pooled_in) = loop {
            let Some(shard) = shards.next() else {
                break (self.pool_unwatched(key, stream, deadline), None);
            };
            let mut state = self.core.shards[shard].lock();
            let Some(unserved) = state.serve_oldest(group, stream, from, deadline) else {
                state.tidy(group);
                return;
            };
            if shards.peek().is_none() {
                let watch = self.pool_unwatched(key, unserved, deadline);
                state.tidy(group);
                break (watch, Some(shard));
            }
            stream = unserved;
            state.tidy(group);
        };
        if let Ok(watch) = watch {
            watch.spawn(runtime, &self.keepalive_pool_callback);
            // Waiters in the other shards, of a group for `key` in another scope.
            self.after_pooled(runtime, key, pooled_in);
        }
    }

    /// Puts a stream nobody waits for in the idle pool and returns its idle watch, to spawn after
    /// unlocking. Under a shard's lock, a request that queues in that shard later looks in the
    /// pool under the same lock first, so it needs no hand-off.
    /// A stream whose idle `deadline` has passed is returned for the caller to drop after
    /// unlocking, and so is one without a runtime to watch it.
    fn pool_unwatched(
        &self,
        key: u64,
        stream: Stream,
        deadline: Option<Instant>,
    ) -> Result<IdleWatch, Stream> {
        // The idle watch needs a runtime; a waiter dropped during runtime shutdown has none, and
        // its connection just closes.
        if idle_expired(deadline) || Handle::try_current().is_err() {
            return Err(stream);
        }
        Ok(pool_put(&self.pool, stream, key, deadline))
    }

    /// Hands a connection that went into the idle pool while requests waited for `key` in
    /// `shards` to the oldest of them in the first shard, from a random one on, that has one.
    /// Taking it out of the pool under the shard's lock keeps a newer request queued in that
    /// shard from taking it first. A request that finds it in the pool before it queues, or that
    /// queues in another shard meanwhile, still takes it.
    #[cold]
    fn nudge(self: &Arc<Self>, runtime: &Handle, key: u64, shards: ShardSet) {
        let group = (self.connector, key);
        for shard in shards.starting_at_random() {
            let mut state = self.core.shards[shard].lock();
            let waiting = state.groups.get(&group);
            if waiting.is_none_or(|group| group.waiters.is_empty()) {
                continue;
            }
            // A request that looked in the pool before this one may have taken it.
            let Some(pooled) = self.pool.get(&key) else {
                return;
            };
            let unsent = state.offer_pooled(group, pooled);
            state.tidy(group);
            drop(state);
            if let Some(pooled) = unsent {
                self.repool(runtime, key, pooled);
            }
            return;
        }
    }

    /// Hands `pooled`, taken out of the idle pool, to the oldest waiter for `key`, or returns it
    /// to the pool.
    fn pass_on(self: &Arc<Self>, runtime: &Handle, key: u64, mut pooled: PooledStream) {
        let group = (self.connector, key);
        // A stale zero only sends the stream through the pool, as in `release`.
        for shard in self
            .waiting_shards(key, Ordering::Relaxed)
            .starting_at_random()
        {
            let mut state = self.core.shards[shard].lock();
            let unsent = state.offer_pooled(group, pooled);
            state.tidy(group);
            drop(state);
            match unsent {
                Some(unsent) => pooled = unsent,
                None => return,
            }
        }
        self.repool(runtime, key, pooled);
    }

    /// Returns a pooled stream whose handoff did not complete to waiters or the idle pool, once
    /// any read poll that holds it ends. Runs on `runtime` and keeps the stream's idle deadline.
    fn repool(self: &Arc<Self>, runtime: &Handle, key: u64, pooled: PooledStream) {
        let admission = self.clone();
        let release_on = runtime.clone();
        runtime.spawn(async move {
            let Some(mut stream) = pooled.take_unexpired().await else {
                return;
            };
            if test_reusable_stream(&mut stream, &admission.unexpected_data_conn_count) {
                admission.release(&release_on, key, stream, pooled.deadline);
            }
        });
    }

    /// Takes the stream out of `pooled`, which the idle pool returned, if it is still usable
    /// for `peer`.
    ///
    /// This only waits when it overlaps a read poll of the connection's idle watch, and then
    /// until `deadline` at most. A request that does not get the connection by then, or is
    /// dropped while it waits, passes it on rather than closing it.
    pub(super) async fn take_for<P: Peer + Send + Sync>(
        self: &Arc<Self>,
        pooled: PooledStream,
        peer: &P,
        deadline: Option<Instant>,
    ) -> Took {
        match pooled.try_take_unexpired() {
            Ok(taken) => self.took(taken, peer),
            Err(_) => self.take_after_read_poll(pooled, peer, deadline).await,
        }
    }

    /// [`Self::take_for`] once the read poll that holds `pooled` ends, unless `deadline` passes
    /// first.
    #[cold]
    async fn take_after_read_poll<P: Peer + Send + Sync>(
        self: &Arc<Self>,
        pooled: PooledStream,
        peer: &P,
        deadline: Option<Instant>,
    ) -> Took {
        let mut taking = Taking {
            admission: self,
            runtime: pingora_runtime::current_handle(),
            key: peer.reuse_hash(),
            pooled,
            armed: true,
        };
        let take = taking.pooled.take_unexpired();
        let taken = match deadline {
            None => take.await,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                match time::timeout(left, take).await {
                    Ok(taken) => taken,
                    // `taking`, still armed, passes the connection on.
                    Err(_) => return Took::Late,
                }
            }
        };
        taking.armed = false;
        self.took(taken, peer)
    }

    /// What a request got out of a pooled connection: its stream, if it is still usable for
    /// `peer`.
    fn took<P: Peer + Send + Sync>(&self, taken: Option<Stream>, peer: &P) -> Took {
        let usable =
            taken.and_then(|stream| usable_for(stream, peer, &self.unexpected_data_conn_count));
        match usable {
            Some(stream) => Took::Stream(stream),
            None => Took::Unusable,
        }
    }

    /// Queues waiter `id` for `key`, unless the idle pool has a connection after all. A request
    /// that queued before is not held to the waiter bound again.
    fn register(
        self: &Arc<Self>,
        key: u64,
        adm: &ConnectAdmission,
        id: u64,
        bounded: bool,
        dialer: &Arc<dyn Dialer>,
    ) -> Registered {
        let group_key = (self.connector, key);
        let own_scope = ScopeKey::of(adm, key);
        let shard = own_scope.shard();
        let counters = self.counters.get_or_init(WaitingCounters::new);
        let counter = counters.counter(key, shard);
        let (tx, rx) = oneshot::channel();
        let mut state = self.core.shards[shard].lock();
        // Count the waiter before looking in the pool: see `counters`.
        counter.fetch_add(1, Ordering::SeqCst);
        if let Some(pooled) = self.pool.get(&key) {
            counter.fetch_sub(1, Ordering::Relaxed);
            return Registered::Pooled(pooled);
        }
        let State { groups, scopes, .. } = &mut *state;
        // A group keeps the scope of the request that created it, which is in this shard too.
        let scope_id = groups.get(&group_key).map_or(own_scope, |g| g.scope);
        let scope = scopes.entry(scope_id).or_insert_with(|| Scope::new(adm));
        let now = Instant::now();
        if let Some(down) = scope.down_error(key, now) {
            counter.fetch_sub(1, Ordering::Relaxed);
            let down = down.clone();
            state.tidy_scope(scope_id);
            return Registered::Down(down);
        }
        if bounded && scope.waiters >= adm.max_waiters {
            counter.fetch_sub(1, Ordering::Relaxed);
            let waiters = scope.waiters;
            state.tidy_scope(scope_id);
            return Registered::Overflow(waiters);
        }
        scope.waiters += 1;
        scope.adm = adm.clone();
        let group = groups.entry(group_key).or_insert_with(|| {
            scope.groups.push(group_key);
            Group {
                scope: scope_id,
                waiters: VecDeque::new(),
                dials_in_flight: 0,
                counters: counters.clone(),
            }
        });
        let at = group.waiters.partition_point(|w| w.id < id);
        let waiter = Waiter {
            id,
            tx,
            dialer: dialer.clone(),
        };
        group.waiters.insert(at, waiter);
        let grants = state.fill_window(scope_id, adm, now);
        drop(state);
        let guard = WaitGuard {
            admission: self.clone(),
            runtime: dialer.runtime().clone(),
            shard,
            key,
            id,
            rx,
            queued: true,
        };
        Registered::Waiting(guard, grants)
    }

    /// Removes a waiter from its queue in `shard`. Returns `false` if it was no longer there.
    fn remove_waiter(&self, shard: usize, key: u64, id: u64) -> bool {
        let group = (self.connector, key);
        let mut state = self.core.shards[shard].lock();
        if !state.remove_waiter(group, id) {
            return false;
        }
        state.tidy(group);
        true
    }

    /// Waits for a connection to `peer` after a miss in the idle pool. The deadline also bounds
    /// the wait for a read poll that holds a pooled connection.
    ///
    /// Returns the stream and whether it was used before.
    pub(super) async fn wait<P: Peer + Send + Sync + 'static>(
        self: &Arc<Self>,
        peer: &P,
        adm: &ConnectAdmission,
    ) -> Result<(Stream, bool)> {
        let since = Instant::now();
        let key = peer.reuse_hash();
        // The id keeps the request's place in the queue when it queues again after a pooled
        // connection it was handed turned out unusable.
        let id = self.core.next_waiter.fetch_add(1, Ordering::Relaxed);
        let (bound, what) = match peer.total_connection_timeout() {
            Some(t) => (t, "total-connection timeout"),
            None => (
                adm.handshake_timeout,
                "no total-connection timeout, handshake timeout",
            ),
        };
        let deadline = since.checked_add(bound);
        // The request's runtime runs the dials that cover it, and any task that passes on a
        // connection it was handed.
        let runtime = pingora_runtime::current_handle();
        // Built before taking the lock, so that a dial covering this request uses its peer and
        // runtime: one peer clone per request that misses the pool.
        let dialer: Arc<dyn Dialer> = Arc::new(PeerDialer {
            admission: self.clone(),
            peer: peer.clone(),
            runtime: runtime.clone(),
        });
        let mut announced: Option<Announced> = None;
        let timed_out = || {
            Error::explain(
                ConnectTimedout,
                format!("waiting for a connection to {peer}, {what} {bound:?}"),
            )
        };
        loop {
            // A request that queues again after a connection it was handed turned out unusable
            // is not held to the waiter bound.
            let bounded = announced.is_none();
            let registered = self.register(key, adm, id, bounded, &dialer);
            let (pooled, from) = match registered {
                Registered::Overflow(waiters) => {
                    self.emit(AdmissionEvent::Overflow);
                    return Error::e_explain(
                        CONNECT_ADMISSION_OVERFLOW,
                        format!(
                            "{waiters} requests already wait for a connection in the admission scope of {peer}"
                        ),
                    );
                }
                Registered::Down(down) => {
                    // A request that queued before fails as a waiter.
                    match announced.as_mut() {
                        Some(announced) => announced.finish(AdmissionEvent::WaitFailed {
                            waited: since.elapsed(),
                        }),
                        None => self.emit(AdmissionEvent::RejectedWhileDown),
                    }
                    return Err(down.error(format_args!("no idle connection to {peer}")));
                }
                // Found when it started waiting, or when it queued again.
                Registered::Pooled(pooled) if announced.is_none() => (pooled, ServedFrom::Pool),
                Registered::Pooled(pooled) => (pooled, ServedFrom::Released),
                Registered::Waiting(mut guard, grants) => {
                    start_dials(grants);
                    let announced = announced.get_or_insert_with(|| Announced::new(self, since));
                    let handoff = match deadline {
                        None => Some(guard.recv().await),
                        Some(deadline) => match time::timeout(
                            deadline.saturating_duration_since(Instant::now()),
                            guard.recv(),
                        )
                        .await
                        {
                            Ok(handoff) => Some(handoff),
                            Err(_) => guard.leave(),
                        },
                    };
                    let waited = since.elapsed();
                    match handoff {
                        None => {
                            announced.finish(AdmissionEvent::WaitTimedOut { waited });
                            return Err(timed_out());
                        }
                        Some(Handoff::Stream(stream, from, _)) => {
                            // Released connections get the same check as pooled ones.
                            if from == ServedFrom::Released && !stream_matches_peer(&stream, peer) {
                                continue;
                            }
                            announced.finish(AdmissionEvent::Served { from, waited });
                            return Ok((stream, from != ServedFrom::Dialed));
                        }
                        Some(Handoff::Failed(e)) => {
                            announced.finish(AdmissionEvent::WaitFailed { waited });
                            return Err(e);
                        }
                        Some(Handoff::Pooled(pooled)) => (pooled, ServedFrom::Released),
                    }
                }
            };
            match self.take_for(pooled, peer, deadline).await {
                Took::Stream(stream) => {
                    announced
                        .get_or_insert_with(|| Announced::new(self, since))
                        .finish(AdmissionEvent::Served {
                            from,
                            waited: since.elapsed(),
                        });
                    return Ok((stream, true));
                }
                // Past the deadline, an unusable connection ends the wait rather than queueing
                // again.
                Took::Unusable if deadline.is_none_or(|deadline| Instant::now() < deadline) => {
                    continue;
                }
                Took::Unusable | Took::Late => {}
            }
            announced
                .get_or_insert_with(|| Announced::new(self, since))
                .finish(AdmissionEvent::WaitTimedOut {
                    waited: since.elapsed(),
                });
            return Err(timed_out());
        }
    }

    /// Runs a dial already counted in its group and scope, then gives the count back.
    ///
    /// Dials like [`TransportConnector::new_stream`](super::TransportConnector::new_stream) but
    /// with [`admission_dial`]'s timeouts.
    async fn run_dial<P: Peer + Send + Sync + 'static>(
        self: Arc<Self>,
        peer: P,
        adm: ConnectAdmission,
        pending: PendingDial,
    ) {
        let bind_to = l4::bind_to_random(&peer, &self.dial.bind_to_v4, &self.dial.bind_to_v6);
        let alpn_override = self.dial.preferred_http_version.get(&peer);
        let timeout = adm.handshake_timeout;
        let rt = self
            .dial
            .offload
            .as_ref()
            .map(|o| o.get_runtime(peer.reuse_hash()));
        let Some(rt) = rt else {
            let tls_ctx = &self.dial.tls_ctx.ctx;
            let (res, elapsed) = dial(&peer, bind_to, alpn_override, tls_ctx, None, timeout).await;
            return self.dial_done(&peer, &adm, res, elapsed, pending);
        };
        // The offloaded task holds the count, so that a dial that runs on after this task is
        // dropped at runtime shutdown still counts until it ends.
        let dial_peer = peer.clone();
        let tls_ctx = self.dial.tls_ctx.clone();
        let offload_start = Instant::now();
        let offloaded = rt.spawn(async move {
            let offload_wait = Some(offload_start.elapsed());
            let tls_ctx = &tls_ctx.ctx;
            let dialed = dial(
                &dial_peer,
                bind_to,
                alpn_override,
                tls_ctx,
                offload_wait,
                timeout,
            );
            let (res, elapsed) = dialed.await;
            (res, elapsed, pending)
        });
        // A task dropped at the offload runtime's shutdown gave back the count when it dropped.
        if let Ok((res, elapsed, pending)) = offloaded.await {
            self.dial_done(&peer, &adm, res, elapsed, pending);
        }
    }

    fn dial_done<P: Peer + Send + Sync + 'static>(
        self: &Arc<Self>,
        peer: &P,
        adm: &ConnectAdmission,
        res: Result<Stream>,
        elapsed: Duration,
        mut pending: PendingDial,
    ) {
        let key = peer.reuse_hash();
        let group_key = pending.group;
        let outcome = DialOutcome::of(&res);
        let now = Instant::now();
        let mut pause = None;
        let mut events = Vec::new();
        // The waiters to fail, and only those of `key` when the breaker of `key` tripped.
        let mut failed_by: Option<(TripCause, Option<u64>)> = None;
        // A dial's group, while it has dials, keeps its scope, so this is the shard of both.
        let shard = pending.scope.shard();
        let mut state = self.core.shards[shard].lock();
        pending.armed = false;
        let scope_id = state.release_dial(group_key, pending.scope);
        if let Some(scope) = state.scopes.get_mut(&scope_id) {
            match (&res, outcome) {
                (Ok(_), _) => {
                    scope.backoff.recover(adm);
                    if scope.breaker.succeed() {
                        self.core.down.fetch_sub(1, Ordering::Relaxed);
                        events.push(AdmissionEvent::Recovered {
                            cause: TripCause::Unreachable,
                        });
                    }
                    if let Some(mut breaker) = scope.cert_breakers.remove(&key) {
                        if breaker.succeed() {
                            events.push(AdmissionEvent::Recovered {
                                cause: TripCause::CertRejected,
                            });
                        }
                    }
                }
                (Err(e), outcome) => {
                    let error = |cause| move |failures| DownError::new(e, peer, failures, cause);
                    // Each breaker counts its own kind of failure; for the other, a probe
                    // failed without telling whether the server is back.
                    let (cause, only, trip) = match outcome {
                        DialOutcome::Unreachable => {
                            let cause = TripCause::Unreachable;
                            // Counts the scope as down only if it trips from closed.
                            let may_trip = || self.core.reserve_down();
                            let trip = scope.breaker.fail(adm, now, may_trip, error(cause));
                            if let Some(breaker) = scope.cert_breakers.get_mut(&key) {
                                breaker.keep_probing(adm, now);
                            }
                            (cause, None, trip)
                        }
                        DialOutcome::CertRejected => {
                            let cause = TripCause::CertRejected;
                            scope.breaker.keep_probing(adm, now);
                            let breaker = scope.cert_breakers.entry(key).or_default();
                            (
                                cause,
                                Some(key),
                                breaker.fail(adm, now, || true, error(cause)),
                            )
                        }
                        _ => {
                            scope.breaker.keep_probing(adm, now);
                            if let Some(breaker) = scope.cert_breakers.get_mut(&key) {
                                breaker.keep_probing(adm, now);
                            }
                            (TripCause::Unreachable, None, Trip::No)
                        }
                    };
                    // A refused or unroutable dial costs the server nothing, so it only counts
                    // toward the breaker, unless the cap keeps the breaker from tripping.
                    if outcome != DialOutcome::Unreachable || trip == Trip::Capped {
                        pause = Some(scope.backoff.extend(adm, now));
                    }
                    match trip {
                        Trip::No => {}
                        Trip::Tripped => {
                            events.push(AdmissionEvent::Tripped { cause });
                            failed_by = Some((cause, only));
                        }
                        Trip::Capped => events.push(AdmissionEvent::TripCapped),
                    }
                }
            }
        }
        let (failed, emptied, down) = match failed_by {
            Some((cause, only)) => {
                let down = state.scopes.get(&scope_id).and_then(|scope| {
                    let breaker = match cause {
                        TripCause::Unreachable => Some(&scope.breaker),
                        TripCause::CertRejected => scope.cert_breakers.get(&key),
                    };
                    Some(breaker?.tripped.as_ref()?.error.clone())
                });
                let (failed, emptied) = state.take_scope_waiters(scope_id, only);
                (failed, emptied, down)
            }
            None => (Vec::new(), Vec::new(), None),
        };
        let watch = match res {
            Ok(stream) => {
                let deadline = peer
                    .idle_timeout()
                    .and_then(|timeout| now.checked_add(timeout));
                let unserved = state.serve_oldest(group_key, stream, ServedFrom::Dialed, deadline);
                unserved.map(|s| self.pool_unwatched(key, s, deadline))
            }
            Err(_) => None,
        };
        let grants = state.fill_window(scope_id, adm, now);
        let State { groups, scopes, .. } = &mut *state;
        let timer = scopes
            .get_mut(&scope_id)
            .and_then(|scope| scope.arm_timer(groups, now));
        state.tidy(group_key);
        for group in emptied {
            state.tidy(group);
        }
        drop(state);

        if let Some(Ok(watch)) = watch {
            watch.spawn(&pending.runtime, &self.keepalive_pool_callback);
            // Waiters in the other shards, of a group for `key` in another scope.
            self.after_pooled(&pending.runtime, key, Some(shard));
        }
        // Before the callback runs: the grants already count in the window.
        start_dials(grants);
        if let Some(until) = timer {
            self.spawn_timer(&pending.runtime, scope_id, until);
        }
        // Before the waiters below wake and report their own events.
        self.emit(AdmissionEvent::DialDone { elapsed, outcome });
        if let Some(pause) = pause {
            self.emit(AdmissionEvent::BackoffEntered { pause });
        }
        for event in events {
            self.emit(event);
        }
        if let Some(down) = down {
            // Sent outside the lock: a waiter that leaves meanwhile just does not see its error.
            for waiter in failed {
                let e = down.error("waiting for a connection");
                let _ = waiter.tx.send(Handoff::Failed(e));
            }
        }
    }

    /// Gives back the count of a dial whose task was dropped, then starts the dials its scope
    /// still needs.
    fn dial_dropped(&self, group: GroupKey, scope: ScopeKey) {
        // A dial started here on a runtime that is shutting down is dropped inside `spawn`; it
        // only gives its count back, so that this cannot recurse.
        let nested = GIVING_BACK.with(|g| g.replace(true));
        let mut state = self.core.shard(scope);
        let scope_id = state.release_dial(group, scope);
        let grants = match state.scopes.get(&scope_id) {
            Some(scope) if !nested => {
                let adm = scope.adm.clone();
                state.fill_window(scope_id, &adm, Instant::now())
            }
            _ => Vec::new(),
        };
        state.tidy(group);
        drop(state);
        start_dials(grants);
        if !nested {
            GIVING_BACK.with(|g| g.set(false));
        }
    }

    /// Wakes a scope at `until`, on `runtime`, to hand out the free dials of a backoff that
    /// ended, end a breaker's down time, or forget a trip.
    fn spawn_timer(self: &Arc<Self>, runtime: &Handle, scope: ScopeKey, until: Instant) {
        let mut timer = ScopeTimer {
            admission: self.clone(),
            scope,
            until,
            fired: false,
        };
        let rearm_on = runtime.clone();
        runtime.spawn(async move {
            time::sleep(until.saturating_duration_since(Instant::now())).await;
            timer.fired = true;
            timer.admission.timer_fired(&rearm_on, timer.scope, until);
        });
    }

    fn timer_fired(self: &Arc<Self>, runtime: &Handle, scope_id: ScopeKey, until: Instant) {
        let now = Instant::now();
        let mut state = self.core.shard(scope_id);
        let State { groups, scopes, .. } = &mut *state;
        let Some(scope) = scopes.get_mut(&scope_id) else {
            return;
        };
        if scope.timer_at == Some(until) {
            scope.timer_at = None;
        }
        let forgotten = scope.forget_stale_trips(groups, now);
        let adm = scope.adm.clone();
        if forgotten.contains(&TripCause::Unreachable) {
            self.core.down.fetch_sub(1, Ordering::Relaxed);
        }
        let grants = state.fill_window(scope_id, &adm, now);
        // A dial that failed meanwhile extended the backoff, or tripped a breaker.
        let State { groups, scopes, .. } = &mut *state;
        let timer = scopes
            .get_mut(&scope_id)
            .and_then(|scope| scope.arm_timer(groups, now));
        state.tidy_scope(scope_id);
        drop(state);
        start_dials(grants);
        if let Some(until) = timer {
            self.spawn_timer(runtime, scope_id, until);
        }
        for cause in forgotten {
            self.emit(AdmissionEvent::TripForgotten { cause });
        }
    }

    /// Disarms the timer of a scope whose timer task, due `until`, was dropped at runtime
    /// shutdown.
    fn timer_dropped(&self, scope_id: ScopeKey, until: Instant) {
        let mut state = self.core.shard(scope_id);
        if let Some(scope) = state.scopes.get_mut(&scope_id) {
            if scope.timer_at == Some(until) {
                scope.timer_at = None;
            }
        }
        state.tidy_scope(scope_id);
    }
}

/// A scope's timer task. Dropping it unfired, at runtime shutdown, disarms the timer.
struct ScopeTimer {
    admission: Arc<Admission>,
    scope: ScopeKey,
    until: Instant,
    fired: bool,
}

impl Drop for ScopeTimer {
    fn drop(&mut self) {
        if !self.fired {
            self.admission.timer_dropped(self.scope, self.until);
        }
    }
}

/// Reports a request's wait: [`AdmissionEvent::Queued`] when created, then exactly one outcome,
/// [`AdmissionEvent::WaitCancelled`] if the request is dropped first.
struct Announced<'a> {
    admission: &'a Admission,
    since: Instant,
    done: bool,
}

impl<'a> Announced<'a> {
    fn new(admission: &'a Admission, since: Instant) -> Self {
        admission.emit(AdmissionEvent::Queued);
        Announced {
            admission,
            since,
            done: false,
        }
    }

    fn finish(&mut self, event: AdmissionEvent) {
        self.done = true;
        self.admission.emit(event);
    }
}

impl Drop for Announced<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.done = true;
            let waited = self.since.elapsed();
            self.admission
                .emit(AdmissionEvent::WaitCancelled { waited });
        }
    }
}

/// A pooled connection that a request waits to take while a read poll of its idle watch holds
/// it. Dropping it armed, when the request is dropped or reaches its deadline first, passes the
/// connection on.
struct Taking<'a> {
    admission: &'a Arc<Admission>,
    /// The taking request's runtime.
    runtime: Handle,
    key: u64,
    pooled: PooledStream,
    armed: bool,
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.admission
                .pass_on(&self.runtime, self.key, self.pooled.clone());
        }
    }
}

/// What came of a request's take of a pooled connection.
pub(super) enum Took {
    Stream(Stream),
    /// The connection was unusable, or another request had taken it.
    Unusable,
    /// The deadline passed while a read poll held the connection, which was passed on.
    Late,
}

/// A queued waiter. Dropping it while queued, when the request is cancelled, leaves the queue and
/// passes on whatever was handed to it meanwhile.
struct WaitGuard {
    admission: Arc<Admission>,
    /// The waiting request's runtime, for what the guard passes on when dropped.
    runtime: Handle,
    /// The shard the waiter queued in.
    shard: usize,
    key: u64,
    id: u64,
    rx: oneshot::Receiver<Handoff>,
    /// In the queue, or handed something not yet received.
    queued: bool,
}

impl WaitGuard {
    /// Cancel-safe: if this is dropped before it finishes, the waiter is still queued.
    async fn recv(&mut self) -> Handoff {
        let handoff = (&mut self.rx).await;
        self.queued = false;
        handoff.unwrap_or_else(|_| {
            Handoff::Failed(Error::explain(
                InternalError,
                "connection admission dropped a waiting request",
            ))
        })
    }

    /// Leaves the queue. Returns what was handed to this waiter before it could leave.
    fn leave(&mut self) -> Option<Handoff> {
        self.queued = false;
        if self.admission.remove_waiter(self.shard, self.key, self.id) {
            return None;
        }
        // Whoever removed this waiter sent a connection under the lock, or is sending a failure.
        self.rx.close();
        self.rx.try_recv().ok()
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if !self.queued {
            return;
        }
        match self.leave() {
            Some(Handoff::Stream(stream, from, deadline)) => {
                // A released connection stayed idle while this waiter held it. A dialed one has
                // not served a request yet, so the next waiter may still take it: only the idle
                // pool turns it away.
                if from == ServedFrom::Released && idle_expired(deadline) {
                    return;
                }
                let shards = self.admission.waiting_shards(self.key, Ordering::Relaxed);
                self.admission
                    .hand_off(&self.runtime, self.key, stream, from, deadline, shards)
            }
            Some(Handoff::Pooled(pooled)) => {
                self.admission.pass_on(&self.runtime, self.key, pooled);
            }
            Some(Handoff::Failed(_)) | None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{idle_deadline, ConnectorOptions, L4Connect, TransportConnector};
    use crate::protocols::l4::socket::SocketAddr as PeerAddr;
    use crate::protocols::l4::stream::Stream as L4Stream;
    use crate::upstreams::peer::BasicPeer;
    use async_trait::async_trait;
    use pingora_error::{ErrorType, OrErr};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Mutex as StdMutex;
    use tokio::net::TcpListener;
    use tokio::sync::Semaphore;
    use tokio::task::JoinHandle;

    // Most tests run on paused tokio time. Dials connect with a blocking connect to a local
    // listener, which completes from the listen backlog, so no test waits on real I/O while the
    // clock jumps ahead.

    impl Admission {
        /// The requests queued for `key`, in every shard.
        fn queued(&self, key: u64) -> usize {
            let group = (self.connector, key);
            self.core
                .shards
                .iter()
                .filter_map(|shard| Some(shard.lock().groups.get(&group)?.waiters.len()))
                .sum()
        }

        fn has_group(&self, key: u64) -> bool {
            let group = (self.connector, key);
            self.core
                .shards
                .iter()
                .any(|shard| shard.lock().groups.contains_key(&group))
        }

        /// Whether a group for `key`, or a scope `key` of either kind, still exists.
        fn has_state(&self, key: u64) -> bool {
            self.has_group(key)
                || [ScopeKey::Reuse(key), ScopeKey::Custom(key)]
                    .into_iter()
                    .any(|scope| self.core.shard(scope).scopes.contains_key(&scope))
        }

        fn scope<T>(&self, key: u64, f: impl FnOnce(&Scope) -> T) -> Option<T> {
            let scope = ScopeKey::Reuse(key);
            self.core.shard(scope).scopes.get(&scope).map(f)
        }

        fn down(&self) -> usize {
            self.core.down.load(Ordering::Relaxed)
        }
    }

    /// An upstream that accepts connections and keeps them open without writing.
    async fn upstream() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        addr
    }

    #[derive(Debug, Clone)]
    enum Step {
        /// Connect after a delay.
        Connect(Duration),
        /// Fail with this error type after a delay.
        Fail(Duration, ErrorType),
        /// Connect once the test adds a permit to `gate`.
        Gated,
        /// Fail with this error type once the test adds a permit to `fail_gate`.
        GatedFail(ErrorType),
        /// Never finish.
        Hang,
        Panic,
    }

    /// A TCP connector whose dials follow a script, then connect at once.
    #[derive(Debug)]
    struct ScriptedDialer {
        script: StdMutex<VecDeque<Step>>,
        gate: Semaphore,
        fail_gate: Semaphore,
        started: AtomicUsize,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl ScriptedDialer {
        fn new(script: impl IntoIterator<Item = Step>) -> Arc<Self> {
            Arc::new(ScriptedDialer {
                script: StdMutex::new(script.into_iter().collect()),
                gate: Semaphore::new(0),
                fail_gate: Semaphore::new(0),
                started: AtomicUsize::new(0),
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            })
        }

        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }
    }

    fn connect_now(addr: &PeerAddr) -> Result<L4Stream> {
        let PeerAddr::Inet(addr) = addr else {
            panic!("test peers are TCP");
        };
        let stream = std::net::TcpStream::connect(addr).or_err(ConnectError, "test connect")?;
        stream
            .set_nonblocking(true)
            .or_err(ConnectError, "test connect")?;
        let stream =
            tokio::net::TcpStream::from_std(stream).or_err(ConnectError, "test connect")?;
        Ok(stream.into())
    }

    async fn sleep(delay: Duration) {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    #[async_trait]
    impl L4Connect for ScriptedDialer {
        async fn connect(&self, addr: &PeerAddr) -> Result<L4Stream> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let step = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Step::Connect(Duration::ZERO));
            let res = match step {
                Step::Connect(delay) => {
                    sleep(delay).await;
                    connect_now(addr)
                }
                Step::Fail(delay, etype) => {
                    sleep(delay).await;
                    Error::e_explain(etype, "scripted dial failure")
                }
                Step::Gated => {
                    self.gate.acquire().await.unwrap().forget();
                    connect_now(addr)
                }
                Step::GatedFail(etype) => {
                    self.fail_gate.acquire().await.unwrap().forget();
                    Error::e_explain(etype, "scripted dial failure")
                }
                Step::Hang => std::future::pending().await,
                Step::Panic => panic!("scripted dial panic"),
            };
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            res
        }
    }

    type Events = Arc<StdMutex<Vec<AdmissionEvent>>>;

    fn connector(offload: Option<(usize, usize)>) -> (Arc<TransportConnector>, Events) {
        let mut options = ConnectorOptions::new(64);
        options.offload_threadpool = offload;
        connector_with(options)
    }

    fn connector_with(mut options: ConnectorOptions) -> (Arc<TransportConnector>, Events) {
        let events = Events::default();
        let recorded = events.clone();
        options.admission_callback = Some(Arc::new(move |e: &AdmissionEvent| {
            recorded.lock().unwrap().push(*e)
        }));
        (Arc::new(TransportConnector::new(Some(options))), events)
    }

    /// Settings with a dial window of `window` and the default breaker.
    fn admission(window: u16) -> ConnectAdmission {
        ConnectAdmission {
            max_connects_in_flight: NonZeroU16::new(window).unwrap(),
            backoff_initial: Duration::from_millis(100),
            backoff_max: Duration::from_millis(400),
            handshake_timeout: Duration::from_secs(1),
            ..Default::default()
        }
    }

    fn with_breaker(mut adm: ConnectAdmission, failures: u16) -> ConnectAdmission {
        adm.breaker_failures = NonZeroU16::new(failures).unwrap();
        adm
    }

    fn peer(
        addr: std::net::SocketAddr,
        dialer: &Arc<ScriptedDialer>,
        adm: Option<ConnectAdmission>,
    ) -> BasicPeer {
        let mut peer = BasicPeer::new(&addr.to_string());
        peer.options.custom_l4 = Some(dialer.clone());
        peer.options.connect_admission = adm;
        peer.options.total_connection_timeout = Some(Duration::from_secs(5));
        peer
    }

    /// Polls `cond` until it holds, failing the test after five seconds.
    async fn until(what: &str, cond: impl Fn() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out: {what}"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    type Acquired = JoinHandle<Result<(Stream, bool)>>;

    fn acquire(connector: &Arc<TransportConnector>, peer: &BasicPeer) -> Acquired {
        let (connector, peer) = (connector.clone(), peer.clone());
        tokio::spawn(async move { connector.get_stream(&peer).await })
    }

    /// Starts a request and waits until it is queued behind the ones already queued.
    async fn enqueue(connector: &Arc<TransportConnector>, peer: &BasicPeer) -> Acquired {
        let key = peer.reuse_hash();
        let before = connector.admission.queued(key);
        let task = acquire(connector, peer);
        until("request queued", || {
            connector.admission.queued(key) == before + 1
        })
        .await;
        task
    }

    fn count(events: &Events, pred: impl Fn(&AdmissionEvent) -> bool) -> usize {
        events.lock().unwrap().iter().filter(|e| pred(e)).count()
    }

    fn outcomes(events: &Events) -> Vec<DialOutcome> {
        let events = events.lock().unwrap();
        events
            .iter()
            .filter_map(|e| match e {
                AdmissionEvent::DialDone { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect()
    }

    fn pauses(events: &Events) -> Vec<Duration> {
        let events = events.lock().unwrap();
        events
            .iter()
            .filter_map(|e| match e {
                AdmissionEvent::BackoffEntered { pause } => Some(*pause),
                _ => None,
            })
            .collect()
    }

    fn wait_failed(e: &AdmissionEvent) -> bool {
        matches!(e, AdmissionEvent::WaitFailed { .. })
    }

    fn tripped(e: &AdmissionEvent) -> bool {
        matches!(e, AdmissionEvent::Tripped { .. })
    }

    #[tokio::test(start_paused = true)]
    async fn none_dials_on_every_miss_and_never_queues() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, None);
        let tasks: Vec<_> = (0..8).map(|_| acquire(&connector, &peer)).collect();
        let mut streams = Vec::new();
        for task in tasks {
            let (stream, reused) = task.await.unwrap().unwrap();
            assert!(!reused);
            streams.push(stream);
        }
        assert_eq!(dialer.started(), 8);
        assert!(!connector.admission.has_state(peer.reuse_hash()));
        assert!(connector.admission.counters.get().is_none());
        for stream in streams {
            connector.release_stream(stream, peer.reuse_hash(), None);
        }
        let (_, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn misses_dial_only_for_uncovered_waiters_within_the_window() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new(std::iter::repeat_n(Step::Gated, 64));
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(admission(4)));
        let key = peer.reuse_hash();

        // Each waiter beyond the dials in flight starts one, up to the window of 4.
        let mut tasks = Vec::new();
        for n in 1..=20 {
            tasks.push(enqueue(&connector, &peer).await);
            assert_eq!(dialer.started(), n.min(4), "after {n} waiters");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(dialer.started(), 4);

        // Each served request releases its connection at once, which serves the next waiter.
        let served: Vec<_> = tasks
            .into_iter()
            .map(|task| {
                let connector = connector.clone();
                tokio::spawn(async move {
                    let (stream, reused) = task.await.unwrap().unwrap();
                    connector.release_stream(stream, key, None);
                    reused
                })
            })
            .collect();
        dialer.gate.add_permits(4);
        let mut reused = 0;
        for task in served {
            reused += usize::from(task.await.unwrap());
        }
        assert!(reused >= 16, "{reused} of 20 reused");
        assert!(dialer.started() <= 8, "{} dials for 20", dialer.started());
        assert_eq!(dialer.max_in_flight.load(Ordering::SeqCst), 4);
        assert_eq!(count(&events, |e| matches!(e, AdmissionEvent::Queued)), 20);
        assert_eq!(
            count(&events, |e| matches!(e, AdmissionEvent::Served { .. })),
            20
        );

        // The dials still in flight finish into the idle pool, and the state goes away.
        dialer.gate.add_permits(64);
        until("state removed", || !connector.admission.has_state(key)).await;
    }

    #[test]
    fn defaults() {
        let adm = ConnectAdmission::default();
        assert_eq!(adm.max_connects_in_flight.get(), 2);
        assert_eq!(adm.breaker_failures.get(), 4);
        assert_eq!(adm.breaker_down_time, Duration::from_secs(2));
        assert_eq!(adm.backoff_initial, Duration::from_millis(50));
        assert_eq!(adm.backoff_max, Duration::from_secs(2));
        assert_eq!(adm.backoff_jitter, Duration::from_millis(100));
        assert_eq!(adm.handshake_timeout, Duration::from_secs(10));
        assert_eq!(adm.scope, None);
        assert_eq!(adm.max_waiters, 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn dials_in_flight_never_exceed_the_window_whatever_the_dial_times() {
        // The default window, then a wider one.
        for window in [None, Some(5)] {
            let addr = upstream().await;
            // Instant and slower dials, all within the 1s handshake timeout.
            let delays = [0, 90, 1, 30, 0, 0, 70, 5];
            let script = (0..40).map(|n| Step::Connect(Duration::from_millis(delays[n % 8])));
            let dialer = ScriptedDialer::new(script);
            let (connector, events) = connector(None);
            let mut adm = admission(1);
            adm.max_connects_in_flight = ConnectAdmission::default().max_connects_in_flight;
            if let Some(window) = window {
                adm.max_connects_in_flight = NonZeroU16::new(window).unwrap();
            }
            let expected = usize::from(adm.max_connects_in_flight.get());
            let peer = peer(addr, &dialer, Some(adm));
            let key = peer.reuse_hash();

            // Nobody releases a connection, so every waiter needs its own dial.
            let tasks: Vec<_> = (0..40).map(|_| acquire(&connector, &peer)).collect();
            let mut streams = Vec::new();
            for task in tasks {
                streams.push(task.await.unwrap().unwrap());
            }
            assert_eq!(dialer.started(), 40);
            assert_eq!(dialer.max_in_flight.load(Ordering::SeqCst), expected);
            assert_eq!(outcomes(&events), [DialOutcome::Ok; 40]);
            assert!(pauses(&events).is_empty());
            until("state removed", || !connector.admission.has_state(key)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_with_a_lower_ceiling_dials_within_it() {
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Gated]),
            ScriptedDialer::new([Step::Gated, Step::Gated]),
        );
        let (connector, _events) = connector(None);
        // Same reuse group. A's window of three lets A's dial start; B's window of one holds
        // back B's waiters while A's dial is in flight.
        let a = peer(addr, &a_dialer, Some(admission(3)));
        let b = peer(addr, &b_dialer, Some(admission(1)));

        let a1 = enqueue(&connector, &a).await;
        let b1 = enqueue(&connector, &b).await;
        let b2 = enqueue(&connector, &b).await;
        assert_eq!((a_dialer.started(), b_dialer.started()), (1, 0));
        a_dialer.gate.add_permits(1);
        b_dialer.gate.add_permits(2);
        for task in [a1, b1, b2] {
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_dials_keep_their_waiter_and_all_but_refused_ones_back_off() {
        use DialOutcome::*;
        for (etype, expected, paused) in [
            (ConnectRefused, Unreachable, false),
            (ConnectNoRoute, Unreachable, false),
            (InvalidCert, CertRejected, true),
            (TLSHandshakeFailure, Failed, true),
            (ConnectionClosed, Failed, true),
            (ConnectTimedout, TimedOut, true),
        ] {
            let addr = upstream().await;
            let dialer = ScriptedDialer::new([Step::Fail(Duration::ZERO, etype.clone())]);
            let (connector, events) = connector(None);
            let peer = peer(addr, &dialer, Some(admission(4)));

            let start = Instant::now();
            let (_s, reused) = connector.get_stream(&peer).await.unwrap();
            assert!(!reused);
            assert_eq!(dialer.started(), 2, "{etype:?}");
            assert_eq!(outcomes(&events), [expected, Ok], "{etype:?}");
            let pauses = pauses(&events);
            assert_eq!(pauses.len(), usize::from(paused), "{etype:?}");
            assert!(start.elapsed() >= pauses.first().copied().unwrap_or_default());
            assert_eq!(count(&events, wait_failed), 0, "{etype:?}");
            assert_eq!(count(&events, tripped), 0, "{etype:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_refused_unroutable_or_cert_rejected_dials_trip_a_breaker() {
        let addr = upstream().await;
        let fail = |etype| Step::Fail(Duration::from_millis(10), etype);
        let dialer = ScriptedDialer::new([
            fail(TLSHandshakeFailure),
            fail(ConnectTimedout),
            fail(ConnectionClosed),
            fail(ConnectError),
            fail(TLSHandshakeFailure),
            fail(ConnectTimedout),
        ]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(1), 2)));
        let key = peer.reuse_hash();

        // Six failures, none of a kind the breaker counts, then a dial connects.
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 7);
        assert_eq!(pauses(&events).len(), 6);
        assert_eq!(count(&events, tripped), 0);
        assert_eq!(count(&events, wait_failed), 0);
        until("state removed", || !connector.admission.has_state(key)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_dial_keeps_its_waiters() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Fail(Duration::from_millis(20), ConnectTimedout)]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(admission(4)));

        let start = Instant::now();
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 2);
        assert_eq!(outcomes(&events), [DialOutcome::TimedOut, DialOutcome::Ok]);
        let pause = pauses(&events)[0];
        assert!(start.elapsed() >= Duration::from_millis(20) + pause);
        assert_eq!(count(&events, wait_failed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn breaker_trips_after_exactly_breaker_failures_in_a_row() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer = ScriptedDialer::new([
            refused(),
            refused(),
            Step::Connect(Duration::ZERO),
            refused(),
            Step::Fail(Duration::ZERO, ConnectTimedout),
            refused(),
            refused(),
        ]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(1), 3)));

        // Two refusals, a success that serves the first waiter, then three refusals with a
        // timeout among them, which neither counts nor resets the count, fail the second.
        let first = acquire(&connector, &peer);
        let second = acquire(&connector, &peer);
        let (_s, reused) = first.await.unwrap().unwrap();
        assert!(!reused);
        let e = second.await.unwrap().unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        let msg = e.to_string();
        assert!(
            msg.contains("3 dials in a row were refused or unroutable"),
            "{msg}"
        );
        assert!(msg.contains("scripted dial failure"), "{msg}");
        assert_eq!(dialer.started(), 7);
        use DialOutcome::*;
        assert_eq!(
            outcomes(&events),
            [
                Unreachable,
                Unreachable,
                Ok,
                Unreachable,
                TimedOut,
                Unreachable,
                Unreachable
            ]
        );
        assert_eq!(count(&events, wait_failed), 1);
        // Only the timeout paused dialing.
        assert_eq!(pauses(&events).len(), 1);
        assert_eq!(
            count(&events, |e| *e
                == AdmissionEvent::Tripped {
                    cause: TripCause::Unreachable
                }),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn refused_dials_refill_the_window_until_the_breaker_trips() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new(std::iter::repeat_n(
            Step::Fail(Duration::from_millis(10), ConnectRefused),
            64,
        ));
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(2), 4)));

        // Two dials are refused at 10ms and replaced at once. At 20ms the first replacement
        // is refused and replaced too, and the second trips the breaker.
        let start = Instant::now();
        let waiters: Vec<_> = (0..8).map(|_| acquire(&connector, &peer)).collect();
        for waiter in waiters {
            let e = waiter.await.unwrap().unwrap_err();
            assert_eq!(e.etype(), &ConnectRefused);
            assert!(e.to_string().contains("4 dials in a row"), "{e}");
        }
        assert_eq!(start.elapsed(), Duration::from_millis(20));
        assert_eq!(dialer.started(), 5);
        assert_eq!(dialer.max_in_flight.load(Ordering::SeqCst), 2);
        assert!(pauses(&events).is_empty());
        assert_eq!(count(&events, wait_failed), 8);
        assert_eq!(count(&events, tripped), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn lone_request_to_a_refused_port_fails_without_pausing() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new(std::iter::repeat_n(
            Step::Fail(Duration::from_millis(1), ConnectRefused),
            8,
        ));
        let (connector, events) = connector(None);
        // The default window and breaker.
        let peer = peer(addr, &dialer, Some(admission(2)));

        // Refused dials cost the server nothing, so the request's dials follow each other
        // without a pause until the breaker trips.
        let start = Instant::now();
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert_eq!(start.elapsed(), Duration::from_millis(4));
        assert_eq!(dialer.started(), 4);
        assert!(pauses(&events).is_empty());
        assert_eq!(count(&events, tripped), 1);
    }

    /// Trips the breaker of `peer`'s scope with `breaker_failures` refused dials, then returns
    /// the time of the trip.
    async fn trip(
        connector: &Arc<TransportConnector>,
        peer: &BasicPeer,
        events: &Events,
    ) -> Instant {
        let e = connector.get_stream(peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert_eq!(count(events, tripped), 1);
        Instant::now()
    }

    #[tokio::test(start_paused = true)]
    async fn down_scope_fails_requests_without_an_idle_connection_at_once() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::from_millis(10), ConnectRefused);
        let dialer = ScriptedDialer::new([refused(), refused()]);
        let (connector, events) = connector(None);
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(1), 2)));
        let key = peer.reuse_hash();
        trip(&connector, &peer, &events).await;

        // No dial, no wait.
        let start = Instant::now();
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(e.etype(), &ConnectRefused);
        let msg = e.to_string();
        assert!(msg.contains("no idle connection to"), "{msg}");
        assert!(msg.contains("2 dials in a row were refused"), "{msg}");
        assert_eq!(dialer.started(), 2);
        assert_eq!(
            count(&events, |e| *e == AdmissionEvent::RejectedWhileDown),
            1
        );
        assert_eq!(count(&events, |e| matches!(e, AdmissionEvent::Queued)), 1);

        // An idle connection still serves a request.
        let held = connector.new_stream(&plain).await.unwrap();
        connector.release_stream(held, key, None);
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);
        // Peers without admission still dial.
        connector.get_stream(&plain).await.unwrap();
        assert_eq!(dialer.started(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn after_the_down_time_one_probe_dials_and_its_success_ends_the_trip() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer =
            ScriptedDialer::new([refused(), refused(), Step::Gated, Step::Gated, Step::Gated]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(2), 2)));
        let tripped_at = trip(&connector, &peer, &events).await;

        tokio::time::sleep_until(tripped_at + ConnectAdmission::default().breaker_down_time).await;
        let waiters = [
            enqueue(&connector, &peer).await,
            enqueue(&connector, &peer).await,
            enqueue(&connector, &peer).await,
        ];
        // One probe, although the window is two.
        assert_eq!(dialer.started(), 3);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(dialer.started(), 3);

        // Its success ends the trip and opens the window.
        dialer.gate.add_permits(1);
        until("window open", || dialer.started() == 5).await;
        assert_eq!(
            count(&events, |e| *e
                == AdmissionEvent::Recovered {
                    cause: TripCause::Unreachable
                }),
            1
        );
        dialer.gate.add_permits(2);
        for waiter in waiters {
            waiter.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refused_probe_makes_the_scope_down_again() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::from_millis(10), ConnectRefused);
        let dialer = ScriptedDialer::new([refused(), refused(), refused()]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(2), 2)));
        let tripped_at = trip(&connector, &peer, &events).await;

        tokio::time::sleep_until(tripped_at + ConnectAdmission::default().breaker_down_time).await;
        let waiters = [
            enqueue(&connector, &peer).await,
            enqueue(&connector, &peer).await,
        ];
        let start = Instant::now();
        for waiter in waiters {
            let e = waiter.await.unwrap().unwrap_err();
            assert_eq!(e.etype(), &ConnectRefused);
            assert!(e.to_string().contains("3 dials in a row"), "{e}");
        }
        // One refused probe was enough.
        assert!(start.elapsed() <= Duration::from_millis(10));
        assert_eq!(dialer.started(), 3);
        assert_eq!(count(&events, tripped), 2);
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert_eq!(dialer.started(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_probe_backs_off_and_probes_again() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer = ScriptedDialer::new([
            refused(),
            refused(),
            Step::Fail(Duration::from_millis(10), ConnectTimedout),
        ]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(2), 2)));
        let tripped_at = trip(&connector, &peer, &events).await;

        // Past the down time, when the scope's timer waits to forget the trip.
        let down_time = ConnectAdmission::default().breaker_down_time;
        tokio::time::sleep_until(tripped_at + down_time + Duration::from_millis(1)).await;
        let start = Instant::now();
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        use DialOutcome::*;
        assert_eq!(outcomes(&events), [Unreachable, Unreachable, TimedOut, Ok]);
        assert_eq!(count(&events, tripped), 1);
        assert_eq!(count(&events, wait_failed), 1);
        // The next probe started when the backoff ended.
        let pause = *pauses(&events).last().unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed <= Duration::from_millis(12) + pause,
            "{elapsed:?} after a {pause:?} pause"
        );
        assert_eq!(connector.admission.down(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn probe_failing_another_way_keeps_the_trip() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        // The rejected probe lasts past the time a trip without a probe is forgotten.
        let dialer = ScriptedDialer::new([
            refused(),
            refused(),
            Step::Fail(Duration::from_millis(2500), InvalidCert),
            refused(),
        ]);
        let (connector, events) = connector(None);
        let mut adm = with_breaker(admission(2), 2);
        adm.handshake_timeout = Duration::from_secs(5);
        let peer = peer(addr, &dialer, Some(adm));
        let tripped_at = trip(&connector, &peer, &events).await;

        tokio::time::sleep_until(tripped_at + ConnectAdmission::default().breaker_down_time).await;
        // The probe after it is refused, and makes the scope down again.
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert!(
            e.to_string().contains("3 dials in a row were refused"),
            "{e}"
        );
        use DialOutcome::*;
        assert_eq!(
            outcomes(&events),
            [Unreachable, Unreachable, CertRejected, Unreachable]
        );
        assert_eq!(count(&events, tripped), 2);
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::TripForgotten { .. }
            )),
            0
        );
        assert_eq!(connector.admission.down(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cert_rejections_make_only_their_reuse_hash_down() {
        let addr = upstream().await;
        let rejected = || Step::Fail(Duration::from_millis(10), InvalidCert);
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([rejected(), rejected()]),
            ScriptedDialer::new([Step::Gated]),
        );
        let (connector, events) = connector(None);
        let mut adm = with_breaker(admission(2), 2);
        adm.scope = Some(7);
        // One scope, two reuse groups.
        let a = peer(addr, &a_dialer, Some(adm.clone()));
        let mut b = peer(addr, &b_dialer, Some(adm));
        b.options.tls_write_coalescing = true;
        assert_ne!(a.reuse_hash(), b.reuse_hash());

        let e = connector.get_stream(&a).await.unwrap_err();
        assert_eq!(e.etype(), &InvalidCert);
        assert!(
            e.to_string()
                .contains("2 dials in a row had their server certificate rejected"),
            "{e}"
        );
        assert_eq!(
            count(&events, |e| *e
                == AdmissionEvent::Tripped {
                    cause: TripCause::CertRejected
                }),
            1
        );
        let e = connector.get_stream(&a).await.unwrap_err();
        assert_eq!(e.etype(), &InvalidCert);
        assert_eq!(a_dialer.started(), 2);
        // Only refused or unroutable dials count toward the cap.
        assert_eq!(connector.admission.down(), 0);

        // The other reuse group still dials once the backoff ends.
        let waiter = enqueue(&connector, &b).await;
        until("b dials", || b_dialer.started() == 1).await;
        b_dialer.gate.add_permits(1);
        let (_s, reused) = waiter.await.unwrap().unwrap();
        assert!(!reused);
    }

    #[tokio::test(start_paused = true)]
    async fn untripped_cert_counts_go_with_their_reuse_group() {
        let (connector, events) = connector(None);
        let mut adm = admission(2);
        adm.scope = Some(7);
        // A request whose dial never ends keeps the scope.
        let keeper_dialer = ScriptedDialer::new([Step::Hang]);
        let keeper = peer(
            "127.0.0.1:1".parse().unwrap(),
            &keeper_dialer,
            Some(adm.clone()),
        );
        let _keeper = enqueue(&connector, &keeper).await;
        let rejected = Step::Fail(Duration::from_millis(10), InvalidCert);
        let dialer = ScriptedDialer::new(std::iter::repeat_n(rejected, 8));
        let admission = &connector.admission;
        for n in 0..8 {
            // A reuse group of its own in the scope, whose request leaves after one rejection.
            let addr = format!("127.0.0.1:{}", 1000 + n).parse().unwrap();
            let peer = peer(addr, &dialer, Some(adm.clone()));
            let waiter = enqueue(&connector, &peer).await;
            until("dial rejected", || outcomes(&events).len() == n + 1).await;
            waiter.abort();
            until("group removed", || !admission.has_group(peer.reuse_hash())).await;
        }
        let state = admission.core.shard(ScopeKey::Custom(7));
        let scope = state.scopes.get(&ScopeKey::Custom(7)).expect("kept");
        assert!(scope.cert_breakers.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn down_reuse_hash_does_not_delay_the_end_of_a_backoff() {
        let addr = upstream().await;
        let rejected = || Step::Fail(Duration::from_millis(10), InvalidCert);
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([rejected(), rejected()]),
            ScriptedDialer::new([Step::Fail(Duration::from_millis(10), ConnectionClosed)]),
        );
        let (connector, events) = connector(None);
        let mut adm = with_breaker(admission(2), 2);
        adm.scope = Some(7);
        // One scope, two reuse groups.
        let a = peer(addr, &a_dialer, Some(adm.clone()));
        let mut b = peer(addr, &b_dialer, Some(adm));
        b.options.tls_write_coalescing = true;
        connector.get_stream(&a).await.unwrap_err();
        // The backoff has ended, and the scope's timer waits for the end of a's down time.
        tokio::time::sleep(Duration::from_millis(700)).await;

        // b's failed dial starts another backoff, and b dials again when that ends.
        let start = Instant::now();
        let (_s, reused) = connector.get_stream(&b).await.unwrap();
        assert!(!reused);
        assert_eq!(b_dialer.started(), 2);
        let pause = *pauses(&events).last().unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed <= Duration::from_millis(12) + pause,
            "{elapsed:?} after a {pause:?} pause"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connectors_sharing_admission_share_breakers() {
        let addr = upstream().await;
        let rejected = || Step::Fail(Duration::ZERO, InvalidCert);
        let dialer = ScriptedDialer::new([rejected(), rejected()]);
        let mut options = ConnectorOptions::new(16);
        options.shared_admission = Some(SharedAdmission::new());
        let (one, _) = connector_with(options.clone());
        let (two, two_events) = connector_with(options);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(1), 2)));

        let e = one.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &InvalidCert);
        let e = two.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &InvalidCert);
        assert_eq!(dialer.started(), 2);
        assert_eq!(
            count(&two_events, |e| *e == AdmissionEvent::RejectedWhileDown),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn down_cap_keeps_waiters_instead_of_tripping() {
        let (x_addr, y_addr) = (upstream().await, upstream().await);
        let refused = || Step::Fail(Duration::from_millis(10), ConnectRefused);
        let x_dialer = ScriptedDialer::new([refused(), refused()]);
        let y_dialer = ScriptedDialer::new([refused(), refused(), refused()]);
        let shared = SharedAdmission::new();
        shared.set_max_down(1);
        let mut options = ConnectorOptions::new(64);
        options.shared_admission = Some(shared);
        let (connector, events) = connector_with(options);
        let x = peer(x_addr, &x_dialer, Some(with_breaker(admission(1), 2)));
        let y = peer(y_addr, &y_dialer, Some(with_breaker(admission(1), 2)));
        trip(&connector, &x, &events).await;

        // The second scope reaches the count, but one is already down: it only backs off, and
        // its waiter is served once a dial connects.
        let (_s, reused) = connector.get_stream(&y).await.unwrap();
        assert!(!reused);
        assert_eq!(y_dialer.started(), 4);
        assert_eq!(count(&events, tripped), 1);
        assert_eq!(count(&events, |e| *e == AdmissionEvent::TripCapped), 2);
        assert_eq!(connector.admission.down(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn down_cap_frees_up_when_a_trip_is_forgotten_or_ends() {
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let (x_dialer, y_dialer, z_dialer) = (
            ScriptedDialer::new([refused(), refused()]),
            ScriptedDialer::new([refused(), refused()]),
            ScriptedDialer::new([refused(), refused()]),
        );
        let shared = SharedAdmission::new();
        shared.set_max_down(1);
        let mut options = ConnectorOptions::new(64);
        options.shared_admission = Some(shared);
        let (connector, events) = connector_with(options);
        let adm = Some(with_breaker(admission(1), 2));
        let x = peer(upstream().await, &x_dialer, adm.clone());
        let y = peer(upstream().await, &y_dialer, adm.clone());
        let z = peer(upstream().await, &z_dialer, adm);
        let down_time = ConnectAdmission::default().breaker_down_time;

        // x goes down, then is forgotten without a probe.
        trip(&connector, &x, &events).await;
        assert_eq!(connector.admission.down(), 1);
        until("x forgotten", || connector.admission.down() == 0).await;

        // So y may go down, and its successful probe ends the trip.
        let e = connector.get_stream(&y).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        let tripped_at = Instant::now();
        assert_eq!(connector.admission.down(), 1);
        tokio::time::sleep_until(tripped_at + down_time).await;
        connector.get_stream(&y).await.unwrap();
        assert_eq!(connector.admission.down(), 0);

        // So z may go down.
        let e = connector.get_stream(&z).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert_eq!(count(&events, tripped), 3);
        assert_eq!(count(&events, |e| *e == AdmissionEvent::TripCapped), 0);
        assert_eq!(connector.admission.down(), 1);
    }

    #[test]
    fn down_scope_dropped_at_runtime_shutdown_frees_up_the_cap() {
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer = ScriptedDialer::new([refused(), refused()]);
        let (connector, _events) = connector(None);
        let adm = Some(with_breaker(admission(1), 2));
        let peer = peer("127.0.0.1:1".parse().unwrap(), &dialer, adm);
        let key = peer.reuse_hash();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let e = rt.block_on(connector.get_stream(&peer)).unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        assert_eq!(connector.admission.down(), 1);
        // Drops the scope's timer.
        drop(rt);
        assert!(!connector.admission.has_state(key));
        assert_eq!(connector.admission.down(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn trip_without_a_probe_is_forgotten() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer = ScriptedDialer::new([refused(), refused(), refused()]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(with_breaker(admission(1), 2)));
        let key = peer.reuse_hash();
        let tripped_at = trip(&connector, &peer, &events).await;

        // Down for the down time, then probing for another, then forgotten.
        let down_time = ConnectAdmission::default().breaker_down_time;
        until("state removed", || !connector.admission.has_state(key)).await;
        assert!(Instant::now() >= tripped_at + down_time * 2);

        assert_eq!(
            count(&events, |e| *e
                == AdmissionEvent::TripForgotten {
                    cause: TripCause::Unreachable
                }),
            1
        );
        assert_eq!(connector.admission.down(), 0);

        // Forgotten: one refused dial no longer trips it.
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 4);
        assert_eq!(count(&events, tripped), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_dial_among_good_dials_and_releases_keeps_every_waiter() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([
            Step::GatedFail(ConnectRefused),
            Step::Gated,
            Step::Gated,
            Step::Gated,
        ]);
        let (connector, events) = connector(None);
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(3)));
        let key = peer.reuse_hash();

        let held = connector.new_stream(&plain).await.unwrap();
        let mut waiters = Vec::new();
        for _ in 0..6 {
            waiters.push(enqueue(&connector, &peer).await);
        }
        assert_eq!(dialer.started(), 3);
        // A returned connection serves the oldest waiter.
        connector.release_stream(held, key, None);
        let (_first, reused) = waiters.remove(0).await.unwrap().unwrap();
        assert!(reused);

        // The refused dial fails nobody, and a new dial replaces it without a pause.
        dialer.fail_gate.add_permits(1);
        until("dial failed", || {
            outcomes(&events) == [DialOutcome::Unreachable]
        })
        .await;
        assert!(pauses(&events).is_empty());
        assert_eq!(connector.admission.queued(key), 5);
        assert_eq!(
            connector.admission.scope(key, |s| s.breaker.failures),
            Some(1)
        );
        until("replacement dial", || dialer.started() == 4).await;

        // A successful dial resets the count.
        dialer.gate.add_permits(1);
        until("a dial succeeded", || {
            outcomes(&events).contains(&DialOutcome::Ok)
        })
        .await;
        assert_eq!(
            connector.admission.scope(key, |s| s.breaker.failures),
            Some(0)
        );
        dialer.gate.add_permits(64);
        for task in waiters {
            task.await.unwrap().unwrap();
        }
        assert_eq!(count(&events, wait_failed), 0);
        assert_eq!(
            count(&events, |e| matches!(e, AdmissionEvent::Served { .. })),
            6
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_waiter_leaves_the_queue_and_its_dial_serves_the_next() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(admission(4)));
        let key = peer.reuse_hash();

        let a = enqueue(&connector, &peer).await;
        assert_eq!(dialer.started(), 1);
        a.abort();
        until("cancelled waiter removed", || {
            connector.admission.queued(key) == 0
        })
        .await;
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitCancelled { .. }
            )),
            1
        );

        // The dial still in flight covers the new waiter.
        let b = enqueue(&connector, &peer).await;
        assert_eq!(dialer.started(), 1);
        dialer.gate.add_permits(1);
        let (_s, reused) = b.await.unwrap().unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 1);
        assert_eq!(count(&events, |e| matches!(e, AdmissionEvent::Queued)), 2);
        assert_eq!(
            count(&events, |e| matches!(e, AdmissionEvent::Served { .. })),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_handed_to_a_cancelled_waiter_passes_to_the_next() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let held = connector.new_stream(&plain).await.unwrap();
        let a = enqueue(&connector, &peer).await;
        let b = enqueue(&connector, &peer).await;
        // Sent to A under the lock; A is aborted before it runs again.
        connector.release_stream(held, key, None);
        a.abort();
        let (_s, reused) = b.await.unwrap().unwrap();
        assert!(reused);
        assert!(a.await.unwrap_err().is_cancelled());
        assert_eq!(dialer.started(), 1);
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitCancelled { .. }
            )),
            1
        );
        dialer.gate.add_permits(1);
    }

    #[tokio::test(start_paused = true)]
    async fn admission_takes_a_pooled_connection_before_its_watch_starts() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        let adm = peer.options.connect_admission.as_ref().unwrap();
        let (stream, reused) = connector
            .admission
            .wait(&peer, adm)
            .now_or_never()
            .expect("admission waited for the idle watcher")
            .unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);
        watch.run(&None).await;
    }

    /// Waits as a request that already missed the pool: the lookup of `get_stream` itself has
    /// no deadline.
    async fn wait_past_the_pool(
        connector: &Arc<TransportConnector>,
        peer: &BasicPeer,
    ) -> Result<(Stream, bool)> {
        let adm = peer.options.connect_admission.clone().unwrap();
        let wait = connector.admission.wait(peer, &adm);
        time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the request ends by its deadline")
    }

    #[tokio::test(start_paused = true)]
    async fn a_pooled_connection_held_past_the_deadline_times_out() {
        let addr = upstream().await;
        let (connector, events) = connector(None);
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let mut peer = peer(addr, &ScriptedDialer::new([Step::Hang]), Some(admission(1)));
        peer.options.total_connection_timeout = Some(Duration::from_millis(20));
        let key = peer.reuse_hash();

        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        // A read poll of the idle watch holds the connection past the request's deadline.
        let read_poll = watch.pooled.stream.try_lock().unwrap();
        let e = wait_past_the_pool(&connector, &peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectTimedout);
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitTimedOut { .. }
            )),
            1
        );
        // The request passed the connection on, so the next request gets it once the read poll
        // ends.
        drop(read_poll);
        peer.options.total_connection_timeout = Some(Duration::from_secs(5));
        let (stream, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);
    }

    #[tokio::test(start_paused = true)]
    async fn a_handed_pooled_connection_held_past_the_deadline_times_out() {
        let addr = upstream().await;
        let (connector, events) = connector(None);
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let mut peer = peer(addr, &ScriptedDialer::new([Step::Hang]), Some(admission(1)));
        peer.options.total_connection_timeout = Some(Duration::from_millis(20));
        let key = peer.reuse_hash();

        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();
        let a = enqueue(&connector, &peer).await;
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        let read_poll = watch.pooled.stream.try_lock().unwrap();
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        let e = time::timeout(Duration::from_secs(10), a)
            .await
            .expect("the request ends by its deadline")
            .unwrap()
            .unwrap_err();
        assert_eq!(e.etype(), &ConnectTimedout);
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitTimedOut { .. }
            )),
            1
        );
        drop(read_poll);
        peer.options.total_connection_timeout = Some(Duration::from_secs(5));
        let (stream, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_dropped_while_taking_a_pooled_connection_passes_it_on() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, _events) = connector(None);
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();
        let a = enqueue(&connector, &peer).await;
        let b = enqueue(&connector, &peer).await;
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        let read_poll = watch.pooled.stream.try_lock().unwrap();
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        // On the paused clock this runs `a` until it waits for the read poll.
        sleep(Duration::from_millis(1)).await;
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled());
        drop(read_poll);
        let (stream, reused) = b.await.unwrap().unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);
        assert_eq!(dialer.started(), 1);
        dialer.gate.add_permits(1);
    }

    #[tokio::test(start_paused = true)]
    async fn pooled_connection_handed_to_a_cancelled_waiter_passes_to_the_next() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();
        let a = enqueue(&connector, &peer).await;
        let b = enqueue(&connector, &peer).await;
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled());
        let (stream, reused) = b.await.unwrap().unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);
        assert_eq!(dialer.started(), 1);
        watch.run(&None).await;
        dialer.gate.add_permits(1);
    }

    #[tokio::test]
    async fn cancelled_handoff_closes_an_expired_pooled_connection() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();

        let waiter = enqueue(&connector, &peer).await;
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(Duration::ZERO)),
        );
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        watch.run(&None).await;

        let read = tokio::time::timeout(Duration::from_secs(5), upstream.read_u8())
            .await
            .expect("the cancelled handoff left the expired socket open");
        assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(connector.connection_pool.get(&key).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_handoff_preserves_remaining_idle_timeout() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang, Step::Hang]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        assert_eq!(peer.options.idle_timeout, None);
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        // A connection pooled with a 5s idle timeout is handed 4s later to a request that is
        // cancelled before it takes it.
        let handed_and_cancelled = || async {
            let stream = connector.new_stream(&plain).await.unwrap();
            let id = stream.id();
            let waiter = enqueue(&connector, &peer).await;
            let watch = pool_put(
                &connector.connection_pool,
                stream,
                key,
                idle_deadline(Some(Duration::from_secs(5))),
            );
            tokio::time::advance(Duration::from_secs(4)).await;
            connector
                .admission
                .after_pooled(&Handle::current(), key, None);
            waiter.abort();
            assert!(waiter.await.unwrap_err().is_cancelled());
            watch.run(&None).await;
            // Let the spawned repool task run and return the stream to the pool.
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            id
        };

        let id = handed_and_cancelled().await;
        tokio::time::advance(Duration::from_millis(900)).await;
        let reused = connector
            .reused_stream(&plain)
            .await
            .expect("the cancelled handoff closed the pooled connection");
        assert_eq!(reused.id(), id);

        handed_and_cancelled().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            connector.reused_stream(&plain).await.is_none(),
            "repool cleared or extended the pooled stream's original idle deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn repooled_connection_keeps_its_idle_deadline_in_a_later_cancelled_handoff() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang, Step::Hang]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        // A connection pooled with a 5s idle timeout is handed 4s later to request A, which is
        // cancelled. The repool hands it to request B, which holds it for 900ms before it is
        // cancelled too.
        let handed_twice_and_cancelled = || async {
            let stream = connector.new_stream(&plain).await.unwrap();
            let id = stream.id();
            let mut a = Box::pin(connector.get_stream(&peer));
            assert!(futures::poll!(a.as_mut()).is_pending());
            let watch = pool_put(
                &connector.connection_pool,
                stream,
                key,
                idle_deadline(Some(Duration::from_secs(5))),
            );
            tokio::time::advance(Duration::from_secs(4)).await;
            connector
                .admission
                .after_pooled(&Handle::current(), key, None);
            // Nobody else waits yet, so A passes the connection to a repool task. B queues
            // before that task runs.
            drop(a);
            let mut b = Box::pin(connector.get_stream(&peer));
            assert!(futures::poll!(b.as_mut()).is_pending());
            watch.run(&None).await;
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            assert_eq!(
                connector.admission.queued(key),
                0,
                "the repool handed the connection to B"
            );
            tokio::time::advance(Duration::from_millis(900)).await;
            drop(b);
            id
        };

        let id = handed_twice_and_cancelled().await;
        tokio::time::advance(Duration::from_millis(50)).await;
        let reused = connector
            .reused_stream(&plain)
            .await
            .expect("the cancelled handoffs closed the pooled connection");
        assert_eq!(reused.id(), id);

        handed_twice_and_cancelled().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(
            connector.reused_stream(&plain).await.is_none(),
            "the repooled connection outlived its idle deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_handoff_from_zero_idle_waiter_keeps_live_pooled_connection() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang]);
        let mut waiter_peer = peer(addr, &dialer, Some(admission(1)));
        waiter_peer.options.idle_timeout = Some(Duration::ZERO);
        let key = waiter_peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();

        let waiter = enqueue(&connector, &waiter_peer).await;
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(Duration::from_secs(60))),
        );
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        watch.run(&None).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let reused = connector
            .reused_stream(&plain)
            .await
            .expect("cancelled zero-idle waiter closed a healthy 60s pooled connection");
        assert_eq!(reused.id(), id);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_handoff_from_zero_idle_waiter_keeps_live_released_connection() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang]);
        let mut waiter_peer = peer(addr, &dialer, Some(admission(1)));
        waiter_peer.options.idle_timeout = Some(Duration::ZERO);
        let key = waiter_peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let id = stream.id();

        let waiter = enqueue(&connector, &waiter_peer).await;
        // The waiter is handed the connection itself and is cancelled before it takes it.
        connector.release_stream(stream, key, Some(Duration::from_secs(60)));
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());

        let reused = connector
            .reused_stream(&plain)
            .await
            .expect("cancelled zero-idle waiter closed a healthy 60s released connection");
        assert_eq!(reused.id(), id);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_handoff_keeps_idle_timeout_of_released_connection() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Hang, Step::Hang]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        assert_eq!(peer.options.idle_timeout, None);
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        // A request is handed a connection released with a 5s idle timeout and is dropped 4s
        // later, before it takes it.
        let handed_and_dropped = || async {
            let stream = connector.new_stream(&plain).await.unwrap();
            let id = stream.id();
            let mut waiter = Box::pin(connector.get_stream(&peer));
            assert!(futures::poll!(waiter.as_mut()).is_pending());
            connector.release_stream(stream, key, Some(Duration::from_secs(5)));
            tokio::time::advance(Duration::from_secs(4)).await;
            drop(waiter);
            id
        };

        let id = handed_and_dropped().await;
        tokio::time::advance(Duration::from_millis(900)).await;
        let reused = connector
            .reused_stream(&plain)
            .await
            .expect("cancelled waiter closed the released connection");
        assert_eq!(reused.id(), id);

        handed_and_dropped().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            connector.reused_stream(&plain).await.is_none(),
            "cancelled waiter restarted or replaced the released connection's idle timeout"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn released_connection_a_cancelled_waiter_held_past_its_idle_timeout_is_not_reused() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();

        let mut a = Box::pin(connector.get_stream(&peer));
        assert!(futures::poll!(a.as_mut()).is_pending());
        let b = enqueue(&connector, &peer).await;
        // A, the oldest waiter, is handed the connection and holds it past its idle timeout.
        connector.release_stream(stream, key, Some(Duration::from_secs(1)));
        tokio::time::advance(Duration::from_secs(1)).await;
        drop(a);
        dialer.gate.add_permits(1);
        let (_stream, reused) = b.await.unwrap().unwrap();
        assert!(
            !reused,
            "a cancelled waiter passed on a connection past its idle deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_handoff_keeps_idle_timeout_of_dialed_connection() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated, Step::Gated]);
        let mut peer = peer(addr, &dialer, Some(admission(1)));
        peer.options.idle_timeout = Some(Duration::from_secs(5));
        let key = peer.reuse_hash();
        // A request dropped before it takes the connection its dial handed to it.
        let dropped_after_handoff = || async {
            let mut waiter = std::pin::pin!(connector.get_stream(&peer));
            assert!(futures::poll!(waiter.as_mut()).is_pending());
            dialer.gate.add_permits(1);
            until("dial served the waiter", || {
                connector.admission.queued(key) == 0
            })
            .await;
        };

        dropped_after_handoff().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(
            connector.reused_stream(&peer).await.is_some(),
            "cancelled waiter closed the dialed connection"
        );

        dropped_after_handoff().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(
            connector.reused_stream(&peer).await.is_none(),
            "cancelled waiter pooled the dialed connection without its idle timeout"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn zero_idle_dial_handed_to_a_cancelled_waiter_serves_the_next() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated, Step::Hang]);
        let mut peer = peer(addr, &dialer, Some(admission(1)));
        peer.options.idle_timeout = Some(Duration::ZERO);
        let key = peer.reuse_hash();

        let mut a = Box::pin(connector.get_stream(&peer));
        assert!(futures::poll!(a.as_mut()).is_pending());
        let b = enqueue(&connector, &peer).await;
        // A's dial serves A, which is dropped before it takes the connection. The dial that
        // then covers B never finishes.
        dialer.gate.add_permits(1);
        until("dial served A", || connector.admission.queued(key) == 1).await;
        drop(a);
        let (_stream, reused) = b
            .await
            .unwrap()
            .expect("the cancelled waiter closed a dial no request had used");
        assert!(!reused);
    }

    #[tokio::test]
    async fn cancelled_handoff_drops_dirty_pooled_connection_before_next_waiter() {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();

        // Server sends unexpected data while the stream is still idle, before handoff.
        upstream.write_all(b"x").await.unwrap();
        // Wait briefly for loopback delivery into the kernel recv buffer.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let mut waiter_a = Box::pin(connector.get_stream(&peer));
        assert!(futures::poll!(waiter_a.as_mut()).is_pending());
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(Duration::from_secs(60))),
        );
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        // Drop waiter_a synchronously (spawning repool), then queue waiter_b before repool runs.
        drop(waiter_a);
        let mut waiter_b = std::pin::pin!(connector.get_stream(&peer));
        assert!(futures::poll!(waiter_b.as_mut()).is_pending());
        watch.run(&None).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Unblock the dial so waiter_b gets a fresh connection if the dirty socket was dropped.
        dialer.gate.add_permits(1);
        let (_stream, reused) = waiter_b.await.unwrap();
        assert!(
            !reused,
            "repool handed a connection with unexpected data directly to the next waiter"
        );
        assert_eq!(connector.unexpected_data_connection_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn released_connection_goes_to_a_waiter_and_dial_result_to_the_pool() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        // Same reuse_hash, one without admission.
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        assert_eq!(plain.reuse_hash(), key);

        let (stream, _) = connector.get_stream(&plain).await.unwrap();
        let waiter = enqueue(&connector, &peer).await;
        connector.release_stream(stream, key, None);
        let (_s, reused) = waiter.await.unwrap().unwrap();
        assert!(reused);
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            AdmissionEvent::Served {
                from: ServedFrom::Released,
                ..
            }
        )));
        assert!(connector.reused_stream(&plain).await.is_none());

        // Nobody waits when the dial finishes, so its connection goes to the idle pool.
        dialer.gate.add_permits(1);
        until("dial finished", || !connector.admission.has_state(key)).await;
        assert!(connector.reused_stream(&plain).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn released_connection_for_a_waiter_bypasses_the_idle_pool() {
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        // Room for one idle connection, taken by another upstream.
        let (connector, _events) = connector_with(ConnectorOptions::new(1));
        let other = peer(upstream().await, &plain_dialer, None);
        let idle = connector.new_stream(&other).await.unwrap();
        connector.release_stream(idle, other.reuse_hash(), None);

        let addr = upstream().await;
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let busy = connector.new_stream(&plain).await.unwrap();
        let waiter = enqueue(&connector, &peer).await;
        connector.release_stream(busy, peer.reuse_hash(), None);
        let (_s, reused) = waiter.await.unwrap().unwrap();
        assert!(reused);
        // Going through the pool would have evicted the other upstream's idle connection.
        assert!(connector.reused_stream(&other).await.is_some());
        dialer.gate.add_permits(1);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_idle_release_is_not_handed_to_a_waiter() {
        let addr = upstream().await;
        let (connector, _events) = connector(None);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let mut peer = peer(addr, &dialer, Some(admission(1)));
        peer.options.idle_timeout = Some(Duration::ZERO);
        let plain = BasicPeer::new(&addr.to_string());
        let stream = connector.new_stream(&plain).await.unwrap();
        let waiter = enqueue(&connector, &peer).await;

        connector.release_stream(stream, peer.reuse_hash(), Some(Duration::ZERO));
        dialer.gate.add_permits(1);
        let (_stream, reused) = waiter.await.unwrap().unwrap();
        assert!(!reused);
    }

    #[tokio::test(start_paused = true)]
    async fn unclaimed_zero_idle_dial_does_not_evict_live_connection() {
        let addr = upstream().await;
        let (connector, events) = connector_with(ConnectorOptions::new(1));
        let dialer = ScriptedDialer::new([Step::Gated]);
        let mut peer = peer(addr, &dialer, Some(admission(1)));
        peer.options.idle_timeout = Some(Duration::ZERO);
        let key = peer.reuse_hash();
        let waiter = enqueue(&connector, &peer).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());

        let plain = BasicPeer::new(&addr.to_string());
        let live = connector.new_stream(&plain).await.unwrap();
        let live_id = live.id();
        connector.release_stream(live, key, Some(Duration::from_secs(60)));
        dialer.gate.add_permits(1);
        until("dial finished", || !connector.admission.has_state(key)).await;
        assert_eq!(outcomes(&events), [DialOutcome::Ok]);
        let reused = connector
            .reused_stream(&peer)
            .await
            .expect("unclaimed dial evicted the live socket");
        assert_eq!(reused.id(), live_id);
    }

    #[tokio::test(start_paused = true)]
    async fn connection_pooled_while_queueing_goes_to_the_waiter() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, _events) = connector(None);
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let stream = connector.new_stream(&plain).await.unwrap();
        let waiter = enqueue(&connector, &peer).await;
        // A release that read no waiters before the waiter queued puts the stream in the pool.
        pool_stream(
            &connector.connection_pool,
            &Handle::current(),
            stream,
            key,
            None,
            &None,
        );
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        let (_s, reused) = waiter.await.unwrap().unwrap();
        assert!(reused);
        dialer.gate.add_permits(1);
    }

    #[tokio::test(start_paused = true)]
    async fn connection_pooled_while_queueing_goes_to_the_waiter_before_newer_requests() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, _events) = connector(None);
        let plain = peer(addr, &plain_dialer, None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();

        let stream = connector.new_stream(&plain).await.unwrap();
        let waiter = enqueue(&connector, &peer).await;
        // A release that read no waiters before the waiter queued puts the stream in the pool.
        pool_stream(
            &connector.connection_pool,
            &Handle::current(),
            stream,
            key,
            None,
            &None,
        );
        connector
            .admission
            .after_pooled(&Handle::current(), key, None);
        // A newer request that looks in the pool before the waiter runs finds it empty.
        let (_newer, reused) = connector.get_stream(&plain).await.unwrap();
        assert!(!reused);
        let (_s, reused) = waiter.await.unwrap().unwrap();
        assert!(reused);
        dialer.gate.add_permits(1);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_timeout_is_a_connect_timeout_and_the_dial_continues() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        let mut peer = peer(addr, &dialer, Some(admission(4)));
        peer.options.total_connection_timeout = Some(Duration::from_millis(50));
        let key = peer.reuse_hash();

        let start = Instant::now();
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_millis(50));
        assert_eq!(e.etype(), &ConnectTimedout);
        let context = e.context.as_ref().unwrap().as_str();
        assert!(context.contains("waiting for a connection to"), "{context}");
        assert!(
            context.contains("total-connection timeout 50ms"),
            "{context}"
        );
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitTimedOut { .. }
            )),
            1
        );
        assert_eq!(connector.admission.queued(key), 0);
        assert!(connector.admission.has_state(key));

        dialer.gate.add_permits(1);
        until("dial finished", || !connector.admission.has_state(key)).await;
        assert!(connector.reused_stream(&peer).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_without_total_timeout_is_bounded_by_the_handshake_timeout() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new(std::iter::repeat_n(
            Step::Fail(Duration::from_millis(5), ConnectTimedout),
            1000,
        ));
        let (connector, events) = connector(None);
        let mut adm = admission(1);
        adm.handshake_timeout = Duration::from_millis(300);
        adm.backoff_initial = Duration::from_millis(10);
        adm.backoff_max = Duration::from_millis(20);
        adm.backoff_jitter = Duration::ZERO;
        let mut peer = peer(addr, &dialer, Some(adm));
        peer.options.total_connection_timeout = None;

        let start = Instant::now();
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        assert_eq!(e.etype(), &ConnectTimedout);
        let context = e.context.as_ref().unwrap().as_str();
        assert!(
            context.contains("no total-connection timeout, handshake timeout 300ms"),
            "{context}"
        );
        assert!(dialer.started() > 5);
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitTimedOut { .. }
            )),
            1
        );
    }

    // Real time: the cap is a pingora_timeout timer.
    #[tokio::test]
    async fn dial_connect_is_capped_by_the_handshake_timeout() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Hang]);
        let (connector, events) = connector(None);
        let mut adm = admission(1);
        adm.handshake_timeout = Duration::from_millis(100);
        adm.backoff_initial = Duration::from_secs(1);
        adm.backoff_max = Duration::from_secs(1);
        let mut peer = peer(addr, &dialer, Some(adm));
        peer.options.total_connection_timeout = Some(Duration::from_millis(400));

        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectTimedout);
        let elapsed = events
            .lock()
            .unwrap()
            .iter()
            .find_map(|e| match e {
                AdmissionEvent::DialDone {
                    elapsed,
                    outcome: DialOutcome::TimedOut,
                } => Some(*elapsed),
                _ => None,
            })
            .expect("the custom connect times out");
        assert!(
            (Duration::from_millis(90)..Duration::from_millis(390)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert_eq!(dialer.started(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn panicking_dial_fails_and_gives_back_its_slot() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Panic]);
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(admission(2)));
        let key = peer.reuse_hash();

        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 2);
        assert_eq!(outcomes(&events), [DialOutcome::Failed, DialOutcome::Ok]);
        until("state removed", || !connector.admission.has_state(key)).await;
    }

    /// A connector whose admission callback panics on the first `DialDone`.
    fn connector_panicking_on_dial_done() -> Arc<TransportConnector> {
        let panicked = AtomicBool::new(false);
        let mut options = ConnectorOptions::new(64);
        options.admission_callback = Some(Arc::new(move |e: &AdmissionEvent| {
            if matches!(e, AdmissionEvent::DialDone { .. })
                && !panicked.swap(true, Ordering::SeqCst)
            {
                panic!("admission callback panic");
            }
        }));
        Arc::new(TransportConnector::new(Some(options)))
    }

    #[tokio::test(start_paused = true)]
    async fn panicking_callback_does_not_lose_the_dials_granted_when_a_dial_ends() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Gated]);
        let connector = connector_panicking_on_dial_done();
        let peer = peer(addr, &dialer, Some(admission(1)));

        let a = enqueue(&connector, &peer).await;
        let b = enqueue(&connector, &peer).await;
        dialer.gate.add_permits(1);
        let (_s, reused) = a.await.unwrap().unwrap();
        assert!(!reused);
        // The first dial's end granted b a dial before the callback panicked.
        let (_s, reused) = b.await.unwrap().unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn panicking_callback_does_not_lose_the_backoff_timer() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Fail(Duration::ZERO, ConnectTimedout)]);
        let connector = connector_panicking_on_dial_done();
        let peer = peer(addr, &dialer, Some(admission(1)));

        // The failed dial armed the backoff timer before the callback panicked, so the request
        // gets its second dial when the backoff ends rather than timing out.
        let start = Instant::now();
        let (_s, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 2);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn dial_dropped_at_runtime_shutdown_gives_back_its_slot() {
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        let peer = peer("127.0.0.1:1".parse().unwrap(), &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let waiter = rt.spawn({
            let (connector, peer) = (connector.clone(), peer.clone());
            async move { connector.get_stream(&peer).await }
        });
        rt.block_on(until("dial started", || dialer.started() == 1));
        // Drops the waiter and the dial, in either order.
        drop(rt);
        drop(waiter);
        assert!(!connector.admission.has_state(key));
        assert_eq!(
            count(&events, |e| matches!(
                e,
                AdmissionEvent::WaitCancelled { .. }
            )),
            1
        );
    }

    #[test]
    fn offloaded_dial_keeps_its_slot_after_its_runtime_shuts_down() {
        // Dials connect from the listen backlog, on either runtime.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dialer = ScriptedDialer::new([Step::Gated, Step::Gated]);
        let (connector, _events) = connector(Some((1, 1)));
        let peer = peer(addr, &dialer, Some(admission(1)));
        let key = peer.reuse_hash();
        let first = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let waiter = first.spawn({
            let (connector, peer) = (connector.clone(), peer.clone());
            async move { connector.get_stream(&peer).await }
        });
        first.block_on(until("dial started", || dialer.started() == 1));
        // The waiter goes, but its dial runs on in the offload runtime.
        drop(first);
        drop(waiter);
        assert!(connector.admission.has_state(key));

        let second = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        second.block_on(async {
            let waiter = enqueue(&connector, &peer).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            // The window of one is still taken by the first dial.
            assert_eq!(dialer.started(), 1);
            dialer.gate.add_permits(1);
            until("second dial", || dialer.started() == 2).await;
            dialer.gate.add_permits(1);
            waiter.await.unwrap().unwrap();
        });
        assert_eq!(dialer.max_in_flight.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dial_uses_the_peer_of_the_waiter_it_covers() {
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Gated]),
            ScriptedDialer::new([Step::Gated]),
        );
        let (connector, _events) = connector(None);
        let a = peer(addr, &a_dialer, Some(admission(2)));
        let b = peer(addr, &b_dialer, Some(admission(2)));
        assert_eq!(a.reuse_hash(), b.reuse_hash());

        let first = enqueue(&connector, &a).await;
        assert_eq!((a_dialer.started(), b_dialer.started()), (1, 0));
        // The second dial covers the second waiter, so it uses that request's peer.
        let second = enqueue(&connector, &b).await;
        assert_eq!((a_dialer.started(), b_dialer.started()), (1, 1));
        a_dialer.gate.add_permits(1);
        b_dialer.gate.add_permits(1);
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scope_timers_never_run_on_the_offload_runtime() {
        let addr = upstream().await;
        let refused = || Step::Fail(Duration::ZERO, ConnectRefused);
        let dialer = ScriptedDialer::new([refused(), refused()]);
        let threads = Arc::new(StdMutex::new(Vec::new()));
        let seen = threads.clone();
        let mut options = ConnectorOptions::new(64);
        options.offload_threadpool = Some((1, 1));
        options.admission_callback = Some(Arc::new(move |e: &AdmissionEvent| {
            if matches!(e, AdmissionEvent::TripForgotten { .. }) {
                let name = std::thread::current().name().map(str::to_owned);
                seen.lock().unwrap().push(name.unwrap_or_default());
            }
        }));
        let connector = Arc::new(TransportConnector::new(Some(options)));
        let mut adm = with_breaker(admission(1), 2);
        adm.breaker_down_time = Duration::from_millis(20);
        let peer = peer(addr, &dialer, Some(adm));
        // Both dials are refused on the offload runtime, and the second trips the breaker.
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectRefused);
        // With no probe, the scope's timer forgets the trip a down time after it ends.
        until("trip forgotten", || !threads.lock().unwrap().is_empty()).await;
        let name = threads.lock().unwrap()[0].clone();
        assert!(
            !name.starts_with("upstream connect offload"),
            "timer ran on {name}"
        );
    }

    #[tokio::test]
    async fn idle_watches_never_run_on_the_offload_runtime() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Connect(Duration::from_millis(50))]);
        let plain_dialer = ScriptedDialer::new([]);
        let threads = Arc::new(StdMutex::new(Vec::new()));
        let seen = threads.clone();
        // One idle connection at most, so that pooling a second evicts the first.
        let mut options = ConnectorOptions::new(1);
        options.offload_threadpool = Some((1, 1));
        options.keepalive_pool_callback = Some(Arc::new(move |_| {
            let name = std::thread::current().name().map(str::to_owned);
            seen.lock().unwrap().push(name.unwrap_or_default());
        }));
        let (connector, events) = connector_with(options);
        let plain = peer(addr, &plain_dialer, None);
        let mut peer = peer(addr, &dialer, Some(admission(1)));
        peer.options.total_connection_timeout = Some(Duration::from_millis(10));
        // The request gives up before its dial finishes on the offload runtime, so the dial's
        // task pools the connection.
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(e.etype(), &ConnectTimedout);
        until("dial done", || {
            let events = events.lock().unwrap();
            events
                .iter()
                .any(|e| matches!(e, AdmissionEvent::DialDone { .. }))
        })
        .await;
        let stream = connector.new_stream(&plain).await.unwrap();
        connector.release_stream(stream, plain.reuse_hash(), None);
        // The eviction ends the first connection's idle watch, which runs the callback.
        until("idle watch evicted", || !threads.lock().unwrap().is_empty()).await;
        let name = threads.lock().unwrap()[0].clone();
        assert!(
            !name.starts_with("upstream connect offload"),
            "idle watch ran on {name}"
        );
    }

    #[tokio::test]
    async fn dials_run_on_the_offload_runtime() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([]);
        let (connector, _events) = connector(Some((1, 1)));
        let peer = peer(addr, &dialer, Some(admission(4)));
        let (stream, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(!reused);
        let timing = stream.get_timing_digest();
        assert!(timing[0].as_ref().unwrap().offload_wait_duration.is_some());
    }

    #[test]
    fn fast_dials_halve_the_backoff() {
        let adm = admission(1);
        let now = Instant::now();
        let mut backoff = Backoff::default();
        backoff.extend(&adm, now);
        assert_eq!(backoff.pause, Duration::from_millis(100));
        backoff.extend(&adm, now);
        assert_eq!(backoff.pause, Duration::from_millis(200));
        backoff.recover(&adm);
        assert_eq!(backoff.pause, Duration::from_millis(100));
        backoff.extend(&adm, now);
        assert_eq!(backoff.pause, Duration::from_millis(200));
        backoff.extend(&adm, now);
        backoff.extend(&adm, now);
        assert_eq!(
            backoff.pause,
            Duration::from_millis(400),
            "capped at backoff_max"
        );
        backoff.recover(&adm);
        backoff.recover(&adm);
        assert_eq!(backoff.pause, Duration::from_millis(100));
        // Below backoff_initial it is gone, and the next pause starts over.
        backoff.recover(&adm);
        assert_eq!(backoff.pause, Duration::ZERO);
        backoff.extend(&adm, now);
        assert_eq!(backoff.pause, Duration::from_millis(100));
    }

    #[test]
    fn jitter_adds_at_most_backoff_jitter() {
        let mut adm = admission(1);
        adm.backoff_jitter = Duration::from_millis(30);
        let now = Instant::now();
        let (low, high) = (Duration::from_millis(100), Duration::from_millis(130));
        let mut backoff = Backoff::default();
        for _ in 0..100 {
            let pause = backoff.extend(&adm, now);
            backoff.pause = Duration::ZERO;
            assert!((low..=high).contains(&pause), "{pause:?}");
        }
        // At backoff_max, jitter still adds on top.
        for _ in 0..3 {
            backoff.extend(&adm, now);
        }
        let pause = backoff.extend(&adm, now);
        assert_eq!(backoff.pause, Duration::from_millis(400));
        assert!(pause >= Duration::from_millis(400) && pause <= Duration::from_millis(430));
        adm.backoff_jitter = Duration::ZERO;
        let mut backoff = Backoff::default();
        assert_eq!(backoff.extend(&adm, now), low);
    }

    #[test]
    fn huge_backoff_settings_do_not_overflow() {
        let mut adm = admission(1);
        adm.backoff_initial = Duration::MAX;
        adm.backoff_max = Duration::MAX;
        adm.backoff_jitter = Duration::MAX;
        let now = Instant::now();
        let mut backoff = Backoff::default();
        for _ in 0..3 {
            assert!(backoff.extend(&adm, now) <= MAX_PAUSE);
        }
        assert!(backoff.end(now).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn fast_dial_does_not_end_a_pause_in_progress() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([
            Step::Fail(Duration::from_millis(500), ConnectTimedout),
            Step::Connect(Duration::from_millis(100)),
        ]);
        let (connector, events) = connector(None);
        let mut adm = admission(2);
        adm.backoff_initial = Duration::from_millis(400);
        adm.backoff_max = Duration::from_secs(1);
        let peer = peer(addr, &dialer, Some(adm));
        let key = peer.reuse_hash();

        // A's dial times out at 500ms and starts a pause of at least 400ms. B's dial, started at
        // 450ms, finishes fast at 550ms and serves A.
        let a = acquire(&connector, &peer);
        tokio::time::sleep(Duration::from_millis(450)).await;
        let b = acquire(&connector, &peer);
        let (_a, _) = a.await.unwrap().unwrap();
        assert_eq!(dialer.started(), 2);
        assert_eq!(outcomes(&events), [DialOutcome::TimedOut, DialOutcome::Ok]);
        assert_eq!(
            connector.admission.scope(key, |s| s.backoff.pause),
            Some(Duration::ZERO)
        );

        // The pause still holds back B's dial.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(dialer.started(), 2);
        assert_eq!(connector.admission.queued(key), 1);
        let (_b, reused) = b.await.unwrap().unwrap();
        assert!(!reused);
        assert_eq!(dialer.started(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn reuse_groups_in_one_scope_share_the_window() {
        let (a_dialer, b_dialer, c_dialer) = (
            ScriptedDialer::new(std::iter::repeat_n(Step::Gated, 8)),
            ScriptedDialer::new(std::iter::repeat_n(Step::Gated, 8)),
            ScriptedDialer::new(std::iter::repeat_n(Step::Gated, 8)),
        );
        let (connector, _events) = connector(None);
        let mut scoped = admission(2);
        scoped.scope = Some(7);
        let a = peer(upstream().await, &a_dialer, Some(scoped.clone()));
        let b = peer(upstream().await, &b_dialer, Some(scoped));
        assert_ne!(a.reuse_hash(), b.reuse_hash());

        let a1 = enqueue(&connector, &a).await;
        let a2 = enqueue(&connector, &a).await;
        let a3 = enqueue(&connector, &a).await;
        let b1 = enqueue(&connector, &b).await;
        assert_eq!((a_dialer.started(), b_dialer.started()), (2, 0));
        // Control: a peer outside the scope dials at once.
        let c = peer(upstream().await, &c_dialer, Some(admission(2)));
        let c1 = enqueue(&connector, &c).await;
        assert_eq!(c_dialer.started(), 1);

        // a3 queued before b1, so the dial that a1's connection frees goes to group a.
        a_dialer.gate.add_permits(1);
        a1.await.unwrap().unwrap();
        until("a's second dial", || a_dialer.started() == 3).await;
        assert_eq!(b_dialer.started(), 0);
        // Now a's waiters are covered, and b1 is the oldest uncovered waiter in the scope.
        a_dialer.gate.add_permits(1);
        a2.await.unwrap().unwrap();
        until("b's dial", || b_dialer.started() == 1).await;

        a_dialer.gate.add_permits(1);
        b_dialer.gate.add_permits(1);
        c_dialer.gate.add_permits(1);
        for task in [a3, b1, c1] {
            task.await.unwrap().unwrap();
        }
        assert_eq!((a_dialer.started(), b_dialer.started()), (3, 1));
        until("state removed", || {
            !connector.admission.has_state(7) && !connector.admission.has_state(a.reuse_hash())
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_scope_set_to_a_reuse_hash_is_its_own_scope() {
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Gated]),
            ScriptedDialer::new([Step::Gated]),
        );
        let (connector, _events) = connector(None);
        let b = peer(upstream().await, &b_dialer, Some(admission(1)));
        let mut scoped = admission(1);
        scoped.scope = Some(b.reuse_hash());
        let a = peer(addr, &a_dialer, Some(scoped));

        let a1 = enqueue(&connector, &a).await;
        let b1 = enqueue(&connector, &b).await;
        assert_eq!((a_dialer.started(), b_dialer.started()), (1, 1));
        a_dialer.gate.add_permits(1);
        b_dialer.gate.add_permits(1);
        a1.await.unwrap().unwrap();
        b1.await.unwrap().unwrap();
    }

    /// Two custom scopes whose state is in different shards, the lower shard first.
    fn scopes_in_two_shards() -> (u64, u64) {
        let a = 7;
        let shard = |scope| ScopeKey::Custom(scope).shard();
        let b = (a + 1..).find(|&b| shard(b) != shard(a)).unwrap();
        if shard(a) < shard(b) {
            (a, b)
        } else {
            (b, a)
        }
    }

    /// Peers with one `reuse_hash` whose scopes are in different shards, the lower shard first.
    fn peers_in_two_shards(
        addr: std::net::SocketAddr,
        a_dialer: &Arc<ScriptedDialer>,
        b_dialer: &Arc<ScriptedDialer>,
    ) -> (BasicPeer, BasicPeer) {
        let (a_scope, b_scope) = scopes_in_two_shards();
        let (mut a_adm, mut b_adm) = (admission(1), admission(1));
        a_adm.scope = Some(a_scope);
        b_adm.scope = Some(b_scope);
        let a = peer(addr, a_dialer, Some(a_adm));
        let b = peer(addr, b_dialer, Some(b_adm));
        assert_eq!(a.reuse_hash(), b.reuse_hash());
        (a, b)
    }

    #[tokio::test(start_paused = true)]
    async fn released_connections_reach_waiters_in_every_shard() {
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Hang]),
            ScriptedDialer::new([Step::Hang]),
        );
        let (connector, _events) = connector(None);
        let (a, b) = peers_in_two_shards(addr, &a_dialer, &b_dialer);
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let key = a.reuse_hash();
        // A waiter for another `reuse_hash` with the same counter slot, in a's shard, so that
        // the second release finds a's shard counted but no waiter there for `key`.
        let slot = fibonacci_index(key, COUNTER_BITS);
        let other_dialer = ScriptedDialer::new([Step::Hang]);
        let other_adm = a.options.connect_admission.clone();
        let other = (1024..=u16::MAX)
            .map(|port| {
                peer(
                    ([127, 0, 0, 2], port).into(),
                    &other_dialer,
                    other_adm.clone(),
                )
            })
            .find(|p| fibonacci_index(p.reuse_hash(), COUNTER_BITS) == slot)
            .unwrap();
        let _o1 = enqueue(&connector, &other).await;

        let a1 = enqueue(&connector, &a).await;
        let b1 = enqueue(&connector, &b).await;
        assert_eq!(connector.admission.queued(key), 2);
        for _ in 0..2 {
            let held = connector.new_stream(&plain).await.unwrap();
            connector.release_stream(held, key, None);
        }
        for task in [a1, b1] {
            let (_s, reused) = task.await.unwrap().unwrap();
            assert!(reused);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn released_connections_favor_neither_shard() {
        // Each release goes to either group with even odds, so one of them gets all of them
        // with odds of 2^-31.
        const RELEASES: usize = 32;
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Hang]),
            ScriptedDialer::new([Step::Hang]),
        );
        let (connector, _events) = connector(None);
        let (a, b) = peers_in_two_shards(addr, &a_dialer, &b_dialer);
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let key = a.reuse_hash();
        let mut a_tasks = Vec::new();
        let mut b_tasks = Vec::new();
        for _ in 0..RELEASES {
            a_tasks.push(enqueue(&connector, &a).await);
            b_tasks.push(enqueue(&connector, &b).await);
        }
        for _ in 0..RELEASES {
            let held = connector.new_stream(&plain).await.unwrap();
            connector.release_stream(held, key, None);
        }
        let served = |tasks: &[Acquired]| tasks.iter().filter(|t| t.is_finished()).count();
        until("released connections served", || {
            served(&a_tasks) + served(&b_tasks) == RELEASES
        })
        .await;
        assert_ne!(served(&a_tasks), 0);
        assert_ne!(served(&b_tasks), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dialed_connection_nobody_waits_for_reaches_a_waiter_in_another_shard() {
        let addr = upstream().await;
        let (a_dialer, b_dialer) = (
            ScriptedDialer::new([Step::Gated]),
            ScriptedDialer::new([Step::Hang]),
        );
        let (connector, events) = connector(None);
        let (a, b) = peers_in_two_shards(addr, &a_dialer, &b_dialer);

        // a's request leaves while its dial runs on, so the dial's connection goes to the idle
        // pool in a's shard, and from there to b's waiter.
        let a1 = enqueue(&connector, &a).await;
        let b1 = enqueue(&connector, &b).await;
        a1.abort();
        until("a left", || connector.admission.queued(a.reuse_hash()) == 1).await;
        a_dialer.gate.add_permits(1);
        let (_s, reused) = b1.await.unwrap().unwrap();
        assert!(reused);
        assert_eq!(outcomes(&events), [DialOutcome::Ok]);
    }

    #[tokio::test(start_paused = true)]
    async fn down_cap_counts_scopes_in_every_shard() {
        let (x_addr, y_addr) = (upstream().await, upstream().await);
        let refused = || Step::Fail(Duration::from_millis(10), ConnectRefused);
        let x_dialer = ScriptedDialer::new([refused(), refused()]);
        let y_dialer = ScriptedDialer::new([refused(), refused(), refused()]);
        let shared = SharedAdmission::new();
        shared.set_max_down(1);
        let mut options = ConnectorOptions::new(64);
        options.shared_admission = Some(shared);
        let (connector, events) = connector_with(options);
        let (x_scope, y_scope) = scopes_in_two_shards();
        let (mut x_adm, mut y_adm) = (with_breaker(admission(1), 2), with_breaker(admission(1), 2));
        x_adm.scope = Some(x_scope);
        y_adm.scope = Some(y_scope);
        let x = peer(x_addr, &x_dialer, Some(x_adm));
        let y = peer(y_addr, &y_dialer, Some(y_adm));
        trip(&connector, &x, &events).await;

        // y's scope is in another shard, but x's already used up the cap.
        let (_s, reused) = connector.get_stream(&y).await.unwrap();
        assert!(!reused);
        assert_eq!(count(&events, tripped), 1);
        assert_eq!(count(&events, |e| *e == AdmissionEvent::TripCapped), 2);
        assert_eq!(connector.admission.down(), 1);
    }

    #[test]
    fn a_locked_shard_does_not_hold_up_scopes_in_other_shards() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let addr = rt.block_on(upstream());
        let (connector, _events) = connector(None);
        let (locked_scope, scope) = scopes_in_two_shards();
        let mut adm = admission(1);
        adm.scope = Some(scope);
        let peer = peer(addr, &ScriptedDialer::new([]), Some(adm));

        let locked = connector
            .admission
            .core
            .shard(ScopeKey::Custom(locked_scope));
        let (tx, rx) = std::sync::mpsc::channel();
        let task_connector = connector.clone();
        rt.spawn(async move {
            let served = task_connector.get_stream(&peer).await;
            let _ = tx.send(served.map(|(_s, reused)| reused));
        });
        let reused = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("served while another shard is locked")
            .unwrap();
        assert!(!reused);
        drop(locked);
    }

    #[tokio::test(start_paused = true)]
    async fn waiters_beyond_the_bound_fail_at_once() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Gated]);
        let (connector, events) = connector(None);
        let mut adm = admission(1);
        adm.max_waiters = 2;
        let plain = peer(addr, &ScriptedDialer::new([]), None);
        let peer = peer(addr, &dialer, Some(adm));

        let first = enqueue(&connector, &peer).await;
        let second = enqueue(&connector, &peer).await;
        let start = Instant::now();
        let e = connector.get_stream(&peer).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(e.etype(), &CONNECT_ADMISSION_OVERFLOW);
        assert_eq!(connector.admission.queued(peer.reuse_hash()), 2);
        assert_eq!(count(&events, |e| matches!(e, AdmissionEvent::Overflow)), 1);
        assert_eq!(count(&events, |e| matches!(e, AdmissionEvent::Queued)), 2);

        // Once a waiter is served there is room again.
        let held = connector.new_stream(&plain).await.unwrap();
        connector.release_stream(held, peer.reuse_hash(), None);
        first.await.unwrap().unwrap();
        let third = enqueue(&connector, &peer).await;
        dialer.gate.add_permits(2);
        second.await.unwrap().unwrap();
        third.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn connectors_sharing_admission_share_the_window() {
        let addr = upstream().await;
        let dialer = ScriptedDialer::new([Step::Gated, Step::Gated]);
        let shared = SharedAdmission::new();
        let mut options = ConnectorOptions::new(16);
        options.shared_admission = Some(shared.clone());
        let (one, _) = connector_with(options.clone());
        let (two, _) = connector_with(options);
        let peer = peer(addr, &dialer, Some(admission(1)));

        let first = enqueue(&one, &peer).await;
        let second = enqueue(&two, &peer).await;
        assert_eq!(dialer.started(), 1);
        dialer.gate.add_permits(1);
        let (_s, reused) = first.await.unwrap().unwrap();
        assert!(!reused);
        // The freed dial goes to the other connector's waiter, with that connector's pool.
        until("second connector's dial", || dialer.started() == 2).await;
        dialer.gate.add_permits(1);
        second.await.unwrap().unwrap();
        assert!(!one.admission.has_state(peer.reuse_hash()));
    }

    /// Requests release and queue for one connection as fast as they can, with every dial after
    /// the first blocked, so only wake-ups between releases and queueing keep them going.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn release_and_queueing_race_never_strands_a_connection() {
        let addr = upstream().await;
        let plain_dialer = ScriptedDialer::new([]);
        let dialer = ScriptedDialer::new(
            std::iter::once(Step::Connect(Duration::ZERO))
                .chain(std::iter::repeat_n(Step::Gated, 1000)),
        );
        let (connector, events) = connector(None);
        let peer = peer(addr, &dialer, Some(admission(1)));
        let plain = self::peer(addr, &plain_dialer, None);
        let key = peer.reuse_hash();
        let (s, _) = connector.get_stream(&peer).await.unwrap();
        connector.release_stream(s, key, None);
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let (c, p) = (connector.clone(), peer.clone());
            tasks.push(tokio::spawn(async move {
                for _ in 0..100 {
                    let (s, _) = c.get_stream(&p).await?;
                    tokio::task::yield_now().await;
                    c.release_stream(s, key, None);
                }
                Ok::<_, Box<Error>>(())
            }));
        }
        // Requests without admission that only take idle connections.
        for _ in 0..4 {
            let (c, p) = (connector.clone(), plain.clone());
            tasks.push(tokio::spawn(async move {
                for _ in 0..200 {
                    if let Some(s) = c.reused_stream(&p).await {
                        tokio::task::yield_now().await;
                        c.release_stream(s, key, None);
                    } else {
                        tokio::task::yield_now().await;
                    }
                }
                Ok(())
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        // Every request that queued was served; the others found the connection idle.
        let queued = count(&events, |e| matches!(e, AdmissionEvent::Queued));
        let served = count(&events, |e| matches!(e, AdmissionEvent::Served { .. }));
        assert_eq!(queued, served);
        assert_eq!(events.lock().unwrap().len(), queued + served + 1);
        dialer.gate.add_permits(1000);
    }

    #[cfg(feature = "any_tls")]
    mod tls {
        use super::*;
        use crate::upstreams::peer::HttpPeer;

        async fn dial_elapsed<P: Peer + Send + Sync + 'static>(peer: P) -> Duration {
            let (connector, events) = connector(None);
            let e = connector.get_stream(&peer).await.unwrap_err();
            assert_eq!(e.etype(), &ConnectTimedout);
            let events = events.lock().unwrap();
            events
                .iter()
                .find_map(|e| match e {
                    AdmissionEvent::DialDone {
                        elapsed,
                        outcome: DialOutcome::TimedOut,
                    } => Some(*elapsed),
                    _ => None,
                })
                .expect("the handshake times out")
        }

        fn tls_admission() -> ConnectAdmission {
            let mut adm = admission(1);
            adm.handshake_timeout = Duration::from_millis(200);
            adm
        }

        #[tokio::test]
        async fn rejected_server_certificates_trip_the_breaker_of_their_reuse_hash() {
            // A server whose self-signed certificate the client does not trust.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let dir = env!("CARGO_MANIFEST_DIR");
            let (cert, key) = (
                format!("{dir}/tests/keys/server.crt"),
                format!("{dir}/tests/keys/key.pem"),
            );
            let acceptor = crate::listeners::tls::TlsSettings::intermediate(&cert, &key)
                .unwrap()
                .build();
            let acceptor = Arc::new(acceptor);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let _ = acceptor.tls_handshake(L4Stream::from(stream)).await;
                    });
                }
            });

            let (connector, events) = connector(None);
            let mut peer = HttpPeer::new(addr, true, "openrusty.org".into()).unwrap();
            peer.options.total_connection_timeout = Some(Duration::from_secs(2));
            peer.options.connect_admission = Some(with_breaker(admission(1), 2));
            // Otherwise s2n reports the rejection only after the handshake timeout.
            #[cfg(feature = "s2n")]
            {
                peer.options.max_blinding_delay = Some(0);
            }
            let e = connector.get_stream(&peer).await.unwrap_err();
            assert_eq!(e.etype(), &InvalidCert, "{e}");
            assert_eq!(
                outcomes(&events),
                [DialOutcome::CertRejected, DialOutcome::CertRejected]
            );
            assert_eq!(
                count(&events, |e| *e
                    == AdmissionEvent::Tripped {
                        cause: TripCause::CertRejected
                    }),
                1
            );
        }

        #[tokio::test]
        async fn handshake_timeout_replaces_connection_timeout() {
            // The upstream never answers the ClientHello.
            let addr = upstream().await;
            let mut peer = HttpPeer::new(addr, true, "admission.test".into()).unwrap();
            peer.options.connection_timeout = Some(Duration::from_millis(20));
            peer.options.total_connection_timeout = Some(Duration::from_millis(500));
            peer.options.connect_admission = Some(tls_admission());
            let elapsed = dial_elapsed(peer).await;
            assert!(elapsed >= Duration::from_millis(190), "{elapsed:?}");
        }

        #[tokio::test]
        async fn handshake_timeout_bounds_peers_without_mutable_options() {
            let addr = upstream().await;
            let mut peer = BasicPeer::new(&addr.to_string());
            peer.sni = "admission.test".into();
            peer.options.total_connection_timeout = Some(Duration::from_millis(500));
            peer.options.connect_admission = Some(tls_admission());
            let elapsed = dial_elapsed(peer).await;
            assert!(
                (Duration::from_millis(190)..Duration::from_millis(400)).contains(&elapsed),
                "{elapsed:?}"
            );
        }
    }
}
