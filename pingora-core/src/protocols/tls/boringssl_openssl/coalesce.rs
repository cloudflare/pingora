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

//! Coalesces the slices of a vectored write to a TLS stream into fewer records.
//!
//! Neither pingora-boringssl's `boring_tokio` nor `tokio-openssl` implements vectored writes,
//! so tokio's default [`AsyncWrite::poll_write_vectored`] hands only the first non-empty
//! slice to `SSL_write`. Each slice then costs its own TLS record, `SSL_write` and usually
//! socket write on this side, and its own `SSL_read` on the peer. h2 writes every DATA frame
//! of 256 bytes or more as two slices: its buffered frames, ending with the frame head topped
//! up to 256 bytes from the payload, and the rest of the payload. The HTTP/1.1 chunked writer
//! writes each chunk as three: size line, data and CRLF.
//!
//! Coalescing only pays when the slices fit in fewer records together than apart. A DATA
//! frame with a payload of up to 16,375 bytes goes out in one record instead of two, but a
//! full 16 KiB frame, 16,393 bytes with its head, takes two either way and is not copied.

// TODO: upstream a vectored write to tokio-openssl and to boring's tokio-boring (which
// `boring_tokio` reimplements), then remove this module.
// `without_write_coalescing_each_slice_goes_out_in_its_own_record` starts failing once the
// inner stream writes a vectored write's slices into fewer records.

use std::cell::Cell;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

/// The most plaintext one TLS record carries, and the most BoringSSL's `SSL_write` takes in
/// one call in partial-write mode; OpenSSL may take more. A session that negotiated smaller
/// records can take less; see [`WriteCoalescer::record_len`].
const MAX_RECORD_PLAINTEXT: usize = 16 * 1024;

/// Number of clipped or multi-slice writes at a reduced [`WriteCoalescer::record_len`]
/// before probing whether the stream accepts larger records again.
///
/// Exceeds the 33 writes a 16 KiB chunk needs at 512-byte records so a genuine small-record
/// session does not re-probe mid-chunk, and doubles after each probe that does not show growth.
/// A write that shows the stream took a whole record larger than the estimate makes the next
/// suitable write a probe instead, since the limit may be larger still.
const INITIAL_PROBE_INTERVAL: u16 = 64;

const MIN_SCRATCH_CAPACITY: usize = 512;
const SCRATCH_CLASSES: usize =
    (MAX_RECORD_PLAINTEXT.ilog2() - MIN_SCRATCH_CAPACITY.ilog2() + 1) as usize;

thread_local! {
    /// One scratch buffer per power-of-two capacity from 512 bytes through 16 KiB.
    /// A blocked write can pin its buffer, so larger buffers stay available for larger writes.
    static SCRATCH: [Cell<Vec<u8>>; SCRATCH_CLASSES] =
        const { [const { Cell::new(Vec::new()) }; SCRATCH_CLASSES] };
}

/// Selects the smallest scratch capacity that can hold a coalesced prefix.
fn scratch_class(len: usize) -> (usize, usize) {
    let capacity = len.max(MIN_SCRATCH_CAPACITY).next_power_of_two();
    let index = (capacity.ilog2() - MIN_SCRATCH_CAPACITY.ilog2()) as usize;
    (index, capacity)
}

fn take_scratch(len: usize) -> Vec<u8> {
    let (index, capacity) = scratch_class(len);
    let buf = SCRATCH
        .try_with(|slots| slots[index].take())
        .unwrap_or_default();
    if buf.capacity() == 0 {
        Vec::with_capacity(capacity)
    } else {
        buf
    }
}

fn return_scratch(mut buf: Vec<u8>) {
    let (index, _) = scratch_class(buf.len());
    buf.clear();
    let _ = SCRATCH.try_with(|slots| slots[index].set(buf));
}

/// Copies the slices of a vectored write into one buffer, up to one TLS record, when that
/// saves a record, and writes the buffer with a single `SSL_write`. Otherwise it passes the
/// first non-empty slice through uncopied.
///
/// A TLS stream that returns `Pending` may already have sealed the bytes it was given into
/// a record, so the retry must offer the same bytes and, unless the context sets
/// `SSL_MODE_ACCEPT_MOVING_WRITE_BUFFER`, from the same address. The coalescer keeps a
/// coalesced buffer until the TLS stream accepts it and offers that same buffer on the
/// retry, and passes a slice it passed through before through again. A retry whose slices
/// no longer start with the bytes of a coalesced buffer fails rather than reporting stale
/// bytes as written.
pub(super) struct WriteCoalescer {
    /// The coalesced bytes of a write the TLS stream returned `Pending` for, and empty
    /// otherwise, so an idle connection holds no buffer.
    pending: Vec<u8>,
    /// The most plaintext the TLS stream is assumed to take in one write:
    /// [`MAX_RECORD_PLAINTEXT`], or less after a short coalesced write. A larger write the
    /// stream takes in one record raises the estimate to that record's size, which is all the
    /// write shows about the limit.
    record_len: u16,
    /// Multi-slice writes that reached or could have exceeded the current record limit.
    writes_toward_probe: u16,
    /// Threshold for probing a larger record size. Doubles when a probe gives no evidence
    /// of growth, and is zero after a write raises the estimate, so the next suitable write
    /// probes.
    probe_interval: u16,
    /// Whether the TLS stream returned `Pending` for a slice passed through uncopied. Its
    /// retry is passed through too, from the caller's buffer, rather than copied to a new one.
    passthrough_pending: bool,
}

impl Default for WriteCoalescer {
    fn default() -> Self {
        WriteCoalescer {
            pending: Vec::new(),
            record_len: MAX_RECORD_PLAINTEXT as u16,
            writes_toward_probe: 0,
            probe_interval: 0,
            passthrough_pending: false,
        }
    }
}

impl WriteCoalescer {
    /// Restores `record_len` to [`MAX_RECORD_PLAINTEXT`] and clears probe state.
    fn reset_record_len(&mut self) {
        self.record_len = MAX_RECORD_PLAINTEXT as u16;
        self.writes_toward_probe = 0;
        self.probe_interval = 0;
    }

    /// Raises `record_len` to `written`, the plaintext of one record the stream took whole.
    /// The limit may be larger still, so the next suitable write probes again.
    fn raise_record_len(&mut self, written: usize) {
        if written >= MAX_RECORD_PLAINTEXT {
            self.reset_record_len();
            return;
        }
        self.record_len = written as u16;
        self.writes_toward_probe = 0;
        self.probe_interval = 0;
    }

    /// Updates the record estimate and probe schedule after a coalesced write completes.
    fn observe_coalesced_write(&mut self, attempted: usize, written: usize, retry: bool) {
        let current = usize::from(self.record_len);
        let grew = written > current && can_infer_record_growth(retry);
        let short = (1..attempted).contains(&written);
        if grew && !short {
            self.raise_record_len(written);
            return;
        }
        if short && (written < current || grew) {
            self.record_len = written as u16;
        }
        if attempted > current || usize::from(self.record_len) != current {
            self.writes_toward_probe = 0;
            self.probe_interval = if grew || self.probe_interval == 0 {
                INITIAL_PROBE_INTERVAL
            } else {
                self.probe_interval.saturating_mul(2)
            };
        } else if current < MAX_RECORD_PLAINTEXT && written == current {
            self.writes_toward_probe = self.writes_toward_probe.saturating_add(1);
        }
    }

    /// Selects a coalesced prefix, giving a due probe first use of a suitable write.
    fn coalesced_len(&self, first: usize, total: usize) -> Option<usize> {
        if self.passthrough_pending {
            return None;
        }
        let current = usize::from(self.record_len);
        let saves = saves_a_record(first, total, current);
        if current < MAX_RECORD_PLAINTEXT
            && self.writes_toward_probe >= self.probe_interval
            && total > current
        {
            let probe = (current * 2).min(MAX_RECORD_PLAINTEXT);
            // The stream writes what fits in one record and leaves the rest, so a probe takes
            // no more records than a coalesced write of `current` bytes would. A write that
            // saves a record at `current` can carry the probe even when records of the probe's
            // size would save none, as with a full-size h2 DATA frame, and a short probe shows
            // the limit itself.
            return (saves || saves_a_record(first, total, probe)).then_some(total.min(probe));
        }
        saves.then_some(total.min(current))
    }

    /// Writes a prefix of `bufs` to `tls` and returns how many bytes of `bufs` it wrote.
    pub(super) fn poll_write_vectored<W: AsyncWrite + ?Sized>(
        &mut self,
        mut tls: Pin<&mut W>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let retry = !self.pending.is_empty();
        let buf = if !retry {
            let total: usize = bufs
                .iter()
                .fold(0usize, |acc, buf| acc.saturating_add(buf.len()));
            let first = bufs
                .iter()
                .find(|buf| !buf.is_empty())
                .map_or(&[][..], |buf| &**buf);
            let Some(len) = self.coalesced_len(first.len(), total) else {
                let retry = self.passthrough_pending;
                let result = tls.as_mut().poll_write(cx, first);
                self.passthrough_pending = result.is_pending();
                let current = usize::from(self.record_len);
                if let Poll::Ready(Ok(n)) = result {
                    if current < MAX_RECORD_PLAINTEXT {
                        if n > current && can_infer_record_growth(retry) {
                            self.raise_record_len(n);
                        } else if n > 0 && first.len() < total && total > current {
                            self.writes_toward_probe = self.writes_toward_probe.saturating_add(1);
                        }
                    }
                }
                return result;
            };
            let mut scratch = take_scratch(len);
            for slice in bufs {
                let remaining = len - scratch.len();
                if remaining == 0 {
                    break;
                }
                let take = slice.len().min(remaining);
                scratch.extend_from_slice(&slice[..take]);
            }
            scratch
        } else {
            if !starts_with(bufs, &self.pending) {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "TLS write retried without the bytes of the pending write",
                )));
            }
            std::mem::take(&mut self.pending)
        };
        let result = tls.poll_write(cx, &buf);
        match &result {
            Poll::Ready(written) => {
                if let Ok(n) = written {
                    self.observe_coalesced_write(buf.len(), *n, retry);
                }
                return_scratch(buf);
            }
            Poll::Pending => {
                // Moving the `Vec` keeps its heap allocation at the same address for the
                // retry, as required when `SSL_MODE_ACCEPT_MOVING_WRITE_BUFFER` is unset.
                self.pending = buf;
            }
        }
        result
    }
}

impl std::fmt::Debug for WriteCoalescer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteCoalescer")
            .field("pending", &self.pending.len())
            .field("passthrough_pending", &self.passthrough_pending)
            .field("record_len", &self.record_len)
            .finish()
    }
}

/// Whether writing `total` bytes at once takes fewer records of `record_len` than writing
/// the `first` slice alone and the rest after it. When it does not, coalescing only costs a
/// copy.
fn saves_a_record(first: usize, total: usize, record_len: usize) -> bool {
    let records = |len: usize| len.div_ceil(record_len);
    first < total && records(total) < 1 + records(total - first)
}

/// In partial-write mode, BoringSSL returns after finishing the pending record. OpenSSL
/// can write a second record on the same retry, so its aggregate cannot raise the estimate.
fn can_infer_record_growth(retry: bool) -> bool {
    !retry || cfg!(feature = "boringssl")
}

/// Whether the concatenation of `bufs` starts with `prefix`.
fn starts_with(bufs: &[IoSlice<'_>], mut prefix: &[u8]) -> bool {
    for buf in bufs {
        if prefix.is_empty() {
            break;
        }
        let n = buf.len().min(prefix.len());
        if buf[..n] != prefix[..n] {
            return false;
        }
        prefix = &prefix[n..];
    }
    prefix.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records each write it is given and accepts it whole, or returns `Pending` for the
    /// next `pending` writes, as a TLS stream does when its socket is full. Like BoringSSL's
    /// `SSL_write` in partial-write mode, it accepts at most one record, of `record_len` if set.
    #[derive(Default)]
    struct Recorder {
        writes: Vec<(*const u8, Vec<u8>)>,
        pending: usize,
        record_len: Option<usize>,
    }

    impl Recorder {
        fn record_len(&self) -> usize {
            self.record_len.unwrap_or(MAX_RECORD_PLAINTEXT)
        }
    }

    impl AsyncWrite for Recorder {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            this.writes.push((buf.as_ptr(), buf.to_vec()));
            if this.pending > 0 {
                this.pending -= 1;
                return Poll::Pending;
            }
            Poll::Ready(Ok(buf.len().min(this.record_len())))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_once(
        coalescer: &mut WriteCoalescer,
        tls: &mut Recorder,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        coalescer.poll_write_vectored(Pin::new(tls), &mut cx, bufs)
    }

    /// A frame head topped up to 256 bytes, as h2 buffers it, and the payload after it.
    fn frame(payload: usize) -> (Vec<u8>, Vec<u8>) {
        let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(256 + payload).collect();
        let (head, rest) = bytes.split_at(256);
        (head.to_vec(), rest.to_vec())
    }

    /// Writes all of `slices` and returns the length of each write offered to the stream.
    fn write_all(
        coalescer: &mut WriteCoalescer,
        tls: &mut Recorder,
        slices: &[&[u8]],
    ) -> Vec<usize> {
        let before = tls.writes.len();
        let mut bufs: Vec<IoSlice> = slices.iter().map(|slice| IoSlice::new(slice)).collect();
        let mut bufs = &mut bufs[..];
        while !bufs.is_empty() {
            let Poll::Ready(Ok(n)) = poll_once(coalescer, tls, bufs) else {
                panic!("the recorder accepts every write");
            };
            IoSlice::advance_slices(&mut bufs, n);
        }
        tls.writes[before..]
            .iter()
            .map(|(_, bytes)| bytes.len())
            .collect()
    }

    #[test]
    fn frame_head_and_payload_go_out_in_one_write() {
        let (head, payload) = frame(4096);
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        let written = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&head), IoSlice::new(&payload)],
        );

        assert!(matches!(written, Poll::Ready(Ok(4352))));
        assert_eq!(tls.writes.len(), 1);
        assert_eq!(tls.writes[0].1, [head, payload].concat());
        assert_eq!(
            coalescer.pending.capacity(),
            0,
            "no buffer outlives the write"
        );
    }

    #[test]
    fn coalesced_write_stops_at_one_record() {
        let (head, payload) = frame(20_000);
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        let written = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&head), IoSlice::new(&payload)],
        );

        assert!(matches!(written, Poll::Ready(Ok(MAX_RECORD_PLAINTEXT))));
        let all = [head, payload].concat();
        assert_eq!(tls.writes[0].1, all[..MAX_RECORD_PLAINTEXT]);
    }

    /// A 64 KiB DATA frame is 65,545 bytes with its head, five records whether or not the
    /// head is coalesced, so the head goes out uncopied.
    #[test]
    fn head_goes_alone_when_coalescing_saves_no_record() {
        let (head, payload) = frame(65_289);
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        let written = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&head), IoSlice::new(&payload)],
        );

        assert!(matches!(written, Poll::Ready(Ok(256))));
        assert_eq!(tls.writes[0].0, head.as_ptr());
    }

    #[test]
    fn single_slice_passes_through_uncopied() {
        let buf = vec![7u8; 300];
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        let written = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&[]), IoSlice::new(&buf)],
        );

        assert!(matches!(written, Poll::Ready(Ok(300))));
        assert_eq!(tls.writes[0].0, buf.as_ptr());
    }

    #[test]
    fn retry_after_pending_offers_the_same_bytes_from_the_same_address() {
        let (head, payload) = frame(4096);
        let bufs = [IoSlice::new(&head), IoSlice::new(&payload)];
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            pending: 1,
            ..Recorder::default()
        };

        assert!(poll_once(&mut coalescer, &mut tls, &bufs).is_pending());
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &bufs),
            Poll::Ready(Ok(4352))
        ));

        let [(first_ptr, first), (retry_ptr, retry)] = &tls.writes[..] else {
            panic!("expected a write and its retry: {:?}", tls.writes.len());
        };
        assert_eq!(retry_ptr, first_ptr);
        assert_eq!(retry, first);
        assert_eq!(
            coalescer.pending.capacity(),
            0,
            "no buffer outlives the write"
        );
    }

    /// h2 keeps buffering frames while a write of its buffer is `Pending`, so the retry can
    /// offer a longer buffer at the same address with a payload slice after it.
    #[test]
    fn retry_of_a_slice_passed_through_is_passed_through_from_the_same_address() {
        let (frames, payload) = frame(4096);
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            pending: 1,
            ..Recorder::default()
        };
        assert!(poll_once(&mut coalescer, &mut tls, &[IoSlice::new(&frames[..100])]).is_pending());

        let retry = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&frames), IoSlice::new(&payload)],
        );

        assert!(matches!(retry, Poll::Ready(Ok(256))));
        assert_eq!(tls.writes[1].0, frames.as_ptr());
    }

    #[test]
    fn retry_with_other_bytes_fails_instead_of_writing_stale_ones() {
        let (head, payload) = frame(4096);
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            pending: 1,
            ..Recorder::default()
        };
        assert!(poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&head), IoSlice::new(&payload)]
        )
        .is_pending());

        let changed = vec![0u8; payload.len()];
        let retry = poll_once(
            &mut coalescer,
            &mut tls,
            &[IoSlice::new(&head), IoSlice::new(&changed)],
        );

        assert!(matches!(retry, Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::InvalidInput));
        assert_eq!(tls.writes.len(), 1, "the stale bytes are not offered again");
    }

    /// After `set_max_send_fragment`, or on an OpenSSL server that honours a client's
    /// `max_fragment_length`, a session's records can be as small as 512 bytes, and
    /// BoringSSL's `SSL_write` then takes one of them per call. An HTTP/1.1 chunk keeps two
    /// slices, its data and CRLF, until the last write, so the coalescer must not copy the
    /// rest of the chunk on every one of those writes.
    #[test]
    fn copies_at_most_one_record_after_the_stream_takes_smaller_records() {
        let (size_line, data, crlf) = (b"4000\r\n".to_vec(), vec![3; 16 * 1024], b"\r\n".to_vec());
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            record_len: Some(512),
            ..Recorder::default()
        };

        let mut bufs = [
            IoSlice::new(&size_line),
            IoSlice::new(&data),
            IoSlice::new(&crlf),
        ];
        let mut bufs = &mut bufs[..];
        while !bufs.is_empty() {
            let Poll::Ready(Ok(n)) = poll_once(&mut coalescer, &mut tls, bufs) else {
                panic!("the recorder accepts every write");
            };
            IoSlice::advance_slices(&mut bufs, n);
        }

        let accepted: Vec<u8> = tls
            .writes
            .iter()
            .flat_map(|(_, bytes)| &bytes[..bytes.len().min(512)])
            .copied()
            .collect();
        assert_eq!(accepted, [&size_line[..], &data, &crlf].concat());
        let caller = [&size_line[..], &data, &crlf];
        let copied: usize = tls
            .writes
            .iter()
            .filter(|(ptr, _)| !caller.iter().any(|buf| buf.as_ptr_range().contains(ptr)))
            .map(|(_, bytes)| bytes.len())
            .sum();
        assert!(
            copied <= MAX_RECORD_PLAINTEXT + 512,
            "copied {copied} bytes"
        );
    }

    #[test]
    fn saves_a_record_only_when_the_tail_spills_past_the_head() {
        const R: usize = MAX_RECORD_PLAINTEXT;
        assert!(saves_a_record(256, 256 + 4096, R));
        assert!(saves_a_record(256, 2 * R, R));
        assert!(!saves_a_record(256, 256 + 65_289, R));
        assert!(!saves_a_record(300, 300, R));
        assert!(!saves_a_record(R, R + 10, R));
        // 512-byte records: a 256-byte head plus a 4 KiB payload takes 9 records either way.
        assert!(!saves_a_record(256, 256 + 4096, 512));
        assert!(saves_a_record(6, 8, 512));
    }

    #[test]
    fn sequential_coalesced_writes_reuse_the_scratch_buffer() {
        let (head, payload) = frame(4096);
        let bufs = [IoSlice::new(&head), IoSlice::new(&payload)];
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &bufs),
            Poll::Ready(Ok(4352))
        ));
        SCRATCH.with(|slots| {
            let (index, _) = scratch_class(4352);
            let cached = slots[index].take();
            assert_eq!(
                cached.as_ptr(),
                tls.writes[0].0,
                "the thread-local cache must hold the first write's allocation"
            );
            slots[index].set(cached);
        });
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &bufs),
            Poll::Ready(Ok(4352))
        ));

        assert_eq!(tls.writes.len(), 2);
        assert_eq!(
            tls.writes[0].0, tls.writes[1].0,
            "second coalesced write must reuse the thread-local scratch allocation"
        );
        assert_eq!(coalescer.pending.capacity(), 0);
    }

    #[test]
    fn blocked_small_write_reuses_a_right_sized_buffer() {
        let (head, large) = frame(13000);
        let small = [1; 16];
        let large = [IoSlice::new(&head), IoSlice::new(&large)];
        let small = [IoSlice::new(&head), IoSlice::new(&small)];
        let (mut coalescer, mut tls) = (WriteCoalescer::default(), Recorder::default());

        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &large),
            Poll::Ready(Ok(13256))
        ));
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &small),
            Poll::Ready(Ok(272))
        ));

        tls.pending = 1;
        assert!(poll_once(&mut coalescer, &mut tls, &small).is_pending());
        assert_eq!(tls.writes[1].0, tls.writes[2].0);
        assert!(coalescer.pending.capacity() <= 512);

        let mut other = WriteCoalescer::default();
        assert!(matches!(
            poll_once(&mut other, &mut tls, &large),
            Poll::Ready(Ok(13256))
        ));
        assert_eq!(tls.writes[0].0, tls.writes[3].0);
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, &small),
            Poll::Ready(Ok(272))
        ));
        assert_eq!(tls.writes[2].0, tls.writes[4].0);
    }

    #[test]
    fn pending_coalesced_write_does_not_block_other_coalescers_on_the_same_thread() {
        let (head_a, payload_a) = frame(4096);
        let (head_b, payload_b) = frame(1024);
        let bufs_a = [IoSlice::new(&head_a), IoSlice::new(&payload_a)];
        let bufs_b = [IoSlice::new(&head_b), IoSlice::new(&payload_b)];

        let mut coalescer_a = WriteCoalescer::default();
        let mut tls_a = Recorder {
            pending: 1,
            ..Recorder::default()
        };
        let mut coalescer_b = WriteCoalescer::default();
        let mut tls_b = Recorder::default();

        assert!(poll_once(&mut coalescer_a, &mut tls_a, &bufs_a).is_pending());
        assert!(matches!(
            poll_once(&mut coalescer_b, &mut tls_b, &bufs_b),
            Poll::Ready(Ok(1280))
        ));
        assert!(matches!(
            poll_once(&mut coalescer_a, &mut tls_a, &bufs_a),
            Poll::Ready(Ok(4352))
        ));

        assert_eq!(tls_a.writes[0].0, tls_a.writes[1].0);
        assert_eq!(tls_a.writes[1].1, [head_a, payload_a].concat());
        assert_eq!(tls_b.writes[0].1, [head_b, payload_b].concat());
        assert_eq!(coalescer_a.pending.capacity(), 0);
        assert_eq!(coalescer_b.pending.capacity(), 0);
    }

    /// A single transient short write (such as an early-data boundary) shrinks `record_len`
    /// immediately. Each larger write the stream then takes whole raises it to that write's
    /// size, and the probe that follows lets the next frame go out in one write again.
    #[test]
    fn transient_short_write_recovers_through_larger_writes() {
        let (head, payload) = frame(4096);
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            record_len: Some(17),
            ..Recorder::default()
        };

        let mut bufs = [IoSlice::new(&head), IoSlice::new(&payload)];
        let mut slice = &mut bufs[..];
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, slice),
            Poll::Ready(Ok(17))
        ));
        assert_eq!(coalescer.record_len, 17);
        IoSlice::advance_slices(&mut slice, 17);

        // Stream returns to full 16 KiB records. The rest of the head (239 B) and then the
        // payload pass through, and each shows only that the limit is at least its own size.
        tls.record_len = None;
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, slice),
            Poll::Ready(Ok(239))
        ));
        assert_eq!(coalescer.record_len, 239);
        IoSlice::advance_slices(&mut slice, 239);
        assert!(matches!(
            poll_once(&mut coalescer, &mut tls, slice),
            Poll::Ready(Ok(4096))
        ));
        assert_eq!(coalescer.record_len, 4096);
        assert_eq!(
            tls.writes[2].0,
            payload.as_ptr(),
            "the payload is not copied"
        );

        // The next frame probes past 4096 bytes and goes out in one write.
        assert_eq!(
            write_all(&mut coalescer, &mut tls, &[&head, &payload]),
            [4352]
        );
        assert_eq!(coalescer.record_len, 4352);
    }

    /// Even when no subsequent slice is larger than the reduced `record_len`, probing
    /// restores coalescing once the transient limit clears, and larger frames then probe
    /// further.
    #[test]
    fn transient_short_write_recovers_via_probes_when_slices_stay_small() {
        let (head, payload) = frame(512);
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            record_len: Some(512),
            ..Recorder::default()
        };

        // One transient short write shrinks `record_len` to 512.
        assert!(matches!(
            poll_once(
                &mut coalescer,
                &mut tls,
                &[IoSlice::new(&head), IoSlice::new(&payload)]
            ),
            Poll::Ready(Ok(512))
        ));
        assert_eq!(coalescer.record_len, 512);

        // Stream returns to full records, but every frame is [256 B, 512 B] so no single
        // passthrough slice exceeds 512 B.
        tls.record_len = None;
        for _ in 0..usize::from(INITIAL_PROBE_INTERVAL) + 2 {
            let mut bufs = [IoSlice::new(&head), IoSlice::new(&payload)];
            let mut slice = &mut bufs[..];
            while !slice.is_empty() {
                let Poll::Ready(Ok(n)) = poll_once(&mut coalescer, &mut tls, slice) else {
                    panic!("the recorder accepts every write");
                };
                IoSlice::advance_slices(&mut slice, n);
            }
        }
        // The probe that went out whole was a 768-byte frame, the most the stream has shown
        // it takes in one record.
        assert_eq!(coalescer.record_len, 768);

        // A larger frame probes at twice that, and the payload's rest, taken whole, raises
        // the estimate again. The next frame's probe then fits the whole frame.
        let (big_head, big_payload) = frame(4096);
        let big: &[&[u8]] = &[&big_head, &big_payload];
        assert_eq!(write_all(&mut coalescer, &mut tls, big), [1536, 2816]);
        assert_eq!(write_all(&mut coalescer, &mut tls, big), [4352]);
        assert_eq!(coalescer.record_len, 4352);
    }

    /// Learns a 12 KiB record limit from a short coalesced write.
    fn coalescer_at_12_kib(tls: &mut Recorder) -> WriteCoalescer {
        let (head, payload) = frame(13_000);
        let mut coalescer = WriteCoalescer::default();
        tls.record_len = Some(12 * 1024);
        assert_eq!(
            write_all(&mut coalescer, tls, &[&head, &payload]),
            [13_256, 968]
        );
        assert_eq!(coalescer.record_len, 12 * 1024);
        coalescer
    }

    /// When the limit grows to less than a full record, the probe of a full-size h2 DATA
    /// frame is cut short at the new limit, and later frames coalesce up to it.
    #[test]
    fn probe_cut_short_by_a_larger_limit_raises_the_estimate_to_it() {
        let (head, payload) = frame(16 * 1024 + 9 - 256);
        let full: &[&[u8]] = &[&head, &payload];
        let mut tls = Recorder::default();
        let mut coalescer = coalescer_at_12_kib(&mut tls);
        for _ in 0..INITIAL_PROBE_INTERVAL {
            assert_eq!(write_all(&mut coalescer, &mut tls, full), [12 * 1024, 4105]);
        }

        tls.record_len = Some(12 * 1024 + 1);
        // The due probe offers a full record.
        assert_eq!(write_all(&mut coalescer, &mut tls, full), [16 * 1024, 4104]);
        assert_eq!(usize::from(coalescer.record_len), 12 * 1024 + 1);
        for _ in 0..3 {
            assert_eq!(
                write_all(&mut coalescer, &mut tls, full),
                [12 * 1024 + 1, 4104]
            );
        }
    }

    /// A slice the stream takes whole raises the estimate to the slice's size, not to a full
    /// record, so full-size h2 DATA frames keep coalescing when the limit grows part of the
    /// way.
    #[test]
    fn passthrough_write_raises_the_estimate_to_its_size() {
        let (head, payload) = frame(16 * 1024 + 9 - 256);
        let full: &[&[u8]] = &[&head, &payload];
        let mut tls = Recorder::default();
        let mut coalescer = coalescer_at_12_kib(&mut tls);

        tls.record_len = Some(14 * 1024);
        let scalar = [4; 16 * 1024];
        assert_eq!(
            write_all(&mut coalescer, &mut tls, &[&scalar]),
            [16 * 1024, 2048]
        );
        assert_eq!(usize::from(coalescer.record_len), 14 * 1024);

        // The raise makes the next frame a probe, which the limit cuts short.
        assert_eq!(write_all(&mut coalescer, &mut tls, full), [16 * 1024, 2057]);
        assert_eq!(write_all(&mut coalescer, &mut tls, full), [14 * 1024, 2057]);
        assert_eq!(usize::from(coalescer.record_len), 14 * 1024);
    }

    /// A session that genuinely uses smaller records backs off probing exponentially so
    /// excess probe copies stay bounded.
    #[test]
    fn genuine_small_record_session_backs_off_probing() {
        let (head, payload) = frame(600);
        let mut coalescer = WriteCoalescer::default();
        let mut tls = Recorder {
            record_len: Some(512),
            ..Recorder::default()
        };

        for _ in 0..300 {
            let mut bufs = [IoSlice::new(&head), IoSlice::new(&payload)];
            let mut slice = &mut bufs[..];
            while !slice.is_empty() {
                let Poll::Ready(Ok(n)) = poll_once(&mut coalescer, &mut tls, slice) else {
                    panic!("the recorder accepts every write");
                };
                IoSlice::advance_slices(&mut slice, n);
            }
        }

        assert_eq!(coalescer.record_len, 512);
        assert!(
            coalescer.probe_interval >= INITIAL_PROBE_INTERVAL * 4,
            "probe_interval should have backed off: {}",
            coalescer.probe_interval
        );
        // Only a handful of probes should have attempted more than 512 bytes.
        let oversized_writes = tls.writes.iter().filter(|(_, b)| b.len() > 512).count();
        assert!(
            oversized_writes <= 4,
            "expected <= 4 oversized probe writes across 300 frames, got {oversized_writes}"
        );
    }
}
