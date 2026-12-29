//! Float arrays are delivered in runs of wire bytes (`Visitor::fp32_run` /
//! `fp64_run`), and `sofab::arrays::append` puts a run into a container.
//!
//! What the runs carry must not depend on where the input was cut: the same
//! elements, bit for bit, in order, at every chunk size. A scalar float must
//! never arrive as a run and an array element never as a scalar, also when the
//! cut falls inside the value.

use sofab::{arrays, ArrayKind, FixlenType, IStream, Id, OStream, Status, Visitor};

const BITS32: [u32; 10] = [
    0x3F80_0000, // 1
    0x8000_0000, // -0
    0x0000_0000,
    0x7F80_0000, // +inf
    0xFF80_0000, // -inf
    0x0000_0001, // smallest subnormal
    0x7FC0_0000, // NaN
    0xFF80_0001, // NaN, signaling and negative: kept as it is
    0x7F7F_FFFF,
    0xC049_0FDB,
];

const BITS64: [u64; 10] = [
    0x3FF0_0000_0000_0000,
    0x8000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x7FF0_0000_0000_0000,
    0xFFF0_0000_0000_0000,
    0x0000_0000_0000_0001,
    0x7FF8_0000_0000_0000,
    0xFFF0_0000_0000_0001,
    0x7FEF_FFFF_FFFF_FFFF,
    0xC009_21FB_5444_2D18,
];

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Scalar (id 1), array of `n` (id 2), the same scalar again (id 3), a `u8`
/// (id 4): built by hand, because the encoder writes only one NaN.
fn message(fp64: bool, n: usize) -> Vec<u8> {
    let (width, tag) = if fp64 { (8, 1) } else { (4, 0) };
    let mut out = Vec::new();
    let elem = |out: &mut Vec<u8>, i: usize| {
        if fp64 {
            out.extend_from_slice(&BITS64[i % 10].to_le_bytes());
        } else {
            out.extend_from_slice(&BITS32[i % 10].to_le_bytes());
        }
    };
    out.extend_from_slice(&[(1 << 3) | 2, (width << 3) | tag]);
    elem(&mut out, 7);
    out.push((2 << 3) | 5);
    varint(&mut out, n as u64);
    out.push((width << 3) | tag);
    for i in 0..n {
        elem(&mut out, i);
    }
    out.extend_from_slice(&[(3 << 3) | 2, (width << 3) | tag]);
    elem(&mut out, 7);
    out.extend_from_slice(&[4 << 3, 9]);
    out
}

/// Takes arrays through the run callbacks.
#[derive(Default)]
struct Runs {
    scalars: Vec<(Id, u64)>,
    f32s: Vec<f32>,
    f64s: Vec<f64>,
    fixlen_begins: usize,
    array_begins: Vec<(Id, ArrayKind, usize)>,
    runs: usize,
}

impl Runs {
    fn array(&self) -> Vec<u64> {
        let a = self.f32s.iter().map(|v| v.to_bits() as u64);
        a.chain(self.f64s.iter().map(|v| v.to_bits())).collect()
    }
}

impl Visitor for Runs {
    fn unsigned(&mut self, id: Id, value: u64) {
        self.scalars.push((id, value));
    }
    fn fp32(&mut self, id: Id, value: f32) {
        self.scalars.push((id, value.to_bits() as u64));
    }
    fn fp64(&mut self, id: Id, value: f64) {
        self.scalars.push((id, value.to_bits()));
    }
    fn fp32_run(&mut self, id: Id, run: &[[u8; 4]]) {
        assert!(id == 2 && !run.is_empty());
        self.runs += 1;
        assert!(arrays::append(&mut self.f32s, run));
    }
    fn fp64_run(&mut self, id: Id, run: &[[u8; 8]]) {
        assert!(id == 2 && !run.is_empty());
        self.runs += 1;
        assert!(arrays::append(&mut self.f64s, run));
    }
    fn fixlen_begin(&mut self, _id: Id, _subtype: FixlenType, _total: usize) {
        self.fixlen_begins += 1;
    }
    fn array_begin(&mut self, id: Id, kind: ArrayKind, count: usize) {
        self.array_begins.push((id, kind, count));
    }
}

/// Overrides no run callback, so every element arrives one by one.
#[derive(Default)]
struct Single(Vec<(Id, u64)>);

impl Visitor for Single {
    fn fp32(&mut self, id: Id, value: f32) {
        self.0.push((id, value.to_bits() as u64));
    }
    fn fp64(&mut self, id: Id, value: f64) {
        self.0.push((id, value.to_bits()));
    }
}

fn feed<V: Visitor>(bytes: &[u8], chunk: usize, v: &mut V) -> Status {
    let mut is = IStream::new();
    let mut last = Status::Complete;
    for part in bytes.chunks(chunk) {
        last = is.feed(part, v).unwrap();
    }
    last
}

fn elem_bits(fp64: bool, i: usize) -> u64 {
    if fp64 {
        BITS64[i % 10]
    } else {
        BITS32[i % 10] as u64
    }
}

#[test]
fn runs_carry_the_same_elements_at_every_chunk_size() {
    for fp64 in [false, true] {
        let kind = [ArrayKind::Fp32, ArrayKind::Fp64][fp64 as usize];
        for n in (0..=40).chain([63, 64, 65, 127, 128, 129, 1000]) {
            let bytes = message(fp64, n);
            let want: Vec<u64> = (0..n).map(|i| elem_bits(fp64, i)).collect();
            let scalar = elem_bits(fp64, 7);
            for chunk in (1..=35).chain([64, 100, bytes.len()]) {
                let mut got = Runs::default();
                let at = format!("fp64={fp64} n={n} chunk={chunk}");
                assert_eq!(feed(&bytes, chunk, &mut got), Status::Complete, "{at}");
                assert_eq!(got.array(), want, "{at}");
                assert_eq!(got.scalars, [(1, scalar), (3, scalar), (4, 9)], "{at}");
                assert_eq!(got.fixlen_begins, 2, "{at}");
                assert_eq!(got.array_begins, [(2, kind, n)], "{at}");
                if chunk == bytes.len() {
                    assert_eq!(got.runs, (n > 0) as usize, "{at}");
                }

                let mut single = Single::default();
                assert_eq!(feed(&bytes, chunk, &mut single), Status::Complete);
                let mut all = vec![(1, scalar)];
                all.extend(want.iter().map(|&b| (2, b)));
                all.push((3, scalar));
                assert_eq!(single.0, all, "one by one, {at}");
            }
        }
    }
}

/// Every cut: Incomplete, with exactly the whole elements that arrived.
#[test]
fn a_cut_array_delivers_its_whole_elements() {
    for fp64 in [false, true] {
        let width = if fp64 { 8 } else { 4 };
        let bytes = message(fp64, 9);
        let start = 2 + width + 3;
        for cut in start..start + 9 * width {
            let mut got = Runs::default();
            assert_eq!(feed(&bytes[..cut], cut, &mut got), Status::Incomplete);
            assert_eq!(got.array().len(), (cut - start) / width, "cut={cut}");
        }
    }
}

/// `append` continues where the array ends and reads its input at any address.
#[test]
fn append_to_a_vec() {
    let mut buf = vec![0u8; 512];
    for n in 0..=70 {
        let values: Vec<f64> = (0..n).map(|i| i as f64 - 3.5).collect();
        for shift in 0..8 {
            for (i, v) in values.iter().enumerate() {
                let at = shift + i * 8;
                if at + 8 <= buf.len() {
                    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            let fit = n.min((buf.len() - shift) / 8);
            // SAFETY: `fit * 8` bytes are inside `buf` at `shift`.
            let run: &[[u8; 8]] =
                unsafe { core::slice::from_raw_parts(buf.as_ptr().add(shift).cast(), fit) };
            let mut out = vec![42.0f64];
            assert!(arrays::append(&mut out, run));
            assert_eq!(out[0], 42.0);
            assert_eq!(out[1..], values[..fit]);
        }
    }
}

#[cfg(any(feature = "heapless", feature = "heapless09"))]
macro_rules! fixed_capacity {
    ($name:ident, $vec:ident) => {
        /// A run that does not fit is refused whole, and one that fills the
        /// container to the last slot is taken.
        #[test]
        fn $name() {
            let run = |r: std::ops::Range<u8>| -> Vec<[u8; 4]> {
                r.map(|i| (i as f32).to_le_bytes()).collect()
            };
            let mut out: $vec::Vec<f32, 5> = $vec::Vec::new();
            assert!(arrays::append(&mut out, &run(0..2)));
            assert!(!arrays::append(&mut out, &run(2..6)));
            assert_eq!(out[..], [0.0, 1.0]);
            assert!(arrays::append(&mut out, &run(2..5)));
            assert_eq!(out[..], [0.0, 1.0, 2.0, 3.0, 4.0]);
            assert!(!arrays::append(&mut out, &run(5..6)));
            assert!(arrays::append(&mut out, &[]));
            assert_eq!(out.len(), 5);
        }
    };
}

#[cfg(feature = "heapless")]
fixed_capacity!(append_to_heapless_08, heapless);
#[cfg(feature = "heapless09")]
fixed_capacity!(append_to_heapless_09, heapless09);

/// Written and read back through the block paths of both sides.
#[test]
fn encoder_output_comes_back() {
    for n in [1usize, 5, 32, 33, 1000, 1025, 3000] {
        let values: Vec<f32> = (0..n).map(|i| i as f32 * -1.25).collect();
        let mut buf = vec![0u8; n * 4 + 32];
        let mut os = OStream::new(&mut buf);
        os.write_array_fp32(2, &values).unwrap();
        let used = os.bytes_used();
        let mut got = Runs::default();
        assert_eq!(feed(&buf[..used], used, &mut got), Status::Complete);
        assert!(sofab::float_bits::bits_equal(&got.f32s, &values));
    }
}
