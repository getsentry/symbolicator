use minidump::Minidump;
use scroll::ctx::{SizeWith, TryFromCtx};
use symbolic::common::ByteView;

pub use scroll::Endian;

/// Unified memory access for crash dumps.
pub trait MemoryAccess: std::fmt::Debug + Send + Sync {
    /// Returns up to `max_size` bytes of memory starting at `addr`.
    ///
    /// Returns fewer bytes than `max_size` when the memory region containing `addr` ends before
    /// `addr + max_size`.
    fn get_memory_up_to(&self, addr: u64, max_size: usize) -> Option<&'_ [u8]>;

    /// The endianness of the crash.
    fn endian(&self) -> Endian;
}

impl MemoryAccess for Minidump<'static, ByteView<'static>> {
    fn get_memory_up_to(&self, addr: u64, max_size: usize) -> Option<&'_ [u8]> {
        let memory = self.get_memory()?;
        let memory = memory.memory_at_address(addr)?;

        let start = addr.checked_sub(memory.base_address())? as usize;
        let bytes = match memory {
            minidump::UnifiedMemory::Memory(region) => region.bytes,
            minidump::UnifiedMemory::Memory64(region) => region.bytes,
        };
        let end = start.saturating_add(max_size).min(bytes.len());

        bytes.get(start..end)
    }

    fn endian(&self) -> Endian {
        self.endian
    }
}

/// Slice-backed memory with addresses interpreted as byte offsets.
#[cfg(test)]
#[derive(Debug)]
pub struct SliceMemory<'a> {
    bytes: &'a [u8],
    endian: Endian,
}

#[cfg(test)]
impl<'a> SliceMemory<'a> {
    pub fn new(bytes: &'a [u8], endian: Endian) -> Self {
        Self { bytes, endian }
    }
}

#[cfg(test)]
impl MemoryAccess for SliceMemory<'_> {
    fn get_memory_up_to(&self, addr: u64, size: usize) -> Option<&[u8]> {
        let start = usize::try_from(addr).ok()?;
        let bytes = self.bytes.get(start..)?;
        bytes.get(..size.min(bytes.len()))
    }

    fn endian(&self) -> Endian {
        self.endian
    }
}

/// Extension trait for [`MemoryAccess`].
pub trait MemoryAccessExt: MemoryAccess {
    /// Attempts to lookup a memory range at the specified `addr` with the specified size.
    fn get_memory_at_address(&self, addr: u64, size: usize) -> Option<&'_ [u8]> {
        self.get_memory_up_to(addr, size)
            .filter(|bytes| bytes.len() == size)
    }

    /// Returns up to `max_count` values of type `T` starting at `addr`.
    ///
    /// Returns fewer values than `max_count` when the memory region containing `addr` ends before
    /// `max_count` values.
    ///
    /// Returns an empty view when no whole value can be read at `addr`: the memory at `addr` is
    /// not readable, the region containing `addr` ends before one whole value, or `max_count` is
    /// 0.
    fn get_values_up_to<T: EndianBytes>(&self, addr: u64, max_count: usize) -> MemoryView<'_, T> {
        let size = std::mem::size_of::<T::Bytes>();
        let bytes = self
            .get_memory_up_to(addr, max_count.saturating_mul(size))
            .unwrap_or_default();
        MemoryView::new(bytes, self.endian())
    }

    /// Helper which accesses the memory of a dump and converts the memory to the specified type.
    fn get_value_at_address<T>(&self, addr: u64) -> Option<T>
    where
        T: SizeWith<Endian>,
        for<'a> T: TryFromCtx<'a, Endian>,
    {
        let endian = self.endian();
        let size = T::size_with(&endian);
        let memory = self.get_memory_at_address(addr, size)?;

        T::try_from_ctx(memory, endian).ok().map(|(value, _)| value)
    }
}

impl<T: MemoryAccess + ?Sized> MemoryAccessExt for T {}

/// An integer type that can be read from memory in a given byte order.
pub trait EndianBytes: Copy {
    /// The bytes of a value, `[u8; size_of::<Self>()]`.
    type Bytes: Copy;

    /// Splits `bytes` into the bytes of whole values, dropping trailing bytes that do not fill a
    /// value.
    fn chunks(bytes: &[u8]) -> &[Self::Bytes];

    /// Converts `bytes`, stored in `endian` byte order, into a value.
    fn from_bytes(bytes: Self::Bytes, endian: Endian) -> Self;
}

macro_rules! impl_endian_bytes {
    ($($ty:ty => $size:literal),*) => {$(
        impl EndianBytes for $ty {
            type Bytes = [u8; $size];

            fn chunks(bytes: &[u8]) -> &[Self::Bytes] {
                bytes.as_chunks().0
            }

            fn from_bytes(bytes: Self::Bytes, endian: Endian) -> Self {
                match endian {
                    Endian::Little => Self::from_le_bytes(bytes),
                    Endian::Big => Self::from_be_bytes(bytes),
                }
            }
        }
    )*};
}

impl_endian_bytes!(u16 => 2, u32 => 4);

/// A view of memory as a sequence of `T` values.
pub struct MemoryView<'a, T: EndianBytes> {
    units: &'a [T::Bytes],
    endian: Endian,
}

impl<'a, T: EndianBytes> MemoryView<'a, T> {
    /// Creates a view of `bytes`, which are stored in `endian` byte order.
    ///
    /// Trailing bytes that do not fill a whole `T` are not part of the view.
    fn new(bytes: &'a [u8], endian: Endian) -> Self {
        Self {
            units: T::chunks(bytes),
            endian,
        }
    }

    /// Returns `true` if the view contains no values.
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Returns the last value in the view and a view of the values before it, or `None` if the
    /// view is empty.
    pub fn split_last(&self) -> Option<(T, Self)> {
        let (&last, rest) = self.units.split_last()?;
        let rest = Self {
            units: rest,
            endian: self.endian,
        };
        Some((T::from_bytes(last, self.endian), rest))
    }

    /// Returns an iterator over the values in the view.
    pub fn iter(&self) -> impl Iterator<Item = T> + 'a {
        let endian = self.endian;
        self.units
            .iter()
            .map(move |&bytes| T::from_bytes(bytes, endian))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_values_up_to_little_endian() {
        let memory = SliceMemory::new(&[0x12, 0x34, 0x56, 0x78], Endian::Little);
        let values: MemoryView<u32> = memory.get_values_up_to(0, 1);
        assert_eq!(values.iter().collect::<Vec<_>>(), [0x78563412]);
    }

    #[test]
    fn test_get_values_up_to_big_endian() {
        let memory = SliceMemory::new(&[0x12, 0x34, 0x56, 0x78], Endian::Big);
        let values: MemoryView<u32> = memory.get_values_up_to(0, 1);
        assert_eq!(values.iter().collect::<Vec<_>>(), [0x12345678]);
    }

    #[test]
    fn test_get_values_up_to_drops_partial_value() {
        // The memory region ends one byte into the second value.
        let memory = SliceMemory::new(&[1, 0, 0, 0, 2, 0], Endian::Little);
        let values: MemoryView<u32> = memory.get_values_up_to(0, 4);
        assert_eq!(values.iter().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn test_get_values_up_to_no_whole_value() {
        // The memory region ends before the first value is complete.
        let memory = SliceMemory::new(&[1, 0, 0], Endian::Little);
        assert!(memory.get_values_up_to::<u32>(0, 4).is_empty());
    }
}
