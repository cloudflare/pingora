# Pingora

![Pingora banner image](https://raw.githubusercontent.com/cloudflare/pingora/main/docs/assets/pingora_banner.png)

## What is Pingora
Pingora is a Rust framework to [build fast, reliable and programmable networked systems](https://blog.cloudflare.com/pingora-open-source).

Pingora is battle tested as it has been serving more than 40 million Internet requests per second for [more than a few years](https://blog.cloudflare.com/how-we-built-pingora-the-proxy-that-connects-cloudflare-to-the-internet).

## Feature highlights
* Async Rust: fast and reliable
* HTTP 1/2 end to end proxy
* TLS over OpenSSL, BoringSSL, s2n-tls, or rustls(experimental).
* gRPC and websocket proxying
* Graceful reload
* Customizable load balancing and failover strategies
* Support for a variety of observability tools

## Reasons to use Pingora
* **Security** is your top priority: Pingora is a more memory safe alternative for services that are written in C/C++
* Your service is **performance-sensitive**: Pingora is fast and efficient
* Your service requires extensive **customization**: The APIs Pingora proxy framework provides are highly programmable

# Getting started

See our [quick starting guide](https://github.com/cloudflare/pingora/blob/main/docs/quick_start.md) to see how easy it is to build a load balancer.

Our [user guide](https://github.com/cloudflare/pingora/blob/main/docs/user_guide/index.md) covers more topics such as how to configure and run Pingora servers, as well as how to build custom HTTP servers and proxy logic on top of Pingora's framework.

# Workspace crates

| Crate | Purpose |
| --- | --- |
| [pingora](https://docs.rs/pingora/) | Entry point for building network services and proxies |
| [pingora-core](https://docs.rs/pingora-core/) | Network protocols and service traits |
| [pingora-proxy](https://docs.rs/pingora-proxy/) | HTTP proxy APIs and traits |
| [pingora-http](https://docs.rs/pingora-http/) | HTTP request and response headers |
| [pingora-http-parser](https://github.com/cloudflare/pingora/tree/main/pingora-http-parser) | HTTP/1 parser compatibility layer |
| [pingora-error](https://docs.rs/pingora-error/) | Shared error types and handling |
| [pingora-load-balancing](https://docs.rs/pingora-load-balancing/) | Load balancing for HTTP proxies |
| [pingora-ketama](https://docs.rs/pingora-ketama/) | [Ketama](https://github.com/RJ/ketama) consistent hashing |
| [pingora-pool](https://docs.rs/pingora-pool/) | Connection pooling and reuse |
| [pingora-limits](https://docs.rs/pingora-limits/) | Rate limiting and event frequency estimation |
| [pingora-runtime](https://docs.rs/pingora-runtime/) | Multithreaded Tokio runtime with optional work stealing |
| [pingora-timeout](https://docs.rs/pingora-timeout/) | Async timers and timeouts for Tokio |
| [pingora-cache](https://docs.rs/pingora-cache/) | HTTP caching for proxies |
| [pingora-header-serde](https://docs.rs/pingora-header-serde/) | HTTP header serialization and compression |
| [pingora-memory-cache](https://docs.rs/pingora-memory-cache/) | Async in-memory cache with cache stampede protection |
| [pingora-lru](https://docs.rs/pingora-lru/) | Concurrent LRU cache with persistence |
| [TinyUFO](https://docs.rs/TinyUFO/) | In-memory cache with TinyLFU admission and S3-FIFO eviction |
| [pingora-openssl](https://docs.rs/pingora-openssl/) | Async OpenSSL APIs |
| [pingora-boringssl](https://docs.rs/pingora-boringssl/) | Async BoringSSL APIs |
| [pingora-s2n](https://docs.rs/pingora-s2n/) | Async s2n-tls APIs |
| [pingora-rustls](https://docs.rs/pingora-rustls/) | Async rustls APIs |
| [pingora-foundations](https://docs.rs/pingora-foundations/) | Foundations telemetry integration |
| [pingora-prometheus](https://docs.rs/pingora-prometheus/) | HTTP server for Prometheus metrics |
| [pingora-test-utils](https://github.com/cloudflare/pingora/tree/main/pingora-test-utils) | Test utilities for services and libraries |

Note that Pingora proxy integration with caching should be considered experimental, and as such APIs related to caching are currently highly volatile.

# System requirements

## Systems
Linux is our tier 1 environment and main focus.

We will try our best for most code to compile for Unix environments. This is for developers and users to have an easier time developing with Pingora in Unix-like environments like macOS (though some features might be missing)

Windows support is preliminary by community's best effort only.

Both x86_64 and aarch64 architectures will be supported.

## Rust version

Pingora keeps a rolling MSRV (minimum supported Rust version) policy of 6 months. This means we will accept PRs that upgrade the MSRV as long as the new Rust version used is at least 6 months old. However, we generally will not bump the highest MSRV across the workspace without a sufficiently compelling reason.

Pingora's default MSRV is 1.85. CI checks the workspace with default features on that version, excluding `pingora-foundations`.

* `pingora-foundations` declares Rust 1.88 as its minimum.
* The optional `dial9` feature in `pingora`, `pingora-core`, and `pingora-runtime` pulls in Metrique dependencies that require Rust 1.89 or later. Build with `--cfg tokio_unstable` when enabling this feature.

Some crates may work on older Rust versions and omit `rust-version` from their manifests.

## Build Requirements

Some of the crates in this repository have dependencies on additional tools and
libraries that must be satisfied in order to build them:

* Make sure that [Clang] is installed on your system (for boringssl)
* Make sure that [Perl 5] is installed on your system (for openssl)

[Clang]:https://clang.llvm.org/
[Perl 5]:https://www.perl.org/

# Contributing
Please see our [contribution guidelines](https://github.com/cloudflare/pingora/blob/main/.github/CONTRIBUTING.md).

# License
This project is Licensed under [Apache License, Version 2.0](https://github.com/cloudflare/pingora/blob/main/LICENSE).
