use std::io::{self, Read, Write};

use flate2::read::GzDecoder as ReadGzDecoder;
use flate2::write::{
    DeflateDecoder, DeflateEncoder, GzDecoder, GzEncoder, ZlibDecoder, ZlibEncoder,
};
use flate2::{Compress, Compression, FlushCompress, Status};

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

#[test]
fn decoder_flush_drains_pending_output_after_a_short_chunk() {
    let input: Vec<u8> = (0..65_537).map(|i| (i / 263 % 251) as u8).collect();
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&input).unwrap();
    encoder.flush().unwrap();

    for end in 0..=encoder.get_ref().len() {
        let mut decoder = DeflateDecoder::new(Vec::new());
        for chunk in encoder.get_ref()[..end].chunks(256) {
            decoder.write_all(chunk).unwrap();
        }
        decoder.flush().unwrap();
        let flushed = decoder.get_ref().len();
        decoder.flush().unwrap();
        assert_eq!(decoder.get_ref().len(), flushed, "compressed prefix {end}");
        assert!(decoder.get_ref() == &input[..flushed]);
    }
}

#[test]
fn flush_drains_all_input_without_finishing() {
    macro_rules! check {
        ($encoder:ident, $decoder:ident) => {
            for len in [0, 32_763, 32_768, 32_769, 65_531, 65_536, 65_537, 131_072] {
                for level in [Compression::none(), Compression::default()] {
                    let input = vec![0; len];
                    let mut encoder = $encoder::new(Vec::new(), level);
                    let mut decoder = $decoder::new(Vec::new());
                    let mut consumed = 0;

                    for round in 1..=2 {
                        encoder.write_all(&input).unwrap();
                        encoder.flush().unwrap();
                        decoder.write_all(&encoder.get_ref()[consumed..]).unwrap();
                        consumed = encoder.get_ref().len();
                        decoder.flush().unwrap();
                        assert_eq!(decoder.get_ref().len(), round * len);
                        assert!(decoder.get_ref().iter().all(|&byte| byte == 0));

                        // A repeated flush with no new input must remain valid and decodable.
                        encoder.flush().unwrap();
                        decoder.write_all(&encoder.get_ref()[consumed..]).unwrap();
                        consumed = encoder.get_ref().len();
                        decoder.flush().unwrap();
                        assert_eq!(decoder.get_ref().len(), round * len);
                        assert!(decoder.get_ref().iter().all(|&byte| byte == 0));
                    }

                    let compressed = encoder.finish().unwrap();
                    decoder.write_all(&compressed[consumed..]).unwrap();
                    assert_eq!(decoder.finish().unwrap().len(), 2 * len);
                }
            }
        };
    }

    check!(DeflateEncoder, DeflateDecoder);
    check!(ZlibEncoder, ZlibDecoder);
    check!(GzEncoder, GzDecoder);
}

#[test]
fn flush_drains_incompressible_input_on_first_flush() {
    // Regression for #593: with miniz_oxide and Compression::fast(), a single
    // `flush()` could return while buffered input and the sync marker had not
    // yet been emitted.
    let lengths = [
        0, 1, 257, 258, 31_744, 31_751, 32_768, 58_274, 58_280, 58_298, 58_300, 58_310, 58_322,
        65_537,
    ];
    let max_len = *lengths.iter().max().unwrap();
    let base_input = incompressible(max_len);
    let second_record = incompressible(1024);

    macro_rules! check {
        ($encoder:ident, $decoder:ident, $check_sync_marker:expr) => {
            for &len in &lengths {
                let input = &base_input[..len];
                for level in [
                    Compression::none(),
                    Compression::fast(),
                    Compression::default(),
                    Compression::best(),
                ] {
                    for chunked in [false, true] {
                        let mut encoder = $encoder::new(Vec::new(), level);
                        if chunked {
                            for chunk in input.chunks(8 * 1024) {
                                encoder.write_all(chunk).unwrap();
                            }
                        } else {
                            encoder.write_all(input).unwrap();
                        }
                        encoder.flush().unwrap();

                        if $check_sync_marker {
                            assert!(
                                encoder.get_ref().ends_with(&[0, 0, 0xff, 0xff]),
                                "missing sync marker for len={len}, level={}, chunked={chunked}",
                                level.level()
                            );
                        }

                        let mut decoder = $decoder::new(Vec::new());
                        decoder.write_all(encoder.get_ref()).unwrap();
                        let mut consumed = encoder.get_ref().len();
                        decoder.flush().unwrap();
                        assert_eq!(
                            decoder.get_ref().as_slice(),
                            input,
                            "short first flush for len={len}, level={}, chunked={chunked}",
                            level.level()
                        );

                        // Appending a second record, flushing once, and finishing must also decode cleanly.
                        encoder.write_all(&second_record).unwrap();
                        encoder.flush().unwrap();
                        decoder.write_all(&encoder.get_ref()[consumed..]).unwrap();
                        consumed = encoder.get_ref().len();
                        decoder.flush().unwrap();

                        let mut expected = Vec::with_capacity(input.len() + second_record.len());
                        expected.extend_from_slice(input);
                        expected.extend_from_slice(&second_record);
                        assert_eq!(
                            decoder.get_ref().as_slice(),
                            expected.as_slice(),
                            "short second flush for len={len}, level={}, chunked={chunked}",
                            level.level()
                        );

                        let compressed = encoder.finish().unwrap();
                        decoder.write_all(&compressed[consumed..]).unwrap();
                        assert_eq!(decoder.finish().unwrap(), expected);
                    }
                }
            }
        };
    }

    check!(DeflateEncoder, DeflateDecoder, true);
    check!(ZlibEncoder, ZlibDecoder, true);
    check!(GzEncoder, GzDecoder, false);
}

#[test]
fn compress_explicit_flush_completes_when_output_space_remains() {
    fn flush_stream(
        compress: &mut Compress,
        mut input: &[u8],
        output_size: usize,
        flush: FlushCompress,
    ) -> Vec<u8> {
        let mut compressed = Vec::new();
        let mut output = vec![0u8; output_size];
        let call_limit = input.len() * 2 + 1024;
        for _ in 0..call_limit {
            let before_in = compress.total_in();
            let before_out = compress.total_out();
            let status = compress.compress(input, &mut output, flush).unwrap();
            let consumed = (compress.total_in() - before_in) as usize;
            let written = (compress.total_out() - before_out) as usize;
            compressed.extend_from_slice(&output[..written]);
            input = &input[consumed..];
            if flush == FlushCompress::Finish {
                if status == Status::StreamEnd {
                    assert!(input.is_empty());
                    return compressed;
                }
                assert!(
                    consumed > 0 || written > 0,
                    "finish made no progress before StreamEnd (status={:?})",
                    status
                );
            } else if written < output.len() {
                assert!(input.is_empty());
                if written > 0 {
                    assert_eq!(status, Status::Ok);
                } else {
                    assert!(
                        matches!(status, Status::Ok | Status::BufError),
                        "unexpected status after exact-boundary flush drain: {:?}",
                        status
                    );
                }
                return compressed;
            }
        }
        panic!(
            "flush did not finish for output_size={}, flush={:?}",
            output_size, flush
        );
    }

    let data = incompressible(58_298);
    for len in [31_751, 58_298] {
        let input = &data[..len];
        for zlib_header in [false, true] {
            for level in [
                Compression::none(),
                Compression::fast(),
                Compression::default(),
                Compression::best(),
            ] {
                for flush in [FlushCompress::Sync, FlushCompress::Full] {
                    for output_size in [257, 8_192, 32_768] {
                        let mut compress = Compress::new(level, zlib_header);
                        let compressed = flush_stream(&mut compress, input, output_size, flush);
                        assert!(
                            compressed.ends_with(&[0, 0, 0xff, 0xff]),
                            "missing sync marker for len={len}, zlib={zlib_header}, level={}, flush={flush:?}, output_size={output_size}",
                            level.level()
                        );

                        if zlib_header {
                            let mut decoder = ZlibDecoder::new(Vec::new());
                            decoder.write_all(&compressed).unwrap();
                            decoder.flush().unwrap();
                            assert_eq!(decoder.get_ref().as_slice(), input);
                        } else {
                            let mut decoder = DeflateDecoder::new(Vec::new());
                            decoder.write_all(&compressed).unwrap();
                            decoder.flush().unwrap();
                            assert_eq!(decoder.get_ref().as_slice(), input);

                            if flush == FlushCompress::Full {
                                // Full flush must have reset the dictionary after draining buffered output.
                                let suffix = flush_stream(
                                    &mut compress,
                                    input,
                                    output_size,
                                    FlushCompress::Finish,
                                );
                                let mut suffix_decoder = DeflateDecoder::new(Vec::new());
                                suffix_decoder.write_all(&suffix).unwrap();
                                assert_eq!(suffix_decoder.finish().unwrap().as_slice(), input);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn flush_drains_incompressible_input_across_would_block() {
    struct IntermittentlyBlockingWriter {
        output: Vec<u8>,
        max_write: usize,
        step: usize,
        retries: usize,
    }

    impl Write for IntermittentlyBlockingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.step += 1;
            if self.step % 3 == 0 {
                self.retries += 1;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if self.step % 5 == 0 {
                self.retries += 1;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(self.max_write);
            self.output.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> T {
        loop {
            match op() {
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                result => return result.unwrap(),
            }
        }
    }

    let input = incompressible(58_298);
    let mut encoder = DeflateEncoder::new(
        IntermittentlyBlockingWriter {
            output: Vec::new(),
            max_write: 4096,
            step: 0,
            retries: 0,
        },
        Compression::fast(),
    );

    let mut remaining = input.as_slice();
    while !remaining.is_empty() {
        let n = retry(|| encoder.write(remaining));
        assert!(n > 0);
        remaining = &remaining[n..];
    }
    retry(|| encoder.flush());
    assert!(encoder.get_ref().retries > 0);

    let mut decoder = DeflateDecoder::new(Vec::new());
    decoder.write_all(&encoder.get_ref().output).unwrap();
    decoder.flush().unwrap();
    assert_eq!(decoder.get_ref().as_slice(), input.as_slice());

    let flushed_len = encoder.get_ref().output.len();
    retry(|| encoder.try_finish());
    let final_writer = encoder.finish().unwrap();
    decoder
        .write_all(&final_writer.output[flushed_len..])
        .unwrap();
    assert_eq!(decoder.finish().unwrap(), input);
}

#[test]
fn smoke() {
    let mut w = GzEncoder::new(Vec::new(), flate2::Compression::default());
    w.flush().unwrap();
    w.write_all(b"hello").unwrap();

    let bytes = w.finish().unwrap();

    let mut r = ReadGzDecoder::new(&bytes[..]);
    let mut s = String::new();
    r.read_to_string(&mut s).unwrap();
    assert_eq!(s, "hello");
}
