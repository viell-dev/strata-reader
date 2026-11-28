//! Model-based test of the reader's buffer lifecycle
//!
//! The other unit tests check each method on its own. This one runs long random sequences of
//! operations, mixed the way a parser would mix them, and after every step compares the reader
//! with a simple model of what it should hold. Each seed replays exactly, so a failure message
//! names the seed and step that reproduce it.
//!
//! The model is deliberately plain: the retained bytes as a `Vec<u8>`, and the read position.
//! The source is a scripted reader over a known stream. It varies the size of every read,
//! interrupts some calls, fails when a step asks it to, and records every call. That record lets
//! the model replay a fill read by read and check that it stopped exactly when it should have.
//!
//! Capacity is predicted exactly wherever the documentation fixes it, such as after `shrink`,
//! `take_consumed`, or a fill that completed or reached EOF. Where it is left to the growth
//! policy, the test checks only the invariants: a multiple of `CHUNK_SIZE`, at least the data,
//! and at most `max_capacity`.

use crate::constants::CHUNK_SIZE;
use crate::{DynamicRead, DynamicReadExt, Reader};
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::slice;

/// Returns `miri` under Miri, which runs far slower, and `native` otherwise.
const fn budget(miri: usize, native: usize) -> usize {
    if cfg!(miri) { miri } else { native }
}

/// Deterministic xorshift generator, so every seed replays the same sequence.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        // Spread small seeds over the state; xorshift needs a nonzero state
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x.wrapping_shl(13);
        x ^= x.wrapping_shr(7);
        x ^= x.wrapping_shl(17);
        self.0 = x;

        x
    }

    /// Returns a value in `0..bound`, or `0` when `bound` is `0`.
    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound.max(1)).unwrap();
        usize::try_from(self.next() % bound).unwrap()
    }
}

// -----------------------------------------------------------------------------
// The scripted source
// -----------------------------------------------------------------------------

/// What the source did on one call to `read`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    /// Returned `Interrupted` without reading anything, which callers are expected to retry.
    Interrupted,
    /// Returned the failure a step asked for, as `ErrorKind::Other`.
    Failed,
    /// Copied `returned` bytes into a slice of `requested` bytes. Zero means EOF.
    Read { requested: usize, returned: usize },
}

/// A seekable source over a fixed stream, with its own random generator for read sizes.
struct Source {
    data: Vec<u8>,
    /// Position of the next byte to read. Like a `Cursor`, seeking may move it past the end.
    position: usize,
    rng: XorShift,
    /// When `Some(n)`, the call after the next `n` calls fails. Each step sets and clears it.
    fail_in: Option<usize>,
    /// Every call to `read` during the current step, in order.
    calls: Vec<Call>,
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(n) = self.fail_in {
            if n == 0 {
                self.fail_in = None;
                self.calls.push(Call::Failed);
                return Err(io::Error::other("failure injected by the test"));
            }
            self.fail_in = Some(n - 1);
        }

        if self.rng.below(8) == 0 {
            self.calls.push(Call::Interrupted);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }

        // Mostly short reads, sometimes as much as the caller asked for
        let limit = match self.rng.below(4) {
            0 => 1 + self.rng.below(8),
            1 => 1 + self.rng.below(512),
            2 => 1 + self.rng.below(2 * CHUNK_SIZE),
            _ => usize::MAX,
        };
        let remaining = self.data.get(self.position..).unwrap_or_default();
        let n = buf.len().min(limit).min(remaining.len());
        buf[..n].copy_from_slice(&remaining[..n]);
        self.position += n;

        self.calls.push(Call::Read {
            requested: buf.len(),
            returned: n,
        });
        Ok(n)
    }
}

impl Seek for Source {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::End(offset) => i128::try_from(self.data.len()).unwrap() + i128::from(offset),
            SeekFrom::Current(offset) => {
                i128::try_from(self.position).unwrap() + i128::from(offset)
            }
        };

        // Like a `Cursor`, refuse positions before the start and allow them past the end
        let Ok(target) = usize::try_from(target) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative position",
            ));
        };
        self.position = target;

        Ok(u64::try_from(target).unwrap())
    }
}

// -----------------------------------------------------------------------------
// The model
// -----------------------------------------------------------------------------

/// What the reader should hold, kept independently of it.
struct Model {
    /// The retained bytes: `buf[..pos]` is consumed lookbehind, `buf[pos..]` is unread.
    buf: Vec<u8>,
    pos: usize,
    /// Set when the source skipped bytes that never reached the buffer: a failed `fill_exact`
    /// advances the source without exposing what it read. The retained text may then hold a
    /// character cut short by the gap, which text fills report as invalid UTF-8 at a point that
    /// depends on read sizes. The test leaves text fills out until the buffer is emptied.
    gap: bool,
}

impl Model {
    fn unread(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.pos = 0;
        self.gap = false;
    }
}

/// Returns `n` bytes of the stream starting at `from`, which may be past the end when `n` is 0.
fn stream_bytes(stream: &[u8], from: usize, n: usize) -> &[u8] {
    &stream[from.min(stream.len())..][..n]
}

/// Whole chunks needed for `len` bytes, at least one: linear rounding, as `shrink`,
/// `with_capacity`, and `grow_targeted_linear` document it.
fn chunks_for(len: usize) -> usize {
    len.div_ceil(CHUNK_SIZE).max(1) * CHUNK_SIZE
}

/// A power-of-two number of chunks for `len` bytes, at least one: exponential rounding, as
/// `grow_targeted` documents it.
fn power_of_two_chunks_for(len: usize) -> usize {
    len.div_ceil(CHUNK_SIZE).max(1).next_power_of_two() * CHUNK_SIZE
}

/// Replays the one read a single fill makes after retrying any interruptions, and appends its
/// bytes to the model. Returns how many bytes it read, or `None` if the read failed.
fn replay_single_read(
    model: &mut Model,
    stream: &[u8],
    calls: &mut slice::Iter<'_, Call>,
    src: &mut usize,
    requested: usize,
    ctx: &str,
) -> Option<usize> {
    loop {
        match calls.next() {
            Some(Call::Interrupted) => {}
            Some(Call::Failed) => return None,
            Some(&Call::Read {
                requested: asked,
                returned,
            }) => {
                assert_eq!(
                    asked, requested,
                    "{ctx}: a single fill reads into all free space"
                );
                model
                    .buf
                    .extend_from_slice(stream_bytes(stream, *src, returned));
                *src += returned;
                return Some(returned);
            }
            None => panic!("{ctx}: the fill made no read"),
        }
    }
}

/// How a fill that can read several times ended, according to its replay.
enum Stop {
    /// It no longer needed to read, after reading this many bytes.
    Done(usize),
    /// The source reached EOF, after this many bytes.
    Eof(usize),
    /// It stopped reading while it still needed more, after this many bytes.
    Capped(usize),
    /// The source failed.
    Failed,
}

/// Replays a fill that keeps reading while `wants_more` holds, and appends each read's bytes to
/// the model. `wants_more` receives the unread bytes and the bytes read so far, and is checked
/// before every read, as the fills check their condition.
///
/// The recorded calls say exactly how many reads the fill made, so the replay checks that it
/// stopped no earlier and no later than it should have: `wants_more` held before every read,
/// and the fill read again only while it held. If the calls run out while it still holds, the
/// fill stopped for some other reason; the caller checks that the buffer was full at its limit.
fn replay_fill(
    model: &mut Model,
    stream: &[u8],
    calls: &[Call],
    mut src: usize,
    mut wants_more: impl FnMut(&[u8], usize) -> bool,
    ctx: &str,
) -> Stop {
    let mut total = 0;
    let mut calls = calls.iter();

    let stop = loop {
        if !wants_more(model.unread(), total) {
            break Stop::Done(total);
        }

        match calls.next() {
            None => break Stop::Capped(total),
            Some(Call::Interrupted) => {} // Retried without checking again
            Some(Call::Failed) => break Stop::Failed,
            Some(Call::Read { returned: 0, .. }) => break Stop::Eof(total),
            Some(&Call::Read { returned, .. }) => {
                model
                    .buf
                    .extend_from_slice(stream_bytes(stream, src, returned));
                src += returned;
                total += returned;
            }
        }
    };

    assert!(
        calls.next().is_none(),
        "{ctx}: read again after it should have stopped"
    );
    stop
}

/// Replays `fill_buf`: an exhausted buffer is cleared and refilled by one read into its whole
/// capacity, retrying interruptions. Returns `false` if that read failed.
fn replay_fill_buf(
    model: &mut Model,
    stream: &[u8],
    calls: &mut slice::Iter<'_, Call>,
    src: &mut usize,
    cap: usize,
    ctx: &str,
) -> bool {
    if model.pos < model.buf.len() {
        return true;
    }

    model.clear();
    replay_single_read(model, stream, calls, src, cap, ctx).is_some()
}

/// Replays `Reader::read` for a `k`-byte request. Returns the bytes it should return, or the
/// kind of error.
fn replay_read(
    model: &mut Model,
    stream: &[u8],
    calls: &mut slice::Iter<'_, Call>,
    src: &mut usize,
    k: usize,
    cap: usize,
    ctx: &str,
) -> Result<Vec<u8>, io::ErrorKind> {
    if model.pos == model.buf.len() && k >= cap {
        /* With nothing unread and a request at least as large as the buffer, buffering would
        only add a copy. The reader clears the buffer and makes one read straight into the
        caller's slice, which also passes an interruption back to the caller */
        model.clear();
        return match calls.next() {
            Some(Call::Interrupted) => Err(io::ErrorKind::Interrupted),
            Some(Call::Failed) => Err(io::ErrorKind::Other),
            Some(&Call::Read {
                requested,
                returned,
            }) => {
                assert_eq!(
                    requested, k,
                    "{ctx}: a direct read uses the caller's whole slice"
                );
                let bytes = stream_bytes(stream, *src, returned).to_vec();
                *src += returned;
                Ok(bytes)
            }
            None => panic!("{ctx}: the direct read made no call"),
        };
    }

    // Otherwise the bytes come through the buffer, refilled first if it is exhausted
    if !replay_fill_buf(model, stream, calls, src, cap, ctx) {
        return Err(io::ErrorKind::Other);
    }

    let n = k.min(model.unread().len());
    let bytes = model.unread()[..n].to_vec();
    model.pos += n;
    Ok(bytes)
}

// -----------------------------------------------------------------------------
// Operations
// -----------------------------------------------------------------------------

/// One step of a sequence, applied to both the reader and the model.
#[derive(Clone, Debug)]
enum Op {
    // Fills, which read from the source into the buffer
    Fill,
    FillAmount(usize),
    FillExact(usize),
    FillToEnd,
    FillUntil(u8),
    FillUntilChar(char),
    FillUntilStr(String),
    FillWhileShorterThan(usize),
    // Moving the read position
    Consume(usize),
    Unconsume(usize),
    SeekRelative { offset: i64, through_trait: bool },
    SeekStart(usize),
    // Managing retained data and capacity
    Compact,
    Shrink,
    ShrinkTargeted(usize),
    GrowTargeted(usize),
    GrowTargetedLinear(usize),
    Clear,
    Discard,
    TakeConsumed,
    TakeBuffer,
    // Standard I/O, which reads through the buffer without growing it
    Read(usize),
    ReadExact(usize),
    FillBuf,
}

/// Characters of one to four bytes for the text between delimiters.
const ORDINARY: [char; 6] = ['a', 'b', 'c', 'é', '界', '😀'];

/// The delimiters that end each record of the text.
const DELIMITERS: [char; 2] = ['\n', ','];

/// Characters the text fills search for. `#` never occurs, so a search for it reads until EOF
/// or the buffer is full.
const SEARCHED: [char; 4] = ['\n', ',', '界', '#'];

/// The input of one sequence: random text and the byte offset of each character in it.
struct Input {
    text: String,
    boundaries: Vec<usize>,
}

impl Input {
    fn random(rng: &mut XorShift) -> Self {
        /* From empty to over the largest max_capacity used, mostly long enough that fills grow
        the buffer and reach the limit before EOF */
        let longest = budget(2 * CHUNK_SIZE, 6 * CHUNK_SIZE);
        let len = match rng.below(8) {
            0 => rng.below(64),
            1 => rng.below(CHUNK_SIZE),
            _ => rng.below(longest),
        };

        /* Records of ordinary characters, each ended by a delimiter. Their lengths range from a
        few bytes to more than a buffer, so delimiter fills sometimes have to grow first */
        let mut text = String::new();
        let mut boundaries = Vec::new();
        while text.len() < len {
            let record = match rng.below(3) {
                0 => rng.below(16),
                1 => rng.below(512),
                _ => rng.below(3 * CHUNK_SIZE),
            };
            let end = (text.len() + record).min(len);
            while text.len() < end {
                boundaries.push(text.len());
                text.push(ORDINARY[rng.below(ORDINARY.len())]);
            }
            boundaries.push(text.len());
            text.push(DELIMITERS[rng.below(DELIMITERS.len())]);
        }
        boundaries.push(text.len());

        Self { text, boundaries }
    }

    /// Returns a needle that usually occurs in the text within `reach` bytes after `from`, or
    /// sometimes one that never occurs.
    fn needle(&self, rng: &mut XorShift, from: usize, reach: usize) -> String {
        // The first character starting at or after a random offset ahead
        let chars = self.boundaries.len() - 1;
        let start = self
            .boundaries
            .partition_point(|&offset| offset < from + rng.below(reach));
        if start >= chars || rng.below(4) == 0 {
            return "#".repeat(1 + rng.below(3));
        }

        // A few characters, or sometimes a long run of them
        let longest = if rng.below(4) == 0 { 64 } else { 6 };
        let end = (start + 1 + rng.below(longest)).min(chars);
        self.text[self.boundaries[start]..self.boundaries[end]].to_owned()
    }
}

/// Returns a size for a request: tiny, short, about a chunk, or, half the time, anywhere up to
/// just past `max`, so requests span several chunks or exceed the limit.
fn random_size(rng: &mut XorShift, max: usize) -> usize {
    match rng.below(6) {
        0 => rng.below(16),
        1 => rng.below(512),
        2 => CHUNK_SIZE - 8 + rng.below(16),
        _ => rng.below(max + CHUNK_SIZE),
    }
}

impl Op {
    /// Picks a random operation. `logical` is the stream offset of the next unread byte.
    fn random(
        rng: &mut XorShift,
        model: &Model,
        input: &Input,
        max: usize,
        logical: usize,
    ) -> Self {
        let size = random_size(rng, max);
        match rng.below(29) {
            0 | 1 => Op::Fill,
            2 => Op::FillAmount(size),
            3 => Op::FillExact(size),
            4 => Op::FillToEnd,
            5 | 6 => Op::FillUntil(b"\n,#"[rng.below(3)]),
            7 if !model.gap => Op::FillUntilChar(SEARCHED[rng.below(SEARCHED.len())]),
            8 | 9 if !model.gap => {
                // Found soon, or after the buffer has grown, or even beyond max_capacity
                let reach = [64, max + CHUNK_SIZE][rng.below(2)];
                Op::FillUntilStr(input.needle(rng, logical, reach))
            }
            7..=10 => Op::FillWhileShorterThan(size),
            // Now and then the largest possible amount, which must clamp rather than overflow
            11 => Op::Consume(if rng.below(16) == 0 { usize::MAX } else { size }),
            12 | 13 => {
                /* As a parser does after a delimiter fill: consume the record up to the first
                delimiter, and either the delimiter too or not, so a fill can start on one */
                let unread = model.unread();
                let record = unread
                    .iter()
                    .position(|byte| DELIMITERS.iter().any(|&d| u32::from(*byte) == u32::from(d)))
                    .unwrap_or(unread.len());
                Op::Consume(record + rng.below(2))
            }
            14 => Op::Unconsume(if rng.below(16) == 0 { usize::MAX } else { size }),
            15 | 16 => {
                let offset = if rng.below(2) == 0 {
                    // To a byte among the retained ones: back into the lookbehind or forward
                    let target = i64::try_from(rng.below(model.buf.len() + 1)).unwrap();
                    target - i64::try_from(model.pos).unwrap()
                } else {
                    // Anywhere nearby, often beyond the retained bytes in either direction
                    let reach = i64::try_from(model.buf.len() + 64).unwrap();
                    let span = usize::try_from(2 * reach + 1).unwrap();
                    i64::try_from(rng.below(span)).unwrap() - reach
                };
                Op::SeekRelative {
                    offset,
                    through_trait: rng.below(2) == 0,
                }
            }
            // Rewinding keeps fills reading data instead of hitting EOF again and again
            17 | 18 => Op::SeekStart(rng.below(input.text.len() + 64)),
            19 => Op::Compact,
            20 => Op::Shrink,
            21 => Op::ShrinkTargeted(size),
            22 => Op::GrowTargeted(rng.below(max + 1)),
            23 => Op::GrowTargetedLinear(rng.below(max + 1)),
            24 => [Op::Clear, Op::Discard][rng.below(2)].clone(),
            25 => [Op::TakeConsumed, Op::TakeBuffer][rng.below(2)].clone(),
            26 => Op::Read(size),
            27 => Op::ReadExact(size),
            _ => Op::FillBuf,
        }
    }
}

/// Checks the result and capacity of a reader fill against how its replay ended.
fn check_fill(
    result: io::Result<usize>,
    stop: &Stop,
    reader: &Reader<Source>,
    model: &Model,
    cap: usize,
    max: usize,
    ctx: &str,
) {
    match *stop {
        Stop::Done(n) | Stop::Eof(n) => {
            assert_eq!(result.unwrap(), n, "{ctx}: bytes read");
            /* Growth during the call is released again, down to the starting capacity or the
            smallest that holds the data, whichever is larger */
            assert_eq!(
                reader.capacity(),
                cap.max(chunks_for(model.buf.len())),
                "{ctx}: capacity after the fill"
            );
        }
        Stop::Capped(n) => {
            assert_eq!(result.unwrap(), n, "{ctx}: bytes read");
            // It may only stop early because the buffer is full at max_capacity
            assert_eq!(
                model.buf.len(),
                max,
                "{ctx}: stopped before the buffer was full"
            );
            assert_eq!(reader.capacity(), max, "{ctx}: stopped below max_capacity");
        }
        Stop::Failed => {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other, "{ctx}");
            // After a read error the capacity is not shrunk, so only the invariants apply
        }
    }
}

/// Applies `op` to the reader and the model, and checks what the operation itself returned.
#[expect(
    clippy::too_many_lines,
    reason = "One arm per operation keeps each prediction next to its call"
)]
fn apply(
    reader: &mut Reader<Source>,
    model: &mut Model,
    stream: &[u8],
    op: &Op,
    max: usize,
    ctx: &str,
) {
    let cap = reader.capacity();
    let len = model.buf.len();
    let mut src = reader.get_ref().position;
    reader.get_mut().calls.clear();

    match *op {
        Op::Fill => {
            let result = reader.fill();
            let calls = reader.get_ref().calls.clone();
            let mut calls = calls.iter();

            if len == cap {
                // A full buffer has no room for a read without growing, which `fill` never does
                assert_eq!(result.unwrap(), 0, "{ctx}");
            } else {
                match replay_single_read(model, stream, &mut calls, &mut src, cap - len, ctx) {
                    Some(n) => assert_eq!(result.unwrap(), n, "{ctx}: bytes read"),
                    None => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other, "{ctx}"),
                }
            }
            assert!(calls.next().is_none(), "{ctx}: a single fill reads once");
            assert_eq!(reader.capacity(), cap, "{ctx}: a single fill does not grow");
        }

        Op::FillAmount(amt) | Op::FillExact(amt) if amt > max.saturating_sub(len) => {
            // The request could not fit within max_capacity, so nothing is read
            let result = if matches!(op, Op::FillAmount(_)) {
                reader.fill_amount(amt).map(|_| ())
            } else {
                reader.fill_exact(amt)
            };
            assert_eq!(
                result.unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{ctx}"
            );
            assert!(reader.get_ref().calls.is_empty(), "{ctx}: read anyway");
            assert_eq!(reader.capacity(), cap, "{ctx}: grew anyway");
        }

        Op::FillAmount(amt) => {
            let result = reader.fill_amount(amt);
            let calls = reader.get_ref().calls.clone();
            let stop = replay_fill(model, stream, &calls, src, |_, total| total < amt, ctx);
            check_fill(result, &stop, reader, model, cap, max, ctx);
        }

        Op::FillExact(amt) => {
            let result = reader.fill_exact(amt);

            /* The reader hands the source one `read_exact` for the whole amount, which retries
            interruptions and asks for the rest after each short read */
            let mut got = 0;
            let mut calls = reader.get_ref().calls.iter();
            let expected = loop {
                if got == amt {
                    break Ok(());
                }
                match calls.next() {
                    Some(Call::Interrupted) => {}
                    Some(Call::Failed) => break Err(io::ErrorKind::Other),
                    Some(&Call::Read {
                        requested,
                        returned,
                    }) => {
                        assert_eq!(requested, amt - got, "{ctx}: asked for the rest");
                        if returned == 0 {
                            break Err(io::ErrorKind::UnexpectedEof);
                        }
                        got += returned;
                    }
                    None => panic!("{ctx}: stopped before the whole amount"),
                }
            };
            assert!(calls.next().is_none(), "{ctx}: read past the amount");

            match expected {
                Ok(()) => {
                    result.unwrap();
                    model.buf.extend_from_slice(stream_bytes(stream, src, amt));
                }
                Err(kind) => {
                    // The buffer does not expose the bytes read before the error
                    assert_eq!(result.unwrap_err().kind(), kind, "{ctx}");
                    if got > 0 && !model.buf.is_empty() {
                        model.gap = true;
                    }
                }
            }

            // The buffer grows to fit the whole amount before reading and keeps that size
            assert_eq!(
                reader.capacity(),
                cap.max(chunks_for(len + amt)),
                "{ctx}: capacity after the fill"
            );
        }

        Op::FillToEnd => {
            let result = reader.fill_to_end();
            let calls = reader.get_ref().calls.clone();
            let stop = replay_fill(model, stream, &calls, src, |_, _| true, ctx);
            check_fill(result, &stop, reader, model, cap, max, ctx);
        }

        Op::FillUntil(byte) => {
            let result = reader.fill_until(byte);
            let calls = reader.get_ref().calls.clone();
            let stop = replay_fill(
                model,
                stream,
                &calls,
                src,
                |unread, _| !unread.contains(&byte),
                ctx,
            );
            check_fill(result, &stop, reader, model, cap, max, ctx);
        }

        Op::FillUntilChar(_) | Op::FillUntilStr(_) => {
            let needle = match op {
                Op::FillUntilChar(ch) => ch.to_string(),
                Op::FillUntilStr(needle) => needle.clone(),
                _ => unreachable!(),
            };
            let result = if let Op::FillUntilChar(ch) = *op {
                reader.fill_until_char(ch)
            } else {
                reader.fill_until_str(&needle)
            };

            /* A byte search is enough: valid UTF-8 can only match valid UTF-8 at a character
            boundary, so it finds the same matches as the reader's text search */
            let needle = needle.as_bytes();
            let calls = reader.get_ref().calls.clone();
            let found = |unread: &[u8]| unread.windows(needle.len()).any(|w| w == needle);
            let stop = replay_fill(model, stream, &calls, src, |unread, _| !found(unread), ctx);
            check_fill(result, &stop, reader, model, cap, max, ctx);
        }

        Op::FillWhileShorterThan(n) => {
            let result = reader.fill_while(|unread| unread.len() < n);
            let calls = reader.get_ref().calls.clone();
            let stop = replay_fill(
                model,
                stream,
                &calls,
                src,
                |unread, _| unread.len() < n,
                ctx,
            );
            check_fill(result, &stop, reader, model, cap, max, ctx);
        }

        Op::Consume(n) => {
            reader.consume(n);
            // Clamped to the end of the data
            model.pos = model.pos.saturating_add(n).min(len);
        }

        Op::Unconsume(n) => {
            reader.buffer.unconsume(n);
            // Clamped to the start of the data
            model.pos -= n.min(model.pos);
        }

        Op::SeekRelative {
            offset,
            through_trait,
        } => {
            let result = if through_trait {
                Seek::seek_relative(reader, offset)
            } else {
                reader.seek_relative(offset)
            };

            let unread = model.unread().len();
            let inside = if offset >= 0 {
                usize::try_from(offset).is_ok_and(|forward| forward <= unread)
            } else {
                usize::try_from(offset.unsigned_abs()).is_ok_and(|back| back <= model.pos)
            };

            if inside {
                // The target is among the retained bytes, so only the read position moves
                result.unwrap();
                model.pos = model
                    .pos
                    .checked_add_signed(isize::try_from(offset).unwrap())
                    .unwrap();
                assert_eq!(reader.get_ref().position, src, "{ctx}: moved the source");
            } else {
                // Otherwise the source seeks to the same logical position and the buffer clears
                let logical = i128::try_from(src - unread).unwrap();
                let target = logical + i128::from(offset);
                if target < 0 {
                    assert_eq!(
                        result.unwrap_err().kind(),
                        io::ErrorKind::InvalidInput,
                        "{ctx}"
                    );
                    assert_eq!(reader.get_ref().position, src, "{ctx}: moved the source");
                } else {
                    result.unwrap();
                    model.clear();
                    assert_eq!(
                        reader.get_ref().position,
                        usize::try_from(target).unwrap(),
                        "{ctx}: source position after the seek"
                    );
                }
            }
            assert!(
                reader.get_ref().calls.is_empty(),
                "{ctx}: read during a seek"
            );
            assert_eq!(reader.capacity(), cap, "{ctx}: a seek changed the capacity");
        }

        Op::SeekStart(target) => {
            let target = u64::try_from(target).unwrap();
            assert_eq!(
                reader.seek(SeekFrom::Start(target)).unwrap(),
                target,
                "{ctx}"
            );
            model.clear();
            assert_eq!(reader.capacity(), cap, "{ctx}: a seek changed the capacity");
        }

        Op::Compact => {
            reader.compact();
            // The unread bytes move to the front and the consumed ones are dropped
            model.buf.drain(..model.pos);
            model.pos = 0;
            assert_eq!(
                reader.capacity(),
                cap,
                "{ctx}: compact changed the capacity"
            );
        }

        Op::Shrink => {
            DynamicRead::shrink(reader);
            assert_eq!(
                reader.capacity(),
                chunks_for(len),
                "{ctx}: capacity after shrink"
            );
        }

        Op::ShrinkTargeted(target) => {
            reader.buffer.shrink_targeted(target);
            // Never grows: a target at or above the capacity leaves it unchanged
            let expected = if chunks_for(target) >= cap {
                cap
            } else {
                chunks_for(len).max(chunks_for(target))
            };
            assert_eq!(
                reader.capacity(),
                expected,
                "{ctx}: capacity after shrink_targeted"
            );
        }

        Op::GrowTargeted(target) => {
            reader.buffer.grow_targeted(target);
            // A capacity that already meets the target is kept, whatever its rounding
            let expected = if target <= cap {
                cap
            } else {
                power_of_two_chunks_for(target)
            };
            assert_eq!(
                reader.capacity(),
                expected,
                "{ctx}: capacity after grow_targeted"
            );
        }

        Op::GrowTargetedLinear(target) => {
            reader.buffer.grow_targeted_linear(target);
            assert_eq!(
                reader.capacity(),
                cap.max(chunks_for(target)),
                "{ctx}: capacity after grow_targeted_linear"
            );
        }

        Op::Clear => {
            reader.clear();
            model.clear();
            assert_eq!(reader.capacity(), cap, "{ctx}: clear changed the capacity");
        }

        Op::Discard => {
            reader.discard();
            model.clear();
            assert_eq!(
                reader.capacity(),
                CHUNK_SIZE,
                "{ctx}: capacity after discard"
            );
        }

        Op::TakeConsumed => {
            let taken = reader.take_consumed();
            taken.assert_invariants(ctx);

            if model.pos == 0 {
                // Nothing is consumed: an empty default buffer, and the reader is untouched
                assert!(
                    taken.is_empty(),
                    "{ctx}: took bytes when none were consumed"
                );
                assert_eq!(
                    taken.cap(),
                    CHUNK_SIZE,
                    "{ctx}: capacity of the empty buffer"
                );
                assert_eq!(
                    reader.capacity(),
                    cap,
                    "{ctx}: changed the reader's capacity"
                );
            } else {
                // The consumed bytes leave, still consumed, in a buffer sized to fit them
                assert_eq!(taken.buf(), &model.buf[..model.pos], "{ctx}: taken bytes");
                assert_eq!(
                    taken.pos(),
                    model.pos,
                    "{ctx}: taken bytes not all consumed"
                );
                assert_eq!(taken.cap(), chunks_for(model.pos), "{ctx}: taken capacity");

                // The unread bytes stay, at the front of a buffer sized to fit them
                model.buf.drain(..model.pos);
                model.pos = 0;
                assert_eq!(
                    reader.capacity(),
                    chunks_for(model.buf.len()),
                    "{ctx}: capacity left in the reader"
                );
            }
        }

        Op::TakeBuffer => {
            let taken = reader.take_buffer();
            taken.assert_invariants(ctx);

            // The whole buffer leaves, unread bytes included, and a default one replaces it
            assert_eq!(taken.buf(), &model.buf[..], "{ctx}: taken bytes");
            assert_eq!(taken.pos(), model.pos, "{ctx}: taken read position");
            assert_eq!(taken.cap(), cap, "{ctx}: taken capacity");
            model.clear();
            assert_eq!(reader.capacity(), CHUNK_SIZE, "{ctx}: replacement capacity");
        }

        Op::Read(k) => {
            let mut out = vec![0; k];
            let result = reader.read(&mut out);

            let recorded = reader.get_ref().calls.clone();
            let mut calls = recorded.iter();
            match replay_read(model, stream, &mut calls, &mut src, k, cap, ctx) {
                Ok(bytes) => {
                    assert_eq!(result.unwrap(), bytes.len(), "{ctx}: bytes read");
                    assert_eq!(&out[..bytes.len()], &bytes[..], "{ctx}: bytes returned");
                }
                Err(kind) => assert_eq!(result.unwrap_err().kind(), kind, "{ctx}"),
            }
            assert!(calls.next().is_none(), "{ctx}: read more than once");
            assert_eq!(reader.capacity(), cap, "{ctx}: read changed the capacity");
        }

        Op::ReadExact(k) => {
            let mut out = vec![0; k];
            let result = reader.read_exact(&mut out);

            let recorded = reader.get_ref().calls.clone();
            let mut calls = recorded.iter();
            let expected = if model.pos + k <= len {
                // Enough unread bytes: copied from the buffer without reading
                let bytes = model.unread()[..k].to_vec();
                model.pos += k;
                Ok(bytes)
            } else {
                /* Otherwise `read` repeats until the request is filled, retrying interruptions,
                and an empty read before then is an unexpected EOF */
                let mut got = Vec::new();
                loop {
                    if got.len() == k {
                        break Ok(got);
                    }
                    let rest = k - got.len();
                    match replay_read(model, stream, &mut calls, &mut src, rest, cap, ctx) {
                        Ok(bytes) if bytes.is_empty() => break Err(io::ErrorKind::UnexpectedEof),
                        Ok(bytes) => got.extend_from_slice(&bytes),
                        Err(io::ErrorKind::Interrupted) => {}
                        Err(kind) => break Err(kind),
                    }
                }
            };

            match expected {
                Ok(bytes) => {
                    result.unwrap();
                    assert_eq!(out, bytes, "{ctx}: bytes returned");
                }
                Err(kind) => assert_eq!(result.unwrap_err().kind(), kind, "{ctx}"),
            }
            assert!(calls.next().is_none(), "{ctx}: read more than needed");
            assert_eq!(
                reader.capacity(),
                cap,
                "{ctx}: read_exact changed the capacity"
            );
        }

        Op::FillBuf => {
            let result = reader.fill_buf().map(<[u8]>::to_vec);

            let recorded = reader.get_ref().calls.clone();
            let mut calls = recorded.iter();
            if replay_fill_buf(model, stream, &mut calls, &mut src, cap, ctx) {
                assert_eq!(result.unwrap(), model.unread(), "{ctx}: bytes returned");
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other, "{ctx}");
            }
            assert!(calls.next().is_none(), "{ctx}: read more than once");
            assert_eq!(
                reader.capacity(),
                cap,
                "{ctx}: fill_buf changed the capacity"
            );
        }
    }
}

/// Checks what every step must leave consistent, whatever the operation was.
fn check_state(
    reader: &mut Reader<Source>,
    model: &Model,
    max: usize,
    rng: &mut XorShift,
    ctx: &str,
) {
    assert_eq!(reader.buffer(), &model.buf[..], "{ctx}: retained bytes");
    assert_eq!(reader.pos(), model.pos, "{ctx}: read position");

    // Positions in order, chunk-aligned capacity, and storage matching the capacity
    reader.buffer.assert_invariants(ctx);
    assert!(
        reader.capacity() <= max,
        "{ctx}: capacity above max_capacity"
    );

    // Peeking either way returns at most what is there
    let n = rng.below(model.buf.len() + 2);
    let unread = model.unread();
    assert_eq!(
        reader.peek(n),
        &unread[..n.min(unread.len())],
        "{ctx}: peek({n})"
    );
    let behind = &model.buf[..model.pos];
    assert_eq!(
        reader.peek_behind(n),
        &behind[behind.len() - n.min(behind.len())..],
        "{ctx}: peek_behind({n})"
    );

    // The logical position is the source's, less the bytes buffered but not yet consumed
    let logical = reader.get_ref().position - unread.len();
    assert_eq!(
        reader.stream_position().unwrap(),
        u64::try_from(logical).unwrap(),
        "{ctx}: stream_position"
    );
}

/// Runs one random sequence of `steps` operations, checking the reader after each.
fn run_sequence(seed: u64, steps: usize) {
    let mut rng = XorShift::new(seed);
    let input = Input::random(&mut rng);
    let stream = input.text.as_bytes().to_vec();

    // Small capacities, so sequences reach max_capacity often
    let initial = [CHUNK_SIZE, 2 * CHUNK_SIZE][rng.below(2)];
    let max = [CHUNK_SIZE, 2 * CHUNK_SIZE, 4 * CHUNK_SIZE][rng.below(3)];
    let source = Source {
        data: stream.clone(),
        position: 0,
        rng: XorShift::new(rng.next()),
        fail_in: None,
        calls: Vec::new(),
    };
    let mut reader = Reader::builder(source)
        .initial_capacity(initial)
        .max_capacity(max)
        .build();
    let max = reader.max_capacity(); // Raised to the initial capacity when that is larger

    let mut model = Model {
        buf: Vec::new(),
        pos: 0,
        gap: false,
    };

    for step in 0..steps {
        let logical = reader.get_ref().position - model.unread().len();
        let op = Op::random(&mut rng, &model, &input, max, logical);

        // Now and then, make one of the source's next few calls fail
        let fail_in = (rng.below(16) == 0).then(|| rng.below(3));
        reader.get_mut().fail_in = fail_in;

        let ctx = format!("seed {seed}, step {step}, {op:?}, failing call {fail_in:?}");
        apply(&mut reader, &mut model, &stream, &op, max, &ctx);
        reader.get_mut().fail_in = None;

        check_state(&mut reader, &model, max, &mut rng, &ctx);
    }
}

#[test]
fn test_reader_model_random_sequences() {
    for seed in 0..u64::try_from(budget(2, 200)).unwrap() {
        run_sequence(seed, budget(40, 300));
    }
}
