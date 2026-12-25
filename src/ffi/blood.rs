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

pub struct Inflate(Inflater);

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
        self.0.total_in()
    }

    fn total_out(&self) -> u64 {
        self.0.total_out()
    }

    fn can_read_without_input(&self) -> bool {
        self.0.can_read_without_input()
    }
}

impl InflateBackend for Inflate {
    fn make(zlib_header: bool, _window_bits: u8) -> Self {
        // Match miniz and zlib for legacy streams that understate CINFO.
        Self(Inflater::new_compatible(zlib_header))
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
        match self.0.decompress(input, output) {
            Ok(done) => Ok(status(done, before != (self.total_in(), self.total_out()))),
            Err(Error::NeedDict(id)) => mem::decompress_need_dict(id),
            Err(error) => mem::decompress_failed(ErrorMessage(error.message())),
        }
    }

    fn reset(&mut self, zlib_header: bool) {
        self.0.reset(zlib_header);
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
