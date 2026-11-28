//! How does a text search's cost grow with the needle length when reads are short?
//! Reader searches 16 KiB through a source that returns at most 1 byte, 64 bytes, or as much as
//! requested per read. `fill_until_str` looks for needles of 4 bytes, 256 bytes, or 4 KiB, and
//! `fill_until` for a single byte, as a control that searches without validating UTF-8. Every
//! search ends at the last byte of the input. Construction, reads, the search, and destruction
//! are timed; input generation is outside timing.

use criterion::{BenchmarkId, Criterion, Throughput};
use std::hint::black_box;
use std::io::{self, Cursor, Read};
use strata_reader::{DynamicRead, Reader};

/// A source that returns at most `limit` bytes per read.
struct ShortReads<R> {
    inner: R,
    limit: usize,
}

impl<R: Read> Read for ShortReads<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(self.limit);
        self.inner.read(&mut buf[..len])
    }
}

/// Searches `data` for `needle`, or for its last byte with `fill_until` when `needle` is `None`.
/// Returns the bytes read and the reader.
fn search<'a>(
    data: &'a [u8],
    limit: usize,
    needle: Option<&str>,
) -> (usize, Reader<ShortReads<Cursor<&'a [u8]>>>) {
    let source = ShortReads {
        inner: Cursor::new(data),
        limit,
    };
    let mut reader = Reader::new(source);
    let len = match needle {
        Some(needle) => reader.fill_until_str(needle).unwrap(),
        None => reader.fill_until(b'b').unwrap(),
    };
    (len, reader)
}

pub(super) fn bench(c: &mut Criterion) {
    // `a` bytes ending in `b`: every needle below is `a` bytes ending in `b`, so it only matches
    // at the very end, and the search reads the whole input
    let mut data = vec![b'a'; 16 * 1024];
    *data.last_mut().unwrap() = b'b';
    let needles: Vec<(String, Option<String>)> = [4, 256, 4096]
        .into_iter()
        .map(|len| {
            (
                format!("str_{len}"),
                Some(format!("{}b", "a".repeat(len - 1))),
            )
        })
        .chain([("byte".to_owned(), None)])
        .collect();

    let mut group = c.benchmark_group("search");
    group.throughput(Throughput::Bytes(u64::try_from(data.len()).unwrap()));
    for (limit, reads) in [(1, "1"), (64, "64"), (usize::MAX, "whole")] {
        for (name, needle) in &needles {
            // Each search must read exactly the whole input, which stays buffered
            let (len, reader) = search(&data, limit, needle.as_deref());
            assert_eq!(len, data.len());
            assert_eq!(reader.buffer(), data);

            group.bench_with_input(BenchmarkId::new(name, reads), &data, |b, data| {
                b.iter(|| search(black_box(data), limit, needle.as_deref()));
            });
        }
    }
    group.finish();
}
