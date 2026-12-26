//! Adapt the `blood-deflate` streaming codecs to flate2's slice API.

use super::*;
use crate::mem;
use blood_deflate::inflate::{Error, Inflater};
use blood_deflate::{Encoder, Flush};
use core::fmt;

pub const MZ_NO_FLUSH: isize = 0;
pub const MZ_PARTIAL_FLUSH: isize = 1;
pub const MZ_SYNC_FLUSH: isize = 2;
pub const MZ_FULL_FLUSH: isize = 3;
pub const MZ_FINISH: isize = 4;
pub const MZ_DEFAULT_WINDOW_BITS: core::ffi::c_int = 15;

#[derive(Clone)]
pub struct ErrorMessage(&'static str);

impl ErrorMessage {
    pub fn get(&self) -> Option<&str> {
        Some(self.0)
    }
}

fn status(done: bool, progressed: bool) -> Status {
    if done {
        Status::StreamEnd
    } else if progressed {
        Status::Ok
    } else {
        Status::BufError
    }
}

pub struct Inflate {
    decoder: Inflater,
    /// How much of a large uninitialized output to clear at first.
    room: usize,
}

/// The least to clear at once. More pieces cost more than clearing this.
const ROOM: usize = 32 * 1024;

impl fmt::Debug for Inflate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inflate")
            .field("total_in", &self.total_in())
            .field("total_out", &self.total_out())
            .finish()
    }
}

impl Backend for Inflate {
    fn total_in(&self) -> u64 {
        self.decoder.total_in()
    }

    fn total_out(&self) -> u64 {
        self.decoder.total_out()
    }

    fn can_read_without_input(&self) -> bool {
        self.decoder.can_read_without_input()
    }
}

impl InflateBackend for Inflate {
    fn make(zlib_header: bool, _window_bits: u8) -> Self {
        // Match miniz and zlib for legacy streams that understate CINFO.
        Self {
            decoder: Inflater::new_compatible(zlib_header),
            room: ROOM,
        }
    }

    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        _flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        // A short stream, even on Finish, is not a malformed stream. zio
        // reports UnexpectedEof when no further progress is possible.
        let before = (self.total_in(), self.total_out());
        let result = self.decoder.decompress(input, output);
        verdict(result, before != (self.total_in(), self.total_out()))
    }

    fn decompress_uninit(
        &mut self,
        mut input: &[u8],
        mut output: &mut [MaybeUninit<u8>],
        _flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        // Callers may offer far more room than the input fills. Clear only what
        // it is likely to fill, and go on with more if it does.
        let mut room = self.room.max(input.len().saturating_mul(4));
        let before = (self.total_in(), self.total_out());
        loop {
            let piece = room.min(output.len());
            let start = (self.total_in(), self.total_out());
            let result = self
                .decoder
                .decompress(input, initialize_buffer(&mut output[..piece]));
            let read = (self.total_in() - start.0) as usize;
            let written = (self.total_out() - start.1) as usize;
            if result != Ok(false) || written < piece || piece == output.len() {
                // Each piece costs time, so let the next call like this one
                // need only one.
                self.room = if written < room / 4 {
                    (room / 2).max(ROOM)
                } else {
                    room
                };
                return verdict(result, before != (self.total_in(), self.total_out()));
            }
            input = &input[read..];
            output = &mut output[written..];
            room = room.saturating_mul(4);
        }
    }

    fn reset(&mut self, zlib_header: bool) {
        self.decoder.reset(zlib_header);
    }
}

fn verdict(result: Result<bool, Error>, progress: bool) -> Result<Status, DecompressError> {
    match result {
        Ok(done) => Ok(status(done, progress)),
        Err(Error::NeedDict(id)) => mem::decompress_need_dict(id),
        Err(error) => mem::decompress_failed(ErrorMessage(error.message())),
    }
}

pub struct Deflate {
    encoder: Encoder,
    total_in: u64,
    total_out: u64,
    finishing: bool,
    finished: bool,
}

impl fmt::Debug for Deflate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deflate")
            .field("total_in", &self.total_in)
            .field("total_out", &self.total_out)
            .finish()
    }
}

impl Backend for Deflate {
    fn total_in(&self) -> u64 {
        self.total_in
    }

    fn total_out(&self) -> u64 {
        self.total_out
    }

    fn can_read_without_input(&self) -> bool {
        // zio drains pending bytes with None. At EOF it must use Finish.
        !self.finishing && self.encoder.has_pending_output()
    }
}

impl DeflateBackend for Deflate {
    fn make(level: Compression, zlib_header: bool, _window_bits: u8) -> Self {
        Self {
            encoder: Encoder::new(zlib_header, level.level().min(10) as u8),
            total_in: 0,
            total_out: 0,
            finishing: false,
            finished: false,
        }
    }

    fn compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        if self.finished {
            return Ok(status(
                flush == FlushCompress::Finish && input.is_empty(),
                false,
            ));
        }
        if self.finishing && flush != FlushCompress::Finish {
            return mem::compress_failed(ErrorMessage("stream is being finished"));
        }
        if output.is_empty() {
            // No bytes can be accepted, so Finish must not lock the stream.
            return Ok(Status::BufError);
        }
        let mode = match flush {
            FlushCompress::None => Flush::None,
            FlushCompress::Partial => Flush::Partial,
            FlushCompress::Sync => Flush::Sync,
            FlushCompress::Full => Flush::Full,
            FlushCompress::Finish => Flush::Finish,
        };
        let p = self.encoder.compress(input, output, mode);
        self.total_in += p.consumed as u64;
        self.total_out += p.written as u64;
        self.finishing = flush == FlushCompress::Finish;
        self.finished = p.done;
        Ok(status(p.done, p.consumed != 0 || p.written != 0))
    }

    fn reset(&mut self) {
        self.encoder.reset();
        self.total_in = 0;
        self.total_out = 0;
        self.finishing = false;
        self.finished = false;
    }
}
