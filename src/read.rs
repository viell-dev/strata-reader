use std::io::{self, BufRead};

/// Extension of [`std::io::BufRead`] with retained-buffer inspection and capacity management.
///
/// Provides access to retained buffer contents and methods to manage their memory. Implementors may
/// grow during fills. Capacity changes depend on the implementation; explicit shrinking is also
/// available.
///
/// This trait is the retained-buffer surface. Its fill methods preserve retained consumed data
/// while reading. Inherited [`std::io::BufRead`] and [`std::io::Read`] methods may discard retained
/// consumed data when they need to synchronize with the underlying reader.
///
/// Use [`buffer()`](Self::buffer), [`pos()`](Self::pos), and [`capacity()`](Self::capacity) to
/// inspect the retained buffer. Use [`shrink()`](Self::shrink), [`compact()`](Self::compact),
/// [`clear()`](Self::clear), and [`discard()`](Self::discard) to manage it. Use
/// [`fill()`](Self::fill) for a single read or [`fill_while_dyn()`](Self::fill_while_dyn) to read
/// until a predicate is satisfied. [`DynamicReadExt::fill_while`] is the generic convenience wrapper
/// around the object-safe [`fill_while_dyn()`](Self::fill_while_dyn) primitive.
///
/// Implement `DynamicRead` directly; [`DynamicReadExt`] is blanket-implemented.
pub trait DynamicRead: BufRead {
    /// Returns all data currently retained in the buffer.
    ///
    /// This may include consumed bytes; use [`pos()`](Self::pos) to find where the unconsumed
    /// portion begins.
    fn buffer(&self) -> &[u8];

    /// Returns the offset of the unconsumed portion within [`buffer()`](Self::buffer).
    fn pos(&self) -> usize;

    /// Returns the current buffer capacity in bytes.
    fn capacity(&self) -> usize;

    /// Shrinks the buffer capacity to fit the retained data.
    ///
    /// The resulting capacity is implementation-defined but sufficient to hold all retained data.
    fn shrink(&mut self);

    /// Moves unconsumed data to the start of the buffer.
    ///
    /// After this operation, the read position is reset to 0. Capacity remains unchanged.
    fn compact(&mut self);

    /// Clears all buffered data, retaining allocated capacity.
    fn clear(&mut self);

    /// Discards all buffered data and shrinks to minimal capacity.
    ///
    /// This is equivalent to [`clear()`](Self::clear) followed by [`shrink()`](Self::shrink),
    /// but implementations may optimize this operation.
    fn discard(&mut self) {
        self.clear();
        self.shrink();
    }

    /// Performs one read attempt, retrying if interrupted, from the underlying reader into
    /// available buffer space.
    ///
    /// Returns the number of bytes read, or `0` if the buffer is full or no more data could be
    /// read. The count alone cannot tell those two apart: to see whether the buffer is full,
    /// compare the length of [`buffer`](Self::buffer) with [`capacity`](Self::capacity).
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying reader other than
    /// [`Interrupted`](io::ErrorKind::Interrupted), which is retried.
    fn fill(&mut self) -> io::Result<usize>;

    /// Reads from the underlying reader while `predicate` returns `true`.
    ///
    /// Object-safe primitive used by [`DynamicReadExt::fill_while`].
    ///
    /// Before each read, `predicate` is called with the current unconsumed data, not just newly
    /// read data.
    ///
    /// Returns the total number of new bytes read. A return of `0` while `predicate` still returns
    /// `true` means it could not read more. See the implementor's documentation for specific stop
    /// conditions.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying reader. Implementors document what stays in the
    /// buffer after one.
    fn fill_while_dyn(&mut self, predicate: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<usize>;
}

/// Ergonomic extensions to [`DynamicRead`].
///
/// Provides generic wrappers around object-safe [`DynamicRead`] methods. Blanket-implemented for
/// every `DynamicRead` implementor, including `dyn DynamicRead`, so do not implement it directly.
/// Its methods can therefore be called through a `&mut dyn DynamicRead`. References and boxes do
/// not implement `DynamicRead` themselves, though, so `&mut R` or `Box<R>` cannot be passed where
/// a `DynamicRead` type is expected.
pub trait DynamicReadExt: DynamicRead {
    /// Reads from the underlying reader while `predicate` returns `true`.
    ///
    /// Generic wrapper around [`DynamicRead::fill_while_dyn`]; see that method for the contract.
    ///
    /// # Examples
    ///
    /// Reading until a newline is found, capturing its position.
    ///
    /// **Note**: For larger buffers you may want to track checked data to avoid re-checking the
    /// same data.
    ///
    /// ```
    /// use strata_reader::{DynamicReadExt, Reader};
    /// use std::io::{self, Cursor};
    ///
    /// # fn main() -> io::Result<()> {
    /// let data = b"first\nsecond\n";
    /// let mut reader = Reader::new(Cursor::new(data));
    /// let mut newline_pos = None;
    /// let bytes_read = reader.fill_while(|buf| {
    ///     newline_pos = buf.iter().position(|&b| b == b'\n');
    ///     newline_pos.is_none()
    /// })?;
    ///
    /// // The predicate finds the first newline; the read can include later records too.
    /// assert_eq!(newline_pos, Some(5));
    /// assert_eq!(bytes_read, data.len());
    /// assert_eq!(reader.peek(6), b"first\n");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying reader. Implementors document what stays in the
    /// buffer after one.
    fn fill_while<P>(&mut self, mut predicate: P) -> io::Result<usize>
    where
        P: FnMut(&[u8]) -> bool,
    {
        self.fill_while_dyn(&mut predicate)
    }
}

impl<T: DynamicRead + ?Sized> DynamicReadExt for T {}
