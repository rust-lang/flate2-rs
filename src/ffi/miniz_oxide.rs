//! Implementation for `miniz_oxide` rust backend.

use alloc::boxed::Box;
use core::convert::TryInto;
use core::fmt;

use ::miniz_oxide::deflate::core::{CompressorOxide, TDEFLFlush, TDEFLStatus};
use ::miniz_oxide::inflate::stream::{FullReset, InflateState};
pub use ::miniz_oxide::*;

pub const MZ_NO_FLUSH: isize = MZFlush::None as isize;
pub const MZ_PARTIAL_FLUSH: isize = MZFlush::Partial as isize;
pub const MZ_SYNC_FLUSH: isize = MZFlush::Sync as isize;
pub const MZ_FULL_FLUSH: isize = MZFlush::Full as isize;
pub const MZ_FINISH: isize = MZFlush::Finish as isize;

use super::*;
use crate::mem;

// miniz_oxide doesn't provide any error messages (yet?)
#[derive(Clone, Default)]
pub struct ErrorMessage;

impl ErrorMessage {
    pub fn get(&self) -> Option<&str> {
        None
    }
}

fn format_from_bool(zlib_header: bool) -> DataFormat {
    if zlib_header {
        DataFormat::Zlib
    } else {
        DataFormat::Raw
    }
}

pub struct Inflate {
    inner: Box<InflateState>,
    total_in: u64,
    total_out: u64,
}

impl fmt::Debug for Inflate {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "miniz_oxide inflate internal state. total_in: {}, total_out: {}",
            self.total_in, self.total_out,
        )
    }
}

impl From<FlushDecompress> for MZFlush {
    fn from(value: FlushDecompress) -> Self {
        match value {
            FlushDecompress::None => Self::None,
            FlushDecompress::Sync => Self::Sync,
            FlushDecompress::Finish => Self::Finish,
        }
    }
}

impl InflateBackend for Inflate {
    fn make(zlib_header: bool, _window_bits: u8) -> Self {
        let format = format_from_bool(zlib_header);

        Inflate {
            inner: InflateState::new_boxed(format),
            total_in: 0,
            total_out: 0,
        }
    }

    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        let mz_flush = flush.into();
        let res = inflate::stream::inflate(&mut self.inner, input, output, mz_flush);
        self.total_in += res.bytes_consumed as u64;
        self.total_out += res.bytes_written as u64;

        match res.status {
            Ok(status) => match status {
                MZStatus::Ok => Ok(Status::Ok),
                MZStatus::StreamEnd => Ok(Status::StreamEnd),
                MZStatus::NeedDict => {
                    mem::decompress_need_dict(self.inner.decompressor().adler32().unwrap_or(0))
                }
            },
            Err(status) => match status {
                MZError::Buf => Ok(Status::BufError),
                _ => mem::decompress_failed(ErrorMessage),
            },
        }
    }

    fn reset(&mut self, zlib_header: bool) {
        self.inner
            .reset_as(FullReset(format_from_bool(zlib_header)));
        self.total_in = 0;
        self.total_out = 0;
    }
}

impl Backend for Inflate {
    #[inline]
    fn total_in(&self) -> u64 {
        self.total_in
    }

    #[inline]
    fn total_out(&self) -> u64 {
        self.total_out
    }
}

pub struct Deflate {
    inner: Box<CompressorOxide>,
    total_in: u64,
    total_out: u64,
    /// When an explicit flush (`Partial`, `Sync`, or `Full`) fills the caller's
    /// output buffer, `CompressorOxide` may still hold remaining bytes of that
    /// flush in its internal buffer. Remembering the flush mode lets a retry
    /// drain those bytes without emitting a second flush marker.
    pending_flush: Option<FlushCompress>,
}

impl fmt::Debug for Deflate {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "miniz_oxide deflate internal state. total_in: {}, total_out: {}",
            self.total_in, self.total_out,
        )
    }
}

impl From<FlushCompress> for MZFlush {
    fn from(value: FlushCompress) -> Self {
        match value {
            FlushCompress::None => Self::None,
            FlushCompress::Partial => Self::Partial,
            FlushCompress::Sync => Self::Sync,
            FlushCompress::Full => Self::Full,
            FlushCompress::Finish => Self::Finish,
        }
    }
}

impl Deflate {
    fn finish_result(
        &mut self,
        bytes_consumed: usize,
        bytes_written: usize,
        status: Result<Status, ErrorMessage>,
    ) -> Result<Status, CompressError> {
        self.total_in += bytes_consumed as u64;
        self.total_out += bytes_written as u64;
        match status {
            Ok(status) => Ok(status),
            Err(msg) => mem::compress_failed(msg),
        }
    }

    fn compress_none(&mut self, input: &[u8], output: &mut [u8]) -> Result<Status, CompressError> {
        let mut next_in = input;
        let mut next_out = output;
        let mut bytes_consumed = 0;
        let mut bytes_written = 0;

        let status = loop {
            let (defl_status, in_bytes, out_bytes) =
                deflate::core::compress(&mut self.inner, next_in, next_out, TDEFLFlush::None);
            next_in = &next_in[in_bytes..];
            next_out = &mut next_out[out_bytes..];
            bytes_consumed += in_bytes;
            bytes_written += out_bytes;

            match defl_status {
                TDEFLStatus::BadParam | TDEFLStatus::PutBufFailed => break Err(ErrorMessage),
                TDEFLStatus::Done => {
                    self.pending_flush = None;
                    break Ok(Status::StreamEnd);
                }
                _ => {}
            }

            if !next_out.is_empty() || in_bytes > 0 {
                self.pending_flush = None;
            }

            if next_out.is_empty() {
                break Ok(Status::Ok);
            }

            if next_in.is_empty() || (in_bytes == 0 && out_bytes == 0) {
                break if bytes_written > 0 || bytes_consumed > 0 {
                    Ok(Status::Ok)
                } else {
                    Ok(Status::BufError)
                };
            }
        };

        self.finish_result(bytes_consumed, bytes_written, status)
    }

    fn compress_explicit_flush(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        let mut next_in = input;
        let mut next_out = output;
        let mut bytes_consumed = 0;
        let mut bytes_written = 0;

        // If the previous call already generated this explicit flush and filled
        // the output buffer, only drain any remaining buffered bytes on retry
        // so we do not emit a duplicate flush marker.
        if next_in.is_empty() && self.pending_flush == Some(flush) {
            let (defl_status, in_bytes, out_bytes) =
                deflate::core::compress(&mut self.inner, &[], next_out, TDEFLFlush::None);
            next_out = &mut next_out[out_bytes..];
            bytes_consumed += in_bytes;
            bytes_written += out_bytes;

            let status = match defl_status {
                TDEFLStatus::BadParam | TDEFLStatus::PutBufFailed => Err(ErrorMessage),
                TDEFLStatus::Done => {
                    self.pending_flush = None;
                    Ok(Status::StreamEnd)
                }
                _ => {
                    if !next_out.is_empty() {
                        self.pending_flush = None;
                    }
                    Ok(Status::Ok)
                }
            };
            return self.finish_result(bytes_consumed, bytes_written, status);
        }

        // In miniz_oxide 0.9.x, `core::compress` returns immediately after
        // draining `flush_remaining` without running the requested explicit
        // flush, so `deflate::stream::deflate` can stop with spare output
        // capacity while input remains in the lookahead buffer and no flush
        // marker has been written.
        //
        // Drain any buffered output, consume `input`, and flush pending
        // lookahead/block bytes with `NoSync` (which never writes a flush
        // marker) until no pending bytes remain, then emit the requested flush.
        loop {
            let (defl_status, in_bytes, out_bytes) =
                deflate::core::compress(&mut self.inner, next_in, next_out, TDEFLFlush::NoSync);
            next_in = &next_in[in_bytes..];
            next_out = &mut next_out[out_bytes..];
            bytes_consumed += in_bytes;
            bytes_written += out_bytes;

            match defl_status {
                TDEFLStatus::BadParam | TDEFLStatus::PutBufFailed => {
                    return self.finish_result(bytes_consumed, bytes_written, Err(ErrorMessage));
                }
                TDEFLStatus::Done => {
                    self.pending_flush = None;
                    return self.finish_result(
                        bytes_consumed,
                        bytes_written,
                        Ok(Status::StreamEnd),
                    );
                }
                _ => {}
            }

            if !next_out.is_empty() || in_bytes > 0 {
                self.pending_flush = None;
            }

            if next_out.is_empty() {
                return self.finish_result(bytes_consumed, bytes_written, Ok(Status::Ok));
            }

            if in_bytes == 0 && out_bytes == 0 {
                if next_in.is_empty() {
                    break;
                }
                let status = if bytes_written > 0 || bytes_consumed > 0 {
                    Ok(Status::Ok)
                } else {
                    Ok(Status::BufError)
                };
                return self.finish_result(bytes_consumed, bytes_written, status);
            }
        }

        let tdefl_flush = TDEFLFlush::from(MZFlush::from(flush));
        let (defl_status, in_bytes, out_bytes) =
            deflate::core::compress(&mut self.inner, &[], next_out, tdefl_flush);
        next_out = &mut next_out[out_bytes..];
        bytes_consumed += in_bytes;
        bytes_written += out_bytes;

        let status = match defl_status {
            TDEFLStatus::BadParam | TDEFLStatus::PutBufFailed => Err(ErrorMessage),
            TDEFLStatus::Done => {
                self.pending_flush = None;
                Ok(Status::StreamEnd)
            }
            _ => {
                if next_out.is_empty() {
                    self.pending_flush = Some(flush);
                }
                Ok(Status::Ok)
            }
        };
        self.finish_result(bytes_consumed, bytes_written, status)
    }
}

impl DeflateBackend for Deflate {
    fn make(level: Compression, zlib_header: bool, _window_bits: u8) -> Self {
        // Check in case the integer value changes at some point. Unlike the other zlib
        // implementations, miniz_oxide actually has a compression level 10.
        debug_assert!(level.level() <= 10);

        let mut inner: Box<CompressorOxide> = Box::default();
        let format = format_from_bool(zlib_header);
        inner.set_format_and_level(format, level.level().try_into().unwrap_or(1));

        Deflate {
            inner,
            total_in: 0,
            total_out: 0,
            pending_flush: None,
        }
    }

    fn compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        if output.is_empty() {
            return Ok(Status::BufError);
        }

        if self.inner.prev_return_status() == TDEFLStatus::Done {
            return if flush == FlushCompress::Finish {
                Ok(Status::StreamEnd)
            } else {
                Ok(Status::BufError)
            };
        }

        match flush {
            FlushCompress::None => self.compress_none(input, output),
            FlushCompress::Finish => {
                self.pending_flush = None;
                let res = deflate::stream::deflate(&mut self.inner, input, output, MZFlush::Finish);
                self.total_in += res.bytes_consumed as u64;
                self.total_out += res.bytes_written as u64;

                match res.status {
                    Ok(status) => match status {
                        MZStatus::Ok => Ok(Status::Ok),
                        MZStatus::StreamEnd => Ok(Status::StreamEnd),
                        MZStatus::NeedDict => mem::compress_failed(ErrorMessage),
                    },
                    Err(status) => match status {
                        MZError::Buf => Ok(Status::BufError),
                        _ => mem::compress_failed(ErrorMessage),
                    },
                }
            }
            FlushCompress::Partial | FlushCompress::Sync | FlushCompress::Full => {
                self.compress_explicit_flush(input, output, flush)
            }
        }
    }

    fn reset(&mut self) {
        self.total_in = 0;
        self.total_out = 0;
        self.pending_flush = None;
        self.inner.reset();
    }
}

impl Backend for Deflate {
    #[inline]
    fn total_in(&self) -> u64 {
        self.total_in
    }

    #[inline]
    fn total_out(&self) -> u64 {
        self.total_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::miniz_oxide::deflate::core::compress_to_output;
    use ::miniz_oxide::inflate::{decompress_to_vec, decompress_to_vec_zlib};
    use alloc::vec;
    use alloc::vec::Vec;

    fn incompressible(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    fn reference_output(
        level: Compression,
        zlib_header: bool,
        input: &[u8],
        flush: FlushCompress,
    ) -> Vec<u8> {
        let mut c = Box::<CompressorOxide>::default();
        c.set_format_and_level(
            format_from_bool(zlib_header),
            level.level().try_into().unwrap(),
        );
        let mut out = Vec::new();
        let tdefl_flush = TDEFLFlush::from(MZFlush::from(flush));
        let (status, consumed) = compress_to_output(&mut c, input, tdefl_flush, |chunk| {
            out.extend_from_slice(chunk);
            true
        });
        assert_eq!(consumed, input.len());
        assert_eq!(
            status,
            if flush == FlushCompress::Finish {
                TDEFLStatus::Done
            } else {
                TDEFLStatus::Okay
            }
        );
        out
    }

    fn flush_with_chunk_size(
        deflate: &mut Deflate,
        mut input: &[u8],
        chunk_size: usize,
        flush: FlushCompress,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk_size];
        let limit = input.len() * 2 + 1024;
        for _ in 0..limit {
            let before_in = deflate.total_in();
            let before_out = deflate.total_out();
            let status = deflate.compress(input, &mut buf, flush).unwrap();
            let consumed = (deflate.total_in() - before_in) as usize;
            let written = (deflate.total_out() - before_out) as usize;
            input = &input[consumed..];
            out.extend_from_slice(&buf[..written]);
            if written < buf.len() || status == Status::StreamEnd {
                assert!(input.is_empty());
                assert_eq!(
                    status,
                    if flush == FlushCompress::Finish {
                        Status::StreamEnd
                    } else {
                        Status::Ok
                    }
                );
                return out;
            }
        }
        panic!(
            "flush did not terminate for chunk_size={}, flush={:?}",
            chunk_size, flush
        );
    }

    #[test]
    fn explicit_flush_matches_callback_output_even_with_tiny_buffers() {
        let data = incompressible(512);
        for zlib_header in [false, true] {
            for level in [
                Compression::none(),
                Compression::fast(),
                Compression::default(),
                Compression::best(),
            ] {
                for flush in [
                    FlushCompress::Partial,
                    FlushCompress::Sync,
                    FlushCompress::Full,
                ] {
                    let expected = reference_output(level, zlib_header, &data, flush);
                    for chunk_size in [1, 2, 4, 5, 6, 7, 64, expected.len(), expected.len() + 16] {
                        let mut d = Deflate::make(level, zlib_header, 15);
                        let actual = flush_with_chunk_size(&mut d, &data, chunk_size, flush);
                        assert_eq!(
                            actual, expected,
                            "mismatch for zlib_header={zlib_header}, level={}, flush={flush:?}, chunk_size={chunk_size}",
                            level.level()
                        );

                        // A subsequent explicit flush on the same compressor still works.
                        let second = flush_with_chunk_size(&mut d, &[], chunk_size, flush);
                        assert!(!second.is_empty());
                        let mut full = actual;
                        full.extend_from_slice(&second);
                        let tail =
                            flush_with_chunk_size(&mut d, &[], chunk_size, FlushCompress::Finish);
                        full.extend_from_slice(&tail);
                        let decoded = if zlib_header {
                            decompress_to_vec_zlib(&full).unwrap()
                        } else {
                            decompress_to_vec(&full).unwrap()
                        };
                        assert_eq!(decoded, data);
                    }
                }
            }
        }
    }

    #[test]
    fn empty_stream_explicit_flush_with_tiny_buffers() {
        for zlib_header in [false, true] {
            for flush in [
                FlushCompress::Partial,
                FlushCompress::Sync,
                FlushCompress::Full,
            ] {
                let expected = reference_output(Compression::default(), zlib_header, &[], flush);
                for chunk_size in [1, 2, 4, 5, 16] {
                    let mut d = Deflate::make(Compression::default(), zlib_header, 15);
                    let actual = flush_with_chunk_size(&mut d, &[], chunk_size, flush);
                    assert_eq!(
                        actual, expected,
                        "empty mismatch for zlib_header={zlib_header}, flush={flush:?}, chunk_size={chunk_size}"
                    );
                }
            }
        }
    }

    #[test]
    fn pending_flush_mode_transitions_and_reset() {
        let data = incompressible(512);

        // Partial flush split across a 1-byte buffer, then drained via None, then resumed with Sync.
        let mut d = Deflate::make(Compression::default(), false, 15);
        let mut one = [0u8; 1];
        let mut compressed = Vec::new();
        let st = d.compress(&data, &mut one, FlushCompress::Partial).unwrap();
        assert_eq!(st, Status::Ok);
        compressed.push(one[0]);

        // Partial None drain should keep pending Partial flush intact until drained.
        let st = d.compress(&[], &mut one, FlushCompress::None).unwrap();
        assert_eq!(st, Status::Ok);
        compressed.push(one[0]);

        // Switching to Sync must still emit a Sync marker after draining the Partial output.
        let rest = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Sync);
        compressed.extend_from_slice(&rest);
        assert!(compressed.ends_with(&[0, 0, 0xff, 0xff]));
        let tail = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Finish);
        compressed.extend_from_slice(&tail);
        assert_eq!(decompress_to_vec(&compressed).unwrap(), data);

        // Reset while a pending_flush is active must clear state cleanly.
        let mut d = Deflate::make(Compression::default(), true, 15);
        let expected = reference_output(Compression::default(), true, &data, FlushCompress::Sync);
        let mut exact = vec![0u8; expected.len()];
        let st = d.compress(&data, &mut exact, FlushCompress::Sync).unwrap();
        assert_eq!(st, Status::Ok);
        assert_eq!(exact, expected);
        assert_eq!(d.pending_flush, Some(FlushCompress::Sync));

        d.reset();
        assert_eq!(d.pending_flush, None);
        let fresh = flush_with_chunk_size(&mut d, &data, 64, FlushCompress::Sync);
        assert_eq!(fresh, expected);
    }

    #[test]
    fn none_flush_after_pending_sync_with_new_input_clears_pending_flush() {
        let data = incompressible(512);
        let expected = reference_output(Compression::default(), false, &data, FlushCompress::Sync);
        let mut d = Deflate::make(Compression::default(), false, 15);

        // Fill output with Sync marker so pending_flush == Some(Sync).
        let mut first = vec![0u8; expected.len() - 2];
        assert_eq!(
            d.compress(&data, &mut first, FlushCompress::Sync).unwrap(),
            Status::Ok
        );
        assert_eq!(d.pending_flush, Some(FlushCompress::Sync));

        // Feed new input with FlushCompress::None into a buffer large enough to drain
        // the 2 leftover bytes and consume the new input.
        let mut out = vec![0u8; 4096];
        let before_in = d.total_in();
        let before_out = d.total_out();
        assert_eq!(
            d.compress(b"more data", &mut out, FlushCompress::None)
                .unwrap(),
            Status::Ok
        );
        assert_eq!((d.total_in() - before_in) as usize, 9);
        assert_eq!(d.pending_flush, None);
        first.extend_from_slice(&out[..(d.total_out() - before_out) as usize]);

        // Now Sync must flush the new input and end with the sync marker.
        let synced = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Sync);
        first.extend_from_slice(&synced);
        assert!(first.ends_with(&[0, 0, 0xff, 0xff]));

        let tail = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Finish);
        first.extend_from_slice(&tail);
        let mut expected_plain = data;
        expected_plain.extend_from_slice(b"more data");
        assert_eq!(decompress_to_vec(&first).unwrap(), expected_plain);
    }

    #[test]
    fn explicit_flush_and_none_mid_finish_and_after_stream_end() {
        let data = incompressible(512);

        // Starting Finish into a tiny buffer leaves flush_remaining > 0 before Done.
        // Switching to Sync or None before Done must fail like stream::deflate.
        for bad_flush in [FlushCompress::Sync, FlushCompress::None] {
            let mut d = Deflate::make(Compression::default(), false, 15);
            let mut tiny = [0u8; 4];
            assert_eq!(
                d.compress(&data, &mut tiny, FlushCompress::Finish).unwrap(),
                Status::Ok
            );
            let total_in_before = d.total_in();
            let total_out_before = d.total_out();
            let mut out = [0u8; 64];
            assert!(d.compress(&[], &mut out, bad_flush).is_err());
            assert_eq!(d.total_in(), total_in_before);
            assert_eq!(d.total_out(), total_out_before);
        }

        // After StreamEnd, non-Finish flushes return BufError with no total change,
        // and Finish keeps returning StreamEnd.
        let mut d = Deflate::make(Compression::default(), false, 15);
        let _ = flush_with_chunk_size(&mut d, &data, 64, FlushCompress::Finish);
        let total_in_done = d.total_in();
        let total_out_done = d.total_out();
        let mut out = [0u8; 64];
        for flush in [
            FlushCompress::None,
            FlushCompress::Partial,
            FlushCompress::Sync,
            FlushCompress::Full,
        ] {
            assert_eq!(d.compress(&[], &mut out, flush).unwrap(), Status::BufError);
            assert_eq!(d.total_in(), total_in_done);
            assert_eq!(d.total_out(), total_out_done);
        }
        assert_eq!(
            d.compress(&[], &mut out, FlushCompress::Finish).unwrap(),
            Status::StreamEnd
        );
        assert_eq!(d.total_in(), total_in_done);
        assert_eq!(d.total_out(), total_out_done);
    }

    #[test]
    fn exact_boundary_fill_mode_switch_and_nonempty_input() {
        let data = incompressible(512);
        let expected = reference_output(Compression::default(), false, &data, FlushCompress::Sync);

        // (a) Exact-boundary Sync followed by switching to Full resets the dictionary.
        let mut d = Deflate::make(Compression::default(), false, 15);
        let mut exact = vec![0u8; expected.len()];
        assert_eq!(
            d.compress(&data, &mut exact, FlushCompress::Sync).unwrap(),
            Status::Ok
        );
        assert_eq!(exact, expected);
        assert_eq!(d.pending_flush, Some(FlushCompress::Sync));

        let full_marker = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Full);
        assert!(full_marker.ends_with(&[0, 0, 0xff, 0xff]));
        let suffix = flush_with_chunk_size(&mut d, &data, 64, FlushCompress::Finish);
        assert_eq!(decompress_to_vec(&suffix).unwrap(), data);

        // (b) Exact-boundary Sync followed by switching to Partial emits a Partial flush.
        let mut d = Deflate::make(Compression::default(), false, 15);
        let mut exact = vec![0u8; expected.len()];
        assert_eq!(
            d.compress(&data, &mut exact, FlushCompress::Sync).unwrap(),
            Status::Ok
        );
        assert_eq!(d.pending_flush, Some(FlushCompress::Sync));
        let partial = flush_with_chunk_size(&mut d, &[], 64, FlushCompress::Partial);
        assert!(!partial.is_empty());
        let mut full = exact;
        full.extend_from_slice(&partial);
        full.extend_from_slice(&flush_with_chunk_size(
            &mut d,
            &[],
            64,
            FlushCompress::Finish,
        ));
        assert_eq!(decompress_to_vec(&full).unwrap(), data);

        // (c) Exact-boundary Sync followed by non-empty input with Sync flushes new input.
        let mut d = Deflate::make(Compression::default(), false, 15);
        let mut exact = vec![0u8; expected.len()];
        assert_eq!(
            d.compress(&data, &mut exact, FlushCompress::Sync).unwrap(),
            Status::Ok
        );
        assert_eq!(d.pending_flush, Some(FlushCompress::Sync));
        let second = flush_with_chunk_size(&mut d, b"second record", 64, FlushCompress::Sync);
        assert!(second.ends_with(&[0, 0, 0xff, 0xff]));
        let mut combined = exact;
        combined.extend_from_slice(&second);
        combined.extend_from_slice(&flush_with_chunk_size(
            &mut d,
            &[],
            64,
            FlushCompress::Finish,
        ));
        let mut expected_plain = data;
        expected_plain.extend_from_slice(b"second record");
        assert_eq!(decompress_to_vec(&combined).unwrap(), expected_plain);
    }
}
