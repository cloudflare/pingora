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

use bytes::Bytes;
use futures::Stream;
use http::HeaderMap;
use pingora_error::Result;
use pingora_http::{RequestHeader, ResponseHeader};

use crate::protocols::{
    http::{DownstreamGone, HttpTask},
    l4::socket::SocketAddr,
    Digest,
};

use super::CustomMessageWrite;

#[doc(hidden)]
/// A concrete custom downstream session.
///
/// Async operations return concrete `Send` futures so dispatch does not require
/// an allocation per call. Implementations may use `async fn` to satisfy these
/// methods. This trait is intentionally not dyn-compatible.
pub trait Session: Send + Sync + Unpin + 'static {
    fn req_header(&self) -> &RequestHeader;

    fn req_header_mut(&mut self) -> &mut RequestHeader;

    fn read_body_bytes(&mut self) -> impl Future<Output = Result<Option<Bytes>>> + Send;

    fn drain_request_body(&mut self) -> impl Future<Output = Result<()>> + Send;

    fn write_response_header(
        &mut self,
        resp: Box<ResponseHeader>,
        end: bool,
    ) -> impl Future<Output = Result<()>> + Send;

    fn write_response_header_ref(
        &mut self,
        resp: &ResponseHeader,
        end: bool,
    ) -> impl Future<Output = Result<()>> + Send;

    fn write_body(&mut self, data: Bytes, end: bool) -> impl Future<Output = Result<()>> + Send;

    fn write_trailers(&mut self, trailers: HeaderMap) -> impl Future<Output = Result<()>> + Send;

    fn response_duplex_vec(
        &mut self,
        tasks: Vec<HttpTask>,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Whether the cancel-safe proxy task API is enabled for this session.
    fn proxy_tasks_enabled(&self) -> bool {
        false
    }

    /// Enable or disable the cancel-safe proxy task API for this session.
    fn set_proxy_tasks_enabled(&mut self, _enabled: bool) {}

    /// Queue a proxy task for cancel-safe writing.
    ///
    /// # Panics
    /// Panics if the Custom session does not implement the proxy task API.
    #[track_caller]
    fn send_proxy_task(&mut self, _task: HttpTask) {
        panic!("Custom proxy task API not implemented")
    }

    /// Whether there are pending proxy tasks queued for writing.
    fn has_pending_proxy_tasks(&self) -> bool {
        false
    }

    /// Write queued proxy tasks in a cancel-safe manner.
    ///
    /// # Panics
    /// Panics if the Custom session does not implement the proxy task API.
    fn write_proxy_tasks(&mut self) -> impl Future<Output = Result<bool>> + Send {
        async { panic!("Custom proxy task API not implemented") }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>);

    fn get_read_timeout(&self) -> Option<Duration>;

    fn set_write_timeout(&mut self, timeout: Option<Duration>);

    fn get_write_timeout(&self) -> Option<Duration>;

    fn set_total_drain_timeout(&mut self, timeout: Option<Duration>);

    fn get_total_drain_timeout(&self) -> Option<Duration>;

    fn request_summary(&self) -> String;

    fn response_written(&self) -> Option<&ResponseHeader>;

    /// Whether the whole response is written, so nothing is left to deliver to the client.
    ///
    /// The proxy uses this to tell a client that failed after receiving its whole response from
    /// one that left before it was complete. With the default `false`, every failure the proxy
    /// counts as the client leaving is taken as leaving before the response was complete.
    fn is_response_complete(&self) -> bool {
        false
    }

    fn shutdown(&mut self, code: u32, ctx: &str) -> impl Future<Output = ()> + Send;

    /// Abandon the response mid-message, in a way the peer can tell apart from a
    /// response that was completed.
    ///
    /// Callers use this to signal that the message they were sending cannot be
    /// finished, so the peer must not treat what it has already received as a
    /// whole message. It is the counterpart of [`Session::finish`], which ends a
    /// message that *is* complete.
    ///
    /// Defaults to [`Session::shutdown`], preserving the behavior of
    /// implementations that predate this method. Implementations whose protocol
    /// can distinguish an abandoned message from a completed one should override
    /// this; otherwise a peer may read the abandoned message as successful.
    fn abandon(&mut self, ctx: &str) -> impl Future<Output = ()> + Send {
        async move {
            self.shutdown(0, ctx).await;
        }
    }

    fn is_body_done(&mut self) -> bool;

    fn finish(&mut self) -> impl Future<Output = Result<()>> + Send;

    fn is_body_empty(&mut self) -> bool;

    /// Read a request-body chunk, or watch for transport termination while idle.
    ///
    /// When `no_body_expected` is `false`, return body bytes or `Ok(None)` for EOF.
    /// When it is `true`, no further request-body events are expected: remain pending
    /// until a reset, disconnect, or other transport error can be returned as `Err`.
    /// Do not return `Ok(None)` again or return additional body bytes in idle mode.
    /// Implementations should reject either result as an internal error.
    ///
    /// This operation must be cancellation-safe: proxy loops may drop and recreate
    /// its future when another request or response event becomes ready. Dropping
    /// the future must not lose body bytes or a termination notification.
    fn read_body_or_idle(
        &mut self,
        no_body_expected: bool,
    ) -> impl Future<Output = Result<Option<Bytes>>> + Send;

    /// Waits until the client is gone. It never returns for a client that stays, and it must
    /// not read request data before [`Session::is_body_done`]. The proxy drops the future when
    /// it stops waiting, so dropping it must be safe. Polling it one time is the check of
    /// [`crate::protocols::http::server::Session::downstream_gone`], so the first poll must not
    /// block. That check polls it outside Tokio's cooperative budget, so resources that count
    /// against the budget still answer.
    ///
    /// The default awaits [`Session::read_body_or_idle`], but only after
    /// [`Session::is_body_done`]. Before that time, it never returns. An error from the idle read
    /// counts as [`DownstreamGone::Reset`], except that `ConnectionClosed` counts as
    /// [`DownstreamGone::Closed`] and `ConnectError` as [`DownstreamGone::UnexpectedData`].
    /// Override this function if the session can find a close or a reset without the idle read.
    fn wait_downstream_gone(&mut self) -> impl Future<Output = DownstreamGone> + Send {
        async move {
            if !self.is_body_done() {
                return std::future::pending().await;
            }
            match self.read_body_or_idle(true).await {
                Err(error) => DownstreamGone::from_idle_error(&error),
                // The idle read returns only errors.
                Ok(_) => std::future::pending().await,
            }
        }
    }

    fn body_bytes_sent(&self) -> usize;

    fn body_bytes_read(&self) -> usize;

    fn digest(&self) -> Option<&Digest>;

    fn digest_mut(&mut self) -> Option<&mut Digest>;

    fn client_addr(&self) -> Option<&SocketAddr>;

    fn server_addr(&self) -> Option<&SocketAddr>;

    fn pseudo_raw_h1_request_header(&self) -> Bytes;

    fn enable_retry_buffering(&mut self);

    fn retry_buffer_truncated(&self) -> bool;

    fn get_retry_buffer(&self) -> Option<Bytes>;

    fn finish_custom(&mut self) -> impl Future<Output = Result<()>> + Send;

    fn take_custom_message_reader(
        &mut self,
    ) -> Option<Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>>;

    fn restore_custom_message_reader(
        &mut self,
        reader: Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>,
    ) -> Result<()>;

    fn take_custom_message_writer(&mut self) -> Option<Box<dyn CustomMessageWrite>>;

    fn restore_custom_message_writer(&mut self, writer: Box<dyn CustomMessageWrite>) -> Result<()>;

    /// Whether this request is for upgrade (e.g., websocket).
    ///
    /// Returns `true` if the request has HTTP/1.1 version and contains an Upgrade header.
    fn is_upgrade_req(&self) -> bool {
        false
    }

    /// Whether this session was fully upgraded (completed Upgrade handshake).
    ///
    /// Returns `true` if the request was an upgrade request and a 101 response was sent.
    fn was_upgraded(&self) -> bool {
        false
    }
}

#[doc(hidden)]
impl Session for () {
    fn req_header(&self) -> &RequestHeader {
        unreachable!("server session: req_header")
    }

    fn req_header_mut(&mut self) -> &mut RequestHeader {
        unreachable!("server session: req_header_mut")
    }

    async fn read_body_bytes(&mut self) -> Result<Option<Bytes>> {
        unreachable!("server session: read_body_bytes")
    }

    async fn drain_request_body(&mut self) -> Result<()> {
        unreachable!("server session: drain_request_body")
    }

    async fn write_response_header(
        &mut self,
        _resp: Box<ResponseHeader>,
        _end: bool,
    ) -> Result<()> {
        unreachable!("server session: write_response_header")
    }

    async fn write_response_header_ref(
        &mut self,
        _resp: &ResponseHeader,
        _end: bool,
    ) -> Result<()> {
        unreachable!("server session: write_response_header_ref")
    }

    async fn write_body(&mut self, _data: Bytes, _end: bool) -> Result<()> {
        unreachable!("server session: write_body")
    }

    async fn write_trailers(&mut self, _trailers: HeaderMap) -> Result<()> {
        unreachable!("server session: write_trailers")
    }

    async fn response_duplex_vec(&mut self, _tasks: Vec<HttpTask>) -> Result<bool> {
        unreachable!("server session: response_duplex_vec")
    }

    fn set_read_timeout(&mut self, _timeout: Option<Duration>) {
        unreachable!("server session: set_read_timeout")
    }

    fn get_read_timeout(&self) -> Option<Duration> {
        unreachable!("server_session: get_read_timeout")
    }

    fn set_write_timeout(&mut self, _timeout: Option<Duration>) {
        unreachable!("server session: set_write_timeout")
    }

    fn get_write_timeout(&self) -> Option<Duration> {
        unreachable!("server_session: get_write_timeout")
    }

    fn set_total_drain_timeout(&mut self, _timeout: Option<Duration>) {
        unreachable!("server session: set_total_drain_timeout")
    }

    fn get_total_drain_timeout(&self) -> Option<Duration> {
        unreachable!("server_session: get_total_drain_timeout")
    }

    fn request_summary(&self) -> String {
        unreachable!("server session: request_summary")
    }

    fn response_written(&self) -> Option<&ResponseHeader> {
        unreachable!("server session: response_written")
    }

    async fn shutdown(&mut self, _code: u32, _ctx: &str) {
        unreachable!("server session: shutdown")
    }

    fn is_body_done(&mut self) -> bool {
        unreachable!("server session: is_body_done")
    }

    async fn finish(&mut self) -> Result<()> {
        unreachable!("server session: finish")
    }

    fn is_body_empty(&mut self) -> bool {
        unreachable!("server session: is_body_empty")
    }

    async fn read_body_or_idle(&mut self, _no_body_expected: bool) -> Result<Option<Bytes>> {
        unreachable!("server session: read_body_or_idle")
    }

    fn body_bytes_sent(&self) -> usize {
        unreachable!("server session: body_bytes_sent")
    }

    fn body_bytes_read(&self) -> usize {
        unreachable!("server session: body_bytes_read")
    }

    fn digest(&self) -> Option<&Digest> {
        unreachable!("server session: digest")
    }

    fn digest_mut(&mut self) -> Option<&mut Digest> {
        unreachable!("server session: digest_mut")
    }

    fn client_addr(&self) -> Option<&SocketAddr> {
        unreachable!("server session: client_addr")
    }

    fn server_addr(&self) -> Option<&SocketAddr> {
        unreachable!("server session: server_addr")
    }

    fn pseudo_raw_h1_request_header(&self) -> Bytes {
        unreachable!("server session: pseudo_raw_h1_request_header")
    }

    fn enable_retry_buffering(&mut self) {
        unreachable!("server session: enable_retry_bufferings")
    }

    fn retry_buffer_truncated(&self) -> bool {
        unreachable!("server session: retry_buffer_truncated")
    }

    fn get_retry_buffer(&self) -> Option<Bytes> {
        unreachable!("server session: get_retry_buffer")
    }

    async fn finish_custom(&mut self) -> Result<()> {
        unreachable!("server session: finish_custom")
    }

    fn take_custom_message_reader(
        &mut self,
    ) -> Option<Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>> {
        unreachable!("server session: get_custom_message_reader")
    }

    fn restore_custom_message_reader(
        &mut self,
        _reader: Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>,
    ) -> Result<()> {
        unreachable!("server session: get_custom_message_reader")
    }

    fn take_custom_message_writer(&mut self) -> Option<Box<dyn CustomMessageWrite>> {
        unreachable!("server session: get_custom_message_writer")
    }

    fn restore_custom_message_writer(
        &mut self,
        _writer: Box<dyn CustomMessageWrite>,
    ) -> Result<()> {
        unreachable!("server session: restore_custom_message_writer")
    }

    fn is_upgrade_req(&self) -> bool {
        unreachable!("server session: is_upgrade_req")
    }

    fn was_upgraded(&self) -> bool {
        unreachable!("server session: was_upgraded")
    }
}
