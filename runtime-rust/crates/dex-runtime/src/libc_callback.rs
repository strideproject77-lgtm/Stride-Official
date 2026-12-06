//! libc functions that call back into guest code: `qsort` and `bsearch`.
//!
//! The comparator is a real guest function executed by a nested interpreter run (see
//! `BionicEnvironment::call_guest`). Sorting is an in-place heapsort over guest memory, so the
//! comparator always receives pointers to the real elements; like C `qsort` it is not stable.

use crate::arm64_guest::{Arm64AbiType as T, GuestMemory};

pub const CALLBACK_ABI: &[(&str, &[T], T)] = &[
    ("qsort", &[T::Pointer, T::U64, T::U64, T::Pointer], T::U64),
    ("bsearch", &[T::Pointer, T::Pointer, T::U64, T::U64, T::Pointer], T::Pointer),
    ("pthread_once", &[T::Pointer, T::Pointer], T::I32),
];

pub fn handles(name: &str) -> bool {
    CALLBACK_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

const MAX_ARRAY_BYTES: u64 = 64 * 1024 * 1024;

fn swap(memory: &mut GuestMemory, a: u64, b: u64, size: u64) -> Result<(), String> {
    if a == b { return Ok(()); }
    for offset in 0..size {
        let x = memory.read_u8(a + offset).map_err(|e| format!("qsort read failed: {e:?}"))?;
        let y = memory.read_u8(b + offset).map_err(|e| format!("qsort read failed: {e:?}"))?;
        memory.write_u8(a + offset, y).map_err(|e| format!("qsort write failed: {e:?}"))?;
        memory.write_u8(b + offset, x).map_err(|e| format!("qsort write failed: {e:?}"))?;
    }
    Ok(())
}

/// Sorts `count` elements of `size` bytes at `base`. `compare(a, b)` receives element addresses.
pub fn qsort(
    memory: &mut GuestMemory,
    base: u64,
    count: u64,
    size: u64,
    compare: &mut dyn FnMut(&mut GuestMemory, u64, u64) -> Result<i32, String>,
) -> Result<(), String> {
    if count < 2 || size == 0 { return Ok(()); }
    let total = count.checked_mul(size).ok_or("qsort array size overflows")?;
    if total > MAX_ARRAY_BYTES { return Err(format!("qsort array of {total} bytes exceeds the {MAX_ARRAY_BYTES} byte limit")); }
    let at = |index: u64| base + index * size;

    // sift_down on the max-heap rooted at `root` covering [0, end).
    fn sift_down(
        memory: &mut GuestMemory, root: u64, end: u64, size: u64, base: u64,
        compare: &mut dyn FnMut(&mut GuestMemory, u64, u64) -> Result<i32, String>,
    ) -> Result<(), String> {
        let at = |index: u64| base + index * size;
        let mut root = root;
        loop {
            let mut child = 2 * root + 1;
            if child >= end { return Ok(()); }
            if child + 1 < end && compare(memory, at(child), at(child + 1))? < 0 { child += 1; }
            if compare(memory, at(root), at(child))? >= 0 { return Ok(()); }
            swap(memory, at(root), at(child), size)?;
            root = child;
        }
    }

    for start in (0..count / 2).rev() {
        sift_down(memory, start, count, size, base, compare)?;
    }
    for end in (1..count).rev() {
        swap(memory, at(0), at(end), size)?;
        sift_down(memory, 0, end, size, base, compare)?;
    }
    Ok(())
}

/// Binary search; returns the address of a matching element or 0.
pub fn bsearch(
    memory: &mut GuestMemory,
    key: u64,
    base: u64,
    count: u64,
    size: u64,
    compare: &mut dyn FnMut(&mut GuestMemory, u64, u64) -> Result<i32, String>,
) -> Result<u64, String> {
    let (mut low, mut high) = (0u64, count);
    while low < high {
        let mid = low + (high - low) / 2;
        let element = base + mid * size;
        match compare(memory, key, element)? {
            0 => return Ok(element),
            c if c < 0 => high = mid,
            _ => low = mid + 1,
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int_compare(memory: &mut GuestMemory, a: u64, b: u64) -> Result<i32, String> {
        let (x, y) = (memory.read_u32(a).unwrap() as i32, memory.read_u32(b).unwrap() as i32);
        Ok(x.cmp(&y) as i32)
    }

    #[test]
    fn sorts_and_searches_arrays_of_many_sizes() {
        for count in [0u64, 1, 2, 3, 7, 64, 257] {
            let mut memory = GuestMemory::new(0x1000, 0x4000).unwrap();
            let mut values: Vec<i32> = (0..count as i32).map(|i| (i * 7919 + 13) % 101 - 50).collect();
            for (i, v) in values.iter().enumerate() { memory.write_u32(0x1000 + i as u64 * 4, *v as u32).unwrap(); }
            qsort(&mut memory, 0x1000, count, 4, &mut int_compare).unwrap();
            values.sort();
            for (i, v) in values.iter().enumerate() {
                assert_eq!(memory.read_u32(0x1000 + i as u64 * 4).unwrap() as i32, *v);
            }
            if let Some(&wanted) = values.get(values.len() / 2) {
                memory.write_u32(0x3000, wanted as u32).unwrap();
                let hit = bsearch(&mut memory, 0x3000, 0x1000, count, 4, &mut int_compare).unwrap();
                assert_ne!(hit, 0);
                assert_eq!(memory.read_u32(hit).unwrap() as i32, wanted);
            }
            memory.write_u32(0x3000, 1000).unwrap();
            assert_eq!(bsearch(&mut memory, 0x3000, 0x1000, count, 4, &mut int_compare).unwrap(), 0);
        }
    }

    #[test]
    fn sorts_wide_records_by_their_first_field_and_propagates_comparator_errors() {
        let mut memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        for (i, key) in [5u32, 1, 4, 2, 3].iter().enumerate() {
            memory.write_u32(0x1000 + i as u64 * 16, *key).unwrap();
            memory.write_u32(0x1000 + i as u64 * 16 + 12, *key * 100).unwrap();
        }
        qsort(&mut memory, 0x1000, 5, 16, &mut int_compare).unwrap();
        for i in 0..5u64 {
            assert_eq!(memory.read_u32(0x1000 + i * 16).unwrap() as u64, i + 1);
            assert_eq!(memory.read_u32(0x1000 + i * 16 + 12).unwrap() as u64, (i + 1) * 100, "payload moves with key");
        }
        let mut failing = |_: &mut GuestMemory, _: u64, _: u64| -> Result<i32, String> { Err("guest fault".into()) };
        assert!(qsort(&mut memory, 0x1000, 5, 16, &mut failing).is_err());
    }
}
