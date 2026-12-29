//! Filling a float array destination from the wire — the **support layer**
//! beside the codec, like [`seq`](crate::seq).
//!
//! The decoder hands the elements of an `fp32` / `fp64` array over in runs of
//! wire bytes ([`Visitor::fp32_run`](crate::Visitor::fp32_run),
//! [`Visitor::fp64_run`](crate::Visitor::fp64_run)). [`append`] puts such a run
//! at the end of the array it belongs to. On a little-endian host the wire
//! bytes are the memory image of the elements, so this is one block copy.
//!
//! The bound on the element count is not checked here: the count is announced
//! before the first run, and that is where the caller decides
//! ([`Visitor::array_begin`](crate::Visitor::array_begin)).

/// A float element type and its form on the wire.
///
/// Sealed: [`f32`] and [`f64`] are the only ones.
pub trait FloatElem: Copy + sealed::Sealed {
    /// The element as it is on the wire: its little-endian bytes.
    type Wire: Copy;

    /// The element these wire bytes stand for, bit for bit.
    fn from_wire(wire: Self::Wire) -> Self;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for f32 {}
    impl Sealed for f64 {}
}

impl FloatElem for f32 {
    type Wire = [u8; 4];

    #[inline]
    fn from_wire(wire: [u8; 4]) -> f32 {
        f32::from_le_bytes(wire)
    }
}

impl FloatElem for f64 {
    type Wire = [u8; 8];

    #[inline]
    fn from_wire(wire: [u8; 8]) -> f64 {
        f64::from_le_bytes(wire)
    }
}

/// The destination of a float array.
///
/// Implemented for `Vec<T>` and, behind the `heapless` / `heapless09`
/// features, `heapless::Vec<T, N>` of heapless 0.8 / 0.9. Implement it for any
/// other container a message holds.
pub trait FloatVec<T: FloatElem> {
    /// Add every element of `run` at the end, in order.
    ///
    /// Returns `false` when the container cannot hold them all, and then it
    /// must have added none. A growable container returns `true`.
    fn append(&mut self, run: &[T::Wire]) -> bool;
}

/// Add a run of elements at the end of `out`.
///
/// Returns `false`, with `out` unchanged, when a fixed-capacity container
/// cannot hold them all.
///
/// ```
/// use sofab::{arrays, decode, Id, Visitor};
///
/// #[derive(Default)]
/// struct Dest { samples: Vec<f32> }
/// impl Visitor for Dest {
///     fn fp32_run(&mut self, id: Id, run: &[[u8; 4]]) {
///         if id == 1 { arrays::append(&mut self.samples, run); }
///     }
/// }
///
/// let mut buf = [0u8; 32];
/// let n = {
///     let mut os = sofab::OStream::new(&mut buf);
///     os.write_array_fp32(1, &[1.5, -0.0]).unwrap();
///     os.bytes_used()
/// };
/// let mut dest = Dest::default();
/// decode(&buf[..n], &mut dest).unwrap();
/// assert_eq!(dest.samples, [1.5, -0.0]);
/// ```
#[inline]
pub fn append<T: FloatElem, C: FloatVec<T> + ?Sized>(out: &mut C, run: &[T::Wire]) -> bool {
    out.append(run)
}

/// Store the elements of `run` at `dst`.
///
/// # Safety
///
/// `dst` must be aligned and valid for writing `run.len()` elements, and must
/// not overlap `run`.
#[inline(always)]
unsafe fn store<T: FloatElem>(run: &[T::Wire], dst: *mut T) {
    if cfg!(target_endian = "little") {
        // The wire bytes are the elements. `Wire` is the byte array of `T`'s
        // size (the trait is sealed), and every bit pattern is a valid float.
        let len = core::mem::size_of_val(run);
        let (src, dst) = (run.as_ptr().cast::<u8>(), dst.cast::<u8>());
        match len {
            16..=32 => copy_ends::<16>(src, dst, len),
            33..=64 => copy_ends::<32>(src, dst, len),
            _ => core::ptr::copy_nonoverlapping(src, dst, len),
        }
    } else {
        for (i, &wire) in run.iter().enumerate() {
            dst.add(i).write(T::from_wire(wire));
        }
    }
}

/// Copy `len` bytes as the first `K` and the last `K` of them, which may
/// overlap each other: a short array without a call to `memcpy`.
///
/// # Safety
///
/// `K <= len <= 2 * K`, and `len` bytes must be readable at `src` and writable
/// at `dst`, the two apart from each other.
#[inline(always)]
unsafe fn copy_ends<const K: usize>(src: *const u8, dst: *mut u8, len: usize) {
    let head = src.cast::<[u8; K]>().read();
    let tail = src.add(len - K).cast::<[u8; K]>().read();
    dst.cast::<[u8; K]>().write(head);
    dst.add(len - K).cast::<[u8; K]>().write(tail);
}

impl<T: FloatElem> FloatVec<T> for Vec<T> {
    #[inline]
    fn append(&mut self, run: &[T::Wire]) -> bool {
        self.reserve(run.len());
        let len = self.len();
        // SAFETY: `run.len()` elements of spare capacity were just reserved
        // after `len`; `store` initializes all of them; `run` is borrowed
        // apart from `self`, so the two cannot overlap.
        unsafe {
            store::<T>(run, self.as_mut_ptr().add(len));
            self.set_len(len + run.len());
        }
        true
    }
}

macro_rules! impl_heapless {
    ($feature:literal, [$($gen:tt)*], $vec:ty) => {
        #[cfg(feature = $feature)]
        impl<T: FloatElem, $($gen)*> FloatVec<T> for $vec {
            #[inline]
            fn append(&mut self, run: &[T::Wire]) -> bool {
                let len = self.as_slice().len();
                if run.len() > N - len {
                    return false;
                }
                // SAFETY: the inline storage holds `N` elements, so `run.len()`
                // of them fit after `len`; `store` initializes all of them;
                // `run` is borrowed apart from `self`.
                unsafe {
                    store::<T>(run, self.as_mut_ptr().add(len));
                    self.set_len(len + run.len());
                }
                true
            }
        }
    };
}

impl_heapless!("heapless", [const N: usize], heapless::Vec<T, N>);
impl_heapless!("heapless09", [LenT: heapless09::LenType, const N: usize], heapless09::Vec<T, N, LenT>);
