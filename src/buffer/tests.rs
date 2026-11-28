//! Tests for the Buffer

#![expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    clippy::unwrap_used,
    reason = "Okay in tests"
)]

use super::*;
use crate::constants::{CHUNK_SIZE, MAX_EXPONENTIAL_CAPACITY, MAX_SUPPORTED_CAPACITY};
use std::cell::Cell;
use std::io::{self, BorrowedCursor, Cursor, Read};
use std::panic;

/// A reader that returns `Interrupted` once, then delegates to inner.
pub(crate) struct InterruptOnceReader<R> {
    pub(crate) inner: R,
    pub(crate) interrupted: bool,
}

impl<R: Read> Read for InterruptOnceReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.interrupted {
            self.interrupted = true;
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        self.inner.read(buf)
    }
}

/// A reader that returns at most `limit` bytes per read.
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

/// A reader that uses the default `read_buf`, which initializes the whole destination first.
struct DefaultRead<R> {
    inner: R,
}

impl<R: Read> Read for DefaultRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// A reader that writes directly through `BorrowedCursor` and records its initialization state.
pub(crate) struct DirectReadBuf<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) observed_init: Vec<bool>,
}

/// A fallback reader that records each initialized slice passed to `Read::read`.
struct RecordingRead<'a> {
    data: &'a [u8],
    requested: Vec<usize>,
}

impl Read for RecordingRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.requested.push(buf.len());

        let amt = self.data.len().min(buf.len());
        let (read, remaining) = self.data.split_at(amt);
        let (destination, _) = buf.split_at_mut(amt);
        destination.copy_from_slice(read);
        self.data = remaining;

        Ok(amt)
    }
}

/// What a [`ScriptedReadExact`] call does after appending its bytes.
#[derive(Clone, Copy, Debug)]
enum Then {
    Succeed,
    Fail,
    Panic,
}

/// A reader whose `read_buf_exact` appends only the next scripted number of bytes, then succeeds,
/// fails, or panics as scripted. Succeeding after a short append is something a safe
/// implementation can do despite the method's contract. `usize::MAX` appends all the cursor takes.
struct ScriptedReadExact<'a> {
    data: &'a [u8],
    script: Vec<(usize, Then)>,
    calls: usize,
}

impl Read for ScriptedReadExact<'_> {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("the scripted read_buf_exact implementation should be used")
    }

    fn read_buf_exact(&mut self, mut buf: BorrowedCursor<'_, u8>) -> io::Result<()> {
        let (fill, then) = self
            .script
            .get(self.calls)
            .copied()
            .unwrap_or((0, Then::Succeed));
        self.calls = self.calls.saturating_add(1);

        let amt = fill.min(buf.capacity()).min(self.data.len());
        let (read, remaining) = self.data.split_at(amt);
        buf.append(read);
        self.data = remaining;

        match then {
            Then::Succeed => Ok(()),
            Then::Fail => Err(io::Error::other("failed after appending")),
            Then::Panic => panic!("panicked after appending"),
        }
    }
}

/// A reader that appends data and returns an error from the same `read_buf` call.
struct PartialErrorRead<'a> {
    data: &'a [u8],
    kind: io::ErrorKind,
    calls: usize,
}

impl Read for PartialErrorRead<'_> {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("the partial-error read_buf implementation should be used")
    }

    fn read_buf(&mut self, mut buf: BorrowedCursor<'_, u8>) -> io::Result<()> {
        self.calls = self.calls.saturating_add(1);

        let amt = self.data.len().min(buf.capacity());
        let (read, _) = self.data.split_at(amt);
        buf.append(read);

        Err(io::Error::new(self.kind, "partial read failure"))
    }
}

impl Read for DirectReadBuf<'_> {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("the direct read_buf implementation should be used")
    }

    fn read_buf(&mut self, mut buf: BorrowedCursor<'_, u8>) -> io::Result<()> {
        self.observed_init.push(buf.is_init());

        let amt = self.data.len().min(buf.capacity());
        let (read, remaining) = self.data.split_at(amt);
        buf.append(read);
        self.data = remaining;

        Ok(())
    }
}

impl Buffer {
    /// Test helper to append data directly into the buffer.
    ///
    /// This bypasses the normal fill operations and directly appends to the buffer
    /// contents, useful for testing specific buffer states. It does not validate
    /// that the buffer invariants are maintained.
    ///
    /// # Panics
    ///
    /// Panics if the appended data would exceed the buffer's allocated capacity.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Tests size the data to fit the free capacity; it panics otherwise, as documented"
    )]
    pub fn inject_test_data(&mut self, data: &[u8]) {
        self.write_at(self.len, data);
        self.len += data.len();
    }
}

thread_local! {
    /// Replaces the supported maximum as the growth limit of uncapped fills on this thread.
    pub(super) static UNCAPPED_GROWTH_LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Lowers the growth limit of uncapped fills on this thread until dropped.
///
/// The supported maximum is `isize::MAX` rounded down to a chunk, which tests cannot allocate. A
/// limit of a few chunks reaches the same checks.
#[must_use = "the limit is reset when the guard is dropped"]
struct UncappedGrowthLimit;

impl UncappedGrowthLimit {
    fn set(limit: usize) -> Self {
        UNCAPPED_GROWTH_LIMIT.set(Some(limit));
        Self
    }
}

impl Drop for UncappedGrowthLimit {
    fn drop(&mut self) {
        UNCAPPED_GROWTH_LIMIT.set(None);
    }
}

// -----------------------------------------------------------------------------
// FillResult and UnboundedFillResult enums
// -----------------------------------------------------------------------------

#[test]
fn test_fill_result_count() {
    let complete = FillResult::Complete(123);
    assert_eq!(complete.count(), 123);

    let eof = FillResult::Eof(123);
    assert_eq!(eof.count(), 123);
}

#[test]
fn test_unbounded_fill_result_count() {
    let complete = UnboundedFillResult::Complete(123);
    assert_eq!(complete.count(), 123);

    let eof = UnboundedFillResult::Eof(123);
    assert_eq!(eof.count(), 123);

    let capped = UnboundedFillResult::Capped(123);
    assert_eq!(capped.count(), 123);
}

#[test]
fn test_unbounded_fill_result_from_fill_result() {
    let fill_complete = FillResult::Complete(123);
    let fill_eof = FillResult::Eof(123);

    let unbounded_complete = UnboundedFillResult::from(fill_complete);
    let unbounded_eof = UnboundedFillResult::from(fill_eof);

    assert!(matches!(
        unbounded_complete,
        UnboundedFillResult::Complete(123)
    ));
    assert!(matches!(unbounded_eof, UnboundedFillResult::Eof(123)));
}

// -----------------------------------------------------------------------------
// Buffer - Custom Derive-ables
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_clone() {
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    buffer.inject_test_data(b"abcdef");
    buffer.pos = 2;

    // Write distinct bytes into spare capacity beyond the logical `len`
    buffer.buf[buffer.len].write(b'x');
    buffer.buf[buffer.cap - 1].write(b'y');

    // Clone preserves the logical contents and read position
    let cloned = buffer.clone();
    assert_eq!(cloned, buffer);
    assert_eq!(cloned.buf(), b"abcdef");
    assert_eq!(cloned.pos(), 2);

    // Clone rebuilds storage from logical contents only
    assert_eq!(cloned.cap(), CHUNK_SIZE);
    assert_eq!(cloned.initialized, cloned.len);
}

#[test]
fn test_buffer_partial_eq() {
    let mut left = Buffer::with_capacity(4 * CHUNK_SIZE);
    let mut right = Buffer::new();

    left.inject_test_data(b"abcdef");
    right.inject_test_data(b"abcdef");

    // Keep the logical read position the same on both buffers
    left.pos = 2;
    right.pos = 2;

    // Write different bytes into spare capacity beyond each buffer's logical `len`
    left.buf[left.len].write(b'x');
    left.buf[left.cap - 1].write(b'y');
    right.buf[right.len].write(b'z');
    right.buf[right.cap - 1].write(b'w');

    // Equality ignores capacity and spare bytes
    assert_eq!(left, right);

    // Equality still distinguishes different logical read positions
    right.pos = 3;

    assert_ne!(left, right);
}

#[test]
fn test_buffer_debug() {
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    buffer.inject_test_data(b"abcdef");
    buffer.pos = 2;

    // Write a distinct byte into spare capacity to prove it is not printed
    buffer.buf[buffer.len].write(b'x');

    let debug = format!("{buffer:?}");
    let pretty = format!("{buffer:#?}");

    /* Only the logical cursors are exposed; the raw byte storage is omitted,
    marked as non-exhaustive with a trailing `..`. */
    assert_eq!(
        debug,
        format!("Buffer {{ pos: 2, len: 6, cap: {}, .. }}", 4 * CHUNK_SIZE)
    );
    assert!(pretty.starts_with("Buffer {\n"));
    assert!(pretty.contains("pos: 2,"));
    assert!(pretty.contains("len: 6,"));
    assert!(pretty.contains(&format!("cap: {},", 4 * CHUNK_SIZE)));
    assert!(pretty.contains(".."));

    // No raw buffer bytes leak into the output, regardless of format flavor
    assert!(!debug.contains("abcdef"));
    assert!(!pretty.contains("abcdef"));
}

/* Coverage note: `Default` is a thin wrapper over `new`.
 * Its behavior is covered by the `new` tests.
 */

// -----------------------------------------------------------------------------
// Buffer - Creation
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_new() {
    let buffer = Buffer::new();

    // Check that the internal Vec state matches expectations
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Capacity could be larger
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    // Check internal state matches expectations
    assert_eq!(buffer.cap, CHUNK_SIZE);
    assert_eq!(buffer.len, 0);
    assert_eq!(buffer.pos, 0);
}

#[test]
fn test_buffer_with_capacity() {
    let buffer = Buffer::with_capacity(123 * CHUNK_SIZE); // Accepts linear multiple

    // Check that the internal Vec state matches expectations
    assert!(buffer.buf.capacity() >= 123 * CHUNK_SIZE); // Capacity could be larger
    assert_eq!(buffer.buf.len(), 123 * CHUNK_SIZE);

    // Check internal state matches expectations
    assert_eq!(buffer.cap, 123 * CHUNK_SIZE);
    assert_eq!(buffer.len, 0);
    assert_eq!(buffer.pos, 0);
}

/* Coverage note: `with_capacity` relies on `cap_up_linear` for capacity rounding.
 * That behavior is covered by the `cap_up_linear` tests.
 */

// -----------------------------------------------------------------------------
// Buffer - Accessors and is_empty
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_buf() {
    let mut buffer = Buffer::new();

    // Starts empty
    assert_eq!(buffer.buf(), &[]);

    // Manually push data to internal vec for testing
    let data = "Hello, World!";
    buffer.inject_test_data(data.as_bytes());

    // Accessor should now return `data`
    assert_eq!(buffer.buf(), data.as_bytes());
}

#[test]
fn test_buffer_cap() {
    let buffer = Buffer::with_capacity(5 * CHUNK_SIZE); // Not power-of-2 multiple

    // Accessor should return the set capacity
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
}

#[test]
fn test_buffer_len() {
    let mut buffer = Buffer::new();

    // Starts at 0
    assert_eq!(buffer.len(), 0);

    // Inject test data so the buffer is no longer empty
    buffer.inject_test_data(&[b'x'; 123]);

    // Accessor should reflect this
    assert_eq!(buffer.len(), 123);
}

#[test]
fn test_buffer_is_empty() {
    let mut buffer = Buffer::new();

    // Starts empty
    assert!(buffer.is_empty());

    // Inject test data so the buffer is no longer empty
    buffer.inject_test_data(&[b'x'; 123]);

    // No longer empty
    assert!(!buffer.is_empty());
}

#[test]
fn test_buffer_pos() {
    let mut buffer = Buffer::new();

    // Starts at 0
    assert_eq!(buffer.pos(), 0);

    // Inject test data, then mark it consumed to set up the position
    buffer.inject_test_data(&[b'x'; 123]);
    buffer.pos = 123; // consumed manually sine we've not tested consume() yet

    // Accessor should reflect this
    assert_eq!(buffer.pos(), 123);
}

// -----------------------------------------------------------------------------
// Buffer - State mutation
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_clear() {
    let mut buffer = Buffer::new();

    // Calling it on an empty buffer shouldn't change anything
    buffer.clear();

    // It should still be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);

    // Calling it again still shouldn't change anything
    buffer.clear();

    // It should still be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);

    // Inject test data, then mark part of it consumed
    buffer.inject_test_data(&[b'x'; 456]); // More data than is consumed
    buffer.pos = 123; // consumed manually sine we've not tested consume() yet

    // Clearing the buffer should make it empty
    buffer.clear();

    // It should now be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);
}

/* Coverage note: `discard` is composed of `clear` and `shrink`.
 * Its behavior is covered by the `clear` and `shrink_targeted` tests.
 */

#[test]
fn test_buffer_consume() {
    let mut buffer = Buffer::new();

    // Calling consume on an empty buffer shouldn't move pos
    buffer.consume(123);

    // It should not have moved pos
    assert_eq!(buffer.pos(), 0);

    // Calling consume again still shouldn't move pos
    buffer.consume(123);

    // It should not have moved pos
    assert_eq!(buffer.pos(), 0);

    // Inject test data so consume operates on real contents
    buffer.inject_test_data(&[b'x'; 4567]); // almost half a CHUNK_SIZE

    // Consuming some bytes should now move pos
    buffer.consume(123);

    // It should have moved pos to match
    assert_eq!(buffer.pos(), 123);

    // Consuming some more bytes should still move pos
    buffer.consume(333);

    // It should have moved pos to match the total consumed
    assert_eq!(buffer.pos(), 456);

    // Consuming more than available should cap out
    buffer.consume(5000);

    // It should match the len we set
    assert_eq!(buffer.pos(), 4567);

    // Consuming when all is already consumed should not change anything
    buffer.consume(123);

    // It should still match the len we set
    assert_eq!(buffer.pos(), 4567);

    // Consuming the maximum amount when all is already consumed should not overflow
    buffer.consume(usize::MAX);

    // It should still match the len we set
    assert_eq!(buffer.pos(), 4567);

    // Inject more test data so part of the buffer is unconsumed again
    buffer.inject_test_data(&[b'x'; 1111]);

    // It should not have moved pos
    assert_eq!(buffer.pos(), 4567);
    assert_eq!(buffer.len(), 5678);

    // Consuming the maximum amount from inside the data should clamp to len
    buffer.consume(usize::MAX);

    // It should match the new len
    assert_eq!(buffer.pos(), 5678);
}

#[test]
fn test_buffer_unconsume() {
    let mut buffer = Buffer::new();

    // Calling unconsume on an empty buffer should cap out
    buffer.unconsume(123);

    // It should not have moved pos
    assert_eq!(buffer.pos(), 0);

    // Inject test data so unconsume operates on real contents
    buffer.inject_test_data(&[b'x'; 4567]); // almost half a CHUNK_SIZE

    // Calling unconsume with only unconsumed data should cap out
    buffer.unconsume(123);

    // It should not have moved pos
    assert_eq!(buffer.pos(), 0);

    // Consume part of the data so we can unconsume
    buffer.consume(3000);

    // Unconsuming some data should move pos
    buffer.unconsume(123);

    // It should move pos backwards
    assert_eq!(buffer.pos(), 2877); // = 3000 - 123

    // Unconsuming some more bytes should still move pos
    buffer.unconsume(877);

    // It should have moved pos further backwards
    assert_eq!(buffer.pos(), 2000); // = 2877 - 877

    // Unconsuming more than available should cap out
    buffer.unconsume(5000);

    // It should unconsume all data
    assert_eq!(buffer.pos(), 0);
}

#[test]
fn test_buffer_compact() {
    let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE); // Power-of-2 multiple

    // Calling it on an empty buffer shouldn't change anything
    buffer.compact();

    // It should still be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);

    // Calling it again still shouldn't change anything
    buffer.compact();

    // It should still be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);

    // Manually push data to internal vec for testing
    let raw = "Hello, World!".repeat(36); // 13 × 36 > 456
    buffer.inject_test_data(&raw.as_bytes()[..456]);

    // Why 456? Because I said so…
    buffer.consume(123);

    // It should match the following now
    assert_eq!(&buffer.buf()[..13], "Hello, World!".as_bytes());
    assert!(!buffer.is_empty());
    assert_eq!(buffer.len(), 456);
    assert_eq!(buffer.pos(), 123);

    // Compacting the buffer should work now
    buffer.compact();

    // It should match the following now
    assert_eq!(
        &buffer.buf()[..13],
        " World!Hello,".as_bytes() // 123 % 13 = 6, so I rotated the string left by 6
    );
    assert!(!buffer.is_empty());
    assert_eq!(buffer.len(), 333);
    assert_eq!(buffer.pos(), 0);

    // Consume the rest of the data
    buffer.consume(333);

    // Compacting the buffer should make it empty
    buffer.compact();

    // It should now be empty
    assert!(buffer.is_empty());
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.pos(), 0);
}

#[test]
fn test_buffer_take_consumed() {
    let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE); // Power-of-2 multiple

    // Taking from an empty buffer should yield an empty buffer and change nothing
    let taken = buffer.take_consumed();

    // The taken buffer should be empty and ours should keep its capacity
    assert_eq!(taken, Buffer::default());
    assert!(buffer.is_empty());
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), 8 * CHUNK_SIZE);

    // Inject test data without consuming any of it
    buffer.inject_test_data(b"Hello, World!");

    // Taking with nothing consumed should still yield an empty buffer and change nothing
    let taken = buffer.take_consumed();

    // The taken buffer should be empty and ours should keep its data
    assert_eq!(taken, Buffer::default());
    assert_eq!(buffer.buf(), b"Hello, World!");
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), 8 * CHUNK_SIZE);

    // Consume part of the data
    buffer.consume(7); // Consume "Hello, "

    // Taking should now split the buffer at the read position
    let taken = buffer.take_consumed();

    // The taken buffer should hold exactly the consumed data, still marked consumed
    assert_eq!(taken.buf(), b"Hello, ");
    assert_eq!(taken.len(), 7);
    assert_eq!(taken.pos(), 7);
    assert_eq!(taken.cap(), CHUNK_SIZE); // Shrunk to the smallest capacity that fits

    // Ours should hold the unconsumed remainder at the start of a fresh buffer
    assert_eq!(buffer.buf(), b"World!");
    assert_eq!(buffer.len(), 6);
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Replacement is sized to the unconsumed data

    // Set up a split where both sides span multiple chunks
    let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    let raw = "Hello, World!".repeat(5 * CHUNK_SIZE / 13 + 1); // Long enough to slice down
    let raw = &raw.as_bytes()[..5 * CHUNK_SIZE];
    buffer.inject_test_data(raw);
    buffer.consume(2 * CHUNK_SIZE + 123);

    // Taking should shorten the taken side and size the replacement to the remainder
    let taken = buffer.take_consumed();

    // Both sides should hold their exact bytes, split at the read position
    assert_eq!(taken.buf(), &raw[..2 * CHUNK_SIZE + 123]);
    assert_eq!(buffer.buf(), &raw[2 * CHUNK_SIZE + 123..]);

    // Both sides should be rounded up to the next chunk multiple that fits their data
    assert_eq!(taken.len(), 2 * CHUNK_SIZE + 123);
    assert_eq!(taken.pos(), 2 * CHUNK_SIZE + 123);
    assert_eq!(taken.cap(), 3 * CHUNK_SIZE);
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE - 123);
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);

    // Set up a split exactly on a chunk boundary
    let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    buffer.inject_test_data(raw);
    buffer.consume(2 * CHUNK_SIZE);

    // Taking should not round either side past its exact chunk multiple
    let taken = buffer.take_consumed();

    // Both sides should hold their exact bytes at an exact chunk multiple
    assert_eq!(taken.buf(), &raw[..2 * CHUNK_SIZE]);
    assert_eq!(taken.pos(), 2 * CHUNK_SIZE);
    assert_eq!(taken.cap(), 2 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &raw[2 * CHUNK_SIZE..]);
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);

    // Consume everything that is left
    buffer.consume(3 * CHUNK_SIZE);

    // Taking should move all the data out and leave an empty default-sized buffer behind
    let taken = buffer.take_consumed();

    // The taken buffer should hold the remainder and ours should be fresh
    assert_eq!(taken.buf(), &raw[2 * CHUNK_SIZE..]);
    assert_eq!(taken.pos(), 3 * CHUNK_SIZE);
    assert_eq!(taken.cap(), 3 * CHUNK_SIZE);
    assert!(buffer.is_empty());
    assert_eq!(buffer.pos(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE);
}

// -----------------------------------------------------------------------------
// Buffer - Capacity rounding
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_cap_down() {
    // Sizes below `CHUNK_SIZE` should round up to `CHUNK_SIZE` as that's the min
    assert_eq!(Buffer::cap_down(usize::MIN), CHUNK_SIZE);
    assert_eq!(Buffer::cap_down(CHUNK_SIZE - 1), CHUNK_SIZE);

    // Other values should round down to nearest linear multiple of `CHUNK_SIZE`
    assert_eq!(Buffer::cap_down(CHUNK_SIZE + 123), CHUNK_SIZE);
    assert_eq!(Buffer::cap_down(2 * CHUNK_SIZE + 123), 2 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_down(5 * CHUNK_SIZE + 456), 5 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_down(20 * CHUNK_SIZE + 789), 20 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_down(123 * CHUNK_SIZE + 1234), 123 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_down(MAX_SUPPORTED_CAPACITY - 1),
        MAX_SUPPORTED_CAPACITY - CHUNK_SIZE
    );
    assert_eq!(
        Buffer::cap_down(MAX_SUPPORTED_CAPACITY),
        MAX_SUPPORTED_CAPACITY
    );

    /* Sizes above `MAX_SUPPORTED_CAPACITY` should round down to
    `MAX_SUPPORTED_CAPACITY` as that's the max */
    assert_eq!(Buffer::cap_down(usize::MAX), MAX_SUPPORTED_CAPACITY);
    assert_eq!(
        Buffer::cap_down(MAX_SUPPORTED_CAPACITY + 1234),
        MAX_SUPPORTED_CAPACITY
    );
    assert_eq!(
        Buffer::cap_down(MAX_SUPPORTED_CAPACITY + 1),
        MAX_SUPPORTED_CAPACITY
    );

    // Exact sizes should stay the same
    assert_eq!(Buffer::cap_down(3 * CHUNK_SIZE), 3 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_down(MAX_SUPPORTED_CAPACITY - CHUNK_SIZE),
        MAX_SUPPORTED_CAPACITY - CHUNK_SIZE
    );
}

#[test]
fn test_buffer_cap_up() {
    /* Sizes above `MAX_SUPPORTED_CAPACITY` should round down to
    `MAX_SUPPORTED_CAPACITY` as that's the max */
    assert_eq!(Buffer::cap_up(usize::MAX), MAX_SUPPORTED_CAPACITY);
    assert_eq!(
        Buffer::cap_up(MAX_SUPPORTED_CAPACITY + 1234),
        MAX_SUPPORTED_CAPACITY
    );
    assert_eq!(
        Buffer::cap_up(MAX_SUPPORTED_CAPACITY + 1),
        MAX_SUPPORTED_CAPACITY
    );

    // Other values should round up to the nearest power-of-2 multiple of `CHUNK_SIZE`
    assert_eq!(Buffer::cap_up(CHUNK_SIZE - 123), CHUNK_SIZE);
    assert_eq!(Buffer::cap_up(2 * CHUNK_SIZE - 123), 2 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_up(5 * CHUNK_SIZE - 456), 8 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_up(20 * CHUNK_SIZE - 789), 32 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_up(123 * CHUNK_SIZE - 1234), 128 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_up(MAX_SUPPORTED_CAPACITY - 1),
        MAX_SUPPORTED_CAPACITY
    );
    assert_eq!(
        Buffer::cap_up(MAX_EXPONENTIAL_CAPACITY + 1),
        MAX_SUPPORTED_CAPACITY
    );

    // Sizes below `CHUNK_SIZE` should round up to `CHUNK_SIZE` as that's the min
    assert_eq!(Buffer::cap_up(usize::MIN), CHUNK_SIZE);
    assert_eq!(Buffer::cap_up(CHUNK_SIZE - 1), CHUNK_SIZE);

    // Exact sizes should stay the same
    assert_eq!(Buffer::cap_up(4 * CHUNK_SIZE), 4 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_up(MAX_EXPONENTIAL_CAPACITY),
        MAX_EXPONENTIAL_CAPACITY
    );
}

#[test]
fn test_buffer_cap_up_linear() {
    /* Sizes above `MAX_SUPPORTED_CAPACITY` should round down to
    `MAX_SUPPORTED_CAPACITY` as that's the max */
    assert_eq!(Buffer::cap_up_linear(usize::MAX), MAX_SUPPORTED_CAPACITY);
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY + 1234),
        MAX_SUPPORTED_CAPACITY
    );
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY + 1),
        MAX_SUPPORTED_CAPACITY
    );

    // Other values should round up to nearest linear multiple of `CHUNK_SIZE`
    assert_eq!(Buffer::cap_up_linear(CHUNK_SIZE - 123), CHUNK_SIZE);
    assert_eq!(Buffer::cap_up_linear(2 * CHUNK_SIZE - 123), 2 * CHUNK_SIZE);
    assert_eq!(Buffer::cap_up_linear(5 * CHUNK_SIZE - 456), 5 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_up_linear(20 * CHUNK_SIZE - 789),
        20 * CHUNK_SIZE
    );
    assert_eq!(
        Buffer::cap_up_linear(123 * CHUNK_SIZE - 1234),
        123 * CHUNK_SIZE
    );
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY - 1),
        MAX_SUPPORTED_CAPACITY // Note: `MAX_SUPPORTED_CAPACITY` is a multiple of `CHUNK_SIZE`
    );
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY - CHUNK_SIZE + 1),
        MAX_SUPPORTED_CAPACITY
    );

    // Sizes below `CHUNK_SIZE` should round up to `CHUNK_SIZE` as that's the min
    assert_eq!(Buffer::cap_up_linear(usize::MIN), CHUNK_SIZE);
    assert_eq!(Buffer::cap_up_linear(CHUNK_SIZE - 1), CHUNK_SIZE);

    // Exact sizes should stay the same
    assert_eq!(Buffer::cap_up_linear(3 * CHUNK_SIZE), 3 * CHUNK_SIZE);
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY - CHUNK_SIZE),
        MAX_SUPPORTED_CAPACITY - CHUNK_SIZE
    );
    assert_eq!(
        Buffer::cap_up_linear(MAX_SUPPORTED_CAPACITY),
        MAX_SUPPORTED_CAPACITY
    );
}

// -----------------------------------------------------------------------------
// Buffer - Capacity control
// -----------------------------------------------------------------------------

/* Coverage note: `grow` is a thin wrapper over `grow_targeted`.
 * Its behavior is covered by the `grow_targeted` tests.
 */

#[test]
fn test_buffer_grow_targeted() {
    let mut buffer = Buffer::new(); // Starts at CHUNK_SIZE

    // Double-check the starting cap
    assert_eq!(buffer.cap(), CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    /* Assertion note: these tests only assert `buffer.buf.capacity() >= target`.
     * Allocation uses an "at least" strategy, so no stable upper bound is assumed.
     */

    // Growing with a target equal to the current cap is a no-op
    buffer.grow_targeted(CHUNK_SIZE);
    assert_eq!(buffer.cap(), CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    // Grow to a target that is an exact power-of-2 multiple, no overshoot
    buffer.grow_targeted(4 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 4 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 4 * CHUNK_SIZE);

    // Growing with a target below the current cap is also a no-op, even usize::MIN
    buffer.grow_targeted(usize::MIN); // rounds to CHUNK_SIZE, which is less than 4 * CHUNK_SIZE
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 4 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 4 * CHUNK_SIZE);

    // Grow to a non-aligned target to show rounding to the next power-of-2 multiple
    buffer.grow_targeted(5 * CHUNK_SIZE); // not a power-of-2 multiple
    assert_eq!(buffer.cap(), 8 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 8 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 8 * CHUNK_SIZE);

    // Grow another step
    buffer.grow_targeted(16 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 16 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 16 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 16 * CHUNK_SIZE);

    // And again
    buffer.grow_targeted(64 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 64 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 64 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 64 * CHUNK_SIZE);

    // And finally a large non-aligned jump
    buffer.grow_targeted(200 * CHUNK_SIZE - 123); // not a power-of-2 multiple
    assert_eq!(buffer.cap(), 256 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 256 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 256 * CHUNK_SIZE);

    // A capacity that is not a power-of-2 multiple is kept while it meets the target
    let mut buffer = Buffer::with_capacity(3 * CHUNK_SIZE);

    // An equal target is a no-op, although it rounds to 4 * CHUNK_SIZE
    buffer.grow_targeted(3 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 3 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 3 * CHUNK_SIZE);

    // So is a smaller target that also rounds to 4 * CHUNK_SIZE
    buffer.grow_targeted(2 * CHUNK_SIZE + 1);
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 3 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 3 * CHUNK_SIZE);

    // A target one byte above the capacity still rounds to the next power-of-2 multiple
    buffer.grow_targeted(3 * CHUNK_SIZE + 1);
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 4 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 4 * CHUNK_SIZE);
}

#[test]
fn test_buffer_grow_targeted_linear() {
    let mut buffer = Buffer::new(); // Starts at CHUNK_SIZE

    // Double-check the starting cap
    assert_eq!(buffer.cap(), CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    /* Assertion note: these tests only assert `buffer.buf.capacity() >= target`.
     * Allocation uses an "at least" strategy, so no stable upper bound is assumed.
     */

    // Growing with a target equal to the current cap is a no-op
    buffer.grow_targeted_linear(CHUNK_SIZE);
    assert_eq!(buffer.cap(), CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    // Grow to a target that is an exact multiple, no overshoot
    buffer.grow_targeted_linear(3 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 3 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 3 * CHUNK_SIZE);

    // Growing with a target below the current cap is also a no-op, even usize::MIN
    buffer.grow_targeted_linear(usize::MIN); // rounds to CHUNK_SIZE, still below 3 * CHUNK_SIZE
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 3 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 3 * CHUNK_SIZE);

    // Grow to a non-aligned target to show rounding to the next multiple
    buffer.grow_targeted_linear(5 * CHUNK_SIZE - 123); // not a power-of-2 multiple
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 5 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 5 * CHUNK_SIZE);

    // Grow another step
    buffer.grow_targeted_linear(10 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 10 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 10 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 10 * CHUNK_SIZE);

    // And again
    buffer.grow_targeted_linear(20 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 20 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 20 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 20 * CHUNK_SIZE);

    // And finally a large non-aligned jump
    buffer.grow_targeted_linear(200 * CHUNK_SIZE - 123); // not a multiple
    assert_eq!(buffer.cap(), 200 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 200 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 200 * CHUNK_SIZE);
}

#[test]
fn test_buffer_resize_exact() {
    let mut buffer = Buffer::with_capacity(3 * CHUNK_SIZE); // Not a power-of-2 multiple

    // Double-check the starting cap
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert_eq!(buffer.buf.len(), 3 * CHUNK_SIZE);

    /* Assertion note: unlike the tests above, these also bound `buffer.buf.capacity()` from above.
     * `Vec::resize` alone reserves with amortized growth, at least doubling the allocation, and at
     * a 1 GiB buffer on 32-bit targets that request exceeds `isize::MAX` and panics. Exact
     * reservation keeps the request at the target, which is all the upper bound checks.
     */

    // Grow by one chunk, the step `grow` takes from here
    buffer.resize_exact(4 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 4 * CHUNK_SIZE); // Also double check the internals
    assert!(buffer.buf.capacity() < 2 * 3 * CHUNK_SIZE); // Allocation was not doubled
    assert_eq!(buffer.buf.len(), 4 * CHUNK_SIZE);

    // Grow by less than double again, as a linear step toward a limit can
    buffer.resize_exact(7 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 7 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 7 * CHUNK_SIZE); // Also double check the internals
    assert!(buffer.buf.capacity() < 2 * 4 * CHUNK_SIZE); // Allocation was not doubled
    assert_eq!(buffer.buf.len(), 7 * CHUNK_SIZE);
}

/* Coverage note: `shrink` is a thin wrapper over `shrink_targeted`.
 * Its behavior is covered by the `shrink_targeted` tests.
 */

#[test]
fn test_buffer_shrink_targeted() {
    let mut buffer = Buffer::with_capacity(260 * CHUNK_SIZE); // Not power-of-2 multiple

    // Manually push data to internal vec for testing, we need it for the first set of tests
    let data = "Hello, World!"
        .as_bytes()
        .iter()
        .cycle()
        .take(250 * CHUNK_SIZE - 123)
        .copied()
        .collect::<Vec<_>>();
    buffer.inject_test_data(data.as_slice());

    // Double-check the starting cap after our meddling
    assert_eq!(buffer.cap(), 260 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 260 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 260 * CHUNK_SIZE);

    /* Assertion note: these tests only assert `buffer.buf.capacity() >= target`.
     * Allocation uses an "at least" strategy, so no stable upper bound is assumed.
     */

    // We have just under `250 * CHUNK_SIZE` of data, so data length becomes the shrink target
    buffer.shrink_targeted(usize::MIN); // target gets rounded to `CHUNK_SIZE` here
    assert_eq!(buffer.cap(), 250 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 250 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 250 * CHUNK_SIZE);

    // Trying to shrink to the current size is a no-op
    buffer.shrink_targeted(buffer.cap());
    assert_eq!(buffer.cap(), 250 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 250 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 250 * CHUNK_SIZE);

    // Delete some data
    buffer.consume(150 * CHUNK_SIZE);
    buffer.compact();

    // Shrink to a target greater than our data length
    buffer.shrink_targeted(200 * CHUNK_SIZE - 123); // not aligned, to show we round
    assert_eq!(buffer.cap(), 200 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 200 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 200 * CHUNK_SIZE);

    // And again for good measure
    buffer.shrink_targeted(150 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 150 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 150 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 150 * CHUNK_SIZE);

    // Now with a lower target than the data length again to show the data length is the target
    buffer.shrink_targeted(16 * CHUNK_SIZE); // arbitrary
    assert_eq!(buffer.cap(), 100 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 100 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 100 * CHUNK_SIZE);

    // Delete all data
    buffer.clear(); // soft delete, technically

    // Shrinking with a target is now required to not hit the min cap of `CHUNK_SIZE`
    buffer.shrink_targeted(30 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 30 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 30 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 30 * CHUNK_SIZE);

    // Let's do it again
    buffer.shrink_targeted(15 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 15 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 15 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 15 * CHUNK_SIZE);

    // And again
    buffer.shrink_targeted(8 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 8 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 8 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 8 * CHUNK_SIZE);

    // Shrinking with a target lower than the min of `CHUNK_SIZE` still stops at `CHUNK_SIZE`
    buffer.shrink_targeted(usize::MIN);
    assert_eq!(buffer.cap(), CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), CHUNK_SIZE);

    // Grow the buffer for the next test
    buffer.grow_targeted(4 * CHUNK_SIZE);

    // Attempt to shrink to a larger size.
    buffer.shrink_targeted(8 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    assert!(buffer.buf.capacity() >= 4 * CHUNK_SIZE); // Also double check the internals
    assert_eq!(buffer.buf.len(), 4 * CHUNK_SIZE);
}

// -----------------------------------------------------------------------------
// Buffer - read_once
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_read_once() {
    // Interrupt retry: read_once retries on Interrupted, then succeeds
    let mut buffer = Buffer::new();
    let mut reader = InterruptOnceReader {
        inner: Cursor::new("Hello!"),
        interrupted: false,
    };
    let mut total = 0;
    let result = buffer.read_once(&mut reader, &mut total, Some(buffer.cap()));

    assert_eq!(result.unwrap(), ReadOnce::Read);
    assert_eq!(total, 6);
    assert_eq!(buffer.buf(), b"Hello!");

    // Without a growth limit, growth stops at the supported maximum, here lowered to two chunks
    let _limit = UncappedGrowthLimit::set(2 * CHUNK_SIZE);
    let mut buffer = Buffer::new();
    let mut reader = Cursor::new(vec![b'a'; 3 * CHUNK_SIZE]);
    let mut total = 0;
    let first = buffer.read_once(&mut reader, &mut total, None);
    let second = buffer.read_once(&mut reader, &mut total, None);

    assert_eq!(first.unwrap(), ReadOnce::Read); // fills the starting chunk
    assert_eq!(second.unwrap(), ReadOnce::Read); // grows to the limit first
    assert_eq!(buffer.cap(), 2 * CHUNK_SIZE);

    /* A full buffer at that maximum is capped, rather than passing the reader an empty slice and
    reporting its `Ok(0)` as EOF */
    let result = buffer.read_once(&mut reader, &mut total, None);

    assert_eq!(result.unwrap(), ReadOnce::Capped);
    assert_eq!(total, 2 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 2 * CHUNK_SIZE);
    assert_eq!(reader.position(), u64::try_from(2 * CHUNK_SIZE).unwrap()); // rest left unread
}

#[test]
fn test_buffer_read_buf_initialization_tracking() {
    let mut buffer = Buffer::new();
    assert_eq!(buffer.initialized, 0);

    // A direct implementation receives genuinely uninitialized capacity.
    let mut direct = DirectReadBuf {
        data: b"direct",
        observed_init: Vec::new(),
    };
    assert_eq!(buffer.fill(&mut direct).unwrap(), FillResult::Complete(6));
    assert_eq!(direct.observed_init, [false]);
    assert_eq!(buffer.buf(), b"direct");
    assert_eq!(buffer.initialized, buffer.len);

    // Clearing direct-read data returns the buffer to a wholly uninitialized logical state.
    buffer.clear();
    assert_eq!(buffer.initialized, 0);

    // The default Read::read_buf fallback initializes all spare capacity before calling read.
    let mut default = DefaultRead {
        inner: Cursor::new(b"fallback"),
    };
    assert_eq!(buffer.fill(&mut default).unwrap(), FillResult::Complete(8));
    assert_eq!(buffer.buf(), b"fallback");
    assert_eq!(buffer.initialized, buffer.cap);

    // That initialization is retained across clear and reported to the next reader.
    buffer.clear();
    let mut direct = DirectReadBuf {
        data: b"reused",
        observed_init: Vec::new(),
    };
    assert_eq!(buffer.fill(&mut direct).unwrap(), FillResult::Complete(6));
    assert_eq!(direct.observed_init, [true]);
    assert_eq!(buffer.initialized, buffer.cap);

    // Growth adds uninitialized storage while preserving the old initialized spare prefix.
    let old_cap = buffer.cap;
    buffer.grow();
    assert_eq!(buffer.initialized, old_cap);
    let mut direct = DirectReadBuf {
        data: b"grown",
        observed_init: Vec::new(),
    };
    assert_eq!(buffer.fill(&mut direct).unwrap(), FillResult::Complete(5));
    assert_eq!(direct.observed_init, [true]);
    assert_eq!(buffer.buf(), b"reusedgrown");
    assert_eq!(buffer.initialized, old_cap);
}

#[test]
fn test_buffer_growth_segments_fallback_initialization() {
    let mut buffer = Buffer::new();
    let prefix = vec![b'a'; 1024];

    // The fallback initializes the original capacity while filling only the prefix.
    let mut initial = DefaultRead {
        inner: Cursor::new(&prefix),
    };
    assert_eq!(
        buffer.fill(&mut initial).unwrap(),
        FillResult::Complete(prefix.len())
    );
    let old_cap = buffer.cap;
    assert_eq!(buffer.initialized, old_cap);

    // Growth preserves that initialized boundary instead of forgetting the old spare region.
    buffer.grow();
    assert_eq!(buffer.initialized, old_cap);
    assert_eq!(buffer.cap, 2 * old_cap);

    let old_spare = old_cap - buffer.len;
    let data = vec![b'b'; old_spare + 1];
    let mut fallback = RecordingRead {
        data: &data,
        requested: Vec::new(),
    };

    assert_eq!(
        buffer.fill_amount(&mut fallback, data.len()).unwrap(),
        FillResult::Complete(data.len())
    );

    /* The first fallback call receives only the already-initialized old spare region. The second
    receives only the newly allocated region, so it initializes exactly the growth amount rather
    than the entire spare capacity. */
    assert_eq!(fallback.requested, [old_spare, old_cap]);
    assert_eq!(buffer.initialized, buffer.cap);
    assert_eq!(&buffer.buf()[..prefix.len()], prefix);
    assert_eq!(&buffer.buf()[prefix.len()..], data);
}

#[test]
fn test_buffer_read_buf_partial_error_preserves_state() {
    for kind in [io::ErrorKind::Other, io::ErrorKind::Interrupted] {
        let mut buffer = Buffer::new();
        buffer.inject_test_data(b"kept");
        buffer.consume(2);

        let original_len = buffer.len;
        let original_pos = buffer.pos;
        let original_initialized = buffer.initialized;
        let mut reader = PartialErrorRead {
            data: b"discarded",
            kind,
            calls: 0,
        };

        let error = buffer.fill(&mut reader).unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(reader.calls, 1);
        assert_eq!(buffer.buf(), b"kept");
        assert_eq!(buffer.len, original_len);
        assert_eq!(buffer.pos, original_pos);
        assert_eq!(buffer.initialized, original_initialized);

        // A later read safely overwrites the logically discarded partial bytes.
        let mut recovery = DirectReadBuf {
            data: b"next",
            observed_init: Vec::new(),
        };
        assert_eq!(buffer.fill(&mut recovery).unwrap(), FillResult::Complete(4));
        assert_eq!(recovery.observed_init, [false]);
        assert_eq!(buffer.buf(), b"keptnext");
    }
}

/* Coverage note: `read_once` Read, Eof, Capped, and growth paths are exercised
 * by the `fill`, `fill_amount`, `fill_to_end`, and `fill_while` tests.
 */

// -----------------------------------------------------------------------------
// Buffer - Fill
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_fill() {
    let mut buffer = Buffer::new();
    let data = "Hello, World!";
    let rem = CHUNK_SIZE % data.len();

    // `CHUNK_SIZE` must not divide `data.len()` evenly or this test won't work
    assert_ne!(rem, 0);

    // Let's start with an EOF test
    let cur = Cursor::new("");
    let read = buffer.fill(cur).unwrap();

    // We should not have read any bytes
    assert_eq!(read, FillResult::Eof(0));
    assert_eq!(buffer.len(), 0);

    // While there is enough space to add `data` once more
    while buffer.len() + data.len() < buffer.cap() {
        let cur = Cursor::new(data);
        let read = buffer.fill(cur).unwrap();

        // All bytes should have been read and the data should match
        assert_eq!(read, FillResult::Complete(data.len()));
        assert_eq!(
            &buffer.buf()[(buffer.len() - read.count())..],
            data.as_bytes()
        );
    }

    // The remaining space should match `rem`
    assert_eq!(buffer.cap() - buffer.len(), rem);

    // Fill the last bit
    let cur = Cursor::new(data);
    let read = buffer.fill(cur).unwrap();

    // Only `rem` bytes should have been read and the data should match
    assert_eq!(read, FillResult::Complete(rem));
    assert_eq!(
        &buffer.buf()[(buffer.len() - read.count())..],
        &data.as_bytes()[..read.count()]
    );
    assert_eq!(buffer.len(), buffer.cap());

    // Try to fill once more now that we're full
    let cur = Cursor::new(data);
    let read = buffer.fill(cur).unwrap();

    // We should have not read anything
    assert_eq!(read, FillResult::Complete(0));
}

#[test]
fn test_buffer_fill_amount() {
    let mut buffer = Buffer::new();
    let raw = "Hello, World!";
    let data = raw.repeat(6000); // > 8 × `CHUNK_SIZE`

    // Let's start with an EOF test
    let cur = Cursor::new("");
    let read = buffer.fill_amount(cur, 123).unwrap();

    // We should not have read any bytes
    assert_eq!(read, FillResult::Eof(0));
    assert_eq!(buffer.len(), 0);

    // This time, read a bit before hitting EOF
    let cur = Cursor::new(raw);
    let read = buffer.fill_amount(cur, 123).unwrap();

    // We should have one instance of `raw`
    assert_eq!(read, FillResult::Eof(raw.len()));
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());

    // Fill the buffer to more data for the next test, reads are "at least"
    let mut cur = Cursor::new(&data);
    let read = buffer.fill_amount(&mut cur, 2 * CHUNK_SIZE).unwrap();

    // We should have 3 × `CHUNK_SIZE` bytes of data as there were bytes left in the buffer
    assert_eq!(read, FillResult::Complete(3 * CHUNK_SIZE - raw.len()));
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read a big amount of data, a bit more than 2 × `CHUNK_SIZE`
    let cur = Cursor::new(&data);
    let read = buffer.fill_amount(cur, 2 * CHUNK_SIZE + 1).unwrap();

    // We should have 3 × `CHUNK_SIZE` bytes of data since that's the next multiple
    assert_eq!(read, FillResult::Complete(3 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match

    // Discard everything for a clean slate
    buffer.discard();

    /* Test error when requesting more than the buffer can accommodate. The buffer cannot grow
    beyond `MAX_SUPPORTED_CAPACITY`, so
    `amt > MAX_SUPPORTED_CAPACITY - self.len` is an unfulfillable request. */
    let cur = Cursor::new(&data);
    let result = buffer.fill_amount(cur, MAX_SUPPORTED_CAPACITY + 1);

    // We should get an InvalidInput error
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

    // Even with some data already in the buffer, requesting more than the remaining capacity errors
    let cur = Cursor::new(&data);
    buffer.fill_amount(cur, CHUNK_SIZE).unwrap(); // Add some data first

    let cur = Cursor::new(&data);
    let result = buffer.fill_amount(
        cur,
        MAX_SUPPORTED_CAPACITY, // Now this exceeds remaining capacity
    );

    // We should get an InvalidInput error
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

/* Coverage note: `fill_amount` relies on `grow_targeted_linear`, `read_once`,
 * and `shrink_targeted` on EOF. Those helpers are tested separately; this
 * section covers `fill_amount`-specific behavior.
 */

#[test]
fn test_buffer_fill_exact() {
    let mut buffer = Buffer::new();
    let raw = "Hello, World!";
    let data = raw.repeat(6000); // > 8 × `CHUNK_SIZE`

    // Let's start with an EOF test (requesting more than available)
    let cur = Cursor::new(raw);
    let result = buffer.fill_exact(
        cur, 100, // Request more than `raw.len()`
    );

    // We should get an UnexpectedEof error
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

    // Buffer state is unspecified after error, so discard and start fresh
    buffer.discard();

    // Now let's read exactly what's available
    let cur = Cursor::new(raw);
    buffer.fill_exact(cur, raw.len()).unwrap();

    // We should have exactly `raw.len()` bytes
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());

    // Fill more data on top of existing data
    let mut cur = Cursor::new(&data);
    buffer.fill_exact(&mut cur, 2 * CHUNK_SIZE).unwrap();

    // We should have `raw.len() + 2 × CHUNK_SIZE` bytes
    assert_eq!(buffer.len(), raw.len() + 2 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read a big amount of data, specifically 3 × `CHUNK_SIZE` bytes
    let cur = Cursor::new(&data);
    buffer.fill_exact(cur, 3 * CHUNK_SIZE).unwrap();

    // We should have exactly 3 × `CHUNK_SIZE` bytes
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match

    // Discard everything for a clean slate
    buffer.discard();

    /* Test error when requesting more than the buffer can accommodate. The buffer cannot grow
    beyond `MAX_SUPPORTED_CAPACITY`, so
    `amt > MAX_SUPPORTED_CAPACITY - self.len` is an unfulfillable request. */
    let cur = Cursor::new(&data);
    let result = buffer.fill_exact(cur, MAX_SUPPORTED_CAPACITY + 1);

    // We should get an InvalidInput error
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

    // Even with some data already in the buffer, requesting more than the remaining capacity errors
    let cur = Cursor::new(&data);
    buffer.fill_exact(cur, CHUNK_SIZE).unwrap(); // Add some data first

    let cur = Cursor::new(&data);
    let result = buffer.fill_exact(
        cur,
        MAX_SUPPORTED_CAPACITY, // Now this exceeds remaining capacity
    );

    // We should get an InvalidInput error
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

    /* `read_buf_exact` can return `Ok(())` without filling the cursor. That must be reported as an
    unexpected EOF, and the unfilled bytes must not become part of the buffer's data */

    // No progress at all
    let mut buffer = Buffer::new();
    let reader = ScriptedReadExact {
        data: b"ab",
        script: vec![(0, Then::Succeed)],
        calls: 0,
    };
    let error = buffer.fill_exact(reader, 2).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(buffer.buf(), b"");

    // Partial progress, after which the space is still safe to fill
    let reader = ScriptedReadExact {
        data: b"ab",
        script: vec![(1, Then::Succeed)],
        calls: 0,
    };
    let error = buffer.fill_exact(reader, 2).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(buffer.buf(), b"");
    buffer.fill_exact(Cursor::new(b"cd"), 2).unwrap();
    assert_eq!(buffer.buf(), b"cd");

    /* A request that spans initialized spare capacity and new, uninitialized capacity is read in
    two parts. The default `read_buf` initializes the whole free space, so after this fill the
    rest of the first chunk is initialized, and a chunk-sized request needs new capacity too */
    let mut buffer = Buffer::new();
    buffer
        .fill(DefaultRead {
            inner: Cursor::new(b"abc"),
        })
        .unwrap();
    let reader = ScriptedReadExact {
        data: &data.as_bytes()[..CHUNK_SIZE],
        // The initialized part fills, the uninitialized part does not
        script: vec![(usize::MAX, Then::Succeed), (0, Then::Succeed)],
        calls: 0,
    };
    let error = buffer.fill_exact(reader, CHUNK_SIZE).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(buffer.buf(), b"abc");

    /* An implementation can also append to the second part and then fail or panic. Neither may
    change the data, and the buffer must stay consistent for a later fill across the same boundary */
    for then in [Then::Fail, Then::Panic] {
        let mut buffer = Buffer::new();
        buffer
            .fill(DefaultRead {
                inner: Cursor::new(b"abc"),
            })
            .unwrap();
        let reader = ScriptedReadExact {
            data: &data.as_bytes()[..CHUNK_SIZE],
            script: vec![(usize::MAX, Then::Succeed), (1, then)],
            calls: 0,
        };
        let outcome = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            buffer.fill_exact(reader, CHUNK_SIZE)
        }));

        if matches!(then, Then::Fail) {
            assert_eq!(outcome.unwrap().unwrap_err().kind(), io::ErrorKind::Other);
        } else {
            assert!(outcome.is_err(), "{then:?} should have panicked");
        }
        assert_eq!(buffer.buf(), b"abc");
        assert!(buffer.len <= buffer.initialized && buffer.initialized <= buffer.cap);

        // A later fill across the same boundary writes the discarded bytes again
        let source = Cursor::new(&data.as_bytes()[..CHUNK_SIZE]);
        buffer.fill_exact(source, CHUNK_SIZE).unwrap();

        assert_eq!(&buffer.buf()[..3], b"abc");
        assert_eq!(&buffer.buf()[3..], &data.as_bytes()[..CHUNK_SIZE]);
        assert!(buffer.len <= buffer.initialized && buffer.initialized <= buffer.cap);
    }
}

/* Coverage note: `fill_exact` relies on `grow_targeted_linear` for preallocation.
 * That helper is tested separately; this section covers `fill_exact`-specific behavior.
 */

// -----------------------------------------------------------------------------
// Buffer - fill_to_end
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_fill_to_end() {
    let mut buffer = Buffer::new();

    // Let's start with an empty reader (immediate EOF)
    let cur = Cursor::new("");
    let read = buffer.fill_to_end(cur).unwrap();

    // We should not have read any bytes
    assert_eq!(read, 0);
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Capacity unchanged

    // Read some data that fits within a single chunk
    let raw = "Hello, World!";
    let cur = Cursor::new(raw);
    let read = buffer.fill_to_end(cur).unwrap();

    // We should have read all the data
    assert_eq!(read, raw.len());
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());
    assert_eq!(buffer.cap(), CHUNK_SIZE); // No growth needed

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that exactly fills one chunk; final capacity should stay at one chunk
    let data = raw.repeat(4000); // > 5 × `CHUNK_SIZE`
    let cur = Cursor::new(&data.as_bytes()[..CHUNK_SIZE]);
    let read = buffer.fill_to_end(cur).unwrap();

    // We should have read exactly one chunk
    assert_eq!(read, CHUNK_SIZE);
    assert_eq!(buffer.len(), CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Grew to 2× during the read, then shrunk back

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that spans multiple chunks to exercise growth
    let cur = Cursor::new(&data.as_bytes()[..5 * CHUNK_SIZE]);
    let read = buffer.fill_to_end(cur).unwrap();

    // We should have read all the data
    assert_eq!(read, 5 * CHUNK_SIZE);
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    // Capacity should have shrunk back to fit the data (linear rounding)
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that is not a multiple of `CHUNK_SIZE` to test shrink behavior
    let cur = Cursor::new(&data.as_bytes()[..3 * CHUNK_SIZE + 123]);
    let read = buffer.fill_to_end(cur).unwrap();

    // We should have read all the data
    assert_eq!(read, 3 * CHUNK_SIZE + 123);
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE + 123);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    // Capacity should be the next linear multiple above the data length
    assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read into a buffer that already has data to test appending behavior
    let cur = Cursor::new(raw);
    buffer.fill_to_end(cur).unwrap();

    let cur = Cursor::new(&data.as_bytes()[..2 * CHUNK_SIZE]);
    let read = buffer.fill_to_end(cur).unwrap();

    // We should have appended to the existing data
    assert_eq!(read, 2 * CHUNK_SIZE);
    assert_eq!(buffer.len(), raw.len() + 2 * CHUNK_SIZE);
    // The first part should still be intact
    assert_eq!(&buffer.buf()[..raw.len()], raw.as_bytes());
    // Capacity should accommodate the combined data
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);

    /* Input that does not fit below the supported maximum, here lowered to three chunks, is an
    error rather than success with input left unread */
    let _limit = UncappedGrowthLimit::set(3 * CHUNK_SIZE);
    let mut buffer = Buffer::new();
    let mut cur = Cursor::new(&data.as_bytes()[..4 * CHUNK_SIZE]);
    let err = buffer.fill_to_end(&mut cur).unwrap_err();

    assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
    assert_eq!(buffer.len(), 3 * CHUNK_SIZE); // bytes read before the limit are retained
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    assert_eq!(cur.position(), u64::try_from(3 * CHUNK_SIZE).unwrap()); // rest left unread
}

/* Coverage note: `fill_to_end` relies on `read_once` and `shrink_targeted`.
 * Those behaviors are tested separately; this section covers method-specific behavior.
 */

// -----------------------------------------------------------------------------
// Buffer - fill_while
// -----------------------------------------------------------------------------

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Exercises the full fill_while behavior matrix in one place"
)]
fn test_buffer_fill_while() {
    let mut buffer = Buffer::new();
    let raw = "Hello, World!";
    let data = raw.repeat(6000); // > 8 × `CHUNK_SIZE`

    // Let's start with an empty reader (immediate EOF)
    let cur = Cursor::new("");
    let read = buffer.fill_while(cur, |_| true, None).unwrap();

    // We should not have read any bytes
    assert_eq!(read, UnboundedFillResult::Eof(0));
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Capacity unchanged

    // Read some data where the predicate stops mid-stream (looking for a space)
    let cur = Cursor::new(raw);
    let read = buffer
        .fill_while(cur, |d| !d.contains(&b' '), None)
        .unwrap();

    // The predicate should have stopped, and the buffer should contain a space
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert!(buffer.buf().contains(&b' '));
    assert_eq!(buffer.cap(), CHUNK_SIZE); // No growth needed

    // Discard everything for a clean slate
    buffer.discard();

    // Read data where the predicate is never satisfied, should reach EOF
    let cur = Cursor::new(raw);
    let read = buffer
        .fill_while(cur, |d| !d.contains(&b'\n'), None)
        .unwrap();

    // We should have hit EOF with all the data read
    assert_eq!(read, UnboundedFillResult::Eof(raw.len()));
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that spans multiple chunks to exercise growth
    let cur = Cursor::new(&data.as_bytes()[..5 * CHUNK_SIZE]);
    let read = buffer
        .fill_while(cur, |d| !d.contains(&b'\n'), None)
        .unwrap();

    // We should have hit EOF after reading all the data
    assert_eq!(read, UnboundedFillResult::Eof(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    // Capacity should have shrunk back to fit the data (linear rounding)
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read into a buffer that already has data to test the predicate sees full unconsumed data
    buffer.inject_test_data(b"pre:");
    let cur = Cursor::new(raw);
    let read = buffer
        .fill_while(
            cur,
            |d| {
                // The predicate should always see the "pre:" prefix
                assert!(d.starts_with(b"pre:"));
                !d.contains(&b' ')
            },
            None,
        )
        .unwrap();

    // The predicate should have stopped once it saw the space in "Hello, World!"
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert_eq!(&buffer.buf()[..4], b"pre:");

    // Discard everything for a clean slate
    buffer.discard();

    // Read with consumed data (pos > 0), the predicate should only see unconsumed data
    buffer.inject_test_data(b"consumed:kept:");
    buffer.consume(9); // consume "consumed:"

    let cur = Cursor::new(raw);
    let read = buffer
        .fill_while(
            cur,
            |d| {
                // Should see "kept:" prefix, not "consumed:"
                assert!(d.starts_with(b"kept:"));
                !d.contains(&b' ')
            },
            None,
        )
        .unwrap();

    // The predicate should have stopped
    assert!(matches!(read, UnboundedFillResult::Complete(_)));

    // Discard everything for a clean slate
    buffer.discard();

    // Test growth_limit, cap at `CHUNK_SIZE` with a reader larger than that
    let big_data = vec![b'a'; CHUNK_SIZE * 3];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer.fill_while(cur, |_| true, Some(CHUNK_SIZE)).unwrap();

    // We should have hit the capacity ceiling
    assert!(matches!(read, UnboundedFillResult::Capped(_)));
    assert_eq!(buffer.len(), CHUNK_SIZE); // Filled to cap
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Did not grow beyond

    // Discard everything for a clean slate
    buffer.discard();

    // Test growth_limit with `None`, behaves like unbounded, reads to EOF
    let cur = Cursor::new(&data.as_bytes()[..4 * CHUNK_SIZE]);
    let read = buffer.fill_while(cur, |_| true, None).unwrap();

    // We should have hit EOF
    assert_eq!(read, UnboundedFillResult::Eof(4 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 4 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match

    // Discard everything for a clean slate
    buffer.discard();

    // Condition already fulfilled in existing data, should return without reading
    buffer.inject_test_data(b"has a space here");
    let cur = Cursor::new(b"unreachable");
    let read = buffer
        .fill_while(cur, |d| !d.contains(&b' '), None)
        .unwrap();

    // Should complete immediately with 0 bytes read
    assert_eq!(read, UnboundedFillResult::Complete(0));
    assert_eq!(buffer.buf(), b"has a space here");

    // Discard everything for a clean slate
    buffer.discard();

    /* If the read that reaches the growth limit also makes the predicate fail, the result should be
    `Complete`, not `Capped`. `Capped` is only returned before a read when another read would be
    needed but no more growth is allowed */
    buffer.inject_test_data(&vec![b'a'; CHUNK_SIZE]);

    let mut reader_data = vec![b'b'; CHUNK_SIZE - 512];
    reader_data.push(b'\0'); // Delimiter that makes the predicate false
    reader_data.extend_from_slice(&[b'c'; 511]); // Pad to exactly one chunk

    let read = buffer
        .fill_while(
            Cursor::new(&reader_data),
            |data| !data.contains(&b'\0'),
            Some(2 * CHUNK_SIZE),
        )
        .unwrap();

    assert_eq!(read, UnboundedFillResult::Complete(CHUNK_SIZE));
    assert_eq!(buffer.len(), 2 * CHUNK_SIZE);
    assert!(buffer.buf().contains(&b'\0'));
    assert!(buffer.buf()[..CHUNK_SIZE].iter().all(|&b| b == b'a'));

    // Test non-aligned growth_limit, it should round up and then degrade to linear at the ceiling
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    let big_data = vec![b'a'; CHUNK_SIZE * 6];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer
        .fill_while(cur, |_| true, Some(5 * CHUNK_SIZE - 1))
        .unwrap();

    // We should have filled exactly to the rounded ceiling without overshooting to 8 * CHUNK_SIZE
    assert_eq!(read, UnboundedFillResult::Capped(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
}

/* Coverage note: `fill_while` relies on `read_once` and `shrink_targeted`.
 * Those behaviors are tested separately; this section covers method-specific behavior.
 */

// -----------------------------------------------------------------------------
// Buffer - fill_until
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_fill_until() {
    let mut buffer = Buffer::new();
    let raw = "Hello, World!";
    let data = raw.repeat(6000); // > 8 × `CHUNK_SIZE`

    // Let's start with an empty reader (immediate EOF)
    let cur = Cursor::new("");
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // We should not have read any bytes
    assert_eq!(read, UnboundedFillResult::Eof(0));
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Capacity unchanged

    // Read some data where the delimiter is present
    let cur = Cursor::new(b"key=value\nother");
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // The delimiter should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert!(buffer.buf().contains(&b'\n'));
    assert_eq!(buffer.cap(), CHUNK_SIZE); // No growth needed

    // Discard everything for a clean slate
    buffer.discard();

    // Read data where the delimiter is never found, should reach EOF
    let cur = Cursor::new(raw);
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // We should have hit EOF with all the data read
    assert_eq!(read, UnboundedFillResult::Eof(raw.len()));
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that spans multiple chunks to exercise growth
    let cur = Cursor::new(&data.as_bytes()[..5 * CHUNK_SIZE]);
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // We should have hit EOF after reading all the data (no newlines in `raw`)
    assert_eq!(read, UnboundedFillResult::Eof(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    // Capacity should have shrunk back to fit the data (linear rounding)
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read into a buffer that already has data
    buffer.inject_test_data(b"pre:");
    let cur = Cursor::new(b"data\nmore");
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // The delimiter should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert_eq!(&buffer.buf()[..4], b"pre:");
    assert!(buffer.buf().contains(&b'\n'));

    // Discard everything for a clean slate
    buffer.discard();

    // Read with consumed data (pos > 0), search should only cover unconsumed data
    buffer.inject_test_data(b"consumed\nkept:");
    buffer.consume(9); // consume "consumed\n"

    // The delimiter is in the consumed part, so a search for '\n' should NOT find it
    let cur = Cursor::new(b"more data");
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // We should have hit EOF, no newline in the unconsumed region
    assert!(matches!(read, UnboundedFillResult::Eof(_)));

    // Discard everything for a clean slate
    buffer.discard();

    // Test growth_limit, cap at `CHUNK_SIZE` with a reader larger than that
    let big_data = vec![b'a'; CHUNK_SIZE * 3];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer.fill_until(cur, b'\n', Some(CHUNK_SIZE)).unwrap();

    // We should have hit the capacity ceiling
    assert!(matches!(read, UnboundedFillResult::Capped(_)));
    assert_eq!(buffer.len(), CHUNK_SIZE); // Filled to cap
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Did not grow beyond

    // Discard everything for a clean slate
    buffer.discard();

    // Delimiter already present in existing data, should return without reading
    buffer.inject_test_data(b"already\nhere");
    let cur = Cursor::new(b"unreachable");
    let read = buffer.fill_until(cur, b'\n', None).unwrap();

    // Should complete immediately with 0 bytes read
    assert_eq!(read, UnboundedFillResult::Complete(0));
    assert_eq!(buffer.buf(), b"already\nhere");

    // Test non-aligned growth_limit, it should round up and then degrade to linear at the ceiling
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    let big_data = vec![b'a'; CHUNK_SIZE * 6];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer
        .fill_until(cur, b'\n', Some(5 * CHUNK_SIZE - 1))
        .unwrap();

    // We should have filled exactly to the rounded ceiling without overshooting to 8 * CHUNK_SIZE
    assert_eq!(read, UnboundedFillResult::Capped(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
}

/* Coverage note: `fill_until` relies on `read_once` and `shrink_targeted`.
 * Those behaviors are tested separately; this section covers method-specific behavior.
 */

// -----------------------------------------------------------------------------
// Buffer - UTF-8 Helpers
// -----------------------------------------------------------------------------

/* Test data note: these UTF-8 tests use `"Hello, 世界!"` to exercise char boundaries.
 * Byte layout: "Hello, " = 7 bytes, '世' = 3 bytes, '界' = 3 bytes, '!' = 1 byte.
 */

#[test]
fn test_buffer_align_pos_to_char() {
    let mut buffer = Buffer::new();
    let data = "Hello, 世界!"; // World in Japanese
    let cur = Cursor::new(data);
    buffer.fill(cur).unwrap();

    // Let's start with an offset that is already on a char boundary
    let aligned = buffer.align_pos_to_char(5);
    assert_eq!(aligned, 5); // Start of ','

    // Next let's try one byte into '世', this should return the start offset
    let aligned = buffer.align_pos_to_char(8);
    assert_eq!(aligned, 7); // Aligns back to start of '世'

    // And again with the second byte into '世'
    let aligned = buffer.align_pos_to_char(9);
    assert_eq!(aligned, 7); // Still aligns back to start of '世'

    // The offset should clamp to len as it's max
    let aligned = buffer.align_pos_to_char(100);
    assert_eq!(aligned, buffer.len()); // Clamped to len

    // The offset should clamp to pos as it's min
    buffer.consume(10); // Now pos = 10 (start of '界')
    let aligned = buffer.align_pos_to_char(2);
    assert_eq!(aligned, 10); // Clamped to pos

    // Discard everything for a clean slate
    buffer.discard();

    // For an edge-case test, let's use some random non-UTF-8 bytes
    let garbage: [u8; 8] = [
        0b1010_1010, // 0xAA - valid continuation byte (10xxxxxx)
        0b1100_0000, // 0xC0 - invalid: would start 2-byte seq but is overlong
        0b1011_1111, // 0xBF - valid continuation byte (10xxxxxx)
        0b1000_0000, // 0x80 - valid continuation byte (10xxxxxx)
        0b1111_1000, // 0xF8 - invalid: would start 5-byte seq (not valid UTF-8)
        0b1111_1111, // 0xFF - invalid: all bits set (not valid UTF-8)
        0b1100_0001, // 0xC1 - invalid: would start 2-byte seq but is overlong
        0b1001_0101, // 0x95 - valid continuation byte (10xxxxxx)
    ];
    let cur = Cursor::new(garbage);
    buffer.fill(cur).unwrap();

    // Should find 0xC0 at position 1
    let aligned = buffer.align_pos_to_char(3);
    assert_eq!(aligned, 1);

    // Should find 0xF8 at position 4
    let aligned = buffer.align_pos_to_char(4);
    assert_eq!(aligned, 4);

    // Discard everything for a clean slate
    buffer.discard();

    // Full buffer (len == cap): must not panic
    buffer.inject_test_data(&[b'A'; CHUNK_SIZE]);
    assert_eq!(buffer.len(), buffer.cap());
    let aligned = buffer.align_pos_to_char(buffer.len());
    assert_eq!(aligned, buffer.len());

    // Discard everything for a clean slate
    buffer.discard();

    /* Complete trailing multi-byte char: 世 = [0xE4, 0xB8, 0x96].
    self.len is a valid boundary → returns self.len. */
    buffer.inject_test_data(b"Hello\xE4\xB8\x96");
    let aligned = buffer.align_pos_to_char(buffer.len());
    assert_eq!(aligned, buffer.len());

    // Discard everything for a clean slate
    buffer.discard();

    /* Incomplete trailing 3-byte sequence: first 2 bytes of 世.
    self.len is mid-character → returns start of the incomplete sequence. */
    buffer.inject_test_data(b"Hello\xE4\xB8");
    let aligned = buffer.align_pos_to_char(buffer.len());
    assert_eq!(aligned, 5); // start of the incomplete sequence

    // Discard everything for a clean slate
    buffer.discard();

    // Incomplete trailing 4-byte sequence: only the leading byte
    buffer.inject_test_data(b"Hello\xF0");
    let aligned = buffer.align_pos_to_char(buffer.len());
    assert_eq!(aligned, 5);

    // Discard everything for a clean slate
    buffer.discard();

    // Empty region (pos == len): returns self.len
    assert_eq!(buffer.pos(), buffer.len());
    let aligned = buffer.align_pos_to_char(buffer.len());
    assert_eq!(aligned, buffer.len());
}

#[test]
fn test_buffer_align_pos_to_next_char() {
    let mut buffer = Buffer::new();
    let data = "Hello, 世界!";
    let cur = Cursor::new(data);
    buffer.fill(cur).unwrap();

    // Let's start with an offset that is already on a char boundary
    let aligned = buffer.align_pos_to_next_char(5);
    assert_eq!(aligned, 5); // Start of ','

    // Next let's try one byte into '世', this should return the start offset of the next char
    let aligned = buffer.align_pos_to_next_char(8);
    assert_eq!(aligned, 10); // Aligns forward to start of '界'

    // And again with the second byte into '世'
    let aligned = buffer.align_pos_to_next_char(9);
    assert_eq!(aligned, 10); // Still aligns forward to start of '界'

    // The offset should clamp to len as it's max
    let aligned = buffer.align_pos_to_next_char(100);
    assert_eq!(aligned, buffer.len()); // Clamped to len

    // The offset should clamp to pos as it's min
    buffer.consume(10); // Now pos = 10 (start of '界')
    let aligned = buffer.align_pos_to_next_char(2);
    assert_eq!(aligned, 10); // Clamped to pos

    // Discard everything for a clean slate
    buffer.discard();

    // For an edge-case test, let's use some random non-UTF-8 bytes
    let garbage: [u8; 8] = [
        0b1010_1010, // 0xAA - valid continuation byte (10xxxxxx)
        0b1100_0000, // 0xC0 - invalid: would start 2-byte seq but is overlong
        0b1011_1111, // 0xBF - valid continuation byte (10xxxxxx)
        0b1000_0000, // 0x80 - valid continuation byte (10xxxxxx)
        0b1111_1000, // 0xF8 - invalid: would start 5-byte seq (not valid UTF-8)
        0b1111_1111, // 0xFF - invalid: all bits set (not valid UTF-8)
        0b1100_0001, // 0xC1 - invalid: would start 2-byte seq but is overlong
        0b1001_0101, // 0x95 - valid continuation byte (10xxxxxx)
    ];
    let cur = Cursor::new(garbage);
    buffer.fill(cur).unwrap();

    // Should find 0xF8 at position 4
    let aligned = buffer.align_pos_to_next_char(2);
    assert_eq!(aligned, 4);

    // Should find 0xFF at position 5
    let aligned = buffer.align_pos_to_next_char(5);
    assert_eq!(aligned, 5);
}

/* Coverage note: `as_str` is a thin wrapper over `as_str_from(self.pos())`.
 * Its behavior is covered by the `as_str_from` tests.
 */

#[test]
fn test_buffer_as_str_from() {
    let mut buffer = Buffer::new();
    let data = "Hello, 世界!";
    let cur = Cursor::new(data);
    buffer.fill(cur).unwrap();

    // Get the full string from the start
    let text = buffer.as_str_from(0).unwrap();
    assert_eq!(text, "Hello, 世界!");

    // Get substring from middle (on char boundary)
    let text = buffer.as_str_from(7).unwrap();
    assert_eq!(text, "世界!");

    // Get substring from middle of multibyte char (should skip to next char)
    let text = buffer.as_str_from(8).unwrap();
    assert_eq!(text, "界!"); // Skips incomplete '世'

    // Get substring from end
    let text = buffer.as_str_from(14).unwrap();
    assert_eq!(text, ""); // At end, returns empty string

    // Get substring beyond len (should clamp to len)
    let text = buffer.as_str_from(100).unwrap();
    assert_eq!(text, ""); // Beyond len, returns empty string

    // Test with partial UTF-8 at the end
    let mut buffer = Buffer::new();
    let full_data = "Hello, 世界";
    let bytes = full_data.as_bytes();
    let truncated = bytes.len() - 1; // Remove last byte of '界'
    let cur = Cursor::new(&bytes[0..truncated]);
    buffer.fill(cur).unwrap();

    let text = buffer.as_str_from(0).unwrap();
    assert_eq!(text, "Hello, 世"); // Incomplete '界' at end is trimmed

    // Test with invalid UTF-8 in the middle (not at boundaries)
    let mut buffer = Buffer::new();
    let mut invalid_utf8 = Vec::from(b"Hello");
    invalid_utf8.push(0b1000_0000); // Invalid continuation byte without start
    invalid_utf8.extend_from_slice(b"World!");
    buffer.inject_test_data(&invalid_utf8);

    let result = buffer.as_str_from(0);
    assert!(result.is_err()); // Should error on invalid UTF-8

    // Test with consumed data (pos > 0)
    let mut buffer = Buffer::new();
    let data = "Hello, World!";
    let cur = Cursor::new(data);
    buffer.fill(cur).unwrap();
    buffer.consume(7); // Consume "Hello, "

    // Trying to access before pos should clamp to pos
    let text = buffer.as_str_from(0).unwrap();
    assert_eq!(text, "World!"); // Clamped to pos=7

    let text = buffer.as_str_from(7).unwrap();
    assert_eq!(text, "World!"); // At pos
}

/* Coverage note: extra UTF-8 width cases are omitted here.
 * Boundary handling is covered by `align_pos_to_next_char`; this test focuses on UTF-8 validation.
 */

// -----------------------------------------------------------------------------
// Buffer - fill_until_char
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_fill_until_char() {
    let mut buffer = Buffer::new();

    // Let's start with an empty reader (immediate EOF)
    let cur = Cursor::new("");
    let read = buffer.fill_until_char(cur, '界', None).unwrap();

    // We should not have read any bytes
    assert_eq!(read, UnboundedFillResult::Eof(0));
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Capacity unchanged

    // Read some data containing a multibyte char delimiter
    let cur = Cursor::new("Hello, 世界!");
    let read = buffer.fill_until_char(cur, '界', None).unwrap();

    // The delimiter should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert_eq!(buffer.cap(), CHUNK_SIZE); // No growth needed

    // Discard everything for a clean slate
    buffer.discard();

    // Read with an ASCII char delimiter
    let cur = Cursor::new(b"key=value\nother");
    let read = buffer.fill_until_char(cur, '\n', None).unwrap();

    // The delimiter should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert!(buffer.buf().contains(&b'\n'));

    // Discard everything for a clean slate
    buffer.discard();

    // Read data where the char delimiter is never found, should reach EOF
    let cur = Cursor::new("Hello, World!");
    let read = buffer.fill_until_char(cur, '界', None).unwrap();

    // We should have hit EOF
    assert!(matches!(read, UnboundedFillResult::Eof(_)));
    assert_eq!(buffer.len(), 13);

    // Discard everything for a clean slate
    buffer.discard();

    // Test growth_limit, cap at `CHUNK_SIZE` with a reader larger than that
    let big_data = "a".repeat(CHUNK_SIZE * 3);
    let cur = Cursor::new(big_data.as_bytes());
    let read = buffer.fill_until_char(cur, '界', Some(CHUNK_SIZE)).unwrap();

    // We should have hit the capacity ceiling
    assert!(matches!(read, UnboundedFillResult::Capped(_)));
    assert_eq!(buffer.len(), CHUNK_SIZE); // Filled to cap
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Did not grow beyond

    // Discard everything for a clean slate
    buffer.discard();

    // Delimiter already present in existing data, should return without reading
    buffer.inject_test_data("Hello, 世界!".as_bytes());
    let cur = Cursor::new("unreachable");
    let read = buffer.fill_until_char(cur, '界', None).unwrap();

    // Should complete immediately with 0 bytes read
    assert_eq!(read, UnboundedFillResult::Complete(0));
    assert_eq!(buffer.buf(), "Hello, 世界!".as_bytes());

    // Test non-aligned growth_limit, it should round up and then degrade to linear at the ceiling
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    let big_data = "a".repeat(CHUNK_SIZE * 6);
    let cur = Cursor::new(big_data.as_bytes());
    let read = buffer
        .fill_until_char(cur, '界', Some(5 * CHUNK_SIZE - 1))
        .unwrap();

    // We should have filled exactly to the rounded ceiling without overshooting to 8 * CHUNK_SIZE
    assert_eq!(read, UnboundedFillResult::Capped(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
}

/* Coverage note: `fill_until_char` delegates to `fill_until_str`.
 * The shared behavior is covered by the `fill_until_str` and `shrink_targeted` tests.
 */

// -----------------------------------------------------------------------------
// Buffer - fill_until_str
// -----------------------------------------------------------------------------

#[test]
fn test_buffer_fill_until_str() {
    let mut buffer = Buffer::new();
    let raw = "Hello, World!";
    let data = raw.repeat(6000); // > 8 × `CHUNK_SIZE`

    // Let's start with an empty needle, should return immediately
    let cur = Cursor::new(raw);
    let read = buffer.fill_until_str(cur, "", None).unwrap();

    // We should get Complete(0) without reading anything
    assert_eq!(read, UnboundedFillResult::Complete(0));
    assert_eq!(buffer.len(), 0);

    // Let's try with an empty reader (immediate EOF)
    let cur = Cursor::new("");
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // We should not have read any bytes
    assert_eq!(read, UnboundedFillResult::Eof(0));
    assert_eq!(buffer.len(), 0);
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Capacity unchanged

    // Read some data where the needle is present
    let cur = Cursor::new(b"Hello, World!END more data");
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // The needle should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert_eq!(buffer.cap(), CHUNK_SIZE); // No growth needed

    // Discard everything for a clean slate
    buffer.discard();

    // Read data where the needle is never found, should reach EOF
    let cur = Cursor::new(raw);
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // We should have hit EOF with all the data read
    assert_eq!(read, UnboundedFillResult::Eof(raw.len()));
    assert_eq!(buffer.len(), raw.len());
    assert_eq!(buffer.buf(), raw.as_bytes());

    // Discard everything for a clean slate
    buffer.discard();

    // Read data that spans multiple chunks to exercise growth
    let cur = Cursor::new(&data.as_bytes()[..5 * CHUNK_SIZE]);
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // We should have hit EOF after reading all the data (no "END" in `raw`)
    assert_eq!(read, UnboundedFillResult::Eof(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.buf(), &data.as_bytes()[..buffer.len()]); // Data should match
    // Capacity should have shrunk back to fit the data (linear rounding)
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);

    // Discard everything for a clean slate
    buffer.discard();

    // Read into a buffer that already has data
    buffer.inject_test_data(b"pre:");
    let cur = Cursor::new(b"dataENDmore");
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // The needle should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));
    assert_eq!(&buffer.buf()[..4], b"pre:");

    // Discard everything for a clean slate
    buffer.discard();

    // Read with consumed data (pos > 0), search should only cover unconsumed data
    buffer.inject_test_data(b"consumedENDkept:");
    buffer.consume(11); // consume "consumedEND"

    // The needle is in the consumed part, so a search for "END" should NOT find it
    let cur = Cursor::new(b"more data");
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // We should have hit EOF, no "END" in the unconsumed region
    assert!(matches!(read, UnboundedFillResult::Eof(_)));

    // Discard everything for a clean slate
    buffer.discard();

    // Test growth_limit, cap at `CHUNK_SIZE` with a reader larger than that
    let big_data = vec![b'a'; CHUNK_SIZE * 3];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer.fill_until_str(cur, "END", Some(CHUNK_SIZE)).unwrap();

    // We should have hit the capacity ceiling
    assert!(matches!(read, UnboundedFillResult::Capped(_)));
    assert_eq!(buffer.len(), CHUNK_SIZE); // Filled to cap
    assert_eq!(buffer.cap(), CHUNK_SIZE); // Did not grow beyond

    // Discard everything for a clean slate
    buffer.discard();

    // Test with a multibyte needle to ensure the search works with UTF-8
    let cur = Cursor::new("Hello, 世界! The end.");
    let read = buffer.fill_until_str(cur, "世界", None).unwrap();

    // The needle should have been found
    assert!(matches!(read, UnboundedFillResult::Complete(_)));

    // Discard everything for a clean slate
    buffer.discard();

    // Needle already present in existing data, should return without reading
    buffer.inject_test_data(b"Hello, World!END more data");
    let cur = Cursor::new(b"unreachable");
    let read = buffer.fill_until_str(cur, "END", None).unwrap();

    // Should complete immediately with 0 bytes read
    assert_eq!(read, UnboundedFillResult::Complete(0));
    assert_eq!(buffer.buf(), b"Hello, World!END more data");

    // Test non-aligned growth_limit, it should round up and then degrade to linear at the ceiling
    let mut buffer = Buffer::with_capacity(4 * CHUNK_SIZE);
    let big_data = vec![b'a'; CHUNK_SIZE * 6];
    let cur = Cursor::new(&big_data[..]);
    let read = buffer
        .fill_until_str(cur, "END", Some(5 * CHUNK_SIZE - 1))
        .unwrap();

    // We should have filled exactly to the rounded ceiling without overshooting to 8 * CHUNK_SIZE
    assert_eq!(read, UnboundedFillResult::Capped(5 * CHUNK_SIZE));
    assert_eq!(buffer.len(), 5 * CHUNK_SIZE);
    assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);

    // Long Needle, Short Reads: -------------------------------------------------------------------

    /* One-byte reads keep the data shorter than a long needle for many reads. Until it is long
    enough to match, only the new bytes are decoded, then the search over the overlap takes over */
    let needle = "世界".repeat(8); // 48 bytes
    let data = format!("{}{needle}tail", "aé".repeat(4)); // The needle starts at byte 12

    // A needle that starts while the data is still shorter than it is found
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(data.as_bytes()),
        limit: 1,
    };
    let read = buffer.fill_until_str(source, &needle, None).unwrap();

    // The read that completed the needle was the last one
    let found_len = data.len() - "tail".len();
    assert_eq!(read, UnboundedFillResult::Complete(found_len));
    assert_eq!(buffer.buf(), &data.as_bytes()[..found_len]);

    // A needle longer than the whole input reaches EOF with every byte read
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(&data.as_bytes()[..found_len]),
        limit: 1,
    };
    let longer = format!("{data}!");
    let read = buffer.fill_until_str(source, &longer, None).unwrap();

    assert_eq!(read, UnboundedFillResult::Eof(found_len));
    assert_eq!(buffer.buf(), &data.as_bytes()[..found_len]);

    // Invalid UTF-8 is still reported while the data is too short to search
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(b"ab\xffcd"),
        limit: 1,
    };
    let error = buffer.fill_until_str(source, &needle, None).unwrap_err();

    // The read that brought in the invalid byte was the last one
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(buffer.buf(), b"ab\xff");

    // Consumed data does not count toward the length a match needs
    let mut buffer = Buffer::new();
    buffer.inject_test_data(b"ENDEN");
    buffer.consume(3); // Keeps "EN" unread
    let source = ShortReads {
        inner: Cursor::new(b"D"),
        limit: 1,
    };
    let read = buffer.fill_until_str(source, "ENDEND", None).unwrap();

    // Only "END" is unread, so "ENDEND" is not found
    assert_eq!(read, UnboundedFillResult::Eof(1));
    assert_eq!(buffer.buf(), b"ENDEND");

    // Invalid UTF-8: -----------------------------------------------------------------------------

    /* All unread data is validated, including bytes after the delimiter, so the same input can
    fail or succeed depending on how the source splits its reads */

    // An invalid byte after the delimiter, delivered in the same read, fails the search
    let mut buffer = Buffer::new();
    let error = buffer
        .fill_until_str(Cursor::new(b"END\xff"), "END", None)
        .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(buffer.buf(), b"END\xff"); // The bytes read stay in the buffer

    // The same bytes succeed when the first read ends after the delimiter
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(b"END\xff"),
        limit: 3,
    };
    let read = buffer.fill_until_str(source, "END", None).unwrap();

    assert_eq!(read, UnboundedFillResult::Complete(3));
    assert_eq!(buffer.buf(), b"END"); // The invalid byte was never read

    // A continuation byte at the start of the unread data is skipped, not an error
    let mut buffer = Buffer::new();
    let read = buffer
        .fill_until_str(Cursor::new(b"\x80END"), "END", None)
        .unwrap();

    assert_eq!(read, UnboundedFillResult::Complete(4));

    // An incomplete character at the very end is not an error either, even at EOF
    let mut buffer = Buffer::new();
    let read = buffer
        .fill_until_str(Cursor::new(b"prefix\xe4\xb8"), "END", None)
        .unwrap();

    assert_eq!(read, UnboundedFillResult::Eof(8));
    assert_eq!(buffer.buf(), b"prefix\xe4\xb8");

    // A stray continuation byte after decoded text fails too, even when it starts a read
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(b"ab\x80"),
        limit: 2,
    };
    let error = buffer.fill_until_str(source, "wxyz", None).unwrap_err(); // Longer than the data

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(buffer.buf(), b"ab\x80");

    // So does one before a one-byte needle, whose search starts where the decoded text ends
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(b"ab\x80\n"),
        limit: 2,
    };
    let error = buffer.fill_until_str(source, "\n", None).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(buffer.buf(), b"ab\x80\n");

    // Continuation bytes before any text are all skipped, even across reads
    let mut buffer = Buffer::new();
    let source = ShortReads {
        inner: Cursor::new(b"\x80\x80END"),
        limit: 1,
    };
    let read = buffer.fill_until_str(source, "END", None).unwrap();

    assert_eq!(read, UnboundedFillResult::Complete(5));
}

/* Coverage note: `fill_until_str` relies on `read_once` and `shrink_targeted`.
 * Those behaviors are tested separately; this section covers method-specific behavior.
 */
