#![feature(borrowed_buf_init, core_io_borrowed_buf, read_buf)]

//! A [`BufReader`](std::io::BufReader)-style wrapper with a dynamically growing buffer and explicit
//! memory control.
//!
//! [`BufReader`](std::io::BufReader) allocates a fixed buffer (8 KiB by default). Once set, that
//! size never changes. The [`Reader`] defaults to the same 8 KiB and can grow during multi-read
//! fill operations, up to a configurable maximum. Single [`DynamicRead::fill`] calls and
//! standard I/O operations do not grow the buffer. It also gives you explicit control over memory:
//! you decide when to compact the buffer, shrink its capacity, or discard it.
//!
//! # When to use this
//!
//! This crate is intended for tokenizers, protocol parsers, and other use cases where input sizes
//! are unpredictable, lookbehind is useful, and you want to manage buffer lifetime yourself. For
//! fixed-size buffering, [`std::io::BufReader`] is usually enough.
//!
//! # Quick start
//!
//! ```
//! use strata_reader::{Reader, DynamicRead};
//! use std::io::{BufRead, Cursor};
//!
//! // Simulate a stream of data (e.g. from a file or network socket)
//! let data = b"key=value\nother=data\n";
//! let mut reader = Reader::new(Cursor::new(data.as_slice()));
//!
//! /* Read until '=' is present in the buffer. This is not an exact-length read: the buffer may
//! receive more than "key=", depending on how much the underlying reader provides in one read. */
//! reader.fill_until(b'=').unwrap();
//!
//! /* In this case the entire input landed in the buffer at once, even though we only asked to stop
//! once '=' was found. */
//! assert_eq!(reader.buffer(), b"key=value\nother=data\n");
//!
//! // Peek at just the key without consuming anything
//! assert_eq!(reader.peek(3), b"key");
//!
//! // Consume the key and the '=' delimiter (4 bytes: "key=")
//! reader.consume(4);
//!
//! // The read position has advanced, but consumed data is still retained
//! assert_eq!(reader.peek_behind(4), b"key=");
//!
//! // The remaining unconsumed data is still available going forward
//! assert_eq!(reader.peek(5), b"value");
//!
//! // Move the remaining data to the front to make room for future reads
//! reader.compact();
//! ```
//!
//! # Capacity configuration
//!
//! ```
//! use strata_reader::Reader;
//! use std::io::Cursor;
//!
//! let reader = Reader::builder(Cursor::new(vec![0u8; 1024]))
//!     .initial_capacity(16 * 1024)   // start at 16 KiB
//!     .max_capacity(1024 * 1024)     // grow up to 1 MiB
//!     .build();
//! ```
//!
//! # Crate organization
//!
//! - [`Reader`]: the primary type, wrapping any [`Read`](std::io::Read) with a managed buffer.
//! - [`ReaderBuilder`]: configures initial and maximum capacity before constructing a [`Reader`].
//! - [`DynamicRead`]: trait extending [`BufRead`](std::io::BufRead) with buffer inspection and
//!   memory management methods.
//! - [`buffer::Buffer`]: the standalone buffer for users who want direct control without wrapping a
//!   reader.
//! - [`constants`]: buffer size constants ([`CHUNK_SIZE`](constants::CHUNK_SIZE),
//!   [`DEFAULT_MAX_CAPACITY`](constants::DEFAULT_MAX_CAPACITY)) used throughout the crate.

pub mod buffer;
pub mod constants;
mod read;
mod reader;

pub use read::{DynamicRead, DynamicReadExt};
pub use reader::{Reader, ReaderBuilder};
