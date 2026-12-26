#![cfg(all(
    not(any(feature = "any_zlib", feature = "miniz_oxide", feature = "sirocco")),
    feature = "blood-deflate"
))]

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use miniz_oxide::{deflate, inflate};
use std::io::{Read, Write};

#[test]
fn empty_destination_does_not_commit_finish() {
    let mut c = Compress::new(Compression::default(), false);
    let mut out = Vec::with_capacity(256);
    assert_eq!(
        c.compress(b"ignored", &mut [], FlushCompress::Finish)
            .unwrap(),
        Status::BufError
    );
    assert_eq!((c.total_in(), c.total_out()), (0, 0));
    c.compress_vec(b"accepted", &mut out, FlushCompress::None)
        .unwrap();
    assert_eq!(
        c.compress_vec(b"!", &mut out, FlushCompress::Finish)
            .unwrap(),
        Status::StreamEnd
    );
    assert_eq!(inflate::decompress_to_vec(&out).unwrap(), b"accepted!");
}

#[test]
fn finish_one_byte_at_a_time_and_reset() {
    let text = include_bytes!("good-file.txt");
    for zlib in [false, true] {
        for level in [0, 1, 3, 5, 6, 9, 10] {
            let mut encoder = Compress::new(Compression::new(level), zlib);
            for input in [text.as_slice(), b"", b"abc"] {
                let mut encoded = Vec::new();
                loop {
                    let mut byte = [0];
                    let status = encoder
                        .compress(
                            &input[encoder.total_in() as usize..],
                            &mut byte,
                            FlushCompress::Finish,
                        )
                        .unwrap();
                    if encoder.total_out() > encoded.len() as u64 {
                        encoded.push(byte[0]);
                    }
                    if status == Status::StreamEnd {
                        break;
                    }
                    assert_eq!(status, Status::Ok);
                    assert!(encoded.len() < 2 * input.len() + 64);
                }
                assert_eq!(encoder.total_in(), input.len() as u64);
                let decoded = if zlib {
                    inflate::decompress_to_vec_zlib(&encoded)
                } else {
                    inflate::decompress_to_vec(&encoded)
                };
                assert_eq!(decoded.unwrap(), input);
                assert_eq!(
                    encoder
                        .compress(&[], &mut [0], FlushCompress::Finish)
                        .unwrap(),
                    Status::StreamEnd
                );
                assert_eq!(
                    encoder
                        .compress(b"x", &mut [0], FlushCompress::None)
                        .unwrap(),
                    Status::BufError
                );
                encoder.reset();
                assert_eq!((encoder.total_in(), encoder.total_out()), (0, 0));
            }
        }
    }
}

#[test]
fn sync_partial_and_full_expose_the_prefix() {
    let prefix = include_bytes!("good-file.txt");
    for flush in [
        FlushCompress::Partial,
        FlushCompress::Sync,
        FlushCompress::Full,
    ] {
        let mut c = Compress::new(Compression::default(), false);
        let mut encoded = Vec::with_capacity(64 << 10);
        assert_eq!(
            c.compress_vec(prefix, &mut encoded, flush).unwrap(),
            Status::Ok
        );
        let split = encoded.len();
        let mut d = Decompress::new(false);
        let mut decoded = Vec::with_capacity(2 * prefix.len() + 1);
        assert_eq!(
            d.decompress_vec(&encoded, &mut decoded, FlushDecompress::Sync)
                .unwrap(),
            Status::Ok
        );
        assert_eq!(decoded, prefix);
        assert_eq!(
            c.compress_vec(prefix, &mut encoded, FlushCompress::Finish)
                .unwrap(),
            Status::StreamEnd
        );
        if flush == FlushCompress::Full {
            assert_eq!(
                inflate::decompress_to_vec(&encoded[split..]).unwrap(),
                prefix
            );
        }
        assert_eq!(
            inflate::decompress_to_vec(&encoded).unwrap(),
            prefix.repeat(2)
        );
    }
}

#[test]
fn decoder_consumes_exact_member_and_reports_errors() {
    let text = include_bytes!("good-file.txt");
    let mut decoder = Decompress::new(true);
    let mut encoded = deflate::compress_to_vec_zlib(text, 6);
    let end = encoded.len();
    encoded.extend_from_slice(b"trailing data");
    let mut decoded = Vec::with_capacity(text.len() + 1);
    assert_eq!(
        decoder
            .decompress_vec(&encoded, &mut decoded, FlushDecompress::None)
            .unwrap(),
        Status::StreamEnd
    );
    assert_eq!(decoder.total_in(), end as u64);
    assert_eq!(decoded, text);
    decoder.reset(true);
    decoded.clear();
    encoded[end - 1] ^= 1;
    decoder
        .decompress_vec(&encoded, &mut decoded, FlushDecompress::Finish)
        .unwrap_err();
    assert_eq!(decoder.total_out(), text.len() as u64);
    assert_eq!(decoded, text);
    decoder.reset(true);
    let e = decoder
        .decompress(
            &[0x78, 0x20, 1, 2, 3, 4],
            &mut [0; 32],
            FlushDecompress::None,
        )
        .unwrap_err();
    assert_eq!(e.needs_dictionary(), Some(0x01020304));
}

#[test]
fn reads_legacy_zlib_with_understated_window_after_reset() {
    let input = include_bytes!("good-file.txt").repeat(2);
    let mut encoded = deflate::compress_to_vec_zlib(&input, 6);
    encoded[..2].copy_from_slice(&[0x08, 0x1d]); // Declares only 256 bytes of history.
    assert_eq!(inflate::decompress_to_vec_zlib(&encoded).unwrap(), input);
    let mut decoder = Decompress::new(false);
    decoder.reset(true);
    let mut output = vec![0; input.len()];
    assert_eq!(
        decoder
            .decompress(&encoded, &mut output, FlushDecompress::Finish)
            .unwrap(),
        Status::StreamEnd
    );
    assert_eq!(output, input);
}

#[test]
fn large_incompressible_stream_makes_progress_before_eof() {
    // Force multiple internal blocks and more pending bytes than zio's buffer.
    let mut state = 7u32;
    let data: Vec<u8> = (0..2_100_003)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut c = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
    for part in data.chunks(4096) {
        c.write_all(part).unwrap();
    }
    assert!(c.get_ref().len() > 32768);
    let compressed = c.finish().unwrap();
    assert_eq!(inflate::decompress_to_vec_zlib(&compressed).unwrap(), data);
    let mut reader = flate2::read::ZlibEncoder::new(data.as_slice(), Compression::default());
    let mut out = Vec::new();
    let mut buf = [0; 257];
    loop {
        let n = reader.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    assert_eq!(inflate::decompress_to_vec_zlib(&out).unwrap(), data);
}

/// Decode through uninitialized buffers of these sizes in turn, twice.
fn decode_uninit(encoded: &[u8], text: &[u8], input: usize, rooms: &[usize]) {
    let mut d = Decompress::new(true);
    for _ in 0..2 {
        d.reset(true);
        let mut decoded = Vec::new();
        for room in rooms.iter().cycle() {
            let from = d.total_in() as usize;
            let to = encoded.len().min(from.saturating_add(input));
            let mut out = Vec::with_capacity(room + 1);
            out.push(b'!');
            let status = d
                .decompress_vec(&encoded[from..to], &mut out, FlushDecompress::None)
                .unwrap();
            assert_eq!(out[0], b'!');
            decoded.extend_from_slice(&out[1..]);
            assert_eq!(decoded.len(), d.total_out() as usize);
            if status == Status::StreamEnd {
                break;
            }
            assert_eq!(status, Status::Ok);
        }
        assert!(decoded == text);
        assert_eq!(d.total_in() as usize, encoded.len());
    }
}

#[test]
fn uninitialized_output_of_any_size() {
    let good = include_bytes!("good-file.txt");
    // Ends exactly where a cleared piece does, or next to it.
    let ends = [32 << 10, 160 << 10, 672 << 10];
    for text in ends
        .iter()
        .flat_map(|&end| [end - 1, end, end + 1])
        .map(|end| vec![b'a'; end])
        .chain([good.to_vec(), good.repeat(9)])
    {
        let encoded = deflate::compress_to_vec_zlib(&text, 6);
        for input in [100, 2048, usize::MAX] {
            for rooms in [
                &[text.len()][..],
                &[1 << 20],
                &[1, 128 << 10],
                &[1 << 20, 1000, 100_000],
                &[32 << 10, (32 << 10) + 1, 65_535],
            ] {
                decode_uninit(&encoded, &text, input, rooms);
            }
        }
    }
}

#[test]
fn uninitialized_output_keeps_what_came_before_an_error() {
    let text = vec![b'a'; 500_000];
    let mut encoded = deflate::compress_to_vec_zlib(&text, 6);
    *encoded.last_mut().unwrap() ^= 1;
    let mut d = Decompress::new(true);
    let mut out = Vec::with_capacity(1 << 20);
    assert!(d
        .decompress_vec(&encoded, &mut out, FlushDecompress::Finish)
        .is_err());
    assert!(out == text);

    // All input is taken, but the stream has not ended.
    d.reset(true);
    out.clear();
    let cut = &encoded[..encoded.len() - 1];
    let mut decode = |input: &[u8], out: &mut Vec<u8>| {
        d.decompress_vec(input, out, FlushDecompress::Finish)
            .unwrap()
    };
    assert_eq!(decode(cut, &mut out), Status::Ok);
    assert!(out == text);
    assert_eq!(decode(&[], &mut out), Status::BufError);

    let mut d = Decompress::new(true);
    let e = d
        .decompress_vec(&[0x78, 0x20, 1, 2, 3, 4], &mut out, FlushDecompress::None)
        .unwrap_err();
    assert_eq!(e.needs_dictionary(), Some(0x01020304));
}
