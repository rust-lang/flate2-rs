use std::io::{Read, Write};

use flate2::{read, write, Compression};

#[test]
fn deflate_write_after_finish() {
    for input in [&b""[..], &b"hello"[..]] {
        let mut encoder = write::DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).unwrap();
        encoder.try_finish().unwrap();
        let finished = encoder.get_ref().clone();

        assert_finished(&mut encoder);
        assert_eq!(encoder.get_ref(), &finished);
        assert_eq!(encoder.reset(Vec::new()).unwrap(), finished);
        encoder.write_all(b"new stream").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut decoded = Vec::new();
        read::DeflateDecoder::new(&compressed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, b"new stream");
    }
}

#[test]
fn zlib_write_after_finish() {
    for input in [&b""[..], &b"hello"[..]] {
        let mut encoder = write::ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).unwrap();
        encoder.try_finish().unwrap();
        let finished = encoder.get_ref().clone();

        assert_finished(&mut encoder);
        assert_eq!(encoder.get_ref(), &finished);
        assert_eq!(encoder.reset(Vec::new()).unwrap(), finished);
        encoder.write_all(b"new stream").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut decoded = Vec::new();
        read::ZlibDecoder::new(&compressed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, b"new stream");
    }
}

fn assert_finished(writer: &mut impl Write) {
    assert!(matches!(writer.write(b"X"), Ok(0) | Err(_)));
    assert!(matches!(writer.write(b"X"), Ok(0) | Err(_)));
    assert!(writer.write_all(b"X").is_err());
}

// `try_finish` leaves the inner writer unflushed, so `flush` is the next call
// for a buffered sink.
#[test]
fn flush_after_finish() {
    let mut deflate = write::DeflateEncoder::new(Vec::new(), Compression::default());
    deflate.write_all(b"hello").unwrap();
    deflate.try_finish().unwrap();
    deflate.flush().unwrap();
    let mut decoded = Vec::new();
    read::DeflateDecoder::new(&deflate.finish().unwrap()[..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, b"hello");

    let mut zlib = write::ZlibEncoder::new(Vec::new(), Compression::default());
    zlib.write_all(b"hello").unwrap();
    zlib.try_finish().unwrap();
    zlib.flush().unwrap();
    let mut decoded = Vec::new();
    read::ZlibDecoder::new(&zlib.finish().unwrap()[..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, b"hello");

    let mut gz = write::GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(b"hello").unwrap();
    gz.try_finish().unwrap();
    gz.flush().unwrap();
    let mut decoded = Vec::new();
    read::GzDecoder::new(&gz.finish().unwrap()[..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, b"hello");
}

#[test]
fn flush_after_finish_reaches_inner_writer() {
    let sink = std::io::BufWriter::with_capacity(1024, Vec::new());
    let mut gz = write::GzEncoder::new(sink, Compression::default());
    gz.write_all(b"hello").unwrap();
    gz.try_finish().unwrap();
    assert!(gz.get_ref().get_ref().is_empty());
    gz.flush().unwrap();
    let mut decoded = Vec::new();
    read::GzDecoder::new(&gz.get_ref().get_ref()[..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, b"hello");
}
