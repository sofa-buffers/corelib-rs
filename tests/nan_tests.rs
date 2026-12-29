//! CORELIB_PLAN §6.5, "Testing (normative)" — a NaN has one encoding.
//!
//! §4.6: an encoder writes **every** NaN, whatever its sign, kind (quiet or
//! signaling) or payload, as `0x7FC0_0000` (`fp32`) or `0x7FF8_0000_0000_0000`
//! (`fp64`), at a scalar and at every array element. A decoder accepts every NaN
//! pattern and delivers a NaN. Every other float keeps its exact bits.
//!
//! The encode side is checked through every public writer that can put a float
//! payload on the wire: `write_fp32` / `write_fp64`, `write_array_fp32` /
//! `write_array_fp64`, and the byte-level `write_fixlen` with a float subtype.
//! The array writer has separate paths by length, by the room left in the
//! buffer and by whether a block holds a NaN, so the array tests walk lengths,
//! positions and buffer sizes.
//!
//! The decode side starts from hand-built bytes, over both surfaces: `decode`
//! (one-shot) and `IStream::feed` one byte at a time. It asks only that the
//! value is a NaN, never which one (§6.5).
//!
//! JSON cannot represent NaN (§4.6, §7.1), which is why this is an
//! implementation-level suite rather than a shared vector.

use sofab::{decode, FixlenType, IStream, Id, OStream, Status, Visitor};

const CANONICAL32: u32 = 0x7FC0_0000;
const CANONICAL64: u64 = 0x7FF8_0000_0000_0000;

const NANS32: [(&str, u32); 9] = [
    ("canonical", CANONICAL32),
    ("quiet with a payload", 0x7FC0_0001),
    ("negative quiet", 0xFFC0_0000),
    ("negative quiet with a payload", 0xFFD2_3456),
    ("signaling, lowest payload", 0x7F80_0001),
    ("signaling, highest payload", 0x7FBF_FFFF),
    ("negative signaling", 0xFF80_0001),
    ("all mantissa bits", 0x7FFF_FFFF),
    ("all bits", 0xFFFF_FFFF),
];

const NANS64: [(&str, u64); 10] = [
    ("canonical", CANONICAL64),
    ("quiet with a payload", 0x7FF8_0000_0000_0001),
    ("negative quiet", 0xFFF8_0000_0000_0000),
    ("negative quiet with a payload", 0xFFFA_1234_5678_9ABC),
    // A test that looks at one 32-bit half only misses one of these two.
    ("signaling, low word only", 0x7FF0_0000_0000_0001),
    ("signaling, high word only", 0x7FF0_0001_0000_0000),
    ("signaling, highest payload", 0x7FF7_FFFF_FFFF_FFFF),
    ("negative signaling", 0xFFF0_0000_0000_0001),
    ("all mantissa bits", 0x7FFF_FFFF_FFFF_FFFF),
    ("all bits", 0xFFFF_FFFF_FFFF_FFFF),
];

/// Everything next to a NaN in the encoding space, plus ordinary values: all of
/// it keeps its exact bits.
const NUMBERS32: [u32; 13] = [
    0x0000_0000, // +0
    0x8000_0000, // -0
    0x7F80_0000, // +inf
    0xFF80_0000, // -inf
    0x0000_0001, // smallest subnormal
    0x8000_0001,
    0x007F_FFFF, // largest subnormal
    0x0080_0000, // smallest normal
    0x7F7F_FFFF, // largest finite
    0xFF7F_FFFF,
    0x3F80_0000, // 1
    0xC049_0FDB, // -pi
    0x40C0_0000, // 6: the canonical NaN's mantissa under another exponent
];

const NUMBERS64: [u64; 14] = [
    0x0000_0000_0000_0000, // +0
    0x8000_0000_0000_0000, // -0
    0x7FF0_0000_0000_0000, // +inf
    0xFFF0_0000_0000_0000, // -inf
    0x0000_0000_0000_0001, // smallest subnormal
    0x8000_0000_0000_0001,
    0x000F_FFFF_FFFF_FFFF, // largest subnormal
    0x0010_0000_0000_0000, // smallest normal
    0x7FEF_FFFF_FFFF_FFFF, // largest finite
    0xFFEF_FFFF_FFFF_FFFF,
    0x3FF0_0000_0000_0000, // 1
    0xC009_21FB_5444_2D18, // -pi
    0x4018_0000_0000_0000, // 6
    0x3FF0_0000_7FF8_0001, // a low word that looks like a NaN's high word
];

/// What §4.6 puts on the wire for the bits `b`, decided without a float compare.
fn wire32(b: u32) -> u32 {
    if b & 0x7F80_0000 == 0x7F80_0000 && b & 0x007F_FFFF != 0 {
        CANONICAL32
    } else {
        b
    }
}

fn wire64(b: u64) -> u64 {
    if b & 0x7FF0_0000_0000_0000 == 0x7FF0_0000_0000_0000 && b & 0x000F_FFFF_FFFF_FFFF != 0 {
        CANONICAL64
    } else {
        b
    }
}

/// Encode through a buffer of `size` bytes that is flushed whenever it is full.
fn encode(size: usize, f: impl Fn(&mut OStream<&mut dyn FnMut(&[u8])>)) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sink = |chunk: &[u8]| out.extend_from_slice(chunk);
    let mut buf = vec![0u8; size];
    {
        let mut os = OStream::with_flush(&mut buf, 0, &mut sink as &mut dyn FnMut(&[u8])).unwrap();
        f(&mut os);
        os.flush().unwrap();
    }
    out
}

/// A buffer size where everything fits, the smallest one (§5.1), and sizes that
/// split a value at every offset.
const BUFFERS: [usize; 7] = [16 * 1024, 1, 3, 7, 11, 24, 100];

fn varint(mut v: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while v > 0x7F {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
    out
}

/// `[ header id 1 = FIXLENARRAY ][ count ][ fixlen_word ]`, then the elements.
fn array32(bits: impl ExactSizeIterator<Item = u32>) -> Vec<u8> {
    let mut wire = vec![0x0D];
    wire.extend(varint(bits.len()));
    wire.push(4 << 3);
    bits.for_each(|b| wire.extend_from_slice(&b.to_le_bytes()));
    wire
}

fn array64(bits: impl ExactSizeIterator<Item = u64>) -> Vec<u8> {
    let mut wire = vec![0x0D];
    wire.extend(varint(bits.len()));
    wire.push((8 << 3) | 1);
    bits.for_each(|b| wire.extend_from_slice(&b.to_le_bytes()));
    wire
}

/// `[ header id 1 = FIXLEN ][ fixlen_word ]`, then the value.
fn scalar32(bits: u32) -> Vec<u8> {
    let mut wire = vec![0x0A, 4 << 3];
    wire.extend_from_slice(&bits.to_le_bytes());
    wire
}

fn scalar64(bits: u64) -> Vec<u8> {
    let mut wire = vec![0x0A, (8 << 3) | 1];
    wire.extend_from_slice(&bits.to_le_bytes());
    wire
}

fn check_array32(bits: &[u32], size: usize) {
    let values: Vec<f32> = bits.iter().map(|b| f32::from_bits(*b)).collect();
    assert_eq!(
        encode(size, |os| os.write_array_fp32(1, &values).unwrap()),
        array32(bits.iter().map(|b| wire32(*b))),
        "{} fp32 elements through a {size}-byte buffer",
        bits.len()
    );
}

fn check_array64(bits: &[u64], size: usize) {
    let values: Vec<f64> = bits.iter().map(|b| f64::from_bits(*b)).collect();
    assert_eq!(
        encode(size, |os| os.write_array_fp64(1, &values).unwrap()),
        array64(bits.iter().map(|b| wire64(*b))),
        "{} fp64 elements through a {size}-byte buffer",
        bits.len()
    );
}

// --- encode -----------------------------------------------------------------

/// The two encodings, spelled out as wire bytes once.
#[test]
fn the_canonical_nan_bytes() {
    let snan32 = f32::from_bits(0xFF80_0001);
    let snan64 = f64::from_bits(0xFFF0_0000_0000_0001);
    assert_eq!(
        encode(64, |os| os.write_fp32(1, snan32).unwrap()),
        [0x0A, 0x20, 0x00, 0x00, 0xC0, 0x7F]
    );
    assert_eq!(
        encode(64, |os| os.write_fp64(1, snan64).unwrap()),
        [0x0A, 0x41, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x7F]
    );
    assert_eq!(
        encode(64, |os| os.write_array_fp32(1, &[snan32]).unwrap()),
        [0x0D, 0x01, 0x20, 0x00, 0x00, 0xC0, 0x7F]
    );
    assert_eq!(
        encode(64, |os| os.write_array_fp64(1, &[snan64]).unwrap()),
        [0x0D, 0x01, 0x41, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x7F]
    );
}

#[test]
fn every_scalar_writer_writes_the_canonical_nan_and_keeps_every_number() {
    let cases32 = NANS32.iter().map(|(name, b)| (*name, *b, CANONICAL32));
    let cases32 = cases32.chain(NUMBERS32.iter().map(|b| ("number", *b, *b)));
    for (name, bits, on_wire) in cases32 {
        let expected = scalar32(on_wire);
        for size in BUFFERS {
            assert_eq!(
                encode(size, |os| os.write_fp32(1, f32::from_bits(bits)).unwrap()),
                expected,
                "write_fp32, {name} {bits:#010X}, {size}-byte buffer"
            );
            assert_eq!(
                encode(size, |os| os
                    .write_fixlen(1, &bits.to_le_bytes(), FixlenType::Fp32)
                    .unwrap()),
                expected,
                "write_fixlen, {name} {bits:#010X}, {size}-byte buffer"
            );
        }
    }

    let cases64 = NANS64.iter().map(|(name, b)| (*name, *b, CANONICAL64));
    let cases64 = cases64.chain(NUMBERS64.iter().map(|b| ("number", *b, *b)));
    for (name, bits, on_wire) in cases64 {
        let expected = scalar64(on_wire);
        for size in BUFFERS {
            assert_eq!(
                encode(size, |os| os.write_fp64(1, f64::from_bits(bits)).unwrap()),
                expected,
                "write_fp64, {name} {bits:#018X}, {size}-byte buffer"
            );
            assert_eq!(
                encode(size, |os| os
                    .write_fixlen(1, &bits.to_le_bytes(), FixlenType::Fp64)
                    .unwrap()),
                expected,
                "write_fixlen, {name} {bits:#018X}, {size}-byte buffer"
            );
        }
    }
}

/// Four or eight bytes that spell a NaN are only a NaN under a float subtype.
#[test]
fn a_blob_that_looks_like_a_nan_is_written_as_given() {
    let bits = 0xFFF0_0000_0000_0001u64.to_le_bytes();
    let wire = encode(64, |os| {
        os.write_fixlen(1, &bits, FixlenType::Blob).unwrap()
    });
    assert_eq!(wire[2..], bits);
}

/// Each NaN at the head, in the middle and at the tail of an array of numbers.
#[test]
fn a_nan_between_numbers_leaves_the_numbers_alone() {
    for size in BUFFERS {
        for (_, nan) in NANS32 {
            for at in [0, NUMBERS32.len() / 2, NUMBERS32.len()] {
                let mut bits = NUMBERS32.to_vec();
                bits.insert(at, nan);
                check_array32(&bits, size);
            }
        }
        for (_, nan) in NANS64 {
            for at in [0, NUMBERS64.len() / 2, NUMBERS64.len()] {
                let mut bits = NUMBERS64.to_vec();
                bits.insert(at, nan);
                check_array64(&bits, size);
            }
        }
        check_array32(&NUMBERS32, size);
        check_array64(&NUMBERS64, size);
        check_array32(&NANS32.map(|(_, b)| b), size);
        check_array64(&NANS64.map(|(_, b)| b), size);
    }
}

/// A single NaN at **every** position of an array of every short length, and at
/// sampled positions plus the whole tail for lengths around the encoder's block
/// size: whichever way the array is divided for the scan, no element may be
/// missed.
#[test]
fn a_nan_is_found_at_every_position() {
    let lengths = (0..=130).chain([511, 512, 513, 545, 1023, 1024, 1025, 1060]);
    for len in lengths {
        let numbers32: Vec<u32> = NUMBERS32.iter().copied().cycle().take(len).collect();
        let numbers64: Vec<u64> = NUMBERS64.iter().copied().cycle().take(len).collect();
        check_array32(&numbers32, 16 * 1024);
        check_array64(&numbers64, 16 * 1024);
        let sampled = |at: &usize| len <= 130 || at % 13 == 0 || len - at <= 40;
        for at in (0..len).filter(sampled) {
            let mut bits = numbers32.clone();
            bits[at] = NANS32[at % NANS32.len()].1;
            check_array32(&bits, 16 * 1024);
            let mut bits = numbers64.clone();
            bits[at] = NANS64[at % NANS64.len()].1;
            check_array64(&bits, 16 * 1024);
        }
    }
}

/// The same arrays through buffers they do not fit in.
#[test]
fn a_long_array_with_nans_is_the_same_through_every_buffer() {
    for len in [5, 31, 32, 33, 1500] {
        let mut bits32: Vec<u32> = NUMBERS32.iter().copied().cycle().take(len).collect();
        let mut bits64: Vec<u64> = NUMBERS64.iter().copied().cycle().take(len).collect();
        for size in BUFFERS {
            check_array32(&bits32, size);
            check_array64(&bits64, size);
        }
        // Only the last block holds one, so clean and dirty blocks alternate.
        bits32[len - 1] = 0x7F80_0001;
        bits64[len - 1] = 0x7FF0_0000_0000_0001;
        for size in BUFFERS {
            check_array32(&bits32, size);
            check_array64(&bits64, size);
        }
    }
}

/// With no sink, an array that does not fit is `BufferFull`, NaN or not.
#[test]
fn a_nan_does_not_hide_a_full_buffer() {
    for value in [1.0, f32::NAN] {
        let mut buf = [0u8; 16];
        let mut os = OStream::new(&mut buf);
        assert_eq!(
            os.write_array_fp32(1, &[value; 4]),
            Err(sofab::Error::BufferFull)
        );
    }
}

// --- decode, then re-encode -------------------------------------------------

/// Records the floats the decoder handed over.
#[derive(Default)]
struct Floats {
    fp32: Vec<f32>,
    fp64: Vec<f64>,
}

impl Visitor for Floats {
    fn fp32(&mut self, _id: Id, value: f32) {
        self.fp32.push(value);
    }
    fn fp64(&mut self, _id: Id, value: f64) {
        self.fp64.push(value);
    }
}

/// Decode `wire` whole, and one byte at a time.
fn decode_both_ways(wire: &[u8]) -> [(&'static str, Floats); 2] {
    let mut whole = Floats::default();
    assert_eq!(decode(wire, &mut whole), Ok(Status::Complete));

    let mut split = Floats::default();
    let mut is = IStream::new();
    let mut last = Ok(Status::Complete);
    for byte in wire.chunks(1) {
        last = is.feed(byte, &mut split);
    }
    assert_eq!(last, Ok(Status::Complete), "the chunked feed");
    [("decode", whole), ("feed(1)", split)]
}

#[test]
fn every_nan_pattern_is_accepted_at_a_scalar_and_normalized_on_re_encode() {
    for (name, bits) in NANS32 {
        for (surface, got) in decode_both_ways(&scalar32(bits)) {
            assert_eq!(got.fp32.len(), 1, "[{name} / {surface}]");
            assert!(got.fp32[0].is_nan(), "[{name} / {surface}] not a NaN");
            assert_eq!(
                encode(64, |os| os.write_fp32(1, got.fp32[0]).unwrap()),
                scalar32(CANONICAL32),
                "[{name} / {surface}] re-encode"
            );
        }
    }
    for (name, bits) in NANS64 {
        for (surface, got) in decode_both_ways(&scalar64(bits)) {
            assert_eq!(got.fp64.len(), 1, "[{name} / {surface}]");
            assert!(got.fp64[0].is_nan(), "[{name} / {surface}] not a NaN");
            assert_eq!(
                encode(64, |os| os.write_fp64(1, got.fp64[0]).unwrap()),
                scalar64(CANONICAL64),
                "[{name} / {surface}] re-encode"
            );
        }
    }
}

/// The array twin, with numbers between the NaNs: those come back bit for bit.
#[test]
fn every_nan_pattern_is_accepted_in_an_array_and_normalized_on_re_encode() {
    let nans = NANS32.iter().map(|(_, b)| *b);
    let bits: Vec<u32> = nans.zip(NUMBERS32).flat_map(|(a, b)| [a, b]).collect();
    for (surface, got) in decode_both_ways(&array32(bits.iter().copied())) {
        assert_eq!(got.fp32.len(), bits.len(), "[{surface}]");
        for (value, sent) in got.fp32.iter().zip(&bits) {
            if wire32(*sent) == CANONICAL32 {
                assert!(value.is_nan(), "[{surface}] {sent:#010X}");
            } else {
                assert_eq!(value.to_bits(), *sent, "[{surface}]");
            }
        }
        assert_eq!(
            encode(256, |os| os.write_array_fp32(1, &got.fp32).unwrap()),
            array32(bits.iter().map(|b| wire32(*b))),
            "[{surface}] re-encode"
        );
    }

    let nans = NANS64.iter().map(|(_, b)| *b);
    let bits: Vec<u64> = nans.zip(NUMBERS64).flat_map(|(a, b)| [a, b]).collect();
    for (surface, got) in decode_both_ways(&array64(bits.iter().copied())) {
        assert_eq!(got.fp64.len(), bits.len(), "[{surface}]");
        for (value, sent) in got.fp64.iter().zip(&bits) {
            if wire64(*sent) == CANONICAL64 {
                assert!(value.is_nan(), "[{surface}] {sent:#018X}");
            } else {
                assert_eq!(value.to_bits(), *sent, "[{surface}]");
            }
        }
        assert_eq!(
            encode(256, |os| os.write_array_fp64(1, &got.fp64).unwrap()),
            array64(bits.iter().map(|b| wire64(*b))),
            "[{surface}] re-encode"
        );
    }
}
