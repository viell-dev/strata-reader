# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.4] - 2026-11-28

Bug-fix and documentation release. The public API and the MSRV of 1.87.0 are
unchanged; runtime behavior changes only as the entries below describe.

### Added

- A security policy in `SECURITY.md`: report vulnerabilities privately through
  GitHub's form, which is now enabled for the repository.
- A text-search benchmark group: `fill_until_str` with needles of 4 bytes to
  4 KiB, through a source that returns 1 byte, 64 bytes, or everything
  requested per read, against a `fill_until` control.

### Changed

- The pinned development toolchain in `rust-toolchain.toml` is now Rust
  1.100.1. The Minimum Supported Rust Version is unchanged at 1.87.0.
- `Buffer::fill_until_str`, and with it `Reader::fill_until_str`, decodes each
  read's new bytes once while the unconsumed data is shorter than the needle,
  and searches all of it once the needle fits. Previously it decoded all of
  that data again on every read, which took quadratic time for short reads
  with a needle longer than the input. Once the needle fits, each read still
  revisits up to `needle.len() - 1` earlier bytes, as the documentation now
  states instead of "a small overlap".

### Removed

- The committed benchmark results: `benches/BASELINE.md`, `results.csv`, and
  `baseline.lock`. They recorded one machine's runs of 0.1.2 and went stale
  with every change to the measured code; the study remains at the `0.1.3`
  tag. `benches/README.md` now explains how to compare two commits on your
  own machine, and the README describes the comparison with `BufReader`
  without numbers.

### Fixed

- `Buffer::shrink_targeted` no longer sets the capacity above the allocated
  buffer when the target exceeds the current capacity. Previously this broke
  the buffer's capacity invariant and made the next fill panic. A target at or
  above the current capacity now leaves the buffer unchanged.
- `Buffer::consume`, and with it `BufRead::consume` on `Reader`, now clamps
  the read position to the end of the data for any `amt`, as documented.
  Previously an `amt` that overflowed the position, such as `usize::MAX`,
  panicked in debug builds and moved the position backwards in release builds.
- `Seek::seek_relative` on `Reader` now moves within retained buffered data,
  like the inherent `Reader::seek_relative`. Previously calls through the
  trait, such as from generic code or `&mut dyn Seek`, used the standard
  default, which seeks the inner reader and clears the buffer. The inherent
  method remains and delegates to the trait implementation.
- `Buffer` growth, and with it the `Reader` fills that grow the buffer, now
  reserves exactly the target capacity. Previously `Vec::resize` reserved with
  amortized growth, which could request more than the supported maximum:
  growing a 1 GiB buffer on a 32-bit target panicked with `capacity overflow`
  before attempting any allocation. The request now stays within the maximum;
  as with any `Vec`, an allocation the platform cannot satisfy still aborts.
- `Buffer` fills without a growth limit now stop at the supported maximum
  capacity. Previously they read into an empty slice there and reported EOF:
  `fill_to_end` returned success with input left unread, and `fill_while`,
  `fill_until`, `fill_until_char`, and `fill_until_str` returned `Eof`. Now
  `fill_to_end` returns an `OutOfMemory` error and the others return `Capped`.
  `Reader`'s fills always pass `max_capacity` and are unaffected.
- `Buffer::grow_targeted` no longer grows the buffer when its capacity already
  meets the target, as documented. Previously it rounded the target up to a
  power-of-two multiple of `CHUNK_SIZE` before comparing, so a capacity that
  is not one, such as three chunks from `with_capacity`, grew to the next
  power-of-two multiple. `grow` and the fills always request more than the
  current capacity and are unaffected.
- `Buffer::fill_until_char` and `fill_until_str`, and with them the `Reader`
  methods, now report a stray UTF-8 continuation byte at the start of a read
  as invalid when it follows decoded text. Previously the search skipped it
  for a one-byte delimiter, such as `fill_until_char('\n')`, so the same bytes
  failed in one read but succeeded when split across two.
- Document the errors of `Reader`'s fills, `Reader::seek_relative`,
  `DynamicRead::fill` and `fill_while_dyn`, and `DynamicReadExt::fill_while`,
  and the `InvalidInput` error of `Buffer::fill_amount` and `fill_exact`,
  including the `InvalidData` error that `Reader::fill_until_char` and
  `fill_until_str` return for invalid UTF-8. The text fills of `Reader` and
  `Buffer` now explain when it is reported: all unread data is validated,
  including bytes after the delimiter, so the same input can succeed or fail
  depending on how the source splits its reads.
- Correct `DynamicReadExt`'s documentation, which said it is implemented for
  `&mut dyn DynamicRead`. It is implemented for `dyn DynamicRead`, so its
  methods can be called through `&mut dyn DynamicRead`, but `&mut R` and
  `Box<R>` do not implement `DynamicRead`.
- Correct the `Buffer` overview, which said growth is always automatic and
  exponential and shrinking always manual. It now lists how each operation
  changes the capacity. The replacement buffers of `take_buffer` and
  `take_consumed` are documented to grow only through fills other than a
  single `fill`. Also document that `Reader::fill_amount` and `fill_exact`
  count consumed bytes against `max_capacity`, and that the counts of
  `DynamicRead::fill` and `Reader`'s `fill_to_end` and `fill_until` methods
  do not say why they stopped.

## [0.1.3] - 2026-10-10

Documentation, examples, testing, and project maintenance release. The public
API, runtime behavior, and MSRV of 1.87.0 are unchanged.

### Added

- Public-API integration tests covering record boundaries, retained data,
  buffer ownership, seeking, capacity limits, and recovery after I/O errors.
- Three runnable examples with their own tests: delimiter-separated records,
  length-prefixed binary frames, and retained headers with streamed payloads.
- Criterion benchmarks for sequential reads, record processing, buffer growth,
  and retention, with matched comparison workloads, reproducible methodology,
  paired baseline measurements, and recorded dependency resolution.
- A documented release gate covering the development compiler, exact MSRV,
  package contents, and tests run from the extracted crate.
- GitHub Actions for pull-request checks and manually dispatched release checks.

### Changed

- Include the integration tests, examples, benchmarks, and supporting documents
  in the published crate. Criterion is a development-only dependency; the
  library still has no runtime dependencies.
- Make GitHub the primary source, issue, PR, and release host. Update package
  metadata, contribution and template links, the PR prompt, and changelog
  comparison links. Codeberg remains an optional manual Git mirror.

### Fixed

- Clarify that multi-read fills can grow the buffer, while a single `fill()`
  and standard I/O operations reuse its existing capacity.
- Correct `fill_while` predicate timing and explain zero-byte returns and
  retained partial progress on I/O errors. Its documentation example now runs
  as a doctest.
- Clarify ownership of read-ahead after `take_buffer`, allocation and copying
  in `take_consumed`, and the limits of partial-input recovery with `fill_exact`.
- Correct the default maximum capacity in the historical 0.1.0 entry to 32 MiB
  and distinguish the development compiler from the MSRV in contributor notes.

## [0.1.2] - 2026-09-24

### Added

- `Buffer::take_consumed` and `Reader::take_consumed`, splitting off the
  consumed data as its own buffer, shortened and shrunk to the consumed size,
  while the unconsumed data is retained at the start of a fresh replacement
  buffer. The unconsumed bytes are copied into the replacement; shrinking the
  returned buffer may also move its storage. Both are `#[must_use]`, pointing
  at `compact` for callers that only want to discard the consumed data.

### Changed

- The pinned development toolchain in `rust-toolchain.toml` is now Rust
  1.98.1. The Minimum Supported Rust Version is unchanged at 1.87.0.

## [0.1.1] - 2026-07-28

Documentation and licensing release; no code changes.

### Added

- `LICENSE-CLARIFICATION.md`, the maintainers' statement of intent on how
  MPL-2.0 applies to normal Rust usage (linking, monomorphization, inlining,
  macro expansion), private use, binary distribution, and generated code.
- MIT-0 licensing for example material: documentation code examples,
  `examples/`, `tests/`, and `benches/` may be copied freely under the new
  `LICENSE-MIT-0`, in addition to MPL-2.0.
- `CONTRIBUTING.md`, establishing an inbound=outbound contribution policy, a
  dual-license grant for example material, and contributor endorsement of the
  statement of intent.
- A pull request template recording each contributor's agreement to the
  contribution terms.

### Changed

- Rewrote the README license section to accurately describe MPL-2.0's
  file-level weak copyleft and the notice-and-source obligations of binary
  distribution.
- The published crate package now includes the licensing documents and the
  unit-test submodules, so the packaged source is complete and testable as
  shipped.

## [0.1.0] - 2026-05-06

Initial release of `strata-reader`, a `BufReader`-style wrapper with a
dynamically growing buffer and explicit memory control.

### Added

#### Core types

- `Buffer`, a standalone growable byte buffer with chunk-aligned capacity
  management. Capacity is always a multiple of `CHUNK_SIZE` (8 KiB); growth
  uses exponential or linear chunk alignment depending on the operation.
- `Reader<R>`, a `BufReader`-style wrapper around any `Read` source that
  delegates storage to a `Buffer` and enforces a configurable maximum
  capacity.
- `ReaderBuilder<R>`, returned from `Reader::builder`, for configuring
  `initial_capacity` and `max_capacity` before constructing a `Reader`. Both
  settings round up using their respective capacity alignments, and
  `max_capacity` is raised to match `initial_capacity` if the caller provides
  a smaller ceiling.
- `DynamicRead` trait, extending `BufRead` with buffer inspection and
  explicit memory management. Implemented for `Reader<R>`.
- `DynamicReadExt` trait, blanket-implemented for every `DynamicRead`
  implementor (including `&mut dyn DynamicRead`), providing the generic
  `fill_while` wrapper around the object-safe `fill_while_dyn` primitive.

#### Trait implementations on `Reader<R>`

- `Read`, including `read`, `read_exact`, `read_to_end`, and `read_to_string`.
- `BufRead`, including `fill_buf` and `consume`, with focused coverage of
  the single-read `fill_buf` semantics.
- `Seek`, with `stream_position` reporting the logical stream position and
  `seek` clearing the buffer after a successful seek of the inner reader.
- `Reader::seek_relative`, which can move within retained buffered data
  without touching the inner reader when the target lies inside the buffer.

#### Fill operations

- `fill`, performing a single underlying read into available space without
  growing, retrying interruptions.
- `fill_amount`, a bounded at-least fill that reads the requested number of
  additional bytes or stops when the source signals EOF.
- `fill_exact`, for callers that require an exact additional byte count.
- `fill_to_end`, reading until EOF subject to the maximum capacity.
- `fill_until(byte)`, `fill_until_char(ch)`, and `fill_until_str(needle)`,
  reading until a delimiter appears in the buffer.
- `fill_while(predicate)`, reading while a byte predicate continues to hold.
- Reader fills respect `max_capacity`. Multi-read fills grow as needed, with
  alignment depending on the operation, and may release excess capacity added
  during the call on completion or EOF. They do not shrink after a read error.

#### Inspection and peeking

- `buffer()`, `pos()`, and `capacity()` on `DynamicRead` for direct buffer
  inspection.
- `peek(n)`, returning up to _n_ unconsumed bytes without advancing the read
  position.
- `peek_behind(n)`, returning up to _n_ already-consumed bytes still
  retained in the buffer.
- UTF-8 string accessors with boundary alignment at the buffer end, so
  partial multi-byte sequences are not exposed as valid UTF-8.

#### Memory management

- `compact()` to reclaim consumed space by moving retained data to the front
  of the buffer.
- `shrink()` to release unused capacity back to chunk alignment.
- `clear()` and `discard()` to reset retained data, with documented
  semantics for each.
- `Reader::take_buffer` to move the underlying `Buffer` out of the reader.
- Non-exact fills retain partial progress after read errors. Exact fills can
  advance the source without exposing partial new input in the buffer.

#### Constants and limits

- `CHUNK_SIZE` (8 KiB) as the public chunk alignment.
- `DEFAULT_MAX_CAPACITY` (32 MiB) as the default ceiling for new readers.
- Internal `MAX_SUPPORTED_CAPACITY` and `MAX_EXPONENTIAL_CAPACITY` ceilings
  that clamp growth safely; these are technical limits, not tuning knobs.

#### Project metadata

- Crate-level documentation, README, and usage examples.
- `Cargo.toml` metadata including `repository`, `keywords`, `categories`,
  and a curated `include` list.
- Strict lint configuration: `unsafe_code = "deny"`, warn-level
  `clippy::pedantic` and `clippy::cargo`, and warnings on arithmetic,
  indexing, `unwrap`, and `expect`.
- Mozilla Public License 2.0.
- Minimum Supported Rust Version of **1.87.0** on Rust edition 2024.

[0.1.4]: https://github.com/viell-dev/strata-reader/compare/0.1.3...0.1.4
[0.1.3]: https://github.com/viell-dev/strata-reader/compare/0.1.2...0.1.3
[0.1.2]: https://github.com/viell-dev/strata-reader/compare/0.1.1...0.1.2
[0.1.1]: https://github.com/viell-dev/strata-reader/compare/0.1.0...0.1.1
[0.1.0]: https://github.com/viell-dev/strata-reader/releases/tag/0.1.0
