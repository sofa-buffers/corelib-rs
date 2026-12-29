//! Streaming output stream encoder.
//!
//! [`OStream`] writes Sofab fields into a caller-owned byte buffer. When the
//! buffer fills it hands the bytes to an optional [`Flush`] sink and resumes at
//! the start of the buffer, so messages larger than the buffer can be streamed
//! out (CORELIB_PLAN §5.1). With no sink, a full buffer yields
//! [`Error::BufferFull`].
//!
//! For the common server case where you just want the bytes in a growable `Vec`,
//! drive a small scratch buffer with a flush closure that appends to the `Vec`
//! — that is the back end of the generated-object `serialize()` helper
//! (CORELIB_PLAN §6.1).

use crate::error::{Error, Result};
use crate::types::*;
use crate::varint::{
    write_varint_unchecked, write_varint_unchecked_narrow, zigzag_encode, MAX_VARINT_LEN,
};
use crate::{Id, Signed, Unsigned};
use core::mem::MaybeUninit;

/// Sink that receives the bytes buffered so far when the output buffer fills (or
/// on an explicit [`OStream::flush`]) and **copies** them out — the common case,
/// and the whole of it for a closure sink.
///
/// ```
/// # use sofab::OStream;
/// let mut out: Vec<u8> = Vec::new();
/// let mut scratch = [0u8; 16];
/// let mut os = OStream::with_flush(&mut scratch, 0, |chunk: &[u8]| {
///     out.extend_from_slice(chunk)
/// }).unwrap();
/// os.write_unsigned(1, 42).unwrap();
/// os.flush().unwrap();
/// ```
///
/// Any `FnMut(&[u8])` implements this trait, so callbacks can be passed directly;
/// implement it by hand for a custom transport/writer that copies.
///
/// A sink that instead **takes** the buffer — queues it for an asynchronous
/// write, hands it to a transport, to DMA — cannot be expressed this way,
/// because it has no way to say what the encoder should write into next. That
/// half of the §5.1 handover is [`FlushTake`], and this trait feeds into it:
/// every `Flush` is a copying `FlushTake` at every lifetime, and an [`OStream`]
/// accepts either.
///
/// This trait is also what the generated layer is written against
/// (CORELIB_PLAN §6.1). `sofabgen` emits
/// `serialize<_F: sofab::Flush>(&self, os: &mut OStream<'_, _F>)`, which names no
/// lifetime — so the sink trait a generated crate can spell must not have one.
pub trait Flush {
    /// Consume `data` (e.g. push to a transport or storage). Called with the
    /// bytes accumulated since the last flush.
    fn flush(&mut self, data: &[u8]);
}

impl<T: FnMut(&[u8])> Flush for T {
    #[inline]
    fn flush(&mut self, data: &[u8]) {
        self(data)
    }
}

/// Sink that receives the output **buffer** when it fills (or on an explicit
/// [`OStream::flush`]), and says what the encoder writes into next.
///
/// # The handover contract (CORELIB_PLAN §5.1)
///
/// A sink either **copies** the bytes it was handed or **takes** the buffer —
/// queues it for an asynchronous write, hands it to a transport, to DMA. The
/// encoder cannot tell the two apart, so the sink states which it did by what it
/// returns:
///
/// * **Copied** — return the same buffer with offset `0`. The encoder resumes
///   writing into it from the start.
/// * **Took** — return a *replacement* buffer and the offset to start at. The
///   encoder switches to it and never touches the one it gave away.
///
/// Rust makes the dangerous half impossible rather than merely forbidden: the
/// buffer arrives as an owned `&'a mut [u8]`, so a sink that keeps it has
/// nothing to give back and *must* supply a replacement to compile. There is no
/// "returned without installing anything while secretly retaining the memory"
/// state for this port to guard against.
///
/// The returned buffer is a mid-stream installation like any other, so its
/// capacity (`len - offset`) must be at least [`MIN_OUTPUT_BUFFER`]; a smaller
/// one is refused with [`Error::Argument`] at the flush that returned it. The
/// offset belongs to the installation and is consumed — returning the same
/// buffer with a non-zero offset is how a sink re-arms header room in *every*
/// flushed unit, one framing header per packet.
///
/// # Which of the two to implement
///
/// Implement this trait by hand only for a **taking** sink: keeping the buffer
/// means storing a `&'a mut [u8]`, and the lifetime it is stored under is
/// exactly the `'a` here — which is why the taking half needs a lifetime on the
/// trait and the copying half does not. Everything that copies, closures
/// included, implements [`Flush`] and reaches this trait through the blanket
/// impl below.
pub trait FlushTake<'a> {
    /// Consume the first `used` bytes of `buffer`, then say what to write into
    /// next: `(buffer, 0)` if the bytes were copied, or `(replacement, offset)`
    /// if `buffer` was taken.
    fn flush_take(&mut self, buffer: &'a mut [u8], used: usize) -> (&'a mut [u8], usize);
}

/// A copying sink is a [`FlushTake`] that hands the buffer straight back, at
/// **every** lifetime — which is what lets code bound only by [`Flush`], such as
/// a generated `serialize`, drive a stream over any buffer.
impl<'a, T: Flush> FlushTake<'a> for T {
    #[inline]
    fn flush_take(&mut self, buffer: &'a mut [u8], used: usize) -> (&'a mut [u8], usize) {
        self.flush(&buffer[..used]);
        (buffer, 0)
    }
}

/// A [`Flush`] sink that does nothing. Used as the default type parameter when
/// the stream is constructed without a sink; a full buffer then returns
/// [`Error::BufferFull`] and this sink is never called.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoFlush;

impl Flush for NoFlush {
    #[inline]
    fn flush(&mut self, _data: &[u8]) {}
}

/// Whether the start offset names a position **in** the buffer, which every
/// installation requires — with a sink or without one. `offset == len` is in
/// range: that is a buffer of capacity zero, which a sinkless stream may hold
/// (the first write reports [`Error::BufferFull`]). Past the end it names no
/// installation at all, and §5.1's minimum — waived without a sink — has nothing
/// to say about it either way.
#[inline]
fn check_offset_in_range(len: usize, offset: usize) -> Result<()> {
    if offset <= len {
        Ok(())
    } else {
        Err(Error::Argument)
    }
}

/// Whether a buffer may be installed **with a sink**: its capacity must reach
/// [`MIN_OUTPUT_BUFFER`] (CORELIB_PLAN §5.1). `checked_sub` folds the
/// out-of-range-offset case in — an offset past the end has no capacity at all.
#[inline]
fn check_streaming_capacity(len: usize, offset: usize) -> Result<()> {
    match len.checked_sub(offset) {
        Some(capacity) if capacity >= MIN_OUTPUT_BUFFER => Ok(()),
        _ => Err(Error::Argument),
    }
}

/// The run of held-back sequence ids: the ids of the innermost open sequences
/// whose header has not been written yet (MESSAGE_SPEC §2 lazy framing).
///
/// **Fixed-size state, sized at construction** (CORELIB_PLAN §6.6.2). §6.0.1
/// makes both halves normative at once — "the pending run is fixed-size state:
/// at most `MAX_DEPTH` ids, sized at construction. An implementation **MUST**
/// hold back to the full `MAX_DEPTH` and is thereby canonical at every depth" —
/// and the only shape that satisfies both is a `MAX_DEPTH`-wide array. The
/// alternative §6.0.1 offers (bound the run shorter and frame eagerly past it,
/// emitting the empty frame §2 would have omitted) is reserved to a constrained
/// profile; this crate is the speed build and takes the canonical branch.
///
/// The elements are [`MaybeUninit`] so that constructing an `OStream` costs
/// nothing at all: a `[Id; MAX_DEPTH]` would zero a kilobyte per stream, and a
/// stream is normally built per message. Only slots below `n` have ever been
/// written, and only those are read.
///
/// [`OStream::write_sequence_begin_lazy`] refuses a `MAX_DEPTH + 1`th open
/// sequence, so the array cannot overflow.
///
/// Storage layout: ids `0..n`, in wire order (outermost first).
struct PendingRun {
    ids: [MaybeUninit<Id>; MAX_DEPTH as usize],
    n: usize,
}

impl Default for PendingRun {
    #[inline]
    fn default() -> Self {
        PendingRun {
            // No initialization: an array of `MaybeUninit` is uninitialized by
            // definition, so this compiles to nothing.
            ids: [MaybeUninit::uninit(); MAX_DEPTH as usize],
            n: 0,
        }
    }
}

impl PendingRun {
    /// Number of held-back headers.
    #[inline]
    fn len(&self) -> usize {
        self.n
    }

    /// Whether any header is held back. On the hot path: every field write tests
    /// it once.
    #[inline]
    fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Append an id (the innermost open sequence).
    #[inline]
    fn push(&mut self, id: Id) {
        self.ids[self.n].write(id);
        self.n += 1;
    }

    /// Remove the innermost held-back id, if the innermost open sequence is one.
    #[inline]
    fn pop(&mut self) -> Option<Id> {
        self.n = self.n.checked_sub(1)?;
        // SAFETY: every slot below the old `n` was written by `push`.
        Some(unsafe { self.ids[self.n].assume_init() })
    }

    /// The `i`th held-back id, outermost first.
    #[inline]
    fn get(&self, i: usize) -> Id {
        debug_assert!(i < self.n);
        // SAFETY: callers index within `0..n`, all written by `push`.
        unsafe { self.ids[i].assume_init() }
    }

    /// Drop the outermost `k` ids — the prefix that has reached the wire. The
    /// remainder keeps its order, so it stays the innermost contiguous suffix of
    /// the open sequences.
    fn drop_front(&mut self, k: usize) {
        // The whole run committed: the case every successful commit takes. The
        // general path below shifts a run-length range, which lowers to a
        // `memmove` call — a real one, even when the range is empty, because the
        // length is not a compile-time constant.
        if k == self.n {
            self.n = 0;
            return;
        }
        if k == 0 {
            return;
        }
        self.ids.copy_within(k..self.n, 0);
        self.n -= k;
    }
}

/// Streaming Sofab encoder writing into a caller-provided buffer.
pub struct OStream<'a, F: FlushTake<'a> = NoFlush> {
    buffer: &'a mut [u8],
    end: usize,
    offset: usize,
    /// Number of nested sequences currently open, capped at [`MAX_DEPTH`].
    depth: u32,
    /// Sequence headers held back so far. Always a contiguous suffix of the open
    /// sequences: writing any field commits the whole run at once.
    pending: PendingRun,
    /// `None` means "no sink": a full buffer is an error rather than a flush.
    flush: Option<F>,
    /// Set when a handover left the stream with no buffer it may write into: the
    /// sink took ours and returned a replacement below [`MIN_OUTPUT_BUFFER`]. The
    /// stream is dead from there on — see [`OStream::hand_over`].
    dead: bool,
}

impl<'a> OStream<'a, NoFlush> {
    /// Create an encoder over `buffer` with no flush sink. Writing past the end
    /// of the buffer returns [`Error::BufferFull`].
    ///
    /// Infallible: the cursor starts at `0`, which is in range for every buffer
    /// including an empty one, and no sink means no [`MIN_OUTPUT_BUFFER`]
    /// (§5.1). Use [`OStream::with_offset`] to reserve header room.
    #[inline]
    pub fn new(buffer: &'a mut [u8]) -> Self {
        let end = buffer.len();
        OStream {
            buffer,
            end,
            offset: 0,
            depth: 0,
            pending: PendingRun::default(), // fixed MAX_DEPTH ids, never grows
            flush: None,
            dead: false,
        }
    }

    /// Like [`OStream::new`] but begin writing at `offset` bytes into the
    /// buffer, reserving space for a lower-layer protocol header.
    ///
    /// # Errors
    ///
    /// [`Error::Argument`] if `offset` is past the end of `buffer`. No sink is
    /// attached, so [`MIN_OUTPUT_BUFFER`] does not bind here (§5.1) — but the
    /// waiver is of the *minimum*, not of the offset's range: an offset outside
    /// the buffer names no installation, and accepting it would hand back a
    /// stream whose [`bytes_used`] already points past the caller's own memory.
    /// `offset == buffer.len()` is in range: a capacity of zero, where the first
    /// write reports [`Error::BufferFull`].
    ///
    /// §5.1 allows either "an exception, or an error status" here. This port
    /// reports the status, because `corelib-rs-no-std` cannot do otherwise — a
    /// reachable panic would break that crate's no-`core::panicking` guarantee
    /// and hard-fault on bare metal — and one spelling that means the same thing
    /// in both ports is worth more than an infallible signature in this one.
    /// The two crates therefore share this shape exactly.
    ///
    /// [`bytes_used`]: OStream::bytes_used
    #[inline]
    pub fn with_offset(buffer: &'a mut [u8], offset: usize) -> Result<Self> {
        check_offset_in_range(buffer.len(), offset)?;
        let end = buffer.len();
        Ok(OStream {
            buffer,
            end,
            offset,
            depth: 0,
            pending: PendingRun::default(), // fixed MAX_DEPTH ids, never grows
            flush: None,
            dead: false,
        })
    }
}

impl<'a, F: FlushTake<'a>> OStream<'a, F> {
    /// Create an encoder with a flush `sink`, starting at `offset`. When the
    /// buffer fills, it is handed to `sink` under the [`FlushTake`] handover
    /// contract and writing resumes in whatever the sink left behind.
    ///
    /// # Panics
    ///
    /// If the buffer's capacity — `buffer.len() - offset`, which an offset past
    /// the end makes nonexistent — is below [`MIN_OUTPUT_BUFFER`]. A buffer that
    /// cannot hold a single byte would otherwise flush stale content, or none at
    /// all, partway through a message; the minimum is judged **here**, where the
    /// buffer is handed over, and nowhere later (CORELIB_PLAN §5.1).
    ///
    /// The buffer and its offset come from the calling code, never from decoded
    /// input, so this is a precondition in the same class as an out-of-range
    /// slice index — and §5.1 lets a port refuse by "an exception, or an error
    /// status".
    ///
    /// This port reports the status rather than panicking, so that the spelling
    /// means the same thing here and in `corelib-rs-no-std`, which has no choice:
    /// a reachable panic would break that crate's no-`core::panicking` guarantee
    /// and hard-fault on bare metal. Code written against either crate now
    /// compiles against both.
    ///
    /// The minimum applies only because a sink is attached. Use
    /// [`OStream::new`] / [`OStream::with_offset`] for a buffer without one:
    /// no flush can occur there, so no minimum binds it.
    ///
    /// # Errors
    ///
    /// [`Error::Argument`] if `buffer.len() - offset` is below
    /// [`MIN_OUTPUT_BUFFER`], including the case of an offset past the end.
    #[inline]
    pub fn with_flush(buffer: &'a mut [u8], offset: usize, sink: F) -> Result<Self> {
        check_streaming_capacity(buffer.len(), offset)?;
        let end = buffer.len();
        Ok(OStream {
            buffer,
            end,
            offset,
            depth: 0,
            pending: PendingRun::default(), // fixed MAX_DEPTH ids, never grows
            flush: Some(sink),
            dead: false,
        })
    }

    /// Number of bytes written to the active buffer since the last flush.
    #[inline]
    pub fn bytes_used(&self) -> usize {
        self.offset
    }

    /// Flush any pending bytes to the sink (if one is set) and report how many
    /// bytes were pending. With no sink the buffer is left intact.
    ///
    /// # Errors
    ///
    /// [`Error::Argument`] if the sink took the buffer and returned a replacement
    /// whose capacity is below [`MIN_OUTPUT_BUFFER`]. The bytes reached the sink
    /// either way; what failed is the next installation — and it kills the
    /// stream, so every later call reports the same error rather than a silent
    /// `Ok(0)` tail (see `hand_over`).
    pub fn flush(&mut self) -> Result<usize> {
        if self.dead {
            return Err(Error::Argument);
        }
        let used = self.offset;
        if used > 0 && self.flush.is_some() {
            self.hand_over()?;
        }
        Ok(used)
    }

    /// Replace the active buffer, resuming writes at `offset` in the new one.
    ///
    /// This is the mid-stream buffer-set of CORELIB_PLAN §5.1. A sink does not
    /// call it — it returns its replacement from [`FlushTake::flush_take`]
    /// instead, which is the only point at which the encoder is between buffers.
    /// Use this from the *outside*: to install a bigger buffer after a sinkless
    /// stream reported [`Error::BufferFull`], or to re-arm header room between
    /// messages.
    ///
    /// The offset belongs to this installation and is consumed by it.
    ///
    /// # What happens to the bytes already written
    ///
    /// On a stream **with** a sink they are handed over first, exactly as
    /// [`OStream::flush`] would: there is somewhere to drain to, and dropping
    /// them would truncate the message while every call still reported success —
    /// the "partial output as if it were complete" §5.1 rules out. So a
    /// buffer-set mid-message is byte-transparent, and no separate `flush()` is
    /// needed before one. The replacement the sink leaves behind at that handover
    /// is superseded by `buffer`, the caller's installation being the later word,
    /// so its capacity is not judged here — and a replacement below
    /// [`MIN_OUTPUT_BUFFER`], which would kill the stream anywhere else
    /// (`hand_over`), does not kill it here either: nothing was lost,
    /// nothing was written into the refused buffer, and the buffer that ends up
    /// installed is the one already judged above.
    ///
    /// On a stream **without** a sink there is nowhere to drain to, so the bytes
    /// stay where they are — in the buffer *you* own and still hold. That is the
    /// documented recovery from [`Error::BufferFull`]: read [`bytes_used`], take
    /// the bytes, then install the next buffer and concatenate.
    ///
    /// [`bytes_used`]: OStream::bytes_used
    ///
    /// # Errors
    ///
    /// [`Error::Argument`] if `offset` is past the end of `buffer` — with a sink
    /// or without one, since that offset names no installation at all (see
    /// [`OStream::with_offset`]).
    ///
    /// On a stream **with** a sink, also [`Error::Argument`] if the new buffer's
    /// capacity (`buffer.len() - offset`) is below [`MIN_OUTPUT_BUFFER`]. A
    /// stream without a sink is subject to no minimum, so an in-range offset
    /// never fails there. Either way it is judged before anything is drained, so
    /// a refused installation leaves the stream exactly as it was.
    ///
    /// Also [`Error::Argument`] on a stream a refused replacement already killed:
    /// that stream is missing the write it died on, so there is nothing to resume
    /// into a new buffer.
    #[inline]
    pub fn buffer_set(&mut self, buffer: &'a mut [u8], offset: usize) -> Result<()> {
        if self.dead {
            return Err(Error::Argument);
        }
        // The offset must name a position in the buffer whether or not a sink is
        // attached; only the *minimum* below is waived without one (§5.1).
        check_offset_in_range(buffer.len(), offset)?;
        if self.flush.is_some() {
            check_streaming_capacity(buffer.len(), offset)?;
            if self.offset > 0 {
                // The only failure `hand_over` reports is a replacement below the
                // minimum, which it refuses without installing; `buffer` — judged
                // above — takes its place, so the stream is whole and the death it
                // marks is undone. The bytes reached the sink either way.
                let _ = self.hand_over();
                self.dead = false;
            }
        }
        self.end = buffer.len();
        self.buffer = buffer;
        self.offset = offset;
        Ok(())
    }

    /// Hand the active buffer to the sink and adopt whatever it leaves behind —
    /// the same buffer if it copied, a replacement if it took ours.
    ///
    /// The buffer is moved out with a `mem::take`, because handing a sink
    /// `&'a mut [u8]` is what lets it *keep* the memory; an empty slice stands in
    /// for the moment in between.
    ///
    /// The replacement is judged **before** it is installed, and a refused one is
    /// never installed at all: the stream drops it on the floor and marks itself
    /// `dead`. §5.1 refuses such a buffer "where it is handed over", and installing
    /// it anyway would leave the encoder with only one place to go — back here, at
    /// the next write, handing the sink `offset` bytes of a buffer nothing ever
    /// wrote into, and then carrying on as if the refused write had happened
    /// ("partial output as if it were complete", §5.1's MUST NOT list).
    ///
    /// Dead means the sink is never called again and every later call that would
    /// put a byte on the wire — any write, [`OStream::flush`],
    /// [`OStream::buffer_set`] — reports [`Error::Argument`]. The stream has a hole
    /// in it where the refused write belongs, so there is nothing to resume:
    /// encode the message again over a buffer that is big enough. (A held-back
    /// sequence that emits nothing, opened lazily and closed empty, still answers
    /// `Ok`; it writes no bytes, and the `flush` that would complete the message
    /// does not.)
    fn hand_over(&mut self) -> Result<()> {
        let used = self.offset;
        let buffer = core::mem::take(&mut self.buffer);
        let sink = self
            .flush
            .as_mut()
            .expect("hand_over is only reached with a sink installed");
        let (buffer, offset) = sink.flush_take(buffer, used);
        if check_streaming_capacity(buffer.len(), offset).is_err() {
            // `buffer` is dropped here, unwritten and unread — the sink keeps the
            // memory it handed us, and none of it becomes output. The empty slice
            // left behind by the `mem::take` above stays active: `offset == end`
            // routes every write to `drain_full`, which the flag stops there.
            self.end = 0;
            self.offset = 0;
            self.dead = true;
            return Err(Error::Argument);
        }
        self.end = buffer.len();
        self.buffer = buffer;
        self.offset = offset;
        Ok(())
    }

    // --- primitives ---------------------------------------------------------

    /// Append a single byte, draining the buffer to the sink first if it is full.
    #[inline]
    fn push_byte(&mut self, b: u8) -> Result<()> {
        if self.offset >= self.end {
            self.drain_full()?;
        }
        // SAFETY: `offset < end <= buffer.len()` guaranteed by the check above.
        unsafe { *self.buffer.get_unchecked_mut(self.offset) = b };
        self.offset += 1;
        Ok(())
    }

    /// Cold path: the buffer is full — flush it or report `BufferFull`.
    #[cold]
    #[inline(never)]
    fn drain_full(&mut self) -> Result<()> {
        if self.dead {
            // A refused replacement: the sink is not called again (`hand_over`).
            return Err(Error::Argument);
        }
        if self.flush.is_none() {
            return Err(Error::BufferFull);
        }
        self.hand_over()
    }

    /// Copy a raw byte slice out, draining the buffer as needed. Uses a bulk
    /// `copy_from_slice` per buffer-sized run rather than a byte-at-a-time loop.
    #[inline]
    fn push_raw(&mut self, data: &[u8]) -> Result<()> {
        // The payload fits as it stands — the case for every string or blob
        // written into a buffer sized for the message. One copy, no loop.
        if self.offset + data.len() <= self.end {
            // SAFETY: `data.len()` writable bytes remain at `offset`, and the
            // caller's slice cannot alias the buffer (both are borrowed here).
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    self.buffer.as_mut_ptr().add(self.offset),
                    data.len(),
                );
            }
            self.offset += data.len();
            return Ok(());
        }
        self.push_raw_split(data)
    }

    /// [`OStream::push_raw`] for a payload longer than the room left: emit it in
    /// buffer-sized runs, draining to the sink between them.
    #[inline(never)]
    fn push_raw_split(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            if self.offset >= self.end {
                self.drain_full()?;
            }
            let n = (self.end - self.offset).min(data.len());
            self.buffer[self.offset..self.offset + n].copy_from_slice(&data[..n]);
            self.offset += n;
            data = &data[n..];
        }
        Ok(())
    }

    /// Encode `value` as a base-128 (LEB128) varint: 7 payload bits per byte,
    /// low byte first, with the high bit set on every byte but the last.
    ///
    /// One bounds check covers the whole varint: with a full varint's worth of
    /// room the bytes go out with no per-byte capacity test, buffer-full branch
    /// or `Result` to thread. Only within the last [`MAX_VARINT_LEN`] bytes of
    /// the buffer does it fall back to the byte-at-a-time writer that can flush
    /// mid-varint.
    #[inline]
    fn write_varint(&mut self, value: Unsigned) -> Result<()> {
        let offset = self.offset;
        if offset + MAX_VARINT_LEN <= self.end {
            // SAFETY: `MAX_VARINT_LEN` writable bytes remain at `offset`.
            let n = unsafe {
                write_varint_unchecked_narrow(self.buffer.as_mut_ptr().add(offset), value)
            };
            self.offset = offset + n;
            Ok(())
        } else {
            self.write_varint_split(value)
        }
    }

    /// Varint writer for the tail of the buffer, where the encoding may have to
    /// be split across a flush.
    #[inline(never)]
    fn write_varint_split(&mut self, mut value: Unsigned) -> Result<()> {
        loop {
            let mut b = (value as u8) & 0x7F;
            value >>= 7;
            if value != 0 {
                b |= 0x80;
            }
            self.push_byte(b)?;
            if value == 0 {
                return Ok(());
            }
        }
    }

    /// Write the sequence-end marker: the header `(0 << 3) | T_SEQUENCE_END`,
    /// which is the single byte `0x07`.
    ///
    /// The marker carries **no id** — a sequence end is matched positionally
    /// against the innermost open sequence start, so there is no id to encode
    /// (CORELIB_PLAN §4.9) and nothing to bound against [`ID_MAX`]. Nor does it
    /// commit the held-back run: an end marker is framing, not content, and by
    /// the time one is written the run is already resolved — dropped by
    /// [`OStream::write_sequence_end`], committed by
    /// [`OStream::write_sequence_end_keep`] before the call. The two writers that
    /// do carry the id bound and the hold-back commit are
    /// [`OStream::write_field_varint`] and [`OStream::write_fixlen_fixed`], the
    /// choke points every *content* write passes through.
    #[inline]
    fn write_sequence_end_marker(&mut self) -> Result<()> {
        self.write_varint(T_SEQUENCE_END as Unsigned)
    }

    /// Write out the held-back sequence headers, outermost first.
    ///
    /// Cold: it runs at most once per non-default sequence, never per field.
    ///
    /// Only the headers that actually reached the buffer are dropped from the
    /// run: if the buffer fills mid-run with no sink to drain it, the sequences
    /// that were not written yet stay pending — still the innermost contiguous
    /// suffix of the open sequences, so the run's own bookkeeping survives the
    /// failure intact.
    ///
    /// That is **not** a general recovery guarantee. No writer in this encoder
    /// is atomic on failure, and a header is a varint: the buffer end can fall
    /// *inside* one. The bytes already pushed stay in the buffer while the whole
    /// header stays pending, so a caller that installs a bigger buffer
    /// ([`OStream::buffer_set`]) and retries emits that header's leading bytes
    /// twice — `86 86 01` where id 16's `86 01` was meant, and `86 86 01` is
    /// itself a well-formed header, for sequence id **2144**: the corruption is
    /// silent. Retrying is byte-exact only when the cut fell **between** headers,
    /// which is every cut point when the run's ids are below 16 and their
    /// headers one byte wide. Both halves are pinned by
    /// `tests/ostream_tests.rs::recovery_after_a_cut_is_exact_only_on_a_header_boundary`.
    #[cold]
    #[inline(never)]
    fn commit_pending(&mut self) -> Result<()> {
        let mut written = 0;
        let mut result = Ok(());
        for i in 0..self.pending.len() {
            let tag = ((self.pending.get(i) as Unsigned) << 3) | T_SEQUENCE_START as Unsigned;
            if let Err(e) = self.write_varint(tag) {
                result = Err(e);
                break;
            }
            written += 1;
        }
        self.pending.drop_front(written);
        result
    }

    /// Write a field header followed by one varint value — the shape of every
    /// scalar field — under a **single** capacity check.
    ///
    /// A header and its value are two varints, and checking them separately
    /// costs the whole cursor round trip twice: load `offset`, load `end`,
    /// compare, store `offset`. Reserving both up front leaves the field as two
    /// register-to-memory encodings and one cursor update.
    ///
    /// This is the choke point every scalar and array write passes through, so it
    /// is where both per-field obligations live: the id bound, and committing the
    /// held-back sequence run — writing a field is content, which proves every
    /// enclosing held-back sequence non-default. Only content wire types reach
    /// here — the debug assertion in the body pins that — so the commit is
    /// unconditional rather than type-dependent.
    /// [`OStream::write_fixlen_fixed`] is the one other content writer and
    /// carries the same pair.
    #[inline]
    fn write_field_varint(&mut self, id: Id, wire_type: u8, value: Unsigned) -> Result<()> {
        debug_assert!(wire_type != T_SEQUENCE_START && wire_type != T_SEQUENCE_END);
        if id > ID_MAX {
            return Err(Error::Argument);
        }
        if !self.pending.is_empty() {
            self.commit_pending()?;
        }
        let header = ((id as Unsigned) << 3) | wire_type as Unsigned;
        let offset = self.offset;
        if offset + 2 * MAX_VARINT_LEN <= self.end {
            let base = self.buffer.as_mut_ptr();
            // SAFETY: two full varints' worth of writable bytes remain.
            let mut off = offset;
            unsafe {
                off += write_varint_unchecked_narrow(base.add(off), header);
                off += write_varint_unchecked(base.add(off), value);
            }
            self.offset = off;
            return Ok(());
        }
        self.write_varint_split(header)?;
        self.write_varint_split(value)
    }

    // --- scalar writers -----------------------------------------------------

    /// Write an unsigned-integer field.
    #[inline]
    pub fn write_unsigned(&mut self, id: Id, value: Unsigned) -> Result<()> {
        self.write_field_varint(id, T_VARINT_UNSIGNED, value)
    }

    /// Write a signed-integer field (ZigZag + varint).
    #[inline]
    pub fn write_signed(&mut self, id: Id, value: Signed) -> Result<()> {
        self.write_field_varint(id, T_VARINT_SIGNED, zigzag_encode(value))
    }

    /// Write a boolean as an unsigned `0` / `1`.
    #[inline]
    pub fn write_boolean(&mut self, id: Id, value: bool) -> Result<()> {
        self.write_unsigned(id, value as Unsigned)
    }

    // --- fixed-length writers ----------------------------------------------

    /// Write a fixed-length field: header, `(len << 3) | subtype` varint, then
    /// the raw `data` bytes (already in wire/little-endian order for floats).
    /// The one payload that is not written as given is a NaN: `Fp32` / `Fp64`
    /// bytes holding one go out as the canonical NaN, exactly as
    /// [`OStream::write_fp32`] / [`OStream::write_fp64`] write it (§4.6).
    ///
    /// The payload is validated **against the requested subtype** before any byte
    /// is written, so this byte-level entry point cannot produce a message a
    /// conformant decoder must reject (`Error::Argument`, CORELIB_PLAN §6.3):
    ///
    /// * `Fp32` / `Fp64` — the payload is **exactly** 4 / 8 bytes; a
    ///   `fixlen_word` declaring any other length for these subtypes is
    ///   malformed, the `INVALID` decode outcome (§4.6, §5.2).
    /// * `Str` — the payload must be valid UTF-8; a `string` that is not is
    ///   refused on encode, symmetrically with the decode-side rejection (§6.4,
    ///   MESSAGE_SPEC §8). Put arbitrary bytes in a `Blob` instead.
    /// * `Blob` — opaque, no constraint beyond the length ceiling.
    ///
    /// The typed writers ([`OStream::write_fp32`], [`OStream::write_fp64`],
    /// [`OStream::write_str`], [`OStream::write_blob`]) are correct by
    /// construction — a `&str` is UTF-8, a float's wire image is the right width
    /// — and pay none of this: they go through the unchecked path.
    pub fn write_fixlen(&mut self, id: Id, data: &[u8], subtype: FixlenType) -> Result<()> {
        match subtype {
            FixlenType::Fp32 => match data.try_into() {
                Ok(bytes) => self.write_fp32(id, f32::from_le_bytes(bytes)),
                Err(_) => Err(Error::Argument),
            },
            FixlenType::Fp64 => match data.try_into() {
                Ok(bytes) => self.write_fp64(id, f64::from_le_bytes(bytes)),
                Err(_) => Err(Error::Argument),
            },
            FixlenType::Str if core::str::from_utf8(data).is_err() => Err(Error::Argument),
            FixlenType::Str | FixlenType::Blob => self.write_fixlen_unchecked(id, data, subtype),
        }
    }

    /// [`OStream::write_fixlen`] without the subtype/payload agreement check —
    /// for callers whose payload the type system already constrains. The length
    /// ceiling is still enforced here; it is the one bound a `&[u8]` can break.
    ///
    /// A whole fixlen field is header, `(len << 3) | subtype` word and payload,
    /// and when all three fit in the room left they go out under a **single**
    /// capacity check: two register-to-memory varint encodings, one bulk copy
    /// and one cursor update. Checking each part separately costs the whole
    /// cursor round trip — load `offset`, load `end`, compare, store `offset` —
    /// once per part.
    ///
    /// Like [`OStream::write_field_varint`], which the general path below falls
    /// back to, this is a content choke point and carries both per-field
    /// obligations: the id bound, and committing the held-back sequence run — a
    /// float or string field is content, and a struct whose first member is one
    /// is exactly the case that proves the enclosing sequence non-default.
    #[inline]
    fn write_fixlen_unchecked(&mut self, id: Id, data: &[u8], subtype: FixlenType) -> Result<()> {
        if data.len() as u64 > FIXLEN_MAX {
            return Err(Error::Argument);
        }
        if id > ID_MAX {
            return Err(Error::Argument);
        }
        if !self.pending.is_empty() {
            self.commit_pending()?;
        }
        let header = ((id as Unsigned) << 3) | T_FIXLEN as Unsigned;
        let word = ((data.len() as Unsigned) << 3) | subtype as Unsigned;
        let offset = self.offset;
        // `end - offset` rather than `offset + …`: the capacity cannot underflow
        // (`offset <= end` always), and the sum on the other side cannot
        // overflow either — `data.len()` is past the `FIXLEN_MAX` gate above.
        if self.end - offset >= 2 * MAX_VARINT_LEN + data.len() {
            let base = self.buffer.as_mut_ptr();
            let mut off = offset;
            // SAFETY: header, word and payload all fit in the reserved run, and
            // `data` cannot alias the buffer (both are borrowed here).
            unsafe {
                off += write_varint_unchecked_narrow(base.add(off), header);
                off += write_varint_unchecked_narrow(base.add(off), word);
                core::ptr::copy_nonoverlapping(data.as_ptr(), base.add(off), data.len());
            }
            self.offset = off + data.len();
            return Ok(());
        }
        self.write_fixlen_split(header, word, data)
    }

    /// [`OStream::write_fixlen_unchecked`] when header, word and payload do not
    /// all fit in the room left — a payload longer than the buffer (every
    /// streamed `blob`), or a field that lands in the last bytes of one.
    ///
    /// Outlined so its bookkeeping stays out of the caller, which is inlined
    /// into every `write_str` / `write_blob` / `write_fp32` / `write_fp64` call
    /// site. The header and word still go out under a single reservation
    /// whenever *they* fit, which is the case for a payload that merely exceeds
    /// the buffer; only within a varint's reach of the end does the
    /// byte-at-a-time writer that can flush mid-varint take over.
    #[inline(never)]
    fn write_fixlen_split(&mut self, header: Unsigned, word: Unsigned, data: &[u8]) -> Result<()> {
        let offset = self.offset;
        if self.end - offset >= 2 * MAX_VARINT_LEN {
            let base = self.buffer.as_mut_ptr();
            let mut off = offset;
            // SAFETY: two full varints' worth of writable bytes remain.
            unsafe {
                off += write_varint_unchecked_narrow(base.add(off), header);
                off += write_varint_unchecked_narrow(base.add(off), word);
            }
            self.offset = off;
        } else {
            self.write_varint_split(header)?;
            self.write_varint_split(word)?;
        }
        self.push_raw(data)
    }

    /// Write a 32-bit float field.
    ///
    /// Every NaN, whatever its sign, kind or payload, is written as the canonical
    /// `0x7FC0_0000` (§4.6). Every other value keeps its exact bits.
    #[inline]
    pub fn write_fp32(&mut self, id: Id, value: f32) -> Result<()> {
        self.write_fixlen_unchecked(id, &fp32_to_wire(value), FixlenType::Fp32)
    }

    /// Write a 64-bit float field.
    ///
    /// Every NaN, whatever its sign, kind or payload, is written as the canonical
    /// `0x7FF8_0000_0000_0000` (§4.6). Every other value keeps its exact bits.
    #[inline]
    pub fn write_fp64(&mut self, id: Id, value: f64) -> Result<()> {
        self.write_fixlen_unchecked(id, &fp64_to_wire(value), FixlenType::Fp64)
    }

    /// Write a string field (raw UTF-8 bytes, no NUL on the wire).
    ///
    /// The input is `&str`, so it is **already valid UTF-8** by the type system
    /// — encode is strict by construction here and costs nothing at runtime
    /// (MESSAGE_SPEC §8, CORELIB_PLAN §6.4); the byte-level
    /// [`OStream::write_fixlen`] pays a validation pass instead. For arbitrary
    /// bytes use [`OStream::write_blob`]. Embedded `U+0000` is permitted and
    /// written verbatim (the wire is length-framed, no NUL terminator).
    #[inline]
    pub fn write_str(&mut self, id: Id, text: &str) -> Result<()> {
        self.write_fixlen_unchecked(id, text.as_bytes(), FixlenType::Str)
    }

    /// Write a binary blob field.
    #[inline]
    pub fn write_blob(&mut self, id: Id, data: &[u8]) -> Result<()> {
        self.write_fixlen_unchecked(id, data, FixlenType::Blob)
    }

    // --- array writers ------------------------------------------------------

    /// Write `data.len()` varints, in runs sized to the room left in the buffer.
    ///
    /// The capacity test is per *run*, not per element: with `k` full varints'
    /// worth of space free, the next `k` elements go out through a local cursor
    /// with no bounds check, no buffer reload and no `Result` between them. Only
    /// the element that straddles the end of the buffer takes the byte-at-a-time
    /// path that can flush mid-varint.
    #[inline]
    fn write_varint_run<T: Copy, W: Fn(T) -> Unsigned>(
        &mut self,
        data: &[T],
        to_wire: W,
    ) -> Result<()> {
        // Whole array fits with room to spare: one multiply decides it, and the
        // element loop then carries no bookkeeping at all. This is the case for
        // any array written into a buffer sized for the message.
        if data.len().saturating_mul(MAX_VARINT_LEN) <= self.end - self.offset {
            let base = self.buffer.as_mut_ptr();
            let mut off = self.offset;
            for &e in data {
                // SAFETY: every element has `MAX_VARINT_LEN` bytes of headroom,
                // checked in bulk above.
                off += unsafe { write_varint_unchecked(base.add(off), to_wire(e)) };
            }
            self.offset = off;
            return Ok(());
        }

        self.write_varint_run_chunked(data, to_wire)
    }

    /// [`OStream::write_varint_run`] when the array does not fit in what is left
    /// of the buffer: write it in runs sized to the room available, draining to
    /// the sink in between. Outlined so its bookkeeping stays out of the
    /// fits-in-one-go loop above.
    #[inline(never)]
    fn write_varint_run_chunked<T: Copy, W: Fn(T) -> Unsigned>(
        &mut self,
        data: &[T],
        to_wire: W,
    ) -> Result<()> {
        let mut i = 0;
        while i < data.len() {
            let room = (self.end - self.offset) / MAX_VARINT_LEN;
            if room == 0 {
                // Within a varint's reach of the end: let the splitting writer
                // flush (or report `BufferFull`) for this one element.
                self.write_varint_split(to_wire(data[i]))?;
                i += 1;
                continue;
            }
            let run = room.min(data.len() - i);
            let base = self.buffer.as_mut_ptr();
            let mut off = self.offset;
            for &e in &data[i..i + run] {
                // SAFETY: `off` has at least `MAX_VARINT_LEN` writable bytes —
                // `run` was capped at the number of whole varints that fit.
                off += unsafe { write_varint_unchecked(base.add(off), to_wire(e)) };
            }
            self.offset = off;
            i += run;
        }
        Ok(())
    }

    /// Write an array of unsigned integers (`u8`/`u16`/`u32`/`u64` elements).
    ///
    /// A zero-count array is a valid empty array on the wire — it encodes as
    /// exactly `[ header ][ element_count = 0 ]` with no elements (§4.7).
    pub fn write_array_unsigned<T: UnsignedElem>(&mut self, id: Id, data: &[T]) -> Result<()> {
        if data.len() as u64 > ARRAY_MAX {
            return Err(Error::Argument);
        }
        self.write_field_varint(id, T_VARINTARRAY_UNSIGNED, data.len() as Unsigned)?;
        self.write_varint_run(data, T::widen)
    }

    /// Write an array of signed integers (`i8`/`i16`/`i32`/`i64` elements).
    ///
    /// A zero-count array encodes as exactly `[ header ][ element_count = 0 ]`
    /// with no elements (§4.7).
    pub fn write_array_signed<T: SignedElem>(&mut self, id: Id, data: &[T]) -> Result<()> {
        if data.len() as u64 > ARRAY_MAX {
            return Err(Error::Argument);
        }
        self.write_field_varint(id, T_VARINTARRAY_SIGNED, data.len() as Unsigned)?;
        self.write_varint_run(data, |e: T| zigzag_encode(e.widen()))
    }

    /// Write the payload of a fixlen (float) array: the wire image of every
    /// element, gap-free, behind the count and `fixlen_word` the caller has
    /// already written.
    ///
    /// That payload is the little-endian images of the elements back to back —
    /// which on a little-endian host is *exactly the slice's own memory*, as long
    /// as no element is a NaN (§4.6 gives those one canonical encoding). So the
    /// run is scanned for a NaN and then goes out as one byte slice: one capacity
    /// test and one bulk copy (divided into buffer-sized runs across flushes when
    /// it has to be), rather than a capacity test, a 4/8-byte copy and a cursor
    /// update per element. It is the treatment [`OStream::write_varint_run`]
    /// gives the integer arrays, and it is why a float array does not fall back
    /// to the scalar path element by element. A run that does hold a NaN takes
    /// [`OStream::write_float_run_canonical`].
    ///
    /// The scan goes block by block, so a block is still in the L1 cache when it
    /// is copied and a NaN sends only its own block down the slow path. An array
    /// of up to 32 elements that fits in the buffer is scanned and copied in the
    /// same step, without the `memcpy` call.
    ///
    /// A big-endian host has to byte-swap each element, so there every block
    /// takes the element loop. The branch is a `cfg!` constant.
    #[inline]
    fn write_float_run<T: Copy, const N: usize>(
        &mut self,
        data: &[T],
        is_nan: impl Fn(T) -> bool + Copy,
        to_wire: impl Fn(T) -> [u8; N] + Copy,
    ) -> Result<()> {
        if cfg!(target_endian = "big") {
            return self.write_float_run_canonical(data, to_wire);
        }
        let len = core::mem::size_of_val(data);
        if !data.is_empty() && data.len() <= 32 && len <= self.end - self.offset {
            // SAFETY: `len` writable bytes remain at `offset`, the arm's `K` is
            // at most `data.len()`, and `data` cannot alias the buffer (both are
            // borrowed here).
            let has_nan = unsafe {
                let dst = self.buffer.as_mut_ptr().add(self.offset);
                match data.len() {
                    1..=2 => copy_run::<T, 1>(data, dst, is_nan),
                    3..=4 => copy_run::<T, 2>(data, dst, is_nan),
                    5..=8 => copy_run::<T, 4>(data, dst, is_nan),
                    9..=16 => copy_run::<T, 8>(data, dst, is_nan),
                    _ => copy_run::<T, 16>(data, dst, is_nan),
                }
            };
            if has_nan {
                // The cursor has not moved, so this overwrites the copy.
                return self.write_float_run_canonical(data, to_wire);
            }
            self.offset += len;
            return Ok(());
        }
        for block in data.chunks(FLOAT_BLOCK_BYTES / N) {
            if has_nan(block, is_nan) {
                self.write_float_run_canonical(block, to_wire)?;
                continue;
            }
            // SAFETY: `T` is `f32` or `f64` — the only two instantiations, and
            // the `to_wire` argument pins them — neither of which has padding or
            // an invalid bit pattern, so `size_of_val(block)` initialized bytes
            // are readable at `block.as_ptr()`; on a little-endian host they are
            // the wire image of the block byte for byte.
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    block.as_ptr().cast::<u8>(),
                    core::mem::size_of_val(block),
                )
            };
            self.push_raw(bytes)?;
        }
        Ok(())
    }

    /// [`OStream::write_float_run`] one element at a time: the path for a run
    /// that holds a NaN, and for every run on a big-endian host.
    #[inline(never)]
    fn write_float_run_canonical<T: Copy, const N: usize>(
        &mut self,
        data: &[T],
        to_wire: impl Fn(T) -> [u8; N],
    ) -> Result<()> {
        let len = data.len() * N;
        if len <= self.end - self.offset {
            // The whole run fits: no capacity test per element.
            let out = &mut self.buffer[self.offset..self.offset + len];
            for (dst, &e) in out.chunks_exact_mut(N).zip(data) {
                dst.copy_from_slice(&to_wire(e));
            }
            self.offset += len;
            return Ok(());
        }
        for &e in data {
            // `push_raw` with a statically sized payload: the length is a
            // constant here, so the copy lowers to a single store.
            self.push_raw(&to_wire(e))?;
        }
        Ok(())
    }

    /// Write an array of 32-bit floats. A NaN element is written as the canonical
    /// NaN, as [`OStream::write_fp32`] does.
    ///
    /// A fixlen array **always** carries its `fixlen_word` (the shared element
    /// subtype/width word), even when the array is empty — a zero-count fixlen
    /// array encodes as `[ header ][ element_count = 0 ][ fixlen_word ]` with no
    /// payload, so an empty fp32 array is distinguishable from an empty fp64
    /// array on the wire (§4.8).
    pub fn write_array_fp32(&mut self, id: Id, data: &[f32]) -> Result<()> {
        if data.len() as u64 > ARRAY_MAX {
            return Err(Error::Argument);
        }
        self.write_field_varint(id, T_FIXLENARRAY, data.len() as Unsigned)?;
        self.write_varint((4 << 3) | FixlenType::Fp32 as Unsigned)?;
        self.write_float_run(data, f32::is_nan, fp32_to_wire)
    }

    /// Write an array of 64-bit floats. A NaN element is written as the canonical
    /// NaN, as [`OStream::write_fp64`] does.
    ///
    /// A fixlen array **always** carries its `fixlen_word` (the shared element
    /// subtype/width word), even when the array is empty — a zero-count fixlen
    /// array encodes as `[ header ][ element_count = 0 ][ fixlen_word ]` with no
    /// payload, so an empty fp64 array is distinguishable from an empty fp32
    /// array on the wire (§4.8).
    pub fn write_array_fp64(&mut self, id: Id, data: &[f64]) -> Result<()> {
        if data.len() as u64 > ARRAY_MAX {
            return Err(Error::Argument);
        }
        self.write_field_varint(id, T_FIXLENARRAY, data.len() as Unsigned)?;
        self.write_varint((8 << 3) | FixlenType::Fp64 as Unsigned)?;
        self.write_float_run(data, f64::is_nan, fp64_to_wire)
    }

    // --- sequence writers ---------------------------------------------------

    /// Open a nested sequence whose header is **held back** until the sequence
    /// turns out to have content.
    ///
    /// MESSAGE_SPEC §2 omits a sequence-typed field whose value equals its declared
    /// default, and "not one child was written" is exactly that condition —
    /// evaluated per child field, recursively, for free. A sequence closed with
    /// nothing in it therefore emits **nothing** instead of a two-byte empty frame,
    /// and an all-default message becomes the empty byte string.
    ///
    /// The predicate is never a byte image of the object, so struct padding cannot
    /// influence it and a non-zero nested default is handled by the caller's
    /// ordinary per-field test.
    ///
    /// This is the only way to open a sequence. How it closes decides whether a
    /// contentless one survives: [`OStream::write_sequence_end`] drops it,
    /// [`OStream::write_sequence_end_keep`] forces the frame out.
    ///
    /// There is **no depth window**: the run of held-back headers is sized at
    /// construction to the format's [`MAX_DEPTH`] ceiling, so the omission is
    /// canonical at every legal nesting level (CORELIB_PLAN §6.0.1, "How deep the
    /// hold-back reaches" — only a constrained profile may bound the run shorter
    /// and frame eagerly past the bound). Nothing is allocated for it, at any
    /// depth: see `PendingRun`.
    ///
    /// ```
    /// use sofab::OStream;
    ///
    /// let mut buf = [0u8; 32];
    /// let used = {
    ///     let mut os = OStream::new(&mut buf);
    ///     os.write_sequence_begin_lazy(1).unwrap();  // header held back
    ///     os.write_sequence_end().unwrap();          // no content → nothing is written
    ///     os.write_sequence_begin_lazy(2).unwrap();  // header held back
    ///     os.write_unsigned(0, 42).unwrap();         // content → commits header id 2 first
    ///     os.write_sequence_end().unwrap();
    ///     os.bytes_used()
    /// };
    /// assert_eq!(&buf[..used], &[0x16, 0x00, 0x2A, 0x07]);
    /// ```
    #[inline]
    pub fn write_sequence_begin_lazy(&mut self, id: Id) -> Result<()> {
        if self.depth >= MAX_DEPTH {
            return Err(Error::Argument);
        }
        if id > ID_MAX {
            return Err(Error::Argument);
        }
        self.pending.push(id);
        self.depth += 1;
        Ok(())
    }

    /// Close the most recently opened nested sequence, letting it **vanish** if it
    /// received no content.
    ///
    /// Use it wherever absence encodes the same value as an empty frame: a
    /// `struct`/`union` field, and an array field whose declared `default` is the
    /// empty collection (MESSAGE_SPEC §2). Where the frame must be visible, close
    /// with [`OStream::write_sequence_end_keep`] instead.
    ///
    /// Closing a sequence that is **not open** is [`Error::Argument`], with
    /// nothing written: a lone end marker is malformed *regardless of what
    /// follows* (§5.2 lists "a sequence-end marker with no open sequence" among
    /// those conditions, and this port's own decoder answers `InvalidMsg` to a
    /// bare `0x07`), so the encoder refuses to emit one instead of reporting
    /// success for bytes every conformant decoder must reject. §6.3 leaves a
    /// single code for a caller mistake — the one this writer's siblings already
    /// return for an out-of-range id and for nesting past [`MAX_DEPTH`].
    #[inline]
    pub fn write_sequence_end(&mut self) -> Result<()> {
        if self.depth == 0 {
            return Err(Error::Argument);
        }
        if self.pending.pop().is_some() {
            // The innermost open sequence was the last held-back one: dropped.
            self.depth -= 1;
            return Ok(());
        }
        self.write_sequence_end_marker()?;
        self.depth -= 1;
        Ok(())
    }

    /// Close the most recently opened nested sequence, **keeping** its frame even
    /// when it received no content.
    ///
    /// Behaves like a write: it first emits any held-back headers — this frame's
    /// and every enclosing one's — and then the end marker, so an empty sequence
    /// reaches the wire as `begin` + `end`.
    ///
    /// Required wherever the frame carries information beyond its contents:
    /// - a **wrapper-array element** (`struct`/`union`/nested row): element
    ///   presence is what carries a dynamic array's length — *highest present id +
    ///   1* (§5.1) — so dropping an all-default element would change the decoded
    ///   length, not just the bytes;
    /// - an array field already known to **differ from a non-empty declared
    ///   `default`**: absence would reconstruct that default, so the empty frame is
    ///   the only encoding of "explicitly empty" (§2, §3).
    ///
    /// The two failure directions are not symmetric, which is why this is the safe
    /// choice when in doubt: using it where [`OStream::write_sequence_end`] would
    /// do costs one non-canonical empty frame that a decoder normalizes away, while
    /// the reverse silently changes an array's length.
    ///
    /// Closing a sequence that is **not open** is [`Error::Argument`], with
    /// nothing written — see [`OStream::write_sequence_end`]. The check comes
    /// first, before any held-back header is committed, so a rejected close
    /// leaves the stream exactly as it found it.
    #[inline]
    pub fn write_sequence_end_keep(&mut self) -> Result<()> {
        if self.depth == 0 {
            return Err(Error::Argument);
        }
        if !self.pending.is_empty() {
            self.commit_pending()?;
        }
        self.write_sequence_end_marker()?;
        self.depth -= 1;
        Ok(())
    }
}

/// Block size of the NaN scan in a float array too long for the short path:
/// small enough for the L1 cache, a multiple of both element widths.
const FLOAT_BLOCK_BYTES: usize = 4096;

/// The wire image of an `fp32`: the value's own bits, little-endian, except that
/// every NaN becomes the canonical one (CORELIB_PLAN §4.6, §6.5).
///
/// §6.5 prefers an integer test on the bits, because a fast-math option can
/// remove a float compare. Rust has no such option, so `is_nan` always holds, and
/// it is the cheaper test: fewer instructions for a scalar, and one SSE2 compare
/// covers two vectors of elements, where SSE2 has no 64-bit integer compare.
#[inline(always)]
fn fp32_to_wire(value: f32) -> [u8; 4] {
    let bits = if value.is_nan() {
        0x7FC0_0000
    } else {
        value.to_bits()
    };
    bits.to_le_bytes()
}

/// [`fp32_to_wire`] for an `fp64`.
#[inline(always)]
fn fp64_to_wire(value: f64) -> [u8; 8] {
    let bits = if value.is_nan() {
        0x7FF8_0000_0000_0000
    } else {
        value.to_bits()
    };
    bits.to_le_bytes()
}

/// Whether `head` or `tail` holds a NaN.
///
/// No early exit: a fixed number of elements is what lets the compiler turn this
/// into a few vector compares.
#[inline(always)]
fn either_has_nan<T: Copy, const K: usize>(
    head: &[T; K],
    tail: &[T; K],
    is_nan: impl Fn(T) -> bool,
) -> bool {
    let mut found = false;
    for i in 0..K {
        found |= is_nan(head[i]) | is_nan(tail[i]);
    }
    found
}

/// The first and the last `K` elements of `data`. The two overlap when `data` is
/// shorter than `2 * K`, so they cover every length from `K` to `2 * K` without a
/// remainder loop.
///
/// # Safety
///
/// `K <= data.len()`.
#[inline(always)]
unsafe fn ends<T: Copy, const K: usize>(data: &[T]) -> (&[T; K], &[T; K]) {
    debug_assert!(K <= data.len());
    let head = data.as_ptr();
    let tail = head.add(data.len() - K);
    (&*head.cast(), &*tail.cast())
}

/// Copy `data` to `dst` and report whether it holds a NaN.
///
/// # Safety
///
/// `K <= data.len() <= 2 * K`, and `dst` is writable for all of `data` and does
/// not overlap it.
#[inline(always)]
unsafe fn copy_run<T: Copy, const K: usize>(
    data: &[T],
    dst: *mut u8,
    is_nan: impl Fn(T) -> bool,
) -> bool {
    let (head, tail) = ends::<T, K>(data);
    // Loaded once, for the copy and the scan both.
    let (head, tail) = (*head, *tail);
    let tail_at = (data.len() - K) * core::mem::size_of::<T>();
    dst.cast::<[T; K]>().write_unaligned(head);
    dst.add(tail_at).cast::<[T; K]>().write_unaligned(tail);
    either_has_nan(&head, &tail, is_nan)
}

/// Whether `data` holds a NaN.
///
/// A plain x86-64 build has 16-byte vector registers. A CPU with 32-byte ones
/// runs the same scan compiled for them: a run of 1,000 elements is then written
/// about a sixth faster, copy included.
#[inline]
fn has_nan<T: Copy>(data: &[T], is_nan: impl Fn(T) -> bool + Copy) -> bool {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, just checked.
        return unsafe { scan_nan_avx2(data, is_nan) };
    }
    scan_nan(data, is_nan)
}

/// [`scan_nan`] compiled for AVX2.
///
/// # Safety
///
/// The CPU must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_nan_avx2<T: Copy>(data: &[T], is_nan: impl Fn(T) -> bool + Copy) -> bool {
    scan_nan(data, is_nan)
}

/// The scan of [`has_nan`]. For a run of any length, but tuned for the long
/// ones: 64 elements per step, with an exit after each step, then one step of 32.
#[inline(always)]
fn scan_nan<T: Copy>(data: &[T], is_nan: impl Fn(T) -> bool + Copy) -> bool {
    let mut steps = data.chunks_exact(64);
    for step in &mut steps {
        // SAFETY: the step has exactly 64 elements.
        let (head, tail) = unsafe { ends::<T, 32>(step) };
        if either_has_nan(head, tail, is_nan) {
            return true;
        }
    }
    let mut chunks = steps.remainder().chunks_exact(32);
    for chunk in &mut chunks {
        // SAFETY: the chunk has exactly 32 elements.
        let (head, tail) = unsafe { ends::<T, 16>(chunk) };
        if either_has_nan(head, tail, is_nan) {
            return true;
        }
    }
    if data.len() < 32 {
        return data.iter().any(|&e| is_nan(e));
    }
    if chunks.remainder().is_empty() {
        return false;
    }
    // The remainder, as part of one last step of 32.
    // SAFETY: `data` has at least 32 elements.
    let (head, tail) = unsafe { ends::<T, 16>(&data[data.len() - 32..]) };
    either_has_nan(head, tail, is_nan)
}

/// Unsigned integer element that can be widened to the wire value type.
pub trait UnsignedElem: Copy {
    /// Zero-extend to [`Unsigned`].
    fn widen(self) -> Unsigned;
}

/// Signed integer element that can be widened to the wire value type.
pub trait SignedElem: Copy {
    /// Sign-extend to [`Signed`].
    fn widen(self) -> Signed;
}

macro_rules! impl_unsigned_elem {
    ($($t:ty),*) => {$(
        impl UnsignedElem for $t {
            #[inline]
            fn widen(self) -> Unsigned { self as Unsigned }
        }
    )*};
}

macro_rules! impl_signed_elem {
    ($($t:ty),*) => {$(
        impl SignedElem for $t {
            #[inline]
            fn widen(self) -> Signed { self as Signed }
        }
    )*};
}

impl_unsigned_elem!(u8, u16, u32, u64);
impl_signed_elem!(i8, i16, i32, i64);
