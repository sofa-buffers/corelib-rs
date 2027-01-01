<p align="center"><img src="assets/sofabuffers_logo.png" alt="SofaBuffers" height="140"></p>

# SofaBuffers

<b>Structured Objects For Anyone</b><br>
<i>... so optimized, feels amazing.</i>

[Would you like to know more?](https://github.com/sofa-buffers)

## SofaBuffers Rust library

[![CI](https://github.com/sofa-buffers/corelib-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/sofa-buffers/corelib-rs/actions/workflows/ci.yml)
[![Coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fsofa-buffers%2Fcorelib-rs%2Fbadges%2Fcoverage.json)](https://github.com/sofa-buffers/corelib-rs/actions/workflows/ci.yml)
[![Docs](https://img.shields.io/badge/docs-GitHub%20Pages-1f7feb)](https://sofa-buffers.github.io/corelib-rs/)

[GitHub repository](https://github.com/sofa-buffers/corelib-rs)

A **high-speed**, **streaming** Rust implementation of the SofaBuffers (*Sofab*)
serialization format. Messages of any size are written and read through small buffers, and
the bytes are identical to every other SofaBuffers library.

It is the runtime for **generated code**: [`sofabgen`](https://github.com/sofa-buffers/generator) emits one type per
message that calls the primitives here. The wire format is specified in the [SofaBuffers documentation](https://github.com/sofa-buffers/documentation).

For microcontrollers and `no_std` there is
[`corelib-rs-no-std`](https://github.com/sofa-buffers/corelib-rs-no-std), see
[Choosing between the two Rust corelibs](#choosing-between-the-two-rust-corelibs).

### Requirements

**Rust 1.70** or newer; **1.88** or newer with the `heapless09` feature.

### Dependencies

None, only the standard library. `heapless` is optional, see
[Feature flags](#feature-flags).

### Packaging

The crate is `sofa-buffers-corelib`, the namespace `sofab`:

```bash
cargo add sofa-buffers-corelib
```

```rust
use sofab::{OStream, decode};
```

### Feature flags

The full wire format is always included, and strings are always checked.

| Feature | Default | Adds |
|---------|:------:|------|
| `heapless` | off | support for `Vec` of `heapless` 0.8 as the destination of an array |
| `heapless09` | off | the same for `heapless` 0.9 |

Code generated with `rust.allow_dynamic: false` needs the feature that matches its `heapless`
version; `sofabgen` sets it. RustSec lists soundness advisories for `heapless` 0.8 that are
only fixed in 0.9, so prefer `heapless09`.

## Why this design

| Goal | How |
|------|-----|
| Streaming **out** | `OStream` writes into a caller buffer and hands it to a sink when it fills, so a message can exceed the buffer. |
| Streaming **in** | `IStream::feed` takes chunks of any size; a message may split at any byte. |
| No unnecessary copies | Payloads are passed on as a slice of the input; only the header cut by a chunk boundary is copied. |
| No allocation | The codec allocates nothing at all. |
| Small footprint | No dependencies, fixed-size state. |
| Raw speed | Pointer-advancing varint decoding, float arrays copied as blocks, static dispatch into the `Visitor`. |
| Type safety | Wire types and element widths are part of the type system. |
| Canonical output in one pass | `write_sequence_begin_lazy` holds a sequence header back until the sequence has content. |
| Cross-language compatibility | The shared conformance vectors run in the test suite, also on a big-endian machine. |

## Usage

### Serialize

```rust
use sofab::OStream;

let mut buf = [0u8; 64];
let used = {
    let mut os = OStream::new(&mut buf);
    os.write_unsigned(1, 42).unwrap();
    os.write_signed(2, -7).unwrap();
    os.write_str(3, "hi").unwrap();
    os.bytes_used()
};
let message = &buf[..used];
```

Array writers write every element of the slice, default values at the end included.

`write_fixlen` takes raw bytes and checks them: a string must be valid UTF-8, a float must
have exactly 4 or 8 bytes. Otherwise it returns `Error::Argument` and writes nothing.

### Serialize stream

```rust
use sofab::OStream;

let mut scratch = [0u8; 16];
let mut out = Vec::new();                  // or a socket / file
{
    let mut os = OStream::with_flush(&mut scratch, 0, |chunk: &[u8]| {
        out.extend_from_slice(chunk);
    }).unwrap();                           // Err(Argument) below MIN_OUTPUT_BUFFER,
                                           // or if the offset is past the end
    for i in 0..1000u32 { os.write_unsigned(i, i as u64).unwrap(); }
    os.flush().unwrap();                   // push the tail
}
```

| Sink | Trait | Afterwards |
|---|---|---|
| copies the bytes | `Flush`, implemented by every `FnMut(&[u8])` | writing continues in the same buffer |
| takes the buffer | `FlushTake` | returns the next buffer and its start offset, which can reserve header room |

### Sequences

Open a nested message with `write_sequence_begin_lazy(id)`. The closer depends on the
position in the schema, not on the value:

| Position | Closer | A sequence without content |
|---|---|---|
| `struct` / `union` field, array field | `write_sequence_end` | is not written |
| `struct`, `union` or array **inside** an array | `write_sequence_end_keep` | is written as an empty frame |

```rust
use sofab::OStream;

let mut buf = [0u8; 32];
let used = {
    let mut os = OStream::new(&mut buf);
    os.write_sequence_begin_lazy(1).unwrap();  // header held back
    os.write_sequence_end().unwrap();          // no content → nothing is written
    os.write_sequence_begin_lazy(2).unwrap();  // header held back
    os.write_unsigned(0, 42).unwrap();         // content → commits header id 2 first
    os.write_sequence_end().unwrap();
    os.bytes_used()
};
assert_eq!(&buf[..used], &[0x16, 0x00, 0x2A, 0x07]);
```

A closer without an open sequence returns `Error::Argument`.

### Deserialize

Implement `Visitor` for the field kinds you need; other fields are skipped.

```rust
use sofab::{decode, Status, Visitor, Id, Unsigned, Signed};

#[derive(Default)]
struct My { a: Unsigned, b: Signed, s: String }
impl Visitor for My {
    fn unsigned(&mut self, id: Id, v: Unsigned) { if id == 1 { self.a = v; } }
    fn signed(&mut self, id: Id, v: Signed)     { if id == 2 { self.b = v; } }
    fn string(&mut self, id: Id, _total: usize, _off: usize, c: &[u8]) {
        if id == 3 { self.s.push_str(std::str::from_utf8(c).unwrap()); }
    }
    // blob(), fp32(), fp32_run(), array_begin(), sequence_begin(), … as needed
}

let mut sink = My::default();
assert_eq!(decode(message, &mut sink), Ok(Status::Complete));
assert_eq!((sink.a, sink.b, sink.s.as_str()), (42, -7, "hi"));
```

| `Visitor` method | Called |
|---|---|
| `fixlen_begin` | at the length of a string, blob or float, before its payload |
| `array_begin` | at the element count of an array, before its elements |
| `fp32_run`, `fp64_run` | with as many float array elements as the chunk holds, as bytes; `arrays::append` copies them |

A field with its default value is not in the message, so no callback is called for it. Start
every decode with a destination that holds the defaults:

```rust
#[derive(Default)]
struct Dest { elems: Vec<Unsigned> }
impl Visitor for Dest {
    // Tempting, and wrong: msg B never calls this, so the clear never happens.
    fn sequence_begin(&mut self, id: Id) { if id == 4 { self.elems.clear(); } }
    fn unsigned(&mut self, _id: Id, v: Unsigned) { self.elems.push(v); }
}

// a = array field id 4 with elements [10, 11];  b = the same field all-default,
// which §2 omits entirely, so `b` is zero bytes long.
let mut reused = Dest::default();
decode(a, &mut reused).unwrap();
decode(b, &mut reused).unwrap();
assert_eq!(reused.elems, [10, 11]);   // stale — B's meaning was "empty"

let mut fresh = Dest::default();      // default-initialised per message
decode(b, &mut fresh).unwrap();
assert!(fresh.elems.is_empty());      // absent reconstructs to the default
```

### Deserialize stream

```rust
use sofab::{IStream, Status, Visitor};

#[derive(Default)] struct Sink;
impl Visitor for Sink { /* override the callbacks you care about */ }

let some_byte_stream: Vec<u8> = Vec::new();  // bytes from your transport

let mut sink = Sink::default();
let mut is = IStream::new();
for chunk in some_byte_stream.chunks(7) {  // 7 bytes at a time, or 1, or 64k
    match is.feed(chunk, &mut sink) {
        Ok(Status::Complete) | Ok(Status::Incomplete) => {}   // more may follow
        Err(e) => panic!("malformed: {e}"),
    }
}
// Complete only if the stream ended at a clean boundary.
assert_eq!(is.feed(&[], &mut sink), Ok(Status::Complete));
```

| Result of `feed` | Meaning |
|---|---|
| `Ok(Status::Complete)` | the bytes end at a field boundary |
| `Ok(Status::Incomplete)` | the bytes end inside a field or an open sequence; feed more, or treat it as truncation at the end of input |
| `Err(Error::InvalidMsg)` | malformed message |

There is no extra step at the end; feed an empty chunk to ask again. After an error, every
further `feed` returns it again until `reset()`.

### Code generator

`sofabgen --lang rust` emits one type per message with `encode`, `decode`, `try_decode`,
`serialize` and `decoder`. A hand-written stand-in:

```rust
use sofab::{Error, OStream, IStream, Status, Visitor, Id, Signed};

// generated by: sofabgen --lang rust --in point.yaml --out src/
#[derive(Default)]
struct Point { x: i32, y: i32 }

impl Point {
    const MAX_SIZE: usize = 32;
    // Generic over the sink, so one `serialize` streams into a plain buffer and
    // into a flushing transport alike.
    fn serialize<F: sofab::Flush>(&self, os: &mut OStream<'_, F>) {
        let _ = os.write_signed(1, self.x as Signed);
        let _ = os.write_signed(2, self.y as Signed);
    }
    fn encode(&self) -> Vec<u8> {
        let mut buf = vec![0u8; Self::MAX_SIZE];
        let used = { let mut os = OStream::new(&mut buf); self.serialize(&mut os); os.bytes_used() };
        buf.truncate(used);
        buf
    }
    fn decode(data: &[u8]) -> Self {          // best-effort: unknown fields are skipped and
        let mut m = Self::default();          // a malformed tail is dropped, with no status
        let _ = IStream::new().feed(data, &mut m);
        m
    }
    // Error-checked: use this on untrusted input. `?` rejects malformed bytes;
    // the status comes back with the value, because a truncated message is not
    // an error and only the caller's framing decides whether it is acceptable.
    fn try_decode(data: &[u8]) -> Result<(Status, Self), Error> {
        let mut m = Self::default();
        let st = IStream::new().feed(data, &mut m)?;
        Ok((st, m))
    }
    fn decoder() -> PointDecoder { PointDecoder::default() }   // streaming in
}

impl Visitor for Point {
    fn signed(&mut self, id: Id, v: Signed) { match id { 1 => self.x = v as i32, 2 => self.y = v as i32, _ => {} } }
}

#[derive(Default)]
struct PointDecoder { value: Point, is: IStream }   // `value` is assembled incrementally

impl PointDecoder {
    fn feed(&mut self, chunk: &[u8]) -> Result<Status, Error> { self.is.feed(chunk, &mut self.value) }
}

let wire = Point { x: 3, y: 4 }.encode();
let (st, got) = Point::try_decode(&wire).unwrap();   // st == Complete; got.x == 3, got.y == 4

let mut dec = Point::decoder();                // the same object, never fully buffered
let mut st = Ok(Status::Complete);             // the outcome so far — there is no finalize step
for chunk in wire.chunks(1) {                  // any chunk size, down to one byte
    st = dec.feed(chunk);
    match st {
        Ok(Status::Complete) | Ok(Status::Incomplete) => {}  // mid-field is not a failure: feed more
        Err(e) => panic!("malformed: {e}"),
    }
}
assert_eq!(st, Ok(Status::Complete));          // the status at end-of-input == a complete message
let streamed = dec.value;                      // streamed.x == 3, streamed.y == 4
```

`decode` ignores errors; use `try_decode` for input you do not trust.

Helpers that generated code uses, and that you can use too:

| Symbol | Purpose |
|---|---|
| `seq::place_elem` | put a `string` or `blob` element at the index given by its id |
| `seq::reserve_elem`, `seq::reserve_row` | create the slot of a struct, union or nested element, or a matrix row |
| `seq::reuse_leaf`, `reuse_elem`, `reuse_row` | the same for a destination that holds an earlier message, keeping its memory |
| `seq::check_index`, `seq::check_len` | the checks alone |
| `seq::SeqVec`, `arrays::FloatVec` | traits of the supported containers |
| `arrays::append` | append a block of float elements |
| `float_bits::bits_equal` | compare two float arrays bit by bit: `-0.0` differs from `0.0`, and a NaN equals only the same NaN |
| `PayloadAcc` | join a payload that arrives in pieces |

The library has no built-in limits. Each `seq` call takes one: `Bound::Schema(n)` for the
schema's `count` or `maxlen`, which fails with `InvalidMsg`, or `Bound::Cap(n)` for the
configured limit of a field without one, which fails with `LimitExceeded`.

## Memory handling

| Buffer | Owner | Must stay valid |
|---|---|---|
| Output buffer | caller | until the message is read or flushed |
| Bytes handed to a sink | caller | during the call; `FlushTake` takes the buffer itself |
| Input buffer or chunk | caller | during the `decode` or `feed` call |
| `string` / `blob` piece in a callback | caller (a slice of the input) | until the callback returns; copy what you keep |

- **Output buffer.** The library never allocates or grows it. Without a sink, a full buffer
  returns `Error::BufferFull`. A sink only ever receives memory inside the installed buffer.
- **`buffer_set`** installs the next buffer. With a sink, the bytes written so far are flushed
  first; without one they stay in the old buffer, which is yours.
- **`MIN_OUTPUT_BUFFER` is `1`.** It applies to `buffer.len() - offset` of a buffer installed
  with a sink; a smaller one is refused with `Error::Argument`. If a sink returns such a
  buffer, the stream stays in that error. Without a sink there is no minimum.
- **No wire value decides an allocation in the codec.** It allocates nothing, and there is no
  library-owned buffer for a field cut by a chunk boundary. Decoded values land in the fields
  of your `Visitor`.
- **The helpers allocate** on behalf of generated code: `seq` and `PayloadAcc`.
- **NaN** is always written as `0x7FC00000` (`fp32`) or `0x7FF8000000000000` (`fp64`). Its
  sign and payload are lost.

## Build & test

```bash
cargo build --release
cargo test                       # all tests, with the shared conformance vectors from assets/
cargo test --release             # the same in the shipped configuration
cargo test --all-features        # with both heapless versions
./coverage.sh                    # coverage report
```

CI also runs on the previous two stable releases, on the minimum versions 1.70 and 1.88, and
on a big-endian machine (s390x, emulated).

## Benchmarks

```bash
cargo bench --bench perf          # CPU cycles and time per operation
cargo bench --bench bench         # throughput in MB/s
bash benches/run_callgrind.sh     # instructions per operation (needs valgrind)
```

Workloads and output format are the same for every SofaBuffers library ([BENCH_SPEC](https://github.com/sofa-buffers/documentation/blob/main/BENCH_SPEC.md)). The
instruction counts do not depend on the machine's speed; the other two do.
The `blob 1MB` rows mostly measure memory bandwidth. Compare them with each other only.

Results for all languages are in the [arena](https://github.com/sofa-buffers/arena).

### Choosing between the two Rust corelibs

Both have the same wire format and nearly the same API.

| | `corelib-rs` (this crate) | [`corelib-rs-no-std`](https://github.com/sofa-buffers/corelib-rs-no-std) |
|---|---|---|
| Use it for | servers and desktops | microcontrollers and firmware |
| Needs | `std` | `core` only, no allocator |
| Built for | speed (`opt-level = 3`) | size (`opt-level = "z"`) |
| Wire format | always complete | parts can be switched off |
