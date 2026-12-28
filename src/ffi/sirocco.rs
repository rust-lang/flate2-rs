//! Implementation for the `sirocco` rust backend.
//!
//! sirocco keeps a stream's history in the caller's buffers: the decoder in
//! its output buffer, the encoder in its input buffer. flate2 hands the
//! backend fresh slices on every call, so this adapter owns those buffers,
//! decoding into its own window and copying out, and copying input into its
//! own buffer before compressing from it.

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use ::sirocco::deflate::{Encoder, Flush, Level};
use ::sirocco::inflate::{Decoder, Error};
use ::sirocco::Format;

use super::*;
use crate::mem;

pub const MZ_NO_FLUSH: isize = 0;
pub const MZ_PARTIAL_FLUSH: isize = 1;
pub const MZ_SYNC_FLUSH: isize = 2;
pub const MZ_FULL_FLUSH: isize = 3;
pub const MZ_FINISH: isize = 4;
pub const MZ_DEFAULT_WINDOW_BITS: core::ffi::c_int = 15;

/// The largest the adapter's buffers grow to, after which they are recycled
/// with `make_room`. sirocco streams fastest through 256 KiB or more.
const MAX_BUF: usize = 256 << 10;
/// Where the buffers start, so small streams stay small.
const MIN_BUF: usize = 16 << 10;
/// The most output a stream's first call decodes without the window.
const MAX_START: usize = MAX_BUF / 2;
/// Room enough for that, however much input there is.
const ROOMY: usize = 32 << 10;
/// The least of an uninitialized output to clear at first.
const MIN_CLEAR: usize = 512;

#[derive(Clone)]
pub struct ErrorMessage(&'static str);

impl ErrorMessage {
    pub fn get(&self) -> Option<&str> {
        Some(self.0)
    }
}

fn format_from_bool(zlib_header: bool) -> Format {
    if zlib_header {
        Format::Zlib
    } else {
        Format::Deflate
    }
}

fn message(e: Error) -> &'static str {
    match e {
        Error::BadData => "invalid compressed data",
        Error::ChecksumMismatch => "checksum mismatch in compressed data",
        Error::Truncated => "compressed data ended early",
        Error::PresetDictionary => "zlib stream needs a preset dictionary",
        _ => "decompression failed",
    }
}

/// Grows `buf` (zero-filled) towards `MAX_BUF` when it has no room left.
/// Returns whether it grew.
fn grow(buf: &mut Vec<u8>) -> bool {
    if buf.len() >= MAX_BUF {
        return false;
    }
    let len = (buf.len() * 2).clamp(MIN_BUF, MAX_BUF);
    buf.resize(len, 0);
    true
}

pub struct Inflate {
    /// Boxed: about 30 KiB, which flate2 would otherwise move around.
    dec: Box<Decoder>,
    /// The decoder's window: everything it has written since the last
    /// `make_room`.
    window: Vec<u8>,
    /// Decoded bytes in `window[pending..pos]` not yet handed out.
    pending: usize,
    /// The end of the decoder's output in `window`.
    pos: usize,
    /// The stream ended; once `pending == pos`, every call is `StreamEnd`.
    done: bool,
    /// A data error, which ends the stream for good, as with zlib.
    failed: Option<Error>,
    /// The stream's first bytes, consumed in calls before this one.
    header: [u8; 6],
    header_len: u8,
    total_in: u64,
    total_out: u64,
}

impl fmt::Debug for Inflate {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "sirocco inflate internal state. total_in: {}, total_out: {}",
            self.total_in, self.total_out,
        )
    }
}

impl Inflate {
    /// Keeps the stream's first bytes, for the dictionary id in a zlib header.
    fn capture_header(&mut self, consumed: &[u8]) {
        let have = self.header_len as usize;
        if have < self.header.len() {
            let n = consumed.len().min(self.header.len() - have);
            self.header[have..have + n].copy_from_slice(&consumed[..n]);
            self.header_len += n as u8;
        }
    }

    /// The DICTID of a zlib header with FDICT set, from the header bytes
    /// consumed so far followed by the `rest` of the input.
    fn dict_id(&self, rest: &[u8]) -> Option<u32> {
        let have = self.header_len as usize;
        let mut bytes = [0; 6];
        bytes[..have].copy_from_slice(&self.header[..have]);
        let n = rest.len().min(6 - have);
        bytes[have..have + n].copy_from_slice(&rest[..n]);
        (have + n == 6).then(|| u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]))
    }

    /// Decodes a whole stream straight into `output`, skipping the window,
    /// when this call has all of it. Resets the decoder if it cannot finish.
    fn try_whole(&mut self, input: &[u8], output: &mut [u8]) -> bool {
        match self.dec.decompress(input, output, true) {
            Ok(p) if p.done => {
                self.total_in += p.consumed as u64;
                self.total_out += p.output.len() as u64;
                self.done = true;
                true
            }
            // The window path reports errors and partial progress as zlib does.
            _ => {
                self.dec.reset();
                false
            }
        }
    }

    /// Decodes the start of a stream straight into `output`. Small streams
    /// mostly end there and never need the window, which otherwise gets a copy
    /// to carry on from. Returns the input consumed and the output written.
    /// On bad data, resets the decoder and returns `None`.
    fn start(&mut self, input: &[u8], output: &mut [u8]) -> Option<(usize, usize)> {
        let room = output.len().min(MAX_START);
        let Ok(p) = self.dec.decompress(input, &mut output[..room], false) else {
            self.dec.reset();
            return None;
        };
        let (consumed, written) = (p.consumed, p.output.len());
        self.done = p.done;
        if !p.done {
            while self.window.len() <= written {
                grow(&mut self.window);
            }
            self.window[..written].copy_from_slice(&output[..written]);
            self.pos = written;
            self.pending = written;
        }
        self.capture_header(&input[..consumed]);
        Some((consumed, written))
    }

    // Only the decoder needs initialized output. The window can be copied
    // straight into either kind of caller buffer.
    fn decompress_with_window<T>(
        &mut self,
        input: &[u8],
        output: &mut [T],
        mut in_pos: usize,
        mut out_pos: usize,
        copy: impl Fn(&mut [T], &[u8]),
    ) -> Result<Status, DecompressError> {
        let failure = loop {
            // Hand out what's decoded first.
            let n = (self.pos - self.pending).min(output.len() - out_pos);
            copy(
                &mut output[out_pos..out_pos + n],
                &self.window[self.pending..self.pending + n],
            );
            self.pending += n;
            out_pos += n;
            // With the output full, carry on only while nothing is waiting in the
            // window: the rest of the stream may produce no output, like the
            // final block's end or the zlib trailer.
            if self.done || (out_pos == output.len() && self.pending < self.pos) {
                break None;
            }

            if self.pos == self.window.len() && !grow(&mut self.window) {
                let dropped = self.dec.make_room(&mut self.window);
                self.pos -= dropped;
                self.pending -= dropped;
            }
            // Never tell sirocco the input has ended: a cut-off stream is
            // then a `BufError` without progress, which callers check for,
            // rather than an error that ends the stream.
            // sirocco decodes into the window from `pos` on.
            let before_out = self.dec.total_out();
            let r = self
                .dec
                .decompress(&input[in_pos..], &mut self.window, false);
            let (consumed, written, done) = match r {
                Ok(p) => (p.consumed, p.output.len(), p.done),
                Err(e) => {
                    // A failing step can write to the window before reporting the error.
                    let written = (self.dec.total_out() - before_out) as usize;
                    let n = written.min(output.len() - out_pos);
                    copy(
                        &mut output[out_pos..out_pos + n],
                        &self.window[self.pos..self.pos + n],
                    );
                    out_pos += n;
                    break Some(e);
                }
            };
            self.capture_header(&input[in_pos..in_pos + consumed]);
            in_pos += consumed;
            self.pos += written;
            self.done = done;
            if consumed == 0 && written == 0 && !done {
                // Needs more input.
                break None;
            }
        };

        // The failing decoder step can consume input without returning progress.
        self.total_in = self.dec.total_in();
        self.total_out += out_pos as u64;
        if let Some(e) = failure {
            self.failed = Some(e);
            if e == Error::PresetDictionary {
                if let Some(id) = self.dict_id(&input[in_pos..]) {
                    return mem::decompress_need_dict(id);
                }
            }
            return mem::decompress_failed(ErrorMessage(message(e)));
        }
        if self.done && self.pending == self.pos {
            Ok(Status::StreamEnd)
        } else if in_pos == 0 && out_pos == 0 {
            Ok(Status::BufError)
        } else {
            Ok(Status::Ok)
        }
    }
}

impl InflateBackend for Inflate {
    fn make(zlib_header: bool, _window_bits: u8) -> Self {
        Inflate {
            dec: Box::new(Decoder::new(format_from_bool(zlib_header))),
            window: Vec::new(),
            pending: 0,
            pos: 0,
            done: false,
            failed: None,
            header: [0; 6],
            header_len: 0,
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
        if let Some(e) = self.failed {
            return mem::decompress_failed(ErrorMessage(message(e)));
        }
        if flush == FlushDecompress::Finish
            && self.total_in == 0
            && !self.done
            && !input.is_empty()
            && !output.is_empty()
        {
            if self.try_whole(input, output) {
                return Ok(Status::StreamEnd);
            }
            return self.decompress_with_window(input, output, 0, 0, <[u8]>::copy_from_slice);
        }

        let (mut in_pos, mut out_pos) = (0, 0);
        // With little room for this much input, the stream would have to stop
        // there and carry on in the window, so decode into that from the start.
        let roomy = output.len() >= ROOMY.min(input.len().saturating_mul(2));
        if self.dec.total_in() == 0 && !self.done && !input.is_empty() && roomy {
            (in_pos, out_pos) = self.start(input, output).unwrap_or((0, 0));
        }
        self.decompress_with_window(input, output, in_pos, out_pos, <[u8]>::copy_from_slice)
    }

    fn decompress_uninit(
        &mut self,
        input: &[u8],
        output: &mut [MaybeUninit<u8>],
        flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        if let Some(e) = self.failed {
            return mem::decompress_failed(ErrorMessage(message(e)));
        }

        let (mut read, mut written) = (0, 0);
        if self.dec.total_in() == 0 && !self.done && !input.is_empty() {
            // Clear only the prefix used for direct decoding. `Finish` starts
            // over if it runs out of room, so give it everything.
            let piece = input.len().saturating_mul(8).max(MIN_CLEAR);
            if flush == FlushDecompress::Finish || piece >= output.len() {
                return self.decompress(input, initialize_buffer(output), flush);
            }
            let piece = piece.min(MAX_START);
            (read, written) = self
                .start(input, initialize_buffer(&mut output[..piece]))
                .unwrap_or((0, 0));
            if self.done {
                self.total_in = self.dec.total_in();
                self.total_out += written as u64;
                return Ok(Status::StreamEnd);
            }
        }

        self.decompress_with_window(input, output, read, written, |dst, src| {
            for (slot, &byte) in dst.iter_mut().zip(src) {
                slot.write(byte);
            }
        })
    }

    fn reset(&mut self, zlib_header: bool) {
        // Rebuilding the decoder costs about as much as decoding a tiny
        // stream; only do it when the format changes.
        let format = format_from_bool(zlib_header);
        if self.dec.format() == format {
            self.dec.reset();
        } else {
            *self.dec = Decoder::new(format);
        }
        self.pending = 0;
        self.pos = 0;
        self.done = false;
        self.failed = None;
        self.header_len = 0;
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

    fn can_read_without_input(&self) -> bool {
        self.pending < self.pos || self.done
    }
}

pub struct Deflate {
    enc: Encoder,
    /// The encoder's input: what it matches against, and what it hasn't
    /// consumed yet.
    buf: Vec<u8>,
    /// The end of the input in `buf`.
    len: usize,
    /// The flush mode to repeat without new input while output is pending.
    pending_flush: Option<Flush>,
    /// The trailer is written.
    finished: bool,
    total_in: u64,
}

impl fmt::Debug for Deflate {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(
            f,
            "sirocco deflate internal state. total_in: {}, total_out: {}",
            self.total_in,
            self.enc.total_out(),
        )
    }
}

impl From<FlushCompress> for Flush {
    fn from(value: FlushCompress) -> Self {
        match value {
            FlushCompress::None => Flush::None,
            FlushCompress::Partial => Flush::Partial,
            FlushCompress::Sync => Flush::Sync,
            FlushCompress::Full => Flush::Full,
            FlushCompress::Finish => Flush::Finish,
        }
    }
}

impl DeflateBackend for Deflate {
    fn make(level: Compression, zlib_header: bool, _window_bits: u8) -> Self {
        // flate2 allows level 10 (miniz_oxide's "uber" level); sirocco stops at 9.
        let level = Level::new(level.level().min(9) as u8);
        Deflate {
            enc: Encoder::new(format_from_bool(zlib_header), level),
            buf: Vec::new(),
            len: 0,
            pending_flush: None,
            finished: false,
            total_in: 0,
        }
    }

    fn compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        if self.finished {
            // As zlib: nothing more to say until a reset.
            return Ok(if flush == FlushCompress::Finish && input.is_empty() {
                Status::StreamEnd
            } else {
                Status::BufError
            });
        }
        if self.pending_flush == Some(Flush::Finish) && flush != FlushCompress::Finish {
            // As zlib: a stream being finished can only be finished.
            return mem::compress_failed(ErrorMessage("stream error"));
        }

        let (mut in_pos, mut out_pos) = (0, 0);
        loop {
            // Drain pending output before taking more input.
            let pending = self.pending_flush.take();
            if pending.is_none() && in_pos < input.len() {
                if self.len == self.buf.len() && !grow(&mut self.buf) {
                    self.len -= self.enc.make_room(&mut self.buf[..self.len]);
                }
                let n = (input.len() - in_pos).min(self.buf.len() - self.len);
                self.buf[self.len..self.len + n].copy_from_slice(&input[in_pos..in_pos + n]);
                self.len += n;
                in_pos += n;
            }
            // Only flush once all of this call's input is in.
            let f = match pending {
                Some(f) => f,
                None if in_pos < input.len() => Flush::None,
                None => flush.into(),
            };

            let p = self
                .enc
                .compress(&self.buf[..self.len], &mut output[out_pos..], f);
            let (written, full, done) = (p.output.len(), p.full, p.done);
            out_pos += written;
            if done {
                self.finished = true;
                break;
            }
            if full {
                self.pending_flush = Some(f);
                break;
            }
            if pending.is_some() {
                // The old flush is out; carry on with this call's request.
                continue;
            }
            if in_pos == input.len() || out_pos == output.len() {
                break;
            }
        }

        self.total_in += in_pos as u64;
        if self.finished {
            Ok(Status::StreamEnd)
        } else if in_pos == 0 && out_pos == 0 {
            Ok(Status::BufError)
        } else {
            Ok(Status::Ok)
        }
    }

    fn reset(&mut self) {
        self.enc.reset();
        self.len = 0;
        self.pending_flush = None;
        self.finished = false;
        self.total_in = 0;
    }
}

impl Backend for Deflate {
    #[inline]
    fn total_in(&self) -> u64 {
        self.total_in
    }

    #[inline]
    fn total_out(&self) -> u64 {
        self.enc.total_out()
    }

    fn can_read_without_input(&self) -> bool {
        // The read loop drains with no flush, which cannot resume Finish.
        matches!(self.pending_flush, Some(f) if f != Flush::Finish)
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_BUF, MAX_START, MIN_BUF};
    use crate::io::Write;
    use crate::{write::ZlibEncoder, Compression, Decompress, FlushDecompress, Status};
    use alloc::vec::Vec;

    #[test]
    fn checksum_error_preserves_decompression_progress() {
        let large = vec![b'a'; 3 * MIN_BUF];
        for (input, capacity) in [
            (&b"hello"[..], 5),
            (b"hello", 2),
            (b"hello", 32),
            (b"hello", 1024),
            (&large, large.len()),
        ] {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(input).unwrap();
            let mut compressed = encoder.finish().unwrap();
            *compressed.last_mut().unwrap() ^= 1;

            for flush in [FlushDecompress::None, FlushDecompress::Finish] {
                let mut decoder = Decompress::new(true);
                let mut output = Vec::with_capacity(capacity);
                let error = decoder
                    .decompress_vec(&compressed, &mut output, flush)
                    .unwrap_err();

                assert_eq!(
                    error.message(),
                    Some("checksum mismatch in compressed data")
                );
                assert_eq!(decoder.total_in(), compressed.len() as u64);
                assert_eq!(decoder.total_out(), capacity.min(input.len()) as u64);
                assert_eq!(output, input[..capacity.min(input.len())]);
            }
        }
    }

    #[test]
    fn appends_window_output_across_calls() {
        let input = vec![b'a'; 4 * MIN_BUF];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&input).unwrap();
        let compressed = encoder.finish().unwrap();

        // Outgrow the direct decode prefix, then drain the window into the
        // same vector without overwriting the bytes already there.
        let prefix = b"prefix";
        let mut output = Vec::with_capacity(MIN_BUF);
        output.extend_from_slice(prefix);
        let mut decoder = Decompress::new(true);
        let status = decoder
            .decompress_vec(&compressed, &mut output, FlushDecompress::None)
            .unwrap();
        assert_eq!(status, Status::Ok);
        assert_eq!(output.len(), output.capacity());
        assert_eq!(decoder.total_out() as usize, output.len() - prefix.len());

        let rest = &compressed[decoder.total_in() as usize..];
        output.reserve(input.len());
        let status = decoder
            .decompress_vec(rest, &mut output, FlushDecompress::Finish)
            .unwrap();
        assert_eq!(status, Status::StreamEnd);
        assert_eq!(decoder.total_in() as usize, compressed.len());
        assert_eq!(decoder.total_out() as usize, input.len());
        assert_eq!(&output[..prefix.len()], prefix);
        assert!(output[prefix.len()..] == input);
    }

    /// Streams that end before, at and after the points where decoding moves
    /// from the caller's buffer to the window.
    #[test]
    fn decompresses_across_buffer_boundaries() {
        for len in [
            0,
            1,
            511,
            513,
            MIN_BUF,
            2 * MIN_BUF + 1,
            MAX_START,
            MAX_START + 1,
            2 * MAX_BUF,
        ] {
            let input: Vec<u8> = (0..len as u64).map(|i| ((i * i) >> 9) as u8).collect();
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&input).unwrap();
            let compressed = encoder.finish().unwrap();

            for capacity in [700, 2 * MIN_BUF, MAX_START, len + 1] {
                for flush in [FlushDecompress::None, FlushDecompress::Finish] {
                    let mut decoder = Decompress::new(true);
                    let mut output: Vec<u8> = Vec::new();
                    loop {
                        let mut chunk = Vec::with_capacity(capacity);
                        let rest = &compressed[decoder.total_in() as usize..];
                        let status = decoder.decompress_vec(rest, &mut chunk, flush).unwrap();
                        output.extend(&chunk);
                        if status == Status::StreamEnd {
                            break;
                        }
                        assert_eq!(chunk.len(), capacity);
                    }
                    assert_eq!(decoder.total_in(), compressed.len() as u64);
                    assert!(output == input, "{} bytes in {}s", len, capacity);
                }
            }
        }
    }
}
