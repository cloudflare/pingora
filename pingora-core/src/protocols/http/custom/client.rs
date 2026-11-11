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

use std::{future::Future, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use http::HeaderMap;
use pingora_error::Result;
use pingora_http::{RequestHeader, ResponseHeader};

use crate::protocols::{l4::socket::SocketAddr, Digest, UniqueIDType};

use super::{BodyWrite, CustomMessageWrite};

/// Runs one upstream attempt together with a custom transport's own work, on
/// the task that runs the attempt.
///
/// Some transports have work that must keep running while the proxy is not
/// inside any `Session` method, such as reading a control stream or flushing
/// queued frames. The proxy polls a session only from inside its methods, so
/// without a driver such a transport has to spawn a task per session for that
/// work. A `RequestDriver` lets it poll that work on the attempt's task instead.
///
/// The proxy calls [`run`](Self::run) with a future that performs the whole
/// attempt: upstream hooks, request and response I/O, and connector release.
/// An implementation polls `request` and its transport work together, and:
///
/// - keeps polling transport work whenever `request` is pending, including
///   while it waits on hooks, downstream backpressure or connector release.
///   `request` may be waiting on that work, so pausing it can deadlock;
/// - keeps polling `request` to completion if the transport fails, so the
///   proxy can still handle the error and release the connection;
/// - bounds any transport cleanup that continues after `request` completes;
/// - cancels transport work when the returned future is dropped, without
///   spawning a task to finish it;
/// - resumes the unwind at once if `request` panics, after optionally moving
///   unfinished transport cleanup to another task.
///
/// Transport work stops whenever the attempt's task blocks its thread.
pub trait RequestDriver: Send {
    /// Runs `request` to completion while driving this transport, following
    /// the rules above, and returns `request`'s output. The returned future
    /// may resolve after `request` does, while bounded transport cleanup
    /// finishes.
    fn run<F>(self, request: F) -> impl Future<Output = F::Output> + Send
    where
        F: Future + Send,
        F::Output: Send;
}

impl RequestDriver for () {
    fn run<F>(self, request: F) -> impl Future<Output = F::Output> + Send
    where
        F: Future + Send,
        F::Output: Send,
    {
        request
    }
}

#[doc(hidden)]
#[async_trait]
pub trait Session: Send + Sync + Unpin + 'static {
    /// Hands the transport's own work to the task running this upstream
    /// attempt, as a [`RequestDriver`].
    ///
    /// The proxy calls this once per attempt, after connecting and before the
    /// attempt's upstream hooks (such as `connected_to_upstream`) and I/O, and
    /// runs the rest of the attempt, including connector release, inside the
    /// returned driver. Other callers, such as the HTTP health check, use the
    /// session without ever calling this, so a session must also make progress
    /// when its driver is never taken, for example by starting a task for that
    /// work on first use.
    ///
    /// The default returns `()`, which runs the attempt unchanged, for sessions
    /// that drive their transport some other way.
    fn take_request_driver(&mut self) -> impl RequestDriver + 'static
    where
        Self: Sized,
    {
    }

    async fn write_request_header(&mut self, req: Box<RequestHeader>, end: bool) -> Result<()>;

    async fn write_request_body(&mut self, data: Bytes, end: bool) -> Result<()>;

    async fn finish_request_body(&mut self) -> Result<()>;

    fn set_read_timeout(&mut self, timeout: Option<Duration>);

    fn set_write_timeout(&mut self, timeout: Option<Duration>);

    async fn read_response_header(&mut self) -> Result<()>;

    async fn read_response_body(&mut self) -> Result<Option<Bytes>>;

    fn response_finished(&self) -> bool;

    async fn shutdown(&mut self, code: u32, ctx: &str);

    /// Abandon the request mid-message, in a way the peer can tell apart from a
    /// request that was completed.
    ///
    /// The client-side counterpart of
    /// [`server::Session::abandon`](super::server::Session::abandon); see that
    /// method for the full contract. Defaults to [`Session::shutdown`],
    /// preserving the behavior of implementations that predate this method.
    async fn abandon(&mut self, ctx: &str) {
        self.shutdown(0, ctx).await;
    }

    fn response_header(&self) -> Option<&ResponseHeader>;

    fn was_upgraded(&self) -> bool;

    fn digest(&self) -> Option<&Digest>;

    fn digest_mut(&mut self) -> Option<&mut Digest>;

    fn server_addr(&self) -> Option<&SocketAddr>;

    fn client_addr(&self) -> Option<&SocketAddr>;

    async fn read_trailers(&mut self) -> Result<Option<HeaderMap>>;

    fn fd(&self) -> UniqueIDType;

    async fn check_response_end_or_error(&mut self, headers: bool) -> Result<bool>;

    fn take_request_body_writer(&mut self) -> Option<Box<dyn BodyWrite>>;

    async fn finish_custom(&mut self) -> Result<()>;

    fn take_custom_message_reader(
        &mut self,
    ) -> Option<Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>>;

    async fn drain_custom_messages(&mut self) -> Result<()>;

    fn take_custom_message_writer(&mut self) -> Option<Box<dyn CustomMessageWrite>>;
}

#[doc(hidden)]
#[async_trait]
impl Session for () {
    async fn write_request_header(&mut self, _req: Box<RequestHeader>, _end: bool) -> Result<()> {
        unreachable!("client session: write_request_header")
    }

    async fn write_request_body(&mut self, _data: Bytes, _end: bool) -> Result<()> {
        unreachable!("client session: write_request_body")
    }

    async fn finish_request_body(&mut self) -> Result<()> {
        unreachable!("client session: finish_request_body")
    }

    fn set_read_timeout(&mut self, _timeout: Option<Duration>) {
        unreachable!("client session: set_read_timeout")
    }

    fn set_write_timeout(&mut self, _timeout: Option<Duration>) {
        unreachable!("client session: set_write_timeout")
    }

    async fn read_response_header(&mut self) -> Result<()> {
        unreachable!("client session: read_response_header")
    }

    async fn read_response_body(&mut self) -> Result<Option<Bytes>> {
        unreachable!("client session: read_response_body")
    }

    fn response_finished(&self) -> bool {
        unreachable!("client session: response_finished")
    }

    async fn shutdown(&mut self, _code: u32, _ctx: &str) {
        unreachable!("client session: shutdown")
    }

    fn response_header(&self) -> Option<&ResponseHeader> {
        unreachable!("client session: response_header")
    }

    fn was_upgraded(&self) -> bool {
        unreachable!("client session: was upgraded")
    }

    fn digest(&self) -> Option<&Digest> {
        unreachable!("client session: digest")
    }

    fn digest_mut(&mut self) -> Option<&mut Digest> {
        unreachable!("client session: digest_mut")
    }

    fn server_addr(&self) -> Option<&SocketAddr> {
        unreachable!("client session: server_addr")
    }

    fn client_addr(&self) -> Option<&SocketAddr> {
        unreachable!("client session: client_addr")
    }

    async fn finish_custom(&mut self) -> Result<()> {
        unreachable!("client session: finish_custom")
    }

    async fn read_trailers(&mut self) -> Result<Option<HeaderMap>> {
        unreachable!("client session: read_trailers")
    }

    fn fd(&self) -> UniqueIDType {
        unreachable!("client session: fd")
    }

    async fn check_response_end_or_error(&mut self, _headers: bool) -> Result<bool> {
        unreachable!("client session: check_response_end_or_error")
    }

    fn take_custom_message_reader(
        &mut self,
    ) -> Option<Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>> {
        unreachable!("client session: get_custom_message_reader")
    }

    async fn drain_custom_messages(&mut self) -> Result<()> {
        unreachable!("client session: drain_custom_messages")
    }

    fn take_custom_message_writer(&mut self) -> Option<Box<dyn CustomMessageWrite>> {
        unreachable!("client session: get_custom_message_writer")
    }

    fn take_request_body_writer(&mut self) -> Option<Box<dyn BodyWrite>> {
        unreachable!("client session: take_request_body_writer")
    }
}
