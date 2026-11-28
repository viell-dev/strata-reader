# Benchmarks

Each group below asks one question and links its source module, which holds the inputs,
correctness checks, and timing loops. `cargo bench` builds and measures the library as checked
out. The repository keeps no results, because timings depend on the machine they come from.

```bash
cargo bench --bench reader -- --test       # Check every workload, without timing
cargo bench --bench reader                 # Measure every workload
cargo bench --bench reader -- records      # Measure one group
```

## Sequential reads: what does the wrapper add?

[Source](reader/sequential.rs). Read the same 1 KiB, 8 KiB, or 1 MiB input through `Reader`,
`BufReader`, or a bare `Cursor`, using an identical loop. Both wrappers start with 8 KiB capacity.
The output array is either 1 KiB (smaller than the buffer) or 16 KiB (large enough for their
buffer-bypass paths). Source bytes cycle through all 256 byte values.

One iteration reads the entire input. Timing includes wrapper construction, output-array
initialization, reads/copies, EOF detection, and destruction. Creating source data is excluded.
The `Cursor` control shows the cost of this copy loop without buffering; it is not a substitute
for a buffered reader over an expensive source. These measurements contain no system calls.

Compare Reader/BufReader at the **same input and read size**. Comparing the two read sizes also
changes the number of calls and the output array's initialization cost, not just buffering.

## Records: separate the reader from the processing recipe

[Source](reader/records.rs). Each input contains 64 LF-terminated records, sized at 64, 8192,
or 8193 bytes including LF. Those cases put many records in a buffer, fit exactly one, or make
a record cross the initial buffer capacity. One iteration processes all 64 records.

| Variant | Processing and lifetime |
| --- | --- |
| `reader_copied` | `Reader` through the shared `BufRead::read_until` loop into a reused `Vec` |
| `bufreader_copied` | `BufReader` through that same loop and reused `Vec` |
| `borrowed_compact_each` | `Reader` exposes each consumed record as a slice, then compacts |
| `borrowed_compact_on_fill` | Same borrowed recipe, but compacts only when more input is needed |

The copied pair is the direct reader comparison. The borrowed pair compares compaction schedules.
Comparing copied with borrowed is a choice of recipe: borrowed slices cannot survive the next
mutation, while the copied record lives in a separate reusable allocation. The borrowed recipes
also perform their own delimiter-position search. Timings include those differences.

All variants include construction, reading, searching, record processing via `black_box`,
copying/compaction, EOF, and destruction. Source generation is excluded. Before measurement, each
recipe is checked against an input of the same shape whose records each start with a distinct
byte, so every record's contents, boundaries, and order are verified.

## Retention: discard the prefix or keep owned bytes?

[Source](reader/retention.rs). Start with 64 KiB buffered, with either 8 KiB consumed and 56 KiB
unread, or 56 KiB consumed and 8 KiB unread. One iteration performs one operation.

| Operation | Consumed prefix afterward | Unread suffix afterward |
| --- | --- | --- |
| `compact` | Discarded | At position zero; capacity stays 64 KiB |
| `compact_and_shrink` | Discarded | At position zero; capacity shrinks to suffix size |
| `take_consumed` | Owned `Buffer` | In a replacement reader buffer sized to the suffix |
| `copy_prefix` | Owned `Vec` copied from lookbehind | Compacted and shrunk in the reader |

Compare the two owned alternatives when the requirement is to keep the prefix's bytes. Their
return types differ, but both preserve the same independent prefix and the same unread suffix.
Compare the discard alternatives when no prefix ownership is needed. A discard timing is not a
baseline for judging an ownership operation that does more work.

Fixture construction/filling and final destruction of the fixture and returned value are outside
timing (`iter_batched_ref`, batches of 16). Allocation, copying, or shrinking _inside_ the operation
are timed. This excludes the later cost of dropping a kept prefix. Capacity checks describe the
reader's observable capacity; allocation counts and process memory are not measured.

## Growth: how much capacity should this input start with?

[Source](reader/growth.rs). Fill the same 24 KiB input through EOF, starting at 8, 24, or 32 KiB,
with a 32 KiB maximum. One iteration constructs, fills, and drops the reader. Timing includes
initial allocation/initialization, reading, growth, and any completion-time shrink.

The exact-sized case is deliberate: a full buffer may grow to make the read that discovers EOF.
The final capacities are checked as 24, 24, and 32 KiB respectively. Compare complete lifecycle
times; this experiment cannot isolate the allocator's reallocation cost from everything else.

## Text search: what does a long needle cost with short reads?

[Source](reader/search.rs). Search 16 KiB of `a` bytes ending in `b` through `Reader`, from a
source that returns at most 1 byte, 64 bytes, or as much as requested per read. `fill_until_str`
looks for needles of 4 bytes, 256 bytes, or 4 KiB, each `a` bytes ending in `b`, so every search
reads the whole input before it matches. `fill_until(b'b')` is the control: a byte search that does
not validate UTF-8.

Compare needle lengths at the same read size. Once the needle fits in the unread data, each read
makes `fill_until_str` revisit up to `needle.len() - 1` earlier bytes, so short reads show how that
cost grows with the needle. One iteration constructs the reader, fills it until the needle is found,
and drops it; generating the input is excluded. Before timing, each case is checked to read exactly
the whole input.

## Run and compare

The harness uses [Criterion](https://docs.rs/criterion/) as a development-only dependency, with
plotting and parallel analysis disabled. Exact output checks run before timing; timed loops pass
processed bytes to `std::hint::black_box`. Every case also runs once as a smoke check under
`cargo test --all-targets --all-features`.

Timings depend on the machine, its power settings, and whatever else is running, so measure when
a change is meant to affect speed, or might: before and after, on one machine, and report the
numbers with the change. To compare the current commit with an earlier one:

```bash
git switch --detach <earlier-commit>
cargo bench --bench reader -- --save-baseline before
git switch -
cargo bench --bench reader -- --baseline before
```

Criterion saves `before` under `target/criterion` and reports each case's change against it. Run
both in the same checkout, or point both at one target directory with `CARGO_TARGET_DIR`, and use
the same compiler. Each run measures the benchmark code checked out with it, so compare only cases
that are unchanged between the two commits. With the results, record both commits, the compiler,
the hardware, and anything else running. A second run shows whether differences repeat; neither
says anything about other machines.

These are warm, in-memory inputs, not disk/network or concurrent workloads. Only the text
search limits the size of each read.
Construction and final drops are timed in all groups except retention. Small cases include
harness overhead.

A study of 0.1.2, with two runs on one machine and written conclusions, remains at the
[`0.1.3` tag](https://github.com/viell-dev/strata-reader/blob/0.1.3/benches/BASELINE.md). Its
numbers describe that release on that host only.
