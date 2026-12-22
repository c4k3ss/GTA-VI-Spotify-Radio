// SPDX-License-Identifier: MIT
//! Read-only UI pause observation for Xbox Series 1.0.2.1.
//!
//! Game-layout facts checked directly in the executable:
//! - RVA 0x4ec8b50 loads the UI manager from RVA 0x999abd8.
//! - RVA 0x119a790 supplies its directory/count and the two keys below.
//! - RVA 0x6e640 resolves a key to the object stored at entry +8.
//! - RVA 0x4e236a0 uses accessor +0x28; accessor 0x4df8430 returns object +0x18.
//! - RVA 0x4e236cf reads state +0x22 from that result; 0x4e236f0 tests >=2.
//!
//! This implementation snapshots the directory and checks both observations
//! for consistency. It neither calls the game's lookup nor reproduces its
//! binary-search implementation. Unknown/changing memory is not an unpause.

const IMAGE_BYTES: usize = 0x0b06_d000;
const IMAGE_TIMESTAMP: u32 = 1_794_606_036;
const MANAGER_SLOT: usize = 0x0999_abd8;
const APP_KEYS: [u32; 2] = [0x8646_b488, 0x01c4_6ad2];
const ACCESSOR_RVA: usize = 0x04df_8430;
const RECORD_BYTES: usize = 16;
const MAX_RECORDS: usize = 1024;

// File-derived instruction checks for this one build, not a cross-build resolver.
const CODE_CHECKS: &[(usize, &[u8])] = &[
    (0x04ec_8b50, &[0x48, 0x8b, 0x05, 0x81, 0x20, 0xad, 0x04, 0xc3]),
    (0x0119_a798, &[0x41, 0xb8, 0x88, 0xb4, 0x46, 0x86]),
    (0x0119_a7be, &[0x41, 0xb8, 0xd2, 0x6a, 0xc4, 0x01]),
    (0x04df_8430, &[0x48, 0x8d, 0x41, 0x18, 0xc3]),
    (0x04e2_36f0, &[0x80, 0xf9, 0x02, 0x0f, 0x93, 0xc0, 0xc3]),
];

fn bytes<const N: usize>(read: &impl Fn(usize, &mut [u8]) -> bool, at: usize) -> Option<[u8; N]> {
    at.checked_add(N)?;
    let mut result = [0; N];
    read(at, &mut result).then_some(result)
}

fn pointer(read: &impl Fn(usize, &mut [u8]) -> bool, at: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(bytes(read, at)?)).ok().filter(|p| *p > 0x10000)
}

#[derive(Debug, PartialEq, Eq)]
pub enum BuildError {
    Base,
    Size { observed: usize },
    Timestamp { observed: u32 },
    ImageOverflow,
    CheckRange { offset: usize },
    CheckUnreadable { offset: usize },
    CheckMismatch { offset: usize },
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Base => write!(f, "image base is zero"),
            Self::Size { observed } => write!(f, "image size {observed:#x}, expected {IMAGE_BYTES:#x}"),
            Self::Timestamp { observed } => write!(f, "PE timestamp {observed}, expected {IMAGE_TIMESTAMP}"),
            Self::ImageOverflow => write!(f, "image address range overflows"),
            Self::CheckRange { offset } => write!(f, "instruction check RVA {offset:#x} outside image"),
            Self::CheckUnreadable { offset } => write!(f, "instruction check RVA {offset:#x} unreadable"),
            Self::CheckMismatch { offset } => write!(f, "instruction check RVA {offset:#x} mismatched"),
        }
    }
}

pub fn image_matches(
    base: usize, size: usize, timestamp: u32,
    read: &impl Fn(usize, &mut [u8]) -> bool,
) -> Result<(), BuildError> {
    if base == 0 { return Err(BuildError::Base); }
    if size != IMAGE_BYTES { return Err(BuildError::Size { observed: size }); }
    if timestamp != IMAGE_TIMESTAMP { return Err(BuildError::Timestamp { observed: timestamp }); }
    base.checked_add(size).ok_or(BuildError::ImageOverflow)?;
    for &(offset, expected) in CODE_CHECKS {
        if offset.checked_add(expected.len()).is_none_or(|end| end > size) {
            return Err(BuildError::CheckRange { offset });
        }
        let mut observed = vec![0; expected.len()];
        if !read(base + offset, &mut observed) { return Err(BuildError::CheckUnreadable { offset }); }
        if observed != expected { return Err(BuildError::CheckMismatch { offset }); }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Directory {
    manager: usize,
    records: usize,
    count: usize,
}

fn directory(base: usize, read: &impl Fn(usize, &mut [u8]) -> bool) -> Option<Directory> {
    let manager = pointer(read, base.checked_add(MANAGER_SLOT)?)?;
    let header: [u8; 10] = bytes(read, manager.checked_add(0x20)?)?;
    let records = usize::try_from(u64::from_le_bytes(header[..8].try_into().ok()?)).ok()?;
    let count = usize::from(u16::from_le_bytes(header[8..].try_into().ok()?));
    if records <= 0x10000 || !(1..=MAX_RECORDS).contains(&count) { return None; }
    records.checked_add(count.checked_mul(RECORD_BYTES)?)?;
    Some(Directory { manager, records, count })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AppObservation {
    object: usize,
    vtable: usize,
    phase: u8,
}

fn app(
    object: usize, base: usize, read: &impl Fn(usize, &mut [u8]) -> bool,
) -> Option<AppObservation> {
    let vtable = pointer(read, object)?;
    let method = pointer(read, vtable.checked_add(0x28)?)?;
    if method != base.checked_add(ACCESSOR_RVA)? { return None; }
    let phase = bytes::<1>(read, object.checked_add(0x3a)?)?[0];
    Some(AppObservation { object, vtable, phase })
}

pub fn observe(base: usize, read: &impl Fn(usize, &mut [u8]) -> bool) -> Option<bool> {
    let catalog = directory(base, read)?;
    let mut index = vec![0; catalog.count * RECORD_BYTES];
    if !read(catalog.records, &mut index) { return None; }

    let mut observed = [None; APP_KEYS.len()];
    for record in index.chunks_exact(RECORD_BYTES) {
        let key = u32::from_le_bytes(record[..4].try_into().ok()?);
        if let Some(slot) = APP_KEYS.iter().position(|candidate| *candidate == key) {
            // A duplicate target key is ambiguous; don't pick an arbitrary object.
            if observed[slot].is_some() { return None; }
            let object = usize::try_from(u64::from_le_bytes(record[8..].try_into().ok()?)).ok()?;
            observed[slot] = Some(app(object, base, read)?);
        }
    }

    // Re-read the relevant states and the exact directory bytes. No cached heap
    // pointer is retained between ticks; replacement or transition asks for a retry.
    for previous in observed.iter().flatten() {
        if app(previous.object, base, read)? != *previous { return None; }
    }
    let mut confirmation = vec![0; index.len()];
    if !read(catalog.records, &mut confirmation) || confirmation != index
        || directory(base, read)? != catalog { return None; }
    Some(observed.iter().flatten().any(|entry| entry.phase >= 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::BTreeMap};

    const BASE: usize = 0x1000_0000;
    const OWNER: usize = 0x2000_0000;
    const TABLE: usize = 0x3000_0000;
    const OBJECTS: [usize; 2] = [0x4000_0000, 0x4000_1000];
    const VTABLE: usize = 0x5000_0000;

    struct Fixture(BTreeMap<usize, u8>);
    impl Fixture {
        fn put(&mut self, at: usize, data: &[u8]) {
            self.0.extend(data.iter().enumerate().map(|(i, b)| (at + i, *b)));
        }
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            for (i, byte) in out.iter_mut().enumerate() {
                let Some(value) = at.checked_add(i).and_then(|a| self.0.get(&a)) else { return false; };
                *byte = *value;
            }
            true
        }
        fn new(phases: [u8; 2]) -> Self {
            let mut f = Self(BTreeMap::new());
            f.put(BASE + MANAGER_SLOT, &(OWNER as u64).to_le_bytes());
            f.put(OWNER + 0x20, &(TABLE as u64).to_le_bytes());
            f.put(OWNER + 0x28, &2u16.to_le_bytes());
            // Intentionally unsorted: the implementation doesn't borrow the
            // game's search routine or require a sorted table to find a key.
            for i in 0..2 {
                let mut row = [0; RECORD_BYTES];
                row[..4].copy_from_slice(&APP_KEYS[i].to_le_bytes());
                row[8..].copy_from_slice(&(OBJECTS[i] as u64).to_le_bytes());
                f.put(TABLE + i * RECORD_BYTES, &row);
                f.put(OBJECTS[i], &(VTABLE as u64).to_le_bytes());
                f.put(OBJECTS[i] + 0x3a, &[phases[i]]);
            }
            f.put(VTABLE + 0x28, &((BASE + ACCESSOR_RVA) as u64).to_le_bytes());
            for &(offset, expected) in CODE_CHECKS { f.put(BASE + offset, expected); }
            f
        }
    }

    #[test]
    fn menu_and_map_states_are_combined() {
        for (phases, expected) in [([0, 1], false), ([2, 0], true), ([0, 2], true), ([3, 2], true)] {
            let f = Fixture::new(phases);
            assert_eq!(observe(BASE, &|a, b| f.read(a, b)), Some(expected));
        }
    }
    #[test]
    fn absent_apps_are_not_active_and_duplicate_targets_are_unknown() {
        let mut f = Fixture::new([2, 2]);
        f.put(TABLE, &123u32.to_le_bytes());
        f.put(TABLE + RECORD_BYTES, &124u32.to_le_bytes());
        assert_eq!(observe(BASE, &|a, b| f.read(a, b)), Some(false));
        f.put(TABLE, &APP_KEYS[0].to_le_bytes());
        f.put(TABLE + RECORD_BYTES, &APP_KEYS[0].to_le_bytes());
        assert_eq!(observe(BASE, &|a, b| f.read(a, b)), None);
    }
    #[test]
    fn missing_or_wrong_object_memory_is_unknown() {
        let mut f = Fixture::new([0, 2]);
        f.0.remove(&(OBJECTS[1] + 0x3a));
        assert_eq!(observe(BASE, &|a, b| f.read(a, b)), None);
        let mut f = Fixture::new([0, 2]);
        f.put(VTABLE + 0x28, &1u64.to_le_bytes());
        assert_eq!(observe(BASE, &|a, b| f.read(a, b)), None);
    }
    #[test]
    fn rejects_invalid_counts_and_address_overflow() {
        for n in [0u16, MAX_RECORDS as u16 + 1] {
            let mut f = Fixture::new([0, 0]);
            f.put(OWNER + 0x28, &n.to_le_bytes());
            assert_eq!(observe(BASE, &|a, b| f.read(a, b)), None);
        }
        let mut f = Fixture::new([0, 0]);
        f.put(OWNER + 0x20, &(u64::MAX - 1).to_le_bytes());
        assert_eq!(observe(BASE, &|a, b| f.read(a, b)), None);
    }
    #[test]
    fn changing_directory_or_phase_is_not_an_unpause() {
        let f = Fixture::new([2, 0]);
        let phase_reads = Cell::new(0);
        assert_eq!(observe(BASE, &|a, b| {
            if a == OBJECTS[0] + 0x3a {
                phase_reads.set(phase_reads.get() + 1);
                if phase_reads.get() > 1 { b.fill(0); return true; }
            }
            f.read(a, b)
        }), None);
        let table_reads = Cell::new(0);
        assert_eq!(observe(BASE, &|a, b| {
            let ok = f.read(a, b);
            if a == TABLE {
                table_reads.set(table_reads.get() + 1);
                if table_reads.get() > 1 { b[0] ^= 1; }
            }
            ok
        }), None);
    }
    #[test]
    fn build_identity_and_instruction_checks_are_required() {
        let mut f = Fixture::new([0, 0]);
        assert_eq!(image_matches(BASE, IMAGE_BYTES, IMAGE_TIMESTAMP, &|a, b| f.read(a, b)), Ok(()));
        assert_eq!(image_matches(BASE, IMAGE_BYTES, 0, &|a, b| f.read(a, b)),
                   Err(BuildError::Timestamp { observed: 0 }));
        assert_eq!(image_matches(BASE, IMAGE_BYTES - 1, IMAGE_TIMESTAMP, &|a, b| f.read(a, b)),
                   Err(BuildError::Size { observed: IMAGE_BYTES - 1 }));
        f.put(BASE + CODE_CHECKS[0].0, &[0]);
        assert_eq!(image_matches(BASE, IMAGE_BYTES, IMAGE_TIMESTAMP, &|a, b| f.read(a, b)),
                   Err(BuildError::CheckMismatch { offset: CODE_CHECKS[0].0 }));
    }

    #[test]
    fn unreadable_instruction_check_is_distinct_from_mismatch() {
        let mut f = Fixture::new([0, 0]);
        let offset = CODE_CHECKS[2].0;
        f.0.remove(&(BASE + offset));
        assert_eq!(image_matches(BASE, IMAGE_BYTES, IMAGE_TIMESTAMP, &|a, b| f.read(a, b)),
                   Err(BuildError::CheckUnreadable { offset }));
    }

    #[test]
    fn failed_or_partial_reads_never_produce_a_snapshot() {
        let f = Fixture::new([0, 0]);
        for target in [BASE + MANAGER_SLOT, OWNER + 0x20, TABLE, OBJECTS[0], VTABLE + 0x28, OBJECTS[1] + 0x3a] {
            assert_eq!(observe(BASE, &|a, b| {
                if a == target {
                    // Model an OS read that copied only part of the requested data.
                    let partial = b.len().saturating_sub(1);
                    f.read(a, &mut b[..partial]);
                    return false;
                }
                f.read(a, b)
            }), None);
        }
    }

    #[test]
    fn invalid_image_range_is_rejected_without_reading() {
        let never = |_: usize, _: &mut [u8]| panic!("invalid image must not be read");
        assert_eq!(image_matches(0, IMAGE_BYTES, IMAGE_TIMESTAMP, &never), Err(BuildError::Base));
        assert_eq!(image_matches(usize::MAX, IMAGE_BYTES, IMAGE_TIMESTAMP, &never),
                   Err(BuildError::ImageOverflow));
    }
}
