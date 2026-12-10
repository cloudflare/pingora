# Trace a proxied request with OpenTelemetry

A request span can cover several upstream attempts or a response served entirely from cache. This example sends one span per request to an OpenTelemetry Collector and records the time from acquiring an upstream connection to receiving the first response headers on that connection, when available.

## Configure the exporter

Create a binary crate alongside a checkout of Pingora main (the paths below assume the checkout is named `pingora`). Add these dependencies to `Cargo.toml`. The service adapter and tracing support come from `pingora-foundations`. Enable the gRPC exporter on Foundations itself.

```toml
[dependencies]
async-trait = "0.1"
foundations = { version = "~5.6.5", default-features = false, features = ["telemetry-otlp-grpc"] }
pingora = { path = "../pingora/pingora", features = ["proxy"] }
pingora-foundations = { path = "../pingora/pingora-foundations", default-features = false, features = ["service", "tracing"] }
```

For the published 0.9.1 crates, replace each `path` with `version = "=0.9.1"`. In `upstream_peer` below, omit the `?` after `HttpPeer::new(...)` because that release returns the peer directly.

Run an OpenTelemetry Collector with an OTLP/gRPC receiver. For local testing, save this as `collector.yaml` and run `otelcol --config=collector.yaml`. The debug exporter prints the span and its attributes.

```yaml
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 127.0.0.1:4317
exporters:
  debug:
    verbosity: detailed
service:
  pipelines:
    traces:
      receivers: [otlp]
      exporters: [debug]
```

## Trace the request

Put the following Rust blocks in `src/main.rs`. Store the owned telemetry context in `ProxyHttp::CTX` so it follows the request between callbacks. Enter its thread-local scope only while recording tags.

```rust
use async_trait::async_trait;
use foundations::telemetry::settings::{SamplingStrategy, TelemetrySettings, TracesOutput};
use foundations::telemetry::{tracing, TelemetryContext};
use pingora::prelude::*;
use pingora::protocols::Digest;
use pingora_foundations::{FoundationsTelemetryConfig, FoundationsTelemetryService};
use std::time::Instant;

struct Proxy;

struct RequestTrace {
    span: Option<TelemetryContext>,
    connection: Option<(Instant, bool)>,
}

#[async_trait]
impl ProxyHttp for Proxy {
    type CTX = RequestTrace;

    fn new_ctx(&self) -> RequestTrace {
        let span = tracing::start_trace("proxy.request", Default::default());
        RequestTrace {
            span: Some(span.into_context()),
            connection: None,
        }
    }

    async fn upstream_peer(&self, _: &mut Session, _: &mut RequestTrace) -> Result<Box<HttpPeer>> {
        let peer = HttpPeer::new("127.0.0.1:8000", false, String::new())?;
        Ok(Box::new(peer))
    }

    async fn connected_to_upstream(
        &self,
        _: &mut Session,
        reused: bool,
        _peer: &HttpPeer,
        #[cfg(unix)] _fd: std::os::fd::RawFd,
        #[cfg(windows)] _socket: std::os::windows::io::RawSocket,
        _digest: Option<&Digest>,
        ctx: &mut RequestTrace,
    ) -> Result<()> {
        ctx.connection = Some((Instant::now(), reused));
        Ok(())
    }

    async fn upstream_response_filter(
        &self,
        _: &mut Session,
        _: &mut ResponseHeader,
        ctx: &mut RequestTrace,
    ) -> Result<()> {
        if let (Some(span), Some((start, reused))) = (&ctx.span, ctx.connection.take()) {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            let _scope = span.scope();
            tracing::add_span_tags!(
                "upstream.headers_ms" => elapsed_ms,
                "upstream.reused" => reused
            );
        }
        Ok(())
    }

    async fn logging(&self, _: &mut Session, error: Option<&Error>, ctx: &mut RequestTrace) {
        if let Some(span) = ctx.span.take() {
            let _scope = span.scope();
            tracing::add_span_tags!("proxy.failed" => error.is_some());
        }
    }
}
```

`connected_to_upstream` starts the interval after acquiring a new or pooled connection. Each attempt records both `upstream.headers_ms` and `upstream.reused` when the filter receives its first headers, including informational headers. Both tags describe the most recent attempt that delivered headers, even if a later attempt fails before delivering any. The interval includes time spent forwarding the request before those headers arrive, so a slow upload can increase it. It excludes connection setup and response body transfer. A cache hit that needs no upstream, or a request whose connection attempts all fail, has neither tag. The request span starts after Pingora reads the downstream request headers and creates the context. In `logging`, the example records whether Pingora supplied an error, then drops the telemetry context to finish the span.

## Start the proxy

The exporter takes a gRPC endpoint URL such as `http://127.0.0.1:4317`. The service dependency lets Foundations initialize before the proxy accepts requests. Active sampling records every request for this example.

```rust
fn telemetry_service() -> FoundationsTelemetryService {
    let mut settings = TelemetrySettings::default();
    settings.tracing.output = TracesOutput::OpenTelemetryGrpc(
        foundations::telemetry::settings::OpenTelemetryGrpcOutputSettings {
            endpoint_url: "http://127.0.0.1:4317".into(),
            ..Default::default()
        },
    );
    settings.tracing.sampling_strategy = SamplingStrategy::Active(Default::default());
    let config = FoundationsTelemetryConfig::new(foundations::service_info!(), settings);
    FoundationsTelemetryService::new(config)
}

fn main() {
    let mut server = Server::new(None).unwrap();
    server.bootstrap();
    let telemetry = server.add_service(background_service("Telemetry", telemetry_service()));
    let mut proxy = http_proxy_service(&server.configuration, Proxy);
    proxy.add_tcp("127.0.0.1:6188");
    server.add_service(proxy).add_dependency(&telemetry);
    server.run_forever();
}
```

Run `python3 -m http.server 8000 --bind 127.0.0.1` in one terminal and `cargo run` in another. Send a request with `curl -i http://127.0.0.1:6188/`. Look for a completed `proxy.request` span with `proxy.failed=false` and an `upstream.headers_ms` value in the collector output. Stop the upstream and repeat the request to see a failed span.
