//! Buffer with dynamic capacity management.
//!
//! The [`Buffer`] type provides standalone buffered I/O operations with both manual and automatic
//! growth and shrinking of its capacity. It is used as the internal buffer for the
//! [`Reader`](crate::Reader).
//!
//! # Example
//!
//! ```
//! use strata_reader::buffer::Buffer;
//! use std::io::Cursor;
//!
//! let mut buffer = Buffer::new();
//! let mut reader = Cursor::new(b"Hello, World!");
//!
//! // Fill the buffer from a reader
//! buffer.fill(&mut reader).unwrap();
//!
//! // Inspect the buffered data
//! let data = buffer.buf();
//! assert_eq!(data, b"Hello, World!");
//!
//! // Find the start of the second word and consume past it
//! let offset = data.iter().position(|&b| b == b' ').unwrap() + 1;
//! buffer.consume(offset);
//! assert_eq!(&buffer.buf()[buffer.pos()..], b"World!");
//! ```

use crate::constants::{CHUNK_SIZE, MAX_EXPONENTIAL_CAPACITY, MAX_SUPPORTED_CAPACITY};
use std::cmp;
use std::fmt::{self, Debug};
use std::io::{self, BorrowedBuf, Read};
use std::mem::MaybeUninit;

/// Result type for bounded fill operations.
///
/// The contained byte count represents the total bytes read from the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillResult {
    /// The requested fill completed in full without reaching EOF.
    ///
    /// Contains the total bytes read.
    Complete(usize),

    /// The reader reached end-of-file before the fill could complete.
    ///
    /// Contains the total bytes read before EOF.
    Eof(usize),
}

impl FillResult {
    /// Returns the byte count, regardless of completion status.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::FillResult;
    /// assert_eq!(FillResult::Complete(42).count(), 42);
    /// assert_eq!(FillResult::Eof(10).count(), 10);
    /// ```
    #[inline]
    pub const fn count(&self) -> usize {
        match self {
            Self::Complete(n) | Self::Eof(n) => *n,
        }
    }
}

/// Result type for unbounded fill operations.
///
/// The contained byte count represents the total bytes read from the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnboundedFillResult {
    /// The requested fill completed in full without reaching EOF or a growth limit.
    ///
    /// Contains the total bytes read.
    Complete(usize),

    /// The reader reached end-of-file before the fill could complete.
    ///
    /// Contains the total bytes read before EOF.
    Eof(usize),

    /// The operation was capped before it could complete.
    ///
    /// Contains the total bytes read before the limit was reached.
    Capped(usize),
}

impl UnboundedFillResult {
    /// Returns the byte count, regardless of completion status.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::UnboundedFillResult;
    /// assert_eq!(UnboundedFillResult::Complete(42).count(), 42);
    /// assert_eq!(UnboundedFillResult::Eof(10).count(), 10);
    /// assert_eq!(UnboundedFillResult::Capped(100).count(), 100);
    /// ```
    #[inline]
    pub const fn count(&self) -> usize {
        match self {
            Self::Complete(n) | Self::Eof(n) | Self::Capped(n) => *n,
        }
    }
}

impl From<FillResult> for UnboundedFillResult {
    #[inline]
    fn from(result: FillResult) -> Self {
        match result {
            FillResult::Complete(n) => UnboundedFillResult::Complete(n),
            FillResult::Eof(n) => UnboundedFillResult::Eof(n),
        }
    }
}

/// Result of a single grow-and-read cycle performed by [`Buffer::read_once`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadOnce {
    /// Successfully read bytes.
    ///
    /// `Buffer::len` and `total_bytes_read` have been updated.
    Read,
    /// The reader returned 0 bytes.
    Eof,
    /// The buffer is full and isn't allowed to grow further.
    Capped,
}

/// A dynamically sized buffer with chunked capacity management.
///
/// Provides buffered I/O with automatic capacity growth. Used as the internal buffer for the
/// [`Reader`](crate::Reader).
///
/// # Capacity Management
///
/// All capacities are multiples of [`CHUNK_SIZE`], and at least one chunk. Growth is exponential,
/// to power-of-two multiples of `CHUNK_SIZE`, or linear, to the nearest multiple; shrinking is
/// linear. Which operations change the capacity, and how:
///
/// - [`fill`](Self::fill) reads into the free space only and never grows the buffer.
/// - [`fill_amount`](Self::fill_amount) and [`fill_exact`](Self::fill_exact) grow linearly, before
///   reading, to fit the requested amount. `fill_amount` releases that growth if it reaches EOF
///   first, and `fill_exact` keeps it.
/// - [`fill_to_end`](Self::fill_to_end), [`fill_while`](Self::fill_while), and the `fill_until`
///   methods grow exponentially each time the buffer is full, with a last linear step up to their
///   growth limit. On completion or EOF they release that growth, back to the starting capacity or
///   the smallest that holds the data, whichever is larger. After a read error, or when they stop
///   at the limit, they keep it.
/// - [`grow`](Self::grow) and [`grow_targeted`](Self::grow_targeted) grow exponentially, and
///   [`grow_targeted_linear`](Self::grow_targeted_linear) linearly.
/// - [`shrink`](Self::shrink) shrinks to the smallest capacity that holds the data, and
///   [`shrink_targeted`](Self::shrink_targeted) to that or a target, whichever is larger. Neither
///   ever grows the buffer. [`discard`](Self::discard) clears the data, then shrinks to one chunk.
/// - When any data is consumed, [`take_consumed`](Self::take_consumed) gives both the returned and
///   the remaining buffer the smallest capacity that holds their data.
/// - [`clear`](Self::clear), [`compact`](Self::compact), and moving the read position leave the
///   capacity unchanged.
///
/// # Invariants
///
/// This buffer maintains the invariants `0 <= self.pos <= self.len <= self.initialized <= self.cap
/// == self.buf.len() <= self.buf.capacity()` and that `self.buf[..self.initialized]` is initialized
/// at all times, ensuring memory safety and correctness of all operations.
///
/// # Trait semantics
///
/// Cloning preserves the retained bytes and read position, but rebuilds storage with the smallest
/// [`CHUNK_SIZE`]-aligned capacity that can hold the retained data.
///
/// Equality compares the retained bytes and read position. Buffer capacity is ignored.
pub struct Buffer {
    /// Internal buffer storage.
    buf: Vec<MaybeUninit<u8>>,
    /// Logical capacity of the buffer.
    ///
    /// May be slightly less than `buf.capacity()`.
    cap: usize,
    /// Number of bytes currently stored in the buffer.
    len: usize,
    /// Length of the initialized prefix of `buf`.
    ///
    /// This may exceed `len` when a reader initializes more space than it fills.
    initialized: usize,
    /// Number of bytes that have been consumed (read position).
    pos: usize,
}

impl Clone for Buffer {
    #[inline]
    fn clone(&self) -> Self {
        let cap = Self::cap_up_linear(self.len);
        let mut cloned = Self::with_capacity(cap);
        cloned.write_at(0, self.buf());
        cloned.len = self.len;
        cloned.pos = self.pos;

        cloned
    }
}

impl PartialEq for Buffer {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.pos == other.pos && self.buf() == other.buf()
    }
}

impl Eq for Buffer {}

impl Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("pos", &self.pos)
            .field("len", &self.len)
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

impl Default for Buffer {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Buffer {
    /// Allocates `cap` byte slots without initializing their contents.
    #[expect(unsafe_code, reason = "MaybeUninit elements require no initialization")]
    #[inline]
    fn allocate(cap: usize) -> Vec<MaybeUninit<u8>> {
        let mut buf = Vec::with_capacity(cap);

        // SAFETY: every bit pattern, including uninitialized memory, is valid for MaybeUninit.
        unsafe {
            buf.set_len(cap);
        }

        buf
    }

    /// Writes initialized bytes inside or immediately after the known initialized prefix.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Callers provide in-bounds ranges"
    )]
    #[expect(clippy::indexing_slicing, reason = "Callers provide in-bounds ranges")]
    #[inline]
    fn write_at(&mut self, offset: usize, data: &[u8]) {
        debug_assert!(offset <= self.initialized);
        let end = offset + data.len();

        for (slot, &byte) in self.buf[offset..end].iter_mut().zip(data) {
            slot.write(byte);
        }

        self.initialized = self.initialized.max(end);
    }

    /// Creates a new buffer with the default capacity.
    ///
    /// The buffer is initialized with a capacity of [`CHUNK_SIZE`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// let buffer = Buffer::new();
    /// assert_eq!(buffer.len(), 0);
    /// ```
    #[inline]
    pub fn new() -> Self {
        Self {
            buf: Self::allocate(CHUNK_SIZE),
            cap: CHUNK_SIZE,
            len: 0,
            initialized: 0,
            pos: 0,
        }
    }

    /// Creates a new buffer with at least the specified capacity.
    ///
    /// The requested capacity is rounded up to the nearest [`CHUNK_SIZE`] multiple that can
    /// accommodate it. Extremely large requests saturate at the largest capacity supported by the
    /// implementation.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// let buffer = Buffer::with_capacity(100);
    /// assert!(buffer.cap() >= 100);
    /// assert_eq!(buffer.cap() % CHUNK_SIZE, 0); // Aligned to CHUNK_SIZE
    ///
    /// // Gets exact multiple, not power-of-two
    /// let buffer = Buffer::with_capacity(5 * CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 5 * CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        // Round up to fit the requested capacity (linear, not exponential)
        let cap = Self::cap_up_linear(capacity);

        Self {
            buf: Self::allocate(cap),
            cap,
            len: 0,
            initialized: 0,
            pos: 0,
        }
    }

    /// Returns a slice to the content in the internal buffer.
    ///
    /// This slice includes both consumed and unconsumed data, use with [`pos()`](Self::pos) to
    /// access either unconsumed (`pos()..`) or consumed (`..pos()`) data as needed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new(b"Hello, World!");
    /// buffer.fill(&mut reader).unwrap();
    ///
    /// let slice = buffer.buf();
    /// assert_eq!(slice.len(), 13); // Full data length
    /// // Access unconsumed data: &slice[buffer.pos()..]
    /// ```
    #[expect(
        unsafe_code,
        reason = "The initialized-prefix invariant covers the returned range"
    )]
    #[expect(clippy::indexing_slicing, reason = "Safe by invariant")]
    #[inline]
    pub fn buf(&self) -> &[u8] {
        // SAFETY: `self.len <= self.initialized`, so every element in this prefix is initialized.
        unsafe { self.buf[..self.len].assume_init_ref() }
    }

    /// Returns the current capacity of the buffer in bytes.
    ///
    /// This is always a multiple of [`CHUNK_SIZE`].
    #[inline]
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Returns the number of bytes currently in the buffer.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the buffer contains no data.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the current read position (number of consumed bytes).
    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Clears all data in the buffer.
    ///
    /// Resets both the read position and length to zero, but keeps the current buffer capacity
    /// unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::{buffer::Buffer, constants::CHUNK_SIZE};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    /// buffer.fill(Cursor::new(b"data")).unwrap();
    /// buffer.clear();
    /// assert_eq!(buffer.len(), 0);
    /// assert_eq!(buffer.pos(), 0);
    /// assert_eq!(buffer.cap(), 8 * CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn clear(&mut self) {
        self.pos = 0;
        self.len = 0;
        if self.initialized < self.cap {
            self.initialized = 0;
        }
    }

    /// Discards all data and excess capacity.
    ///
    /// Resets both the read position and length to zero, then shrinks the buffer to the minimum
    /// capacity.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::{buffer::Buffer, constants::CHUNK_SIZE};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    /// buffer.fill(Cursor::new(b"data")).unwrap();
    /// buffer.discard();
    /// assert_eq!(buffer.len(), 0);
    /// assert_eq!(buffer.pos(), 0);
    /// assert_eq!(buffer.cap(), CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn discard(&mut self) {
        self.clear();
        self.shrink();
    }

    /// Marks `amt` bytes as consumed, moving the read position forwards.
    ///
    /// If `amt` exceeds the available unconsumed data, the position is clamped to
    /// [`len()`](Self::len).
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new(b"Hello")).unwrap();
    /// buffer.consume(2);
    /// assert_eq!(buffer.pos(), 2);
    ///
    /// // Consuming more than is available clamps to the end of the data
    /// buffer.consume(usize::MAX);
    /// assert_eq!(buffer.pos(), 5);
    /// ```
    #[inline]
    pub fn consume(&mut self, amt: usize) {
        self.pos = self.pos.saturating_add(amt).min(self.len);
    }

    /// Marks `amt` bytes as unconsumed, moving the read position backwards.
    ///
    /// If `amt` exceeds the available consumed data, the position is clamped to 0.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new(b"Hello")).unwrap();
    /// buffer.consume(3);
    /// assert_eq!(buffer.pos(), 3);
    /// buffer.unconsume(2);
    /// assert_eq!(buffer.pos(), 1);
    /// ```
    #[inline]
    pub fn unconsume(&mut self, amt: usize) {
        self.pos = self.pos.saturating_sub(amt);
    }

    /// Moves the unconsumed data to the start of the buffer, clearing all consumed data.
    ///
    /// The read position is reset to 0 and the capacity stays the same.
    ///
    /// This operation is useful after consuming a significant amount of data to make room for
    /// more reads without growing the buffer.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new(b"Hello, World!")).unwrap();
    /// buffer.consume(7);  // Consume "Hello, "
    ///
    /// let cap_before = buffer.cap();
    /// buffer.compact();   // Move "World!" to start
    ///
    /// assert_eq!(buffer.pos(), 0);
    /// assert_eq!(buffer.len(), 6);  // "World!"
    /// assert_eq!(buffer.cap(), cap_before);  // Capacity unchanged
    ///
    /// // Optionally shrink afterwards
    /// buffer.shrink();
    /// ```
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    #[inline]
    pub fn compact(&mut self) {
        self.buf.copy_within(self.pos..self.len, 0);
        self.len -= self.pos;
        self.pos = 0;
        if self.initialized < self.cap {
            self.initialized = self.len;
        }
    }

    /// Splits off the consumed data into its own buffer, retaining the unconsumed data.
    ///
    /// The returned buffer holds exactly the consumed bytes, shortened and shrunk to the smallest
    /// capacity that fits them. Its read position sits at the end of that data (`pos() == len()`),
    /// so every byte it holds is still marked consumed. The unconsumed bytes are kept at the start
    /// of a fresh replacement buffer with the read position reset to 0.
    ///
    /// A replacement buffer is allocated and the unconsumed bytes are copied into it. The old
    /// storage is transferred to the returned buffer, then shrunk; that shrink may move storage
    /// too. When nothing is consumed, an empty default buffer is returned and `self` is untouched.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new(b"Hello, World!")).unwrap();
    /// buffer.consume(7);  // Consume "Hello, "
    ///
    /// let consumed = buffer.take_consumed();
    /// assert_eq!(consumed.buf(), b"Hello, ");
    /// assert_eq!(consumed.pos(), consumed.len());  // Still marked consumed
    ///
    /// // The unconsumed remainder stays at the start of a fresh buffer
    /// assert_eq!(buffer.buf(), b"World!");
    /// assert_eq!(buffer.pos(), 0);
    /// ```
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "Safe by invariant"
    )]
    #[must_use = "use `compact` to discard the consumed data instead"]
    pub fn take_consumed(&mut self) -> Self {
        if self.pos == 0 {
            // Nothing is consumed, so hand out an empty buffer without any copying
            return Self::new();
        }

        // Build the replacement with the unconsumed data at the start
        let unconsumed = self.len - self.pos;
        let mut replacement = Self::with_capacity(unconsumed);
        replacement.write_at(0, &self.buf()[self.pos..]);
        replacement.len = unconsumed;

        // The existing allocation leaves with the consumed data
        let mut taken = std::mem::replace(self, replacement);

        // Shorten to the consumed data and release the excess capacity
        taken.len = taken.pos;
        taken.shrink();

        taken
    }

    /// Rounds capacity down to the nearest [`CHUNK_SIZE`] multiple.
    ///
    /// This method implements the linear shrinking strategy used by the buffer. It rounds down
    /// the given capacity to the nearest multiple of [`CHUNK_SIZE`], with a minimum of
    /// [`CHUNK_SIZE`] and a maximum supported capacity.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// // Rounds down to nearest CHUNK_SIZE multiple
    /// assert_eq!(Buffer::cap_down(CHUNK_SIZE + 1), CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_down(2 * CHUNK_SIZE + 100), 2 * CHUNK_SIZE);
    ///
    /// // Minimum is CHUNK_SIZE
    /// assert_eq!(Buffer::cap_down(0), CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_down(CHUNK_SIZE / 2), CHUNK_SIZE);
    /// ```
    #[inline]
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by bounds checks")]
    pub fn cap_down(capacity: usize) -> usize {
        // Bounds checks clamp the result to the supported capacity range

        // Min bounds check
        if capacity <= CHUNK_SIZE {
            return CHUNK_SIZE;
        }

        // Max bounds check
        if capacity >= MAX_SUPPORTED_CAPACITY {
            return MAX_SUPPORTED_CAPACITY;
        }

        // Round down `capacity` to the nearest multiple of `CHUNK_SIZE`
        (capacity / CHUNK_SIZE) * CHUNK_SIZE
    }

    /// Rounds capacity up to the nearest power-of-two multiple of [`CHUNK_SIZE`].
    ///
    /// This method implements the exponential growth strategy used by the buffer. It rounds up
    /// the given capacity to the nearest power-of-two multiple of [`CHUNK_SIZE`], with a minimum of
    /// [`CHUNK_SIZE`] and saturation at the implementation's supported maximum.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// // Rounds up to nearest power-of-two multiple of CHUNK_SIZE
    /// assert_eq!(Buffer::cap_up(CHUNK_SIZE), CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up(CHUNK_SIZE + 1), 2 * CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up(2 * CHUNK_SIZE), 2 * CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up(2 * CHUNK_SIZE + 1), 4 * CHUNK_SIZE);
    ///
    /// // Minimum is CHUNK_SIZE
    /// assert_eq!(Buffer::cap_up(0), CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up(100), CHUNK_SIZE);
    /// ```
    #[inline]
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by bounds checks")]
    pub fn cap_up(capacity: usize) -> usize {
        // Bounds checks clamp the result to the supported capacity range

        // Max bounds check
        if capacity > MAX_EXPONENTIAL_CAPACITY {
            return MAX_SUPPORTED_CAPACITY;
        }

        // Min bounds check
        if capacity <= CHUNK_SIZE {
            return CHUNK_SIZE;
        }

        // Round up `capacity` to the nearest power-of-two multiple of `CHUNK_SIZE`
        capacity.div_ceil(CHUNK_SIZE).next_power_of_two() * CHUNK_SIZE
    }

    /// Rounds capacity up to the nearest [`CHUNK_SIZE`] multiple.
    ///
    /// This method provides linear capacity rounding, for precise capacity allocation. It rounds up
    /// the given capacity to the nearest multiple of [`CHUNK_SIZE`], with a minimum of
    /// [`CHUNK_SIZE`] and a maximum supported capacity.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// // Rounds up to nearest CHUNK_SIZE multiple
    /// assert_eq!(Buffer::cap_up_linear(CHUNK_SIZE + 1), 2 * CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up_linear(2 * CHUNK_SIZE), 2 * CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up_linear(5 * CHUNK_SIZE - 1), 5 * CHUNK_SIZE);
    ///
    /// // Minimum is CHUNK_SIZE
    /// assert_eq!(Buffer::cap_up_linear(0), CHUNK_SIZE);
    /// assert_eq!(Buffer::cap_up_linear(100), CHUNK_SIZE);
    /// ```
    #[inline]
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by bounds checks")]
    pub fn cap_up_linear(capacity: usize) -> usize {
        // Bounds checks clamp the result to the supported capacity range

        // Max bounds check
        if capacity > MAX_SUPPORTED_CAPACITY - CHUNK_SIZE {
            return MAX_SUPPORTED_CAPACITY;
        }

        // Min bounds check
        if capacity <= CHUNK_SIZE {
            return CHUNK_SIZE;
        }

        // Round up `capacity` to the nearest multiple of `CHUNK_SIZE`
        capacity.div_ceil(CHUNK_SIZE) * CHUNK_SIZE
    }

    /// Grows the buffer capacity to the next power-of-two multiple of [`CHUNK_SIZE`].
    ///
    /// The capacity grows exponentially until it reaches the supported maximum.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// let mut buffer = Buffer::new();
    /// let initial_cap = buffer.cap();
    /// buffer.grow();
    /// assert_eq!(buffer.cap(), 2 * initial_cap);
    /// ```
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    #[inline]
    pub fn grow(&mut self) {
        self.grow_targeted(self.cap + CHUNK_SIZE);
    }

    /// Grows the buffer capacity to at least the specified target.
    ///
    /// If the buffer's current capacity already meets or exceeds `target`, no operation is
    /// performed. Otherwise, grows to the nearest power-of-two multiple of [`CHUNK_SIZE`] that
    /// accommodates `target`, saturating at the supported maximum.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// let mut buffer = Buffer::new(); // starts at CHUNK_SIZE
    /// buffer.grow_targeted(4 * CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    ///
    /// // No-op when already large enough
    /// buffer.grow_targeted(CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn grow_targeted(&mut self, target: usize) {
        /* Check before rounding: a capacity that is not a power-of-two multiple, as from
        `with_capacity` or linear growth, can meet `target` while `cap_up(target)` exceeds it. */
        if target <= self.cap {
            return;
        }

        let next = Self::cap_up(target);

        if next > self.cap {
            self.resize_exact(next);
        }
    }

    /// Grows the buffer capacity to at least the specified target linearly.
    ///
    /// If the buffer's current capacity already meets or exceeds `target`, no operation is
    /// performed. Otherwise, grows to the nearest multiple of [`CHUNK_SIZE`] that accommodates
    /// `target`, saturating at the supported maximum.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// let mut buffer = Buffer::new(); // starts at CHUNK_SIZE
    /// buffer.grow_targeted_linear(3 * CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    ///
    /// // No-op when already large enough
    /// buffer.grow_targeted_linear(CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 3 * CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn grow_targeted_linear(&mut self, target: usize) {
        let next = Self::cap_up_linear(target);

        if next > self.cap {
            self.resize_exact(next);
        }
    }

    /// Grows the storage to `next` byte slots, reserving exactly that capacity first, without
    /// initializing the added slots.
    ///
    /// `Vec::reserve` reserves with amortized growth, which requests at least twice the current
    /// allocation. Near [`MAX_SUPPORTED_CAPACITY`] that request exceeds `isize::MAX` and panics,
    /// although `next` itself is supported, so the reservation is exact.
    #[expect(unsafe_code, reason = "MaybeUninit elements require no initialization")]
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "next > cap == buf.len() by caller check and Buffer invariant"
    )]
    fn resize_exact(&mut self, next: usize) {
        debug_assert!(next > self.cap);

        self.buf.reserve_exact(next - self.buf.len());

        // SAFETY: the reservation makes room for `next` elements, and every bit pattern,
        // including uninitialized memory, is a valid `MaybeUninit<u8>`.
        unsafe {
            self.buf.set_len(next);
        }

        self.cap = next;
    }

    /// Shrinks the buffer capacity to fit the current data.
    ///
    /// Reduces the buffer's capacity to the smallest multiple of [`CHUNK_SIZE`] that can hold the
    /// current data. The minimum capacity is [`CHUNK_SIZE`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    /// buffer.fill(Cursor::new(b"Hello")).unwrap();
    ///
    /// buffer.shrink();
    /// assert_eq!(buffer.cap(), CHUNK_SIZE);  // Shrinks to minimum for small data
    /// assert_eq!(buffer.len(), 5);
    /// ```
    #[inline]
    pub fn shrink(&mut self) {
        self.shrink_targeted(CHUNK_SIZE);
    }

    /// Shrinks the buffer capacity to fit the current data or a target capacity, whichever is
    /// larger.
    ///
    /// Reduces the buffer's capacity to the smallest [`CHUNK_SIZE`] multiple that can hold either
    /// the current data or the specified target capacity, whichever requires more space. The
    /// minimum capacity is [`CHUNK_SIZE`].
    ///
    /// This never grows the buffer: if `target`, rounded up to a [`CHUNK_SIZE`] multiple, is at
    /// least the current capacity, no operation is performed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::with_capacity(8 * CHUNK_SIZE);
    /// buffer.fill(Cursor::new(b"Hello")).unwrap();
    ///
    /// // Shrink but keep at least 4x CHUNK_SIZE
    /// buffer.shrink_targeted(4 * CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), 4 * CHUNK_SIZE);
    ///
    /// // Shrink with a smaller target
    /// buffer.shrink_targeted(CHUNK_SIZE / 2);
    /// assert_eq!(buffer.cap(), CHUNK_SIZE);  // Minimum capacity is CHUNK_SIZE
    ///
    /// // No-op when the target exceeds the current capacity
    /// buffer.shrink_targeted(16 * CHUNK_SIZE);
    /// assert_eq!(buffer.cap(), CHUNK_SIZE);
    /// ```
    #[inline]
    pub fn shrink_targeted(&mut self, target: usize) {
        // Round up the target to the next chunk boundary
        let next_target = Self::cap_up_linear(target);

        // Do nothing if `next_target` is greater than or equal to `self.cap`
        if next_target >= self.cap {
            return;
        }

        // Round up `self.len` to the next chunk boundary to ensure `next` <= `self.cap`
        let mut next = Self::cap_up_linear(self.len);

        // Take the larger size
        next = next.max(next_target);

        /* Both sizes are bounded by `self.cap`: `next_target` by the early return, and the
        rounded-up `self.len` by the buffer invariants. Thus `next <= self.cap`, and truncation can
        never grow the buffer. If `next == self.cap`, `shrink_to` may still release excess
        allocation without changing the logical capacity. */
        debug_assert!(next <= self.cap);

        // Shrink to the target size
        self.buf.truncate(next);
        self.buf.shrink_to(next);
        self.cap = next;
        self.initialized = self.initialized.min(next);
    }

    /// Reads once into a uniformly initialized or uninitialized storage segment.
    #[expect(
        unsafe_code,
        reason = "The initialized-prefix count satisfies BorrowedBuf::set_init"
    )]
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    #[expect(clippy::indexing_slicing, reason = "Safe by invariant")]
    fn read_segment(
        &mut self,
        reader: &mut impl Read,
        start: usize,
        end: usize,
    ) -> io::Result<usize> {
        loop {
            let was_fully_initialized = self.initialized >= end;
            let mut buf = BorrowedBuf::from(&mut self.buf[start..end]);

            if was_fully_initialized {
                // SAFETY: the initialized-prefix invariant covers this entire segment.
                unsafe {
                    buf.set_init();
                }
            }

            let result = reader.read_buf(buf.unfilled());
            let bytes_read = buf.len();
            let unfilled_is_initialized = buf.is_init();

            match result {
                Ok(()) => {
                    let newly_initialized = if unfilled_is_initialized {
                        end
                    } else {
                        start + bytes_read
                    };
                    self.initialized = self.initialized.max(newly_initialized);
                    return Ok(bytes_read);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted && bytes_read == 0 => {
                    if unfilled_is_initialized {
                        self.initialized = self.initialized.max(end);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads exactly one uniformly initialized or uninitialized storage segment.
    #[expect(
        unsafe_code,
        reason = "The initialized-prefix count satisfies BorrowedBuf::set_init"
    )]
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    #[expect(clippy::indexing_slicing, reason = "Safe by invariant")]
    fn read_exact_segment(
        &mut self,
        reader: &mut impl Read,
        start: usize,
        end: usize,
    ) -> io::Result<()> {
        let was_fully_initialized = self.initialized >= end;
        let mut buf = BorrowedBuf::from(&mut self.buf[start..end]);

        if was_fully_initialized {
            // SAFETY: the initialized-prefix invariant covers this entire segment.
            unsafe {
                buf.set_init();
            }
        }

        reader.read_buf_exact(buf.unfilled())?;

        /* `Read` is a safe trait, so an implementation can return `Ok(())` without filling the
        cursor, against `read_buf_exact`'s contract. Only the filled bytes are then known to be
        initialized, so report the short read as the unexpected EOF it should have been, before
        marking anything initialized. */
        if buf.len() != end - start {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }

        self.initialized = self.initialized.max(end);
        Ok(())
    }

    /// Returns the growth limit of fills called without one: the supported maximum capacity.
    ///
    /// Unit tests can lower it on their own thread, to a [`CHUNK_SIZE`] multiple, so the limit is
    /// reached without allocating `isize::MAX` bytes.
    #[inline]
    fn uncapped_growth_limit() -> usize {
        #[cfg(test)]
        {
            if let Some(limit) = tests::UNCAPPED_GROWTH_LIMIT.get() {
                return limit;
            }
        }

        MAX_SUPPORTED_CAPACITY
    }

    /// Grows (unless capped), reads once from `reader`, and updates bookkeeping.
    ///
    /// When the buffer is full, the growth limit is consulted first: `growth_limit` rounded up to
    /// a [`CHUNK_SIZE`] multiple, or the supported maximum capacity when it is `None`. If
    /// `self.cap` has reached it, the read is skipped and [`ReadOnce::Capped`] is returned.
    /// Otherwise the buffer grows before reading, using exponential growth when the next step fits
    /// within the limit and linear growth toward the limit when it would overshoot.
    ///
    /// On success the read bytes are appended (`self.len` is advanced) and `*total_bytes_read` is
    /// incremented.
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    fn read_once(
        &mut self,
        reader: &mut impl Read,
        total_bytes_read: &mut usize,
        growth_limit: Option<usize>,
    ) -> io::Result<ReadOnce> {
        if self.len >= self.cap {
            debug_assert_eq!(self.len, self.cap);

            /* Without a caller limit, growth still stops at the supported maximum, where `grow`
            is a no-op. Reading on would pass the reader an empty slice and mistake its `Ok(0)`
            for EOF. */
            let limit = growth_limit.map_or_else(Self::uncapped_growth_limit, Self::cap_up_linear);
            if self.cap >= limit {
                return Ok(ReadOnce::Capped);
            }

            if Self::cap_up(self.cap + CHUNK_SIZE) > limit {
                self.grow_targeted_linear(limit);
            } else {
                self.grow();
            }

            // Both growth paths stay within the aligned limit and add at least one chunk
            debug_assert!(self.len < self.cap && self.cap <= limit);
        }

        /* The current BorrowedBuf API can describe an entirely initialized or entirely
        uninitialized destination, but not a partially initialized one. Stop at the initialized
        prefix boundary so fallback readers never reinitialize retained spare capacity. */
        let read_end = if self.initialized > self.len {
            self.initialized
        } else {
            self.cap
        };
        let bytes_read = self.read_segment(reader, self.len, read_end)?;

        if bytes_read == 0 {
            return Ok(ReadOnce::Eof);
        }

        self.len += bytes_read;
        *total_bytes_read += bytes_read;

        Ok(ReadOnce::Read)
    }

    /// Performs a single read into the buffer's available space without growing.
    ///
    /// Makes one read call (retrying on interrupts) into the next uniformly initialized or
    /// uninitialized part of the buffer's available space. After growth, a read may stop at the
    /// boundary between retained initialized spare capacity and newly allocated uninitialized
    /// capacity. Does not loop to fill the buffer completely.
    ///
    /// Returns a [`FillResult`] with the number of bytes read and context about how the operation
    /// completed:
    ///
    /// - [`FillResult::Complete`]: Some bytes were read, or the buffer was already full.
    /// - [`FillResult::Eof`]: The reader returned 0 bytes (end-of-file).
    ///
    /// Both variants represent successful operations, the byte count may be 0 if the buffer is
    /// already full or the reader is at EOF.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, FillResult};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new(b"Hello, World!");
    /// let result = buffer.fill(&mut reader).unwrap();
    /// assert!(matches!(result, FillResult::Complete(13)));
    /// assert_eq!(buffer.len(), 13);
    ///
    /// // Reading from EOF returns Eof(0)
    /// let result = buffer.fill(&mut reader).unwrap();
    /// assert!(matches!(result, FillResult::Eof(0)));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading from the reader.
    pub fn fill(&mut self, mut reader: impl Read) -> io::Result<FillResult> {
        let mut total_bytes_read = 0;

        // Single read attempt; read_once already retries on interrupts
        match self.read_once(&mut reader, &mut total_bytes_read, Some(self.cap))? {
            ReadOnce::Capped | ReadOnce::Read => Ok(FillResult::Complete(total_bytes_read)),
            ReadOnce::Eof => Ok(FillResult::Eof(total_bytes_read)),
        }
    }

    /// Tries to fill the buffer with at least `amt` bytes from a reader, growing as needed.
    ///
    /// Pre-allocates capacity to fit the full requested amount, then reads until the requested
    /// amount is read or EOF is reached. On EOF, any excess capacity beyond the starting capacity
    /// is released.
    ///
    /// Returns a [`FillResult`] with the number of bytes read and context about how the operation
    /// completed:
    ///
    /// - [`FillResult::Complete`]: At least the requested amount of bytes were read.
    /// - [`FillResult::Eof`]: The reader reached end-of-file before reading the requested amount of
    ///   bytes.
    ///
    /// Both variants represent successful operations, the byte count may be 0 if the reader is at
    /// EOF.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, FillResult};
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let data = vec![0u8; 3 * CHUNK_SIZE];
    /// let mut reader = Cursor::new(data);
    /// let result = buffer.fill_amount(&mut reader, 3 * CHUNK_SIZE).unwrap();
    /// assert!(matches!(result, FillResult::Complete(_)));
    /// assert!(result.count() >= 3 * CHUNK_SIZE);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidInput`](io::ErrorKind::InvalidInput) error, without reading, if `amt`
    /// more bytes would exceed the maximum capacity the implementation supports. Otherwise returns
    /// any I/O errors encountered while reading from the reader.
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by overflow check")]
    pub fn fill_amount(&mut self, mut reader: impl Read, amt: usize) -> io::Result<FillResult> {
        // Check if the requested amount exceeds what we can possibly accommodate
        if amt > MAX_SUPPORTED_CAPACITY - self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested amount exceeds maximum buffer capacity",
            ));
        }

        // Capture starting capacity to use as a shrink target
        let starting_capacity = self.cap;

        // Find the target length (safe: checked above)
        let target = self.len + amt;

        // Grow to accommodate amt more bytes of data
        self.grow_targeted_linear(target);

        let mut total_bytes_read = 0;

        while total_bytes_read < amt {
            match self.read_once(&mut reader, &mut total_bytes_read, Some(self.cap))? {
                ReadOnce::Read => {}
                ReadOnce::Eof => {
                    self.shrink_targeted(starting_capacity);
                    return Ok(FillResult::Eof(total_bytes_read));
                }
                /* `read_once` only reports `Capped` for a full buffer. The growth above made
                `cap >= target`, and until `amt` bytes are read, `len < target`, so the loop ends
                before the buffer can fill. */
                ReadOnce::Capped => unreachable!(),
            }
        }

        Ok(FillResult::Complete(total_bytes_read))
    }

    /// Fills the buffer with exactly `amt` bytes from a reader, growing as needed.
    ///
    /// Unlike [`fill_amount`](Self::fill_amount), this method requires the full amount to be read
    /// and returns an error if EOF is reached early.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use strata_reader::constants::CHUNK_SIZE;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let data = vec![0u8; 100];
    /// let mut reader = Cursor::new(data);
    /// buffer.fill_exact(&mut reader, 100).unwrap();
    /// assert_eq!(buffer.len(), 100);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidInput`](io::ErrorKind::InvalidInput) error, without reading, if `amt`
    /// more bytes would exceed the maximum capacity the implementation supports, and
    /// [`io::ErrorKind::UnexpectedEof`] if the reader cannot provide the full amount. On error, the
    /// buffer contents are unspecified (some bytes may have been read).
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    pub fn fill_exact(&mut self, mut reader: impl Read, amt: usize) -> io::Result<()> {
        // Check if the requested amount exceeds what we can possibly accommodate
        if amt > MAX_SUPPORTED_CAPACITY - self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested amount exceeds maximum buffer capacity",
            ));
        }

        // Find the target length (safe: checked above)
        let target = self.len + amt;

        // Grow to accommodate amt more bytes of data
        self.grow_targeted_linear(target);

        /* Read the known-initialized and uninitialized portions separately because BorrowedBuf
        cannot currently describe a partially initialized destination. */
        let initialized_end = self.initialized.min(target);
        if self.len < initialized_end {
            self.read_exact_segment(&mut reader, self.len, initialized_end)?;
        }
        if initialized_end < target {
            self.read_exact_segment(&mut reader, initialized_end, target)?;
        }

        // Update the length
        self.len = target;

        Ok(())
    }

    /// Reads from a reader until EOF, growing the buffer as needed.
    ///
    /// After the operation completes, any excess capacity is shrunk back toward the starting
    /// capacity while still fitting the buffered data.
    ///
    /// This method does not impose a caller-visible growth limit of its own; it keeps reading and
    /// growing until EOF, an error, or the maximum capacity the implementation supports. In
    /// practice, available memory is the meaningful bound.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let data = vec![42u8; 100];
    /// let mut reader = Cursor::new(data);
    /// let bytes_read = buffer.fill_to_end(&mut reader).unwrap();
    /// assert_eq!(bytes_read, 100);
    /// assert_eq!(buffer.len(), 100);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading, or an
    /// [`OutOfMemory`](io::ErrorKind::OutOfMemory) error if the buffer reaches the supported
    /// maximum capacity before EOF. On error, bytes read before the failure remain in the buffer
    /// but the returned count is not available.
    pub fn fill_to_end(&mut self, mut reader: impl Read) -> io::Result<usize> {
        // Capture starting capacity to use as shrink limit
        let starting_capacity = self.cap;
        // Track the total bytes read
        let mut total_bytes_read = 0;

        // Loop until we hit EOF
        loop {
            match self.read_once(&mut reader, &mut total_bytes_read, None)? {
                ReadOnce::Read => {}
                ReadOnce::Eof => break,
                // Like a `Vec` that cannot grow, report that the input did not fit
                ReadOnce::Capped => {
                    return Err(io::Error::new(
                        io::ErrorKind::OutOfMemory,
                        "buffer reached its maximum supported capacity before EOF",
                    ));
                }
            }
        }

        // Shrink in case we were overeager with our growth
        self.shrink_targeted(starting_capacity);

        Ok(total_bytes_read)
    }

    /// Reads from a reader while a predicate holds, growing the buffer as needed.
    ///
    /// Before each read, the predicate is called with the full unconsumed data
    /// (`&self.buf()[self.pos()..self.len()]`). Reading continues while the predicate returns
    /// `true`.
    ///
    /// Pass a `growth_limit` to cap how large the buffer may grow, or `None` to grow up to the
    /// maximum capacity the implementation supports. Non-aligned limits are rounded up to the
    /// next [`CHUNK_SIZE`] multiple. Returns [`UnboundedFillResult::Capped`] if that limit is
    /// reached before the predicate returns `false`.
    ///
    /// # Examples
    ///
    /// Read until a delimiter is found, tracking its position:
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, UnboundedFillResult};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new(b"key=value\nother");
    ///
    /// let mut delim_pos = None;
    /// let result = buffer.fill_while(
    ///     &mut reader,
    ///     |data| {
    ///         match data.iter().position(|&b| b == b'\n') {
    ///             Some(pos) => { delim_pos = Some(pos); false }
    ///             None => true,
    ///         }
    ///     },
    ///     None,
    /// ).unwrap();
    ///
    /// assert!(matches!(result, UnboundedFillResult::Complete(_)));
    /// assert_eq!(delim_pos, Some(9));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading. On error, bytes read before the failure
    /// remain in the buffer but the returned count is not available.
    #[expect(clippy::indexing_slicing, reason = "Safe by invariant")]
    pub fn fill_while(
        &mut self,
        mut reader: impl Read,
        mut predicate: impl FnMut(&[u8]) -> bool,
        growth_limit: Option<usize>,
    ) -> io::Result<UnboundedFillResult> {
        // Capture starting capacity to use as shrink limit
        let starting_capacity = self.cap;
        // Track the total bytes read
        let mut total_bytes_read = 0;

        loop {
            // Check the predicate on current unconsumed data before reading more
            if !predicate(&self.buf()[self.pos..self.len]) {
                break;
            }

            match self.read_once(&mut reader, &mut total_bytes_read, growth_limit)? {
                ReadOnce::Capped => return Ok(UnboundedFillResult::Capped(total_bytes_read)),
                ReadOnce::Eof => {
                    self.shrink_targeted(starting_capacity);
                    return Ok(UnboundedFillResult::Eof(total_bytes_read));
                }
                ReadOnce::Read => {}
            }
        }

        // Shrink in case we were overeager with our growth
        self.shrink_targeted(starting_capacity);

        Ok(UnboundedFillResult::Complete(total_bytes_read))
    }

    /// Reads from a reader until a byte delimiter is found, growing the buffer as needed.
    ///
    /// Existing unconsumed data is checked first, and the search continues from where the previous
    /// check left off.
    ///
    /// Pass a `growth_limit` to cap how large the buffer may grow, or `None` to grow up to the
    /// maximum capacity the implementation supports. Non-aligned limits are rounded up to the
    /// next [`CHUNK_SIZE`] multiple. Returns [`UnboundedFillResult::Capped`] if that limit is
    /// reached before the delimiter is found.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, UnboundedFillResult};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new(b"key=value\nother");
    ///
    /// let result = buffer.fill_until(&mut reader, b'\n', None).unwrap();
    ///
    /// assert!(matches!(result, UnboundedFillResult::Complete(_)));
    /// assert!(buffer.buf().contains(&b'\n'));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading.
    #[expect(clippy::indexing_slicing, reason = "Safe by invariant")]
    pub fn fill_until(
        &mut self,
        mut reader: impl Read,
        byte: u8,
        growth_limit: Option<usize>,
    ) -> io::Result<UnboundedFillResult> {
        // Capture starting capacity to use as shrink limit
        let starting_capacity = self.cap;
        // Track the total bytes read
        let mut total_bytes_read = 0;
        // Start checking from the unconsumed region
        let mut check_pos = self.pos;

        loop {
            // Check the unchecked portion for the delimiter before reading more
            if self.buf()[check_pos..self.len].contains(&byte) {
                break;
            }

            // Advance past what we've already checked
            check_pos = self.len;

            match self.read_once(&mut reader, &mut total_bytes_read, growth_limit)? {
                ReadOnce::Capped => return Ok(UnboundedFillResult::Capped(total_bytes_read)),
                ReadOnce::Eof => {
                    self.shrink_targeted(starting_capacity);
                    return Ok(UnboundedFillResult::Eof(total_bytes_read));
                }
                ReadOnce::Read => {}
            }
        }

        self.shrink_targeted(starting_capacity);

        Ok(UnboundedFillResult::Complete(total_bytes_read))
    }

    /// Aligns a position backward to the start of the current UTF-8 character.
    ///
    /// If `offset` falls in the middle of a UTF-8 multi-byte character, this moves backward to the
    /// start of that character. If already on a character boundary, returns that position. The
    /// offset is clamped to the range `self.pos()..=self.len()`.
    ///
    /// When `offset` is at (or clamps to) `self.len()`, the function checks whether the trailing
    /// bytes form a complete UTF-8 sequence. If they do, `self.len()` is returned as a valid
    /// boundary. If the buffer ends with an incomplete multi-byte character, the position is moved
    /// back to the start of that incomplete sequence.
    ///
    /// Note that if `self.pos()` itself is not on a UTF-8 character boundary (e.g., if positioned
    /// within a multi-byte character), the returned position may still not be on a valid character
    /// boundary, as it cannot move before `self.pos()`.
    ///
    /// This is useful when working with UTF-8 text to ensure operations don't split characters.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new("Hello, 世界!")).unwrap(); // 世界 is World in Japanese
    /// /* "Hello, " = 7 bytes, '世' starts at byte 7 and is 3 bytes long, '界' starts at byte 10
    /// Position 8 is in the middle of the '世' character */
    /// let aligned = buffer.align_pos_to_char(8);
    /// assert_eq!(aligned, 7); // Aligned to start of '世'
    /// ```
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "Safe by invariant"
    )]
    #[inline]
    pub fn align_pos_to_char(&self, offset: usize) -> usize {
        // Clamp the requested offset to the readable range: self.pos <= offset <= self.len
        let clamped = cmp::max(offset, self.pos).min(self.len);

        if clamped == self.len {
            /* Can't use an inclusive range here: buf[len] is outside the logical content, and
            panics when len == cap. Instead, scan the valid bytes to check whether self.len falls
            on a complete character boundary. */
            if self.pos == self.len {
                return self.len;
            }

            // Find the start of the last byte sequence
            let start = self.buf()[self.pos..self.len]
                .iter()
                .rev()
                .position(|&b| b & 0b1100_0000 != 0b1000_0000)
                .map_or(self.pos, |i| self.len - 1 - i);

            // Determine the expected sequence length from the leading byte
            let leading = self.buf()[start];
            let expected = if leading & 0b1000_0000 == 0 {
                1
            } else if leading & 0b1110_0000 == 0b1100_0000 {
                2
            } else if leading & 0b1111_0000 == 0b1110_0000 {
                3
            } else if leading & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                // Invalid leading byte (bare continuation or 0xFF/0xFE), treat as single byte
                1
            };

            if start + expected <= self.len {
                self.len // Trailing character is complete; self.len is a valid boundary
            } else {
                start // Incomplete trailing sequence; back up to its start
            }
        } else {
            // Find the position of first byte that is not a UTF-8 continuation byte
            self.buf()[self.pos..=clamped]
                .iter()
                .rev()
                /* If the top two bits are 10 then it's a continuation byte,
                this bitmask checks that */
                .position(|&b| b & 0b1100_0000 != 0b1000_0000)
                .map_or(self.pos, |i| clamped - i)
        }
    }

    /// Aligns a position forward to the start of the next UTF-8 character.
    ///
    /// If `offset` falls in the middle of a UTF-8 multi-byte character, this moves forward to the
    /// start of the following character. If already on a character boundary, returns that
    /// position. The offset is clamped to the range `self.pos()..=self.len()`.
    ///
    /// Note that if `self.len()` is in the middle of a multi-byte character (e.g., an incomplete
    /// UTF-8 sequence at the end of the buffer), the returned position may still not be on a valid
    /// character boundary, as it cannot move beyond `self.len()`.
    ///
    /// This is useful when working with UTF-8 text to ensure operations don't split characters.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new("Hello, 世界!")).unwrap(); // 世界 is World in Japanese
    /// /* "Hello, " = 7 bytes, '世' starts at byte 7 and is 3 bytes long, '界' starts at byte 10
    /// Position 8 is in the middle of the '世' character */
    /// let aligned = buffer.align_pos_to_next_char(8);
    /// assert_eq!(aligned, 10); // Aligned to start of '界'
    /// ```
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "Safe by invariant"
    )]
    #[inline]
    pub fn align_pos_to_next_char(&self, offset: usize) -> usize {
        // Clamp the requested offset to the readable range: self.pos <= offset <= self.len
        let clamped = cmp::max(offset, self.pos).min(self.len);

        // Find the position of first byte that is not a UTF-8 continuation byte
        self.buf()[clamped..self.len]
            .iter()
            // If the top two bits are 10 then it's a continuation byte, this bitmask checks that
            .position(|&b| b & 0b1100_0000 != 0b1000_0000)
            .map_or(self.len, |i| i + clamped)
    }

    /// Returns the unconsumed buffer data as a UTF-8 string slice.
    ///
    /// Automatically handles partial UTF-8 sequences by:
    /// - Skipping incomplete sequences at the start
    ///   (e.g., if `pos()` is not on a character boundary)
    /// - Trimming incomplete sequences at the end
    ///
    /// This is a convenience method for working with text data without manual UTF-8 handling.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new("Hello, 世界!")).unwrap();
    /// let text = buffer.as_str().unwrap();
    /// assert_eq!(text, "Hello, 世界!");
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] with kind [`InvalidData`](io::ErrorKind::InvalidData) if the buffer
    /// contains invalid UTF-8 sequences (not at boundaries).
    pub fn as_str(&self) -> io::Result<&str> {
        self.as_str_from(self.pos)
    }

    /// Returns buffer data as a UTF-8 string slice starting from a specific offset.
    ///
    /// Like [`as_str()`](Self::as_str), but starts from an offset in the buffer clamped to the
    /// range `self.pos()..=self.len()`. Automatically handles partial UTF-8 sequences at both
    /// boundaries.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::Buffer;
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// buffer.fill(Cursor::new("Hello, World!")).unwrap();
    /// let text = buffer.as_str_from(7).unwrap();
    /// assert_eq!(text, "World!");
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] with kind [`InvalidData`](io::ErrorKind::InvalidData) if the buffer
    /// contains invalid UTF-8 sequences (not at boundaries).
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "Safe by invariant"
    )]
    pub fn as_str_from(&self, offset: usize) -> io::Result<&str> {
        let start = self.align_pos_to_next_char(offset);

        let mut end = self.len;
        while end > start {
            match str::from_utf8(&self.buf()[start..end]) {
                Ok(s) => return Ok(s),
                Err(e) => {
                    // If we have an invalid UTF-8 sequence in the middle
                    if e.error_len().is_some() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, e));
                    }

                    // We have an incomplete sequence at the end, so trim it
                    end = start + e.valid_up_to();
                }
            }
        }

        Ok("")
    }

    /// Reads from a reader until a character delimiter is found, growing the buffer as needed.
    ///
    /// Existing unconsumed data is checked first, and character matches are handled correctly even
    /// when their UTF-8 bytes span read boundaries.
    ///
    /// Pass a `growth_limit` to cap how large the buffer may grow, or `None` to grow up to the
    /// maximum capacity the implementation supports. Non-aligned limits are rounded up to the
    /// next [`CHUNK_SIZE`] multiple. Returns [`UnboundedFillResult::Capped`] if that limit is
    /// reached before `ch` is found.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, UnboundedFillResult};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new("Hello, 世界!");
    ///
    /// let result = buffer.fill_until_char(&mut reader, '界', None).unwrap();
    ///
    /// assert!(matches!(result, UnboundedFillResult::Complete(_)));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading, or an
    /// [`InvalidData`](io::ErrorKind::InvalidData) error if the unread data is not valid UTF-8, as
    /// [`fill_until_str`](Self::fill_until_str) describes. Bytes read before the error stay in the
    /// buffer.
    pub fn fill_until_char(
        &mut self,
        reader: impl Read,
        ch: char,
        growth_limit: Option<usize>,
    ) -> io::Result<UnboundedFillResult> {
        self.fill_until_str(reader, ch.encode_utf8(&mut [0; 4]), growth_limit)
    }

    /// Reads from a reader until a string delimiter is found, growing the buffer as needed.
    ///
    /// Existing unconsumed data is checked first. Up to `needle.len() - 1` bytes may be revisited
    /// between reads so matches spanning read boundaries are not missed.
    ///
    /// Pass a `growth_limit` to cap how large the buffer may grow, or `None` to grow up to the
    /// maximum capacity the implementation supports. Non-aligned limits are rounded up to the
    /// next [`CHUNK_SIZE`] multiple. Returns [`UnboundedFillResult::Capped`] if that limit is
    /// reached before `needle` is found, or [`UnboundedFillResult::Complete`] immediately if
    /// `needle` is empty.
    ///
    /// # Examples
    ///
    /// ```
    /// # use strata_reader::buffer::{Buffer, UnboundedFillResult};
    /// # use std::io::Cursor;
    /// let mut buffer = Buffer::new();
    /// let mut reader = Cursor::new(b"Hello, World!END more data");
    ///
    /// let result = buffer.fill_until_str(&mut reader, "END", None).unwrap();
    ///
    /// assert!(matches!(result, UnboundedFillResult::Complete(_)));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O errors encountered while reading, or an
    /// [`InvalidData`](io::ErrorKind::InvalidData) error if the unread data is not valid UTF-8.
    /// Bytes read before the error stay in the buffer.
    ///
    /// The search validates all the unread data it holds, including bytes after the delimiter that
    /// arrived in the same read, so invalid UTF-8 anywhere in it fails the search even when the
    /// delimiter comes first. Whether a search succeeds can therefore depend on how the source
    /// splits its reads: the delimiter is found if a read ends before the invalid bytes, and the
    /// search fails if they arrive together. Two cases are not errors: continuation bytes at the
    /// start of the unread data, left by a read position inside a character, are skipped, and an
    /// incomplete character at the very end waits for the next read, or stays in the buffer at EOF.
    #[expect(clippy::arithmetic_side_effects, reason = "Safe by invariant")]
    pub fn fill_until_str(
        &mut self,
        mut reader: impl Read,
        needle: &str,
        growth_limit: Option<usize>,
    ) -> io::Result<UnboundedFillResult> {
        if needle.is_empty() {
            return Ok(UnboundedFillResult::Complete(0));
        }

        // Capture starting capacity to use as shrink limit
        let starting_capacity = self.cap;
        let mut total_bytes_read = 0;
        // The text starts at the first char boundary at or after pos
        let mut text_start = self.align_pos_to_next_char(self.pos);
        // Where the next search starts
        let mut check_pos = text_start;
        // End of the text decoded so far
        let mut end = text_start;

        loop {
            /* A continuation byte right after decoded text cannot belong to it, so it is invalid
            UTF-8. Before any text is decoded, continuation bytes instead finish the character the
            read position is inside, and are skipped. as_str_from skips them either way, and the
            next decode starts at `end` while the data is too short for the needle, or for a
            one-byte needle, so check here. */
            let next = self.align_pos_to_next_char(end);
            if next != end {
                if end != text_start {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "stream did not contain valid UTF-8",
                    ));
                }

                text_start = next;
                check_pos = cmp::max(check_pos, next);
                end = next;
            }

            if self.len - check_pos < needle.len() {
                /* Too short to contain the needle, so skip the search and only decode the bytes
                after `end`. `check_pos` stays put, so the first search covers all of the text,
                including a needle that starts in it. Decoding from `check_pos` on every read would
                be quadratic for short reads while the needle is longer than the data. as_str_from
                trims incomplete chars at the trailing edge, so they'll be re-examined next
                iteration */
                end += self.as_str_from(end)?.len();
            } else {
                /* Decode only the unchecked portion as UTF-8 and search for the needle. as_str_from
                trims incomplete chars at the trailing edge, so they'll be re-examined next
                iteration when more bytes arrive */
                let unchecked = self.as_str_from(check_pos)?;
                if unchecked.contains(needle) {
                    break;
                }

                /* Advance past checked data, but back up by `needle.len() - 1` to catch matches
                that span the boundary between this read and the next. align_pos_to_char ensures
                we land on a char boundary (backward) so that as_str_from won't skip past a valid
                needle start */
                end = check_pos + unchecked.len();
                check_pos = cmp::max(
                    self.align_pos_to_char((end + 1).saturating_sub(needle.len())),
                    text_start,
                );
            }

            match self.read_once(&mut reader, &mut total_bytes_read, growth_limit)? {
                ReadOnce::Capped => return Ok(UnboundedFillResult::Capped(total_bytes_read)),
                ReadOnce::Eof => {
                    self.shrink_targeted(starting_capacity);
                    return Ok(UnboundedFillResult::Eof(total_bytes_read));
                }
                ReadOnce::Read => {}
            }
        }

        self.shrink_targeted(starting_capacity);

        Ok(UnboundedFillResult::Complete(total_bytes_read))
    }
}

#[cfg(test)]
pub(crate) mod tests;
