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

use super::*;
use pingora_cache::{
    key::HashBinary,
    CacheKey, CacheMeta, ForcedFreshness, HitHandler, PurgeAction,
    RespCacheable::{self, *},
};
use proxy_cache::range_filter::{self};
use std::any::Any;
use std::time::Duration;

/// Context for proxy warning logs that can be suppressed by
/// [`ProxyHttp::suppress_proxy_warn_log`].
///
/// These contexts are distinct from final proxy errors, which are handled by
/// [`ProxyHttp::suppress_error_log`].
///
/// Experimental: this API may change or be removed until indicated otherwise.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProxyWarnLogContext {
    /// A proxy upstream attempt failed with a retryable error.
    UpstreamRetry,
    /// A downstream error was ignored so cache fill could continue.
    DownstreamCache,
}

/// The interface to control the HTTP proxy
///
/// The methods in [ProxyHttp] are filters/callbacks which will be performed on all requests at their
/// particular stage (if applicable).
///
/// If any of the filters returns [Result::Err], the request will fail, and the error will be logged.
#[cfg_attr(not(doc_async_trait), async_trait)]
pub trait ProxyHttp<DS = ()>
where
    DS: DownstreamSession,
{
    /// The per request object to share state across the different filters
    type CTX;

    /// Define how the `ctx` should be created.
    fn new_ctx(&self) -> Self::CTX;

    /// Define where the proxy should send the request to.
    ///
    /// The returned [HttpPeer] contains the information regarding where and how this request should
    /// be forwarded to.
    async fn upstream_peer(
        &self,
        session: &mut Session<DS>,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>>;

    /// Set up downstream modules.
    ///
    /// In this phase, users can add or configure [HttpModules] before the server starts up.
    ///
    /// In the default implementation of this method, [ResponseCompressionBuilder] is added
    /// and disabled.
    fn init_downstream_modules(&self, modules: &mut HttpModules) {
        // Add disabled downstream compression module by default
        modules.add_module(ResponseCompressionBuilder::enable(0));
    }

    /// Set up upstream modules.
    ///
    /// In this phase, users can add [HttpModules] that will process upstream responses
    /// **before** `upstream_compression`. This is the correct place to register modules
    /// that need to observe the raw (pre-compression) upstream response body, such as
    /// a dictionary store for shared dictionary compression.
    ///
    /// Upstream modules are ordered by [`HttpModuleBuilder::order()`]: higher values run
    /// first. They are invoked on each upstream response task (header, body, trailers)
    /// before `upstream_compression` processes the task.
    ///
    /// By default this method does nothing.
    ///
    /// This method requires the `upstream_modules` feature to be enabled.
    #[cfg(feature = "upstream_modules")]
    fn init_upstream_modules(&self, _modules: &mut HttpModules) {}

    /// Handle the incoming request.
    ///
    /// In this phase, users can parse, validate, rate limit, perform access control and/or
    /// return a response for this request.
    ///
    /// If the user already sent a response to this request, an `Ok(true)` should be returned so that
    /// the proxy would exit. The proxy continues to the next phases when `Ok(false)` is returned.
    ///
    /// By default this filter does nothing and returns `Ok(false)`.
    async fn request_filter(&self, _session: &mut Session<DS>, _ctx: &mut Self::CTX) -> Result<bool>
    where
        Self::CTX: Send + Sync,
    {
        Ok(false)
    }

    /// Handle the incoming request before any downstream module is executed.
    ///
    /// This function is similar to [Self::request_filter()] but executes before any other logic,
    /// including downstream module logic. The main purpose of this function is to provide finer
    /// grained control of the behavior of the modules.
    ///
    /// Note that because this function is executed before any module that might provide access
    /// control or rate limiting, logic should stay in request_filter() if it can in order to be
    /// protected by said modules.
    async fn early_request_filter(
        &self,
        _session: &mut Session<DS>,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Returns whether this session is allowed to spawn subrequests.
    ///
    /// This function is checked after [Self::early_request_filter] to allow that filter to configure
    /// this if required. This will also run for subrequests themselves, which may allowed to spawn
    /// their own subrequests.
    ///
    /// Note that this doesn't prevent subrequests from being spawned based on the session by proxy
    /// core functionality, e.g. background cache revalidation requires spawning subrequests.
    fn allow_spawning_subrequest(&self, _session: &Session<DS>, _ctx: &Self::CTX) -> bool
    where
        Self::CTX: Send + Sync,
    {
        false
    }

    /// Opt this request in to Pingora's handling of a client that leaves while this request's
    /// response is still being produced.
    ///
    /// The proxy calls this once per request, subrequests included, right after
    /// [`Self::early_request_filter`] succeeds and before downstream modules and
    /// [`Self::request_filter`] run, and keeps the answer for the rest of the request; see
    /// [`Session::handles_downstream_abandonment`]. The decision can use what
    /// `early_request_filter` put in the context. A subrequest does not inherit its parent's
    /// answer.
    ///
    /// Returning `true` changes nothing on a proxied response while the client stays connected,
    /// except that a cache failure caused by a fill cancellation is recorded as one (see below).
    /// A client that fails after its response was completely written (see
    /// [`ServerSession::is_response_complete`](pingora_core::protocols::http::ServerSession::is_response_complete)),
    /// an HTTP/1 client that sends its next request before this response is complete, or a
    /// client whose request body read times out or is malformed, is handled exactly as without
    /// this opt-in. A watched cache hit or subrequest pipe, below, is the exception.
    ///
    /// A cache hit also watches its client while it waits for its cached body, until its
    /// response is complete: an HTTP/2 client from the start, since waiting on its stream reads
    /// nothing, and any other client only if its request body is complete when the hit starts,
    /// since the hit never reads that body. A client that closes or resets its connection, or
    /// resets its HTTP/2 stream, ends the hit even while its cache read stalls, so dropping the
    /// request releases that reader; with `abort_on_close` disabled, a half-closed HTTP/1 client
    /// keeps its response. A hit that ends this way is offered to [`Self::suppress_error_log`];
    /// any other failed hit is logged as without this opt-in. An HTTP/1 next request sent early
    /// follows the regular pipelining policy: with pipelining disabled it ends the hit with
    /// `ConnectError`, which is not offered, and with it enabled it is kept for the next request,
    /// as on a proxied response. Once the hit has kept that request's first byte, it no longer
    /// reads its client, so a client that then closes or resets its connection goes unnoticed
    /// until the hit ends or a response write fails, as in the proxy loops. A stale-if-error hit
    /// keeps that path's logging: its caller offers every final error to
    /// [`Self::suppress_error_log`], as without this opt-in.
    ///
    /// A subrequest pipe ([`pipe_subrequest`](crate::subrequest::pipe::pipe_subrequest)) also
    /// watches its client while it waits for the subrequest's response, and fails as soon as the
    /// client leaves: an HTTP/2 client from the start, any other client once its request body is
    /// complete, so unlike a hit, a pipe can start watching partway through. `abort_on_close`
    /// and the pipelining policy apply as for a hit, including that a client that closes after
    /// the pipe kept its next request's first byte goes unnoticed. Without this opt-in, the pipe
    /// reads the client only to forward a body the subrequest asked for, so an early next
    /// request can be left unread. That function documents the details. Returning `true` for a
    /// subrequest makes it treat the request that created it as gone only once that request
    /// stops receiving the subrequest's response, not as soon as it stops sending request input.
    ///
    /// A request to an HTTP/1-only peer under connection admission
    /// ([`PeerOptions::connect_admission`](pingora_core::upstreams::peer::PeerOptions::connect_admission))
    /// stops waiting for its connection once its client leaves, with or without this opt-in,
    /// unless caching is enabled for it. With caching enabled, a cache fill can still come of
    /// the attempt, so the request keeps waiting, and with this opt-in it goes on without its
    /// client as described below, as it does without admission.
    ///
    /// The rest applies only once a client leaves before its response is completely delivered,
    /// while a cache fill can still produce an entry (a miss with an active cache writer, or
    /// streaming storage before the response's cache decision is made). The proxy then records
    /// the abandonment and reports it once through
    /// [`Self::downstream_abandoned_during_cache_fill`]. After that:
    /// - the proxy stops writing to and waiting on that downstream and finishes the upstream
    ///   response for the cache. The default [`Self::fail_to_proxy`] writes no error response to
    ///   it and reports 0. Stale-if-error is the exception: if the upstream fails before any
    ///   response was written and the stale entry can be served on error, that stale response is
    ///   still written to the downstream, as without this opt-in;
    /// - a response that will not be admitted to the cache fails the request, as does a failed
    ///   write of its header or body to the cache, since the cache is its only output. A failed
    ///   finish of the cache entry stays best-effort, as without this opt-in: the entry is not
    ///   admitted, and that failure does not itself fail the request;
    /// - a retry happens only if the request body was read to its end, caching is still
    ///   enabled, and no cache writer is still active;
    /// - the proxy watches the fill's active miss writer for a
    ///   [`CacheFillCancellation`](pingora_cache::CacheFillCancellation) and ends the fill with
    ///   [`ERR_CACHE_FILL_CANCELLED`](pingora_cache::fill_cancellation::ERR_CACHE_FILL_CANCELLED)
    ///   once it is cancelled; see [`Self::downstream_abandoned_during_cache_fill`];
    /// - the default [`Self::suppress_error_log`] does not log that error.
    ///
    /// Whether or not the client left, a cache failure of an opted-in request that
    /// `ERR_CACHE_FILL_CANCELLED` caused, wrapped or not, disables the cache with
    /// [`REASON_CACHE_FILL_CANCELLED`](pingora_cache::fill_cancellation::REASON_CACHE_FILL_CANCELLED)
    /// rather than [`NoCacheReason::StorageError`](pingora_cache::NoCacheReason::StorageError).
    ///
    /// Any other downstream failure is handled as it would be without this opt-in. When it
    /// returns `false`, the default, the proxy behaves as it did before this handling existed,
    /// except that a [`pipe_subrequest`](crate::subrequest::pipe::pipe_subrequest) that fails on
    /// a client read turns keep-alive off with or without this opt-in.
    fn should_handle_downstream_abandonment(
        &self,
        _session: &Session<DS>,
        _ctx: &Self::CTX,
    ) -> bool {
        false
    }

    /// Handle the incoming request body.
    ///
    /// This function will be called every time a piece of request body is received. The `body` is
    /// **not the entire request body**.
    ///
    /// The async nature of this function allows to throttle the upload speed and/or executing
    /// heavy computation logic such as WAF rules on offloaded threads without blocking the threads
    /// who process the requests themselves.
    async fn request_body_filter(
        &self,
        _session: &mut Session<DS>,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// This filter decides if the request is cacheable and what cache backend to use
    ///
    /// The caller can interact with `Session.cache` to enable caching.
    ///
    /// By default this filter does nothing which effectively disables caching.
    // Ideally only session.cache should be modified, TODO: reflect that in this interface
    fn request_cache_filter(&self, _session: &mut Session<DS>, _ctx: &mut Self::CTX) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// This callback generates the cache key.
    ///
    /// This callback is called only when cache is enabled for this request.
    ///
    /// There is no sensible default cache key for all proxy applications. The
    /// correct key depends on which request properties affect upstream responses
    /// (e.g. `Vary` headers, custom request filters that modify the origin host).
    /// Getting this wrong leads to cache poisoning.
    ///
    /// See `pingora-proxy/tests/utils/server_utils.rs` for a minimal (not
    /// production-ready) reference implementation.
    ///
    /// # Panics
    ///
    /// The default implementation panics. You **must** override this method when
    /// caching is enabled.
    fn cache_key_callback(&self, _session: &Session<DS>, _ctx: &mut Self::CTX) -> Result<CacheKey> {
        unimplemented!("cache_key_callback must be implemented when caching is enabled")
    }

    /// This callback is invoked when a cacheable response is ready to be admitted to cache.
    fn cache_miss(&self, session: &mut Session<DS>, _ctx: &mut Self::CTX) {
        session.cache.cache_miss();
    }

    /// This filter is called after a successful cache lookup and before the
    /// cache asset is ready to be used.
    ///
    /// This filter allows the user to log or force invalidate the asset, or
    /// to adjust the body reader associated with the cache hit.
    /// This also runs on stale hit assets (for which `is_fresh` is false).
    ///
    /// The value returned indicates if the force invalidation should be used,
    /// and which kind. Returning `None` indicates no forced invalidation
    async fn cache_hit_filter(
        &self,
        _session: &mut Session<DS>,
        _meta: &CacheMeta,
        _hit_handler: &mut HitHandler,
        _is_fresh: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<Option<ForcedFreshness>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(None)
    }

    /// Decide if a request should continue to upstream after not being served from cache.
    ///
    /// returns: Ok(true) if the request should continue, Ok(false) if a response was written by the
    /// callback and the session should be finished, or an error
    ///
    /// This filter can be used for deferring checks like rate limiting or access control to when they
    /// actually needed after cache miss.
    ///
    /// By default the session will attempt to be reused after returning Ok(false). It is the
    /// caller's responsibility to disable keepalive or drain the request body if needed.
    async fn proxy_upstream_filter(
        &self,
        _session: &mut Session<DS>,
        _ctx: &mut Self::CTX,
    ) -> Result<bool>
    where
        Self::CTX: Send + Sync,
    {
        Ok(true)
    }

    /// Determine whether to buffer the entire request body before connecting to upstream.
    ///
    /// This is called after [`Self::early_request_filter()`],
    /// [`Self::allow_spawning_subrequest()`], and [`Self::should_handle_downstream_abandonment()`],
    /// but before [`Self::request_filter()`] and [`Self::upstream_peer()`]. Nothing has been
    /// buffered yet when it runs: the assembled body is available through
    /// [`Session::get_buffered_body()`] from the downstream modules' header filters and
    /// [`Self::request_filter()`] onward.
    ///
    /// When this returns `Some`, Pingora reads the downstream body itself, so neither this nor
    /// [`Self::early_request_body_filter()`] may read it, including through a spawned subrequest.
    ///
    /// # Returns
    /// - `None`: Don't buffer, stream body to upstream (default)
    /// - `Some(max_size)`: Buffer body with size limit, return 413 error if exceeded
    ///
    /// # Use Cases
    /// - Auth signature verification (need full body before auth decision)
    /// - Content-based routing decisions
    /// - Body transformation before upstream selection
    ///
    /// # Size Limit Enforcement
    /// When returning `Some(max_size)`:
    /// - Content-Length header is checked first (fail fast before reading)
    /// - Input bytes are checked before filtering
    /// - Retained bytes are checked after filtering
    /// - If exceeded, returns HTTP 413 (Payload Too Large)
    ///
    /// # Memory
    /// The limit applies to each request, not to a total. Each HTTP/2 stream buffers separately, so
    /// one connection can retain up to its concurrent stream count times `max_size`: 100 streams
    /// with `Some(10 << 20)` is about 1 GiB. The body is held until the request finishes,
    /// including while a long response streams.
    ///
    /// # Retries
    /// The complete retained body is separate from Pingora's ordinary 64 KiB retry buffer and can
    /// be replayed on every retry allowed by [`Self::error_while_proxy()`].
    /// `retry_buffer_truncated()` does not reflect this buffer's size. Choose a limit that accounts
    /// for retaining and potentially replaying the full body on each attempt.
    ///
    /// The default retry policy still restricts retries to idempotent methods. Applications must
    /// override [`Self::error_while_proxy()`] to opt non-idempotent requests into replay.
    ///
    /// Use [`Self::early_request_body_buffer_timeout()`] to apply a total deadline to this phase.
    ///
    /// Requires the `early_body_buffer` feature.
    #[cfg(feature = "early_body_buffer")]
    fn early_request_body_buffer_limit(
        &self,
        _session: &Session<DS>,
        _ctx: &Self::CTX,
    ) -> Option<usize> {
        None // Default: stream body to upstream
    }

    /// Set a deadline for buffering the entire request body.
    ///
    /// The deadline includes local `100 Continue` handling, downstream reads, and
    /// [`Self::early_request_body_filter()`] calls. When it expires, buffering fails with HTTP 408.
    ///
    /// Returning `None` leaves total buffering time unbounded. No upstream exists yet, so no
    /// upstream timeout backstops this phase: H2 body reads have no per-read timeout, and the H1
    /// downstream read timeout resets on every read. Applications enabling buffering should
    /// return a finite deadline.
    ///
    /// This is only consulted when [`Self::early_request_body_buffer_limit()`] returns `Some`.
    ///
    /// Requires the `early_body_buffer` feature.
    #[cfg(feature = "early_body_buffer")]
    fn early_request_body_buffer_timeout(
        &self,
        _session: &Session<DS>,
        _ctx: &Self::CTX,
    ) -> Option<Duration> {
        None
    }

    /// Handle each chunk of request body during early buffering.
    ///
    /// This is called while the body is buffered early (enabled by
    /// [`Self::early_request_body_buffer_limit()`]) for each body chunk, **before**
    /// [`Self::request_filter()`] and [`Self::upstream_peer()`]. Use this for processing that must
    /// happen before header filters run (e.g., streaming decompression).
    ///
    /// Unlike [`Self::request_body_filter()`], this callback explicitly runs before any
    /// header-phase filters, so it should not depend on state set by [`Self::request_filter()`].
    ///
    /// Modify the current chunk through `body`. Set `*body = None` to discard it; do this on every
    /// invocation to discard the entire body. After the buffering loop finishes, Pingora
    /// assembles the chunks your filter leaves in place and stores the result. Do not call
    /// [`Session::set_buffered_body()`] from this callback because that assembled result may
    /// overwrite it. To replace the fully assembled body, call [`Session::set_buffered_body()`]
    /// later from [`Self::request_filter()`].
    ///
    /// When filtering changes the body length, update `Content-Length` and `Transfer-Encoding`
    /// before forwarding. HTTP/2 stream termination is derived from the buffered body.
    ///
    /// The normal [`Self::request_body_filter()`] still runs during upstream body forwarding.
    ///
    /// Requires the `early_body_buffer` feature.
    #[cfg(feature = "early_body_buffer")]
    async fn early_request_body_filter(
        &self,
        _session: &mut Session<DS>,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Decide if the response is cacheable
    fn response_cache_filter(
        &self,
        _session: &Session<DS>,
        _resp: &ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<RespCacheable> {
        Ok(Uncacheable(NoCacheReason::Custom("default")))
    }

    /// Decide how to generate cache vary key from both request and response
    ///
    /// None means no variance is needed.
    fn cache_vary_filter(
        &self,
        _meta: &CacheMeta,
        _ctx: &mut Self::CTX,
        _req: &RequestHeader,
    ) -> Option<HashBinary> {
        // default to None for now to disable vary feature
        None
    }

    /// Decide if the incoming request's condition _fails_ against the cached response.
    ///
    /// Returning `Ok(true)` means that the response does _not_ match against the condition, and
    /// that the proxy can return `304 Not Modified` downstream.
    ///
    /// An example is a conditional GET request with `If-None-Match: "foobar"`. If the cached
    /// response contains the `ETag: "foobar"`, then the condition fails, and `304 Not Modified`
    /// should be returned. Else, the condition passes which means the full `200 OK` response must
    /// be sent.
    fn cache_not_modified_filter(
        &self,
        session: &Session<DS>,
        resp: &ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<bool> {
        Ok(
            pingora_core::protocols::http::conditional_filter::not_modified_filter(
                session.req_header(),
                resp,
            ),
        )
    }

    /// This filter is called when cache is enabled to determine what byte range to return (in both
    /// cache hit and miss cases) from the response body. It is only used when caching is enabled,
    /// otherwise the upstream is responsible for any filtering. It allows users to define the range
    /// this request is for via its return type `range_filter::RangeType`.
    ///
    /// It also allow users to modify the response header accordingly.
    ///
    /// The default implementation can handle a single-range as per [RFC7232].
    ///
    /// [RFC7232]: https://www.rfc-editor.org/rfc/rfc7232
    fn range_header_filter(
        &self,
        session: &mut Session<DS>,
        resp: &mut ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> range_filter::RangeType {
        const DEFAULT_MAX_RANGES: Option<usize> = Some(200);
        proxy_cache::range_filter::range_header_filter(
            session.req_header(),
            resp,
            DEFAULT_MAX_RANGES,
        )
    }

    /// Modify the request before it is sent to the upstream.
    ///
    /// Unlike [Self::request_filter()], this filter allows changing the request headers sent to
    /// the upstream. Automatic upstream request-header policy configured on the selected peer is
    /// applied before this callback. Headers deliberately added by this callback are treated as
    /// application-controlled upstream behavior, including framing and protocol-upgrade fields.
    /// For an HTTP/1 upstream, if the downstream request has a non-empty body and this callback
    /// leaves neither `Content-Length` nor `Transfer-Encoding`, Pingora adds
    /// `Transfer-Encoding: chunked`.
    async fn upstream_request_filter(
        &self,
        _session: &mut Session<DS>,
        _upstream_request: &mut RequestHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Adjust upstream modules before they process the response header.
    ///
    /// This filter is called when the upstream response header arrives, before upstream modules
    /// (such as `upstream_compression`) run their response header filter. Use this to configure
    /// module behavior based on the response, e.g. setting a dictionary for dictionary-based
    /// content encoding.
    ///
    /// This filter may be called more than once per request if the upstream sends informational
    /// (1xx) response headers before the final response. Implementations can check
    /// [`upstream_response.status.is_informational()`](http::StatusCode::is_informational) to
    /// distinguish informational headers from the final response if needed.
    ///
    /// `end_of_stream` indicates whether the response header is also the end of the response
    /// (e.g. for HEAD responses or 304s with no body).
    ///
    /// The response header is provided as an immutable reference. To modify the response header
    /// itself, use [`Self::upstream_response_filter()`] instead.
    ///
    /// This filter requires the `upstream_modules` feature to be enabled.
    #[cfg(feature = "upstream_modules")]
    async fn adjust_upstream_modules(
        &self,
        _session: &mut Session<DS>,
        _upstream_response: &ResponseHeader,
        _end_of_stream: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Modify the response header from the upstream
    ///
    /// The modification is before caching, so any change here will be stored in the cache if enabled.
    ///
    /// Responses served from cache won't trigger this filter. If the cache needed revalidation,
    /// only the 304 from upstream will trigger the filter (though it will be merged into the
    /// cached header, not served directly to downstream).
    async fn upstream_response_filter(
        &self,
        _session: &mut Session<DS>,
        _upstream_response: &mut ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Modify the response header before it is send to the downstream
    ///
    /// The modification is after caching. This filter is called for all responses including
    /// responses served from cache.
    async fn response_filter(
        &self,
        _session: &mut Session<DS>,
        _upstream_response: &mut ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    // custom_forwarding is called when downstream and upstream connections are successfully established.
    #[doc(hidden)]
    async fn custom_forwarding(
        &self,
        _session: &mut Session<DS>,
        _ctx: &mut Self::CTX,
        _custom_message_to_upstream: Option<mpsc::Sender<Bytes>>,
        _custom_message_to_downstream: mpsc::Sender<Bytes>,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    // received a custom message from the downstream before sending it to the upstream.
    #[doc(hidden)]
    async fn downstream_custom_message_proxy_filter(
        &self,
        _session: &mut Session<DS>,
        custom_message: Bytes,
        _ctx: &mut Self::CTX,
        _final_hop: bool,
    ) -> Result<Option<Bytes>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(Some(custom_message))
    }

    // received a custom message from the upstream before sending it to the downstream.
    #[doc(hidden)]
    async fn upstream_custom_message_proxy_filter(
        &self,
        _session: &mut Session<DS>,
        custom_message: Bytes,
        _ctx: &mut Self::CTX,
        _final_hop: bool,
    ) -> Result<Option<Bytes>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(Some(custom_message))
    }

    /// Similar to [Self::upstream_response_filter()] but for response body
    ///
    /// This function will be called every time a piece of response body is received. The `body` is
    /// **not the entire response body**.
    ///
    /// The async nature of this function allows implementations to await I/O or offload expensive
    /// work without blocking the task processing the request.
    async fn upstream_response_body_filter(
        &self,
        _session: &mut Session<DS>,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<Option<Duration>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(None)
    }

    /// Similar to [Self::upstream_response_filter()] but for response trailers
    ///
    /// The async nature of this function allows implementations to await I/O or offload expensive
    /// work without blocking the task processing the request.
    async fn upstream_response_trailer_filter(
        &self,
        _session: &mut Session<DS>,
        _upstream_trailers: &mut header::HeaderMap,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// Similar to [Self::response_filter()] but for response body chunks
    ///
    /// The async nature of this function allows implementations to await I/O or offload expensive
    /// work without blocking the task processing the request.
    async fn response_body_filter(
        &self,
        _session: &mut Session<DS>,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut Self::CTX,
    ) -> Result<Option<Duration>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(None)
    }

    /// Similar to [Self::response_filter()] but for response trailers.
    /// Note, returning an Ok(Some(Bytes)) will result in the downstream response
    /// trailers being written to the response body.
    ///
    /// TODO: make this interface more intuitive
    async fn response_trailer_filter(
        &self,
        _session: &mut Session<DS>,
        _upstream_trailers: &mut header::HeaderMap,
        _ctx: &mut Self::CTX,
    ) -> Result<Option<Bytes>>
    where
        Self::CTX: Send + Sync,
    {
        Ok(None)
    }

    /// This filter is called when the entire response is sent to the downstream successfully or
    /// there is a fatal error that terminate the request.
    ///
    /// An error log is already emitted if there is any error. This phase is used for collecting
    /// metrics and sending access logs.
    async fn logging(&self, _session: &mut Session<DS>, _e: Option<&Error>, _ctx: &mut Self::CTX)
    where
        Self::CTX: Send + Sync,
    {
    }

    /// Called after [`Self::logging`] when the downstream connection will be reused for another
    /// HTTP/1.x keepalive request. The returned value, if any, will be carried to the next
    /// request on this connection and delivered via [`Self::on_connection_reuse`].
    ///
    /// Use this to persist debugging or timing information across keepalive requests.
    /// This is only called for HTTP/1.x keepalive connections, not for HTTP/2.
    /// It is also called on error paths when the downstream connection is eligible for reuse.
    ///
    /// The default implementation returns `None` (no context persisted).
    fn persist_connection_context(
        &self,
        _session: &Session<DS>,
        _ctx: &Self::CTX,
    ) -> Option<Box<dyn Any + Send + Sync>> {
        None
    }

    /// Called at the start of a new request on a reused HTTP/1.x keepalive connection,
    /// before [`Self::early_request_filter`]. The `prev_ctx` argument is the value returned
    /// by [`Self::persist_connection_context`] from the previous request on this connection.
    ///
    /// This is only called for HTTP/1.x keepalive connections, not for HTTP/2.
    /// It is not called when `persist_connection_context` returned `None` on the previous request.
    ///
    /// Use this to transfer state from the previous request into the new request's context.
    fn on_connection_reuse(
        &self,
        _session: &mut Session<DS>,
        _ctx: &mut Self::CTX,
        _prev_ctx: Box<dyn Any + Send + Sync>,
    ) {
    }

    /// A value of true means that the final proxy error log message will be suppressed.
    ///
    /// By default, once [`Session::downstream_abandoned_during_cache_fill`] is true, suppresses
    /// exactly the cancelled cache fills
    /// [`is_cache_fill_cancelled`](pingora_cache::fill_cancellation::is_cache_fill_cancelled)
    /// recognizes, wrapped or not: the application asked to end an abandoned cache fill early via
    /// [`Self::downstream_abandoned_during_cache_fill`], so it is expected control flow rather
    /// than a failure. The error still reaches [`Self::logging`] unchanged, so access logs and
    /// any custom accounting there are unaffected. For any other request or error the default is
    /// false. An override replaces this default entirely and takes full control of what logs, in
    /// both directions.
    ///
    /// See also: [`Self::suppress_proxy_warn_log`].
    fn suppress_error_log(&self, session: &Session<DS>, _ctx: &Self::CTX, error: &Error) -> bool {
        session.downstream_abandoned_during_cache_fill()
            && pingora_cache::fill_cancellation::is_cache_fill_cancelled(error)
    }

    /// Called at most once when Pingora keeps processing a potential streaming cache fill after
    /// the downstream becomes unusable, for a request that
    /// [`Self::should_handle_downstream_abandonment`] opted in.
    ///
    /// It runs only while the fill can still produce an entry: during a miss with an active cache
    /// writer, or with streaming storage before the response's cache decision is made, which can
    /// be before response cacheability or miss-handler creation is known. Storage backends
    /// without streaming partial writes propagate the downstream error and do not call this hook.
    /// The hook runs inline on proxy I/O paths, so implementations should be cheap.
    ///
    /// It runs at most once per request, retries included, and [`Session::downstream_abandoned_during_cache_fill`]
    /// stays `true` for the rest of the request. Applications can release their downstream demand
    /// here, then call [`HttpCache::release_miss_writer_demand`] if a miss writer already exists.
    /// Calling it before a writer exists does not affect writers created later, by the fill's
    /// cache admission or by a retry, and this hook is not called again for them. An application
    /// whose storage tracks writer demand therefore carries the abandonment to that storage
    /// itself: for example, it keeps the abandonment in the request context, copies it into the
    /// [`CacheMeta`](pingora_cache::CacheMeta) returned by [`Self::response_cache_filter`], and
    /// has [`Storage::get_miss_handler`](pingora_cache::storage::Storage::get_miss_handler)
    /// release the new writer's demand before returning it.
    ///
    /// The fill keeps running until the upstream completes unless a miss writer offers a
    /// [`CacheFillCancellationWatcher`](pingora_cache::CacheFillCancellationWatcher) and its
    /// [`CacheFillCancellation`](pingora_cache::CacheFillCancellation) is cancelled. Cancelling
    /// here, before any miss writer exists, is allowed and sticky; that type's documentation
    /// explains when the proxy first acts on such a cancellation and why retries before then
    /// ignore it.
    /// From the point it applies the proxy ends the fill instead of waiting for more upstream data
    /// and fails the request with
    /// [`ERR_CACHE_FILL_CANCELLED`](pingora_cache::fill_cancellation::ERR_CACHE_FILL_CANCELLED).
    /// The cancellation is observed the next time the proxy asks for upstream data: data the
    /// upstream already handed over is processed first, so a response whose final bytes have
    /// already arrived is committed normally, and only a bounded amount of further data follows,
    /// so an upstream that always has more ready cannot keep a cancelled fill running.
    ///
    /// A cancellation therefore cannot end an upstream that stalls before its response header:
    /// it keeps readers waiting on the cache lock until their lock timeout, and keeps the
    /// upstream connection until the peer's read timeout, which is unset by default. Set
    /// [`PeerOptions::read_timeout`](pingora_core::upstreams::peer::PeerOptions::read_timeout)
    /// and a cache lock timeout to bound both.
    fn downstream_abandoned_during_cache_fill(&self, _session: &Session<DS>, _ctx: &mut Self::CTX) {
    }

    /// A value of true means that the proxy warning log message will be suppressed.
    /// The default value is false.
    ///
    /// This hook currently applies to retryable proxy upstream failures and downstream errors
    /// ignored while cache fill continues. Final proxy errors are still handled by
    /// [`Self::suppress_error_log`].
    ///
    /// Suppressing retry warning logs can remove the only per-retry audit record. Callers that
    /// suppress these logs should provide alternative observability, such as metrics or logs in
    /// their implementation of this hook.
    ///
    /// This hook runs inline on retry and cache-error paths, so implementations should be cheap.
    ///
    /// Experimental: this API may change or be removed until indicated otherwise.
    fn suppress_proxy_warn_log(
        &self,
        _session: &Session<DS>,
        _ctx: &Self::CTX,
        _error: &Error,
        _context: ProxyWarnLogContext,
    ) -> bool {
        false
    }

    /// This filter is called when there is an error **after** a connection is established (or reused)
    /// to the upstream.
    ///
    /// By default, this hook forces retry to false, regardless of the incoming retry state, when
    /// the request method is non-idempotent or the body retry buffer was truncated. For eligible
    /// requests, [`pingora_error::RetryType::ReusedOnly`] errors are retried only on a reused
    /// connection.
    ///
    /// Implementations that override this hook replace the default policy and are responsible for
    /// deciding when a retry is safe.
    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session<DS>,
        e: Box<Error>,
        _ctx: &mut Self::CTX,
        client_reused: bool,
    ) -> Box<Error> {
        let mut e = e.more_context(format!("Peer: {}", peer));
        if !session.req_header().method.is_idempotent() || session.as_ref().retry_buffer_truncated()
        {
            e.set_retry(false);
        } else {
            e.retry.decide_reuse(client_reused);
        }
        e
    }

    /// This filter is called when there is an error in the process of establishing a connection
    /// to the upstream.
    ///
    /// In this filter the user can decide whether the error is retry-able by marking the error `e`.
    ///
    /// If the error can be retried, [Self::upstream_peer()] will be called again so that the user
    /// can decide whether to send the request to the same upstream or another upstream that is possibly
    /// available.
    fn fail_to_connect(
        &self,
        _session: &mut Session<DS>,
        _peer: &HttpPeer,
        _ctx: &mut Self::CTX,
        e: Box<Error>,
    ) -> Box<Error> {
        e
    }

    /// Handle a request header rejected with [`InvalidHTTPHeader`].
    ///
    /// This runs before a proxy [`Session`] or [`Self::CTX`] is created. It covers
    /// the malformed-header rejection in the HTTP/1 request-reading path, not all
    /// protocol errors. The default implementation sends a 400 response.
    ///
    /// The request header may be unavailable or invalid. Request-dependent methods,
    /// including `req_header()` and body-reading methods, may panic and must not be
    /// called here. Connection metadata such as `client_addr()` and `digest()` can
    /// be used with `e` for logging. Normal request filters and [`Self::logging()`]
    /// are not called for this rejected request.
    ///
    /// Override this callback to write a custom response with
    /// [`HttpSession::write_error_response()`], setting `Content-Length` to match
    /// the body, or return `Ok(())` without writing to close silently. The connection
    /// is closed after this callback returns, including on error. A returned error
    /// is logged without attempting a fallback response.
    ///
    /// For example, a callback can replace the default response headers and body:
    ///
    /// ```
    /// # use bytes::Bytes;
    /// # use pingora_core::protocols::http::ServerSession;
    /// # use pingora_error::Result;
    /// # use pingora_http::ResponseHeader;
    /// # async fn custom_error(session: &mut ServerSession) -> Result<()> {
    /// let body = Bytes::from_static(b"Invalid request\n");
    /// let mut response = ResponseHeader::build(400, Some(2))?;
    /// response.set_content_length(body.len())?;
    /// response.insert_header("Content-Type", "text/plain")?;
    /// session.write_error_response(response, body).await
    /// # }
    /// ```
    async fn request_error_filter(&self, session: &mut HttpSession, _e: &Error) -> Result<()> {
        session.respond_error(400).await
    }

    /// This filter is called when the request encounters a fatal error.
    ///
    /// Users may write an error response to the downstream if the downstream is still writable.
    ///
    /// The response status code of the error response may be returned for logging purposes.
    /// By default no error response is written and 0 is returned once
    /// [`Session::downstream_abandoned_during_cache_fill`] is true, since the proxy no longer
    /// writes to that downstream. Overrides that write responses should check it too.
    /// Additionally, the user can return whether this session may be reused in spite of the error.
    /// Today this reuse status is only respected for errors that occur prior to upstream peer
    /// selection, and the keepalive configured on the `Session` itself still takes precedent.
    async fn fail_to_proxy(
        &self,
        session: &mut Session<DS>,
        e: &Error,
        _ctx: &mut Self::CTX,
    ) -> FailToProxy
    where
        Self::CTX: Send + Sync,
    {
        let code = match e.etype() {
            // Nothing written to a downstream that a cache fill abandoned can reach it.
            _ if session.downstream_abandoned_during_cache_fill() => 0,
            HTTPStatus(code) => *code,
            _ => {
                match e.esource() {
                    ErrorSource::Upstream => match e.etype() {
                        // The upstream did not answer in time (RFC 9110 section 15.6.6)
                        ConnectTimedout | TLSHandshakeTimedout | ReadTimedout | WriteTimedout => {
                            504
                        }
                        _ => 502,
                    },
                    ErrorSource::Downstream => {
                        match e.etype() {
                            WriteError | ReadError | ConnectionClosed => {
                                /* conn already dead */
                                0
                            }
                            _ => 400,
                        }
                    }
                    ErrorSource::Internal | ErrorSource::Unset => 500,
                }
            }
        };
        if code > 0 {
            session.respond_error(code).await.unwrap_or_else(|e| {
                error!("failed to send error response to downstream: {e}");
            });
        }

        FailToProxy {
            error_code: code,
            // default to no reuse, which is safest
            can_reuse_downstream: false,
        }
    }

    /// Decide whether should serve stale when encountering an error or during revalidation
    ///
    /// An implementation should follow
    /// <https://datatracker.ietf.org/doc/html/rfc9111#section-4.2.4>
    /// <https://www.rfc-editor.org/rfc/rfc5861#section-4>
    ///
    /// This filter is only called if cache is enabled.
    // 5xx HTTP status will be encoded as ErrorType::HTTPStatus(code)
    fn should_serve_stale(
        &self,
        _session: &mut Session<DS>,
        _ctx: &mut Self::CTX,
        error: Option<&Error>, // None when it is called during stale while revalidate
    ) -> bool {
        // A cache MUST NOT generate a stale response unless
        // it is disconnected
        // or doing so is explicitly permitted by the client or origin server
        // (e.g. headers or an out-of-band contract)
        error.is_some_and(|e| e.esource() == &ErrorSource::Upstream)
    }

    /// This filter is called when the request just established or reused a connection to the upstream
    ///
    /// This filter allows user to log timing and connection related info.
    async fn connected_to_upstream(
        &self,
        _session: &mut Session<DS>,
        _reused: bool,
        _peer: &HttpPeer,
        #[cfg(unix)] _fd: std::os::unix::io::RawFd,
        #[cfg(windows)] _sock: std::os::windows::io::RawSocket,
        _digest: Option<&Digest>,
        _ctx: &mut Self::CTX,
    ) -> Result<()>
    where
        Self::CTX: Send + Sync,
    {
        Ok(())
    }

    /// This callback is invoked every time request related error log needs to be generated
    ///
    /// Users can define what is important to be written about this request via the returned string.
    fn request_summary(&self, session: &Session<DS>, _ctx: &Self::CTX) -> String {
        session.as_ref().request_summary()
    }

    /// Whether the request should be used to invalidate(delete) the HTTP cache
    ///
    /// - `true`: this request will be used to invalidate the cache.
    /// - `false`: this request is a treated as a normal request
    fn is_purge(&self, _session: &Session<DS>, _ctx: &Self::CTX) -> bool {
        false
    }

    /// What a purge request should do to the cached asset.
    ///
    /// Only consulted when [`ProxyHttp::is_purge`] returns `true`. The default deletes the asset.
    /// Returning [`PurgeAction::Expire`] asks to keep it and mark it stale instead, so it
    /// revalidates against the origin rather than being refetched in full. Storage that cannot
    /// mark an entry stale falls back to deleting it.
    fn purge_action(&self, _session: &Session<DS>, _ctx: &Self::CTX) -> PurgeAction {
        PurgeAction::Delete
    }

    /// This filter is called after the proxy cache generates the downstream response to the purge
    /// request (to invalidate or delete from the HTTP cache), based on the purge status, which
    /// indicates whether the request succeeded or failed.
    ///
    /// The filter allows the user to modify or replace the generated downstream response.
    /// If the filter returns `Err`, the proxy will instead send a 500 response.
    fn purge_response_filter(
        &self,
        _session: &Session<DS>,
        _ctx: &mut Self::CTX,
        _purge_status: PurgeStatus,
        _purge_response: &mut std::borrow::Cow<'static, ResponseHeader>,
    ) -> Result<()> {
        Ok(())
    }
}

/// Context struct returned by `fail_to_proxy`.
pub struct FailToProxy {
    /// The response status that describes the failure, or 0 when none applies, such as for a
    /// downstream connection that is already dead or one abandoned during a cache fill. The final
    /// "Fail to proxy" error log reports it.
    pub error_code: u16,
    pub can_reuse_downstream: bool,
}
