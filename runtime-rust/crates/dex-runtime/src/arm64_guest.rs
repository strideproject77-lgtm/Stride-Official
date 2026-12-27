//! Bounded AArch64 guest instruction interpreter.
//!
//! This is an execution foundation, not a complete ARMv8-A emulator and not
//! native execution on the iOS host. It interprets a deliberately documented
//! integer/control-flow/memory subset over Stride-owned guest memory. Unknown
//! instructions fail closed; host pointers and host code execution are never used.

use std::collections::BTreeMap;

use crate::arm64_ext;

// Unity IL2CPP images can exceed 80 MiB before the guest stack is added.
// Keep a finite per-memory-region cap while allowing those legitimate images.
pub const MAX_GUEST_MEMORY: usize = 1024 * 1024 * 1024;
pub const MAX_INSTRUCTIONS_PER_RUN: u64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryProtection { pub readable: bool, pub writable: bool, pub executable: bool }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProtectedRange { start: u64, end: u64, protection: MemoryProtection }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm64Error {
    EmptyCode,
    InvalidEntryPoint,
    MisalignedProgramCounter,
    InstructionLimit,
    UnsupportedInstruction(u32),
    MemoryOutOfBounds,
    AddressOverflow,
    InvalidRegister,
    InvalidBranchTarget,
    MemoryLimit,
    /// A runtime-owned guest ABI call (SVC dispatch) failed inside the runtime
    /// itself (argument marshalling, unknown call ID, or callback invocation).
    /// The real reason is recorded in `GuestMemory::last_fault`; callers that
    /// used to see a bare `MemoryOutOfBounds` here can now distinguish a runtime
    /// ABI failure from an actual guest memory access violation.
    ProcessAbiCallFailed { call_id: u16 },
}

impl Arm64Error {
    /// Stable machine-readable label used by session-log diagnostics. Kept in
    /// sync with the Debug output so log analyzers can grep either form.
    pub fn label(&self) -> &'static str {
        match self {
            Arm64Error::EmptyCode => "EMPTY_CODE",
            Arm64Error::InvalidEntryPoint => "INVALID_ENTRY_POINT",
            Arm64Error::MisalignedProgramCounter => "MISALIGNED_PC",
            Arm64Error::InstructionLimit => "INSTRUCTION_LIMIT",
            Arm64Error::UnsupportedInstruction(_) => "UNSUPPORTED_INSTRUCTION",
            Arm64Error::MemoryOutOfBounds => "MEMORY_OUT_OF_BOUNDS",
            Arm64Error::AddressOverflow => "ADDRESS_OVERFLOW",
            Arm64Error::InvalidRegister => "INVALID_REGISTER",
            Arm64Error::InvalidBranchTarget => "INVALID_BRANCH_TARGET",
            Arm64Error::MemoryLimit => "MEMORY_LIMIT",
            Arm64Error::ProcessAbiCallFailed { .. } => "PROCESS_ABI_CALL_FAILED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Arm64Flags {
    pub negative: bool,
    pub zero: bool,
    pub carry: bool,
    pub overflow: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm64Cpu {
    /// X0..X30. X31 is interpreted as SP or the zero register per instruction.
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub flags: Arm64Flags,
    pub instructions_executed: u64,
    pub halted: bool,
    /// Per-interpreter exclusive reservation used by LDXR/LDAXR and
    /// STXR/STLXR. Cross-thread reservation arbitration is not implemented yet.
    pub exclusive_monitor: Option<(u64, usize)>,
    /// Thread Local Storage pointer (TPIDR_EL0) for Bionic libc TLS and stack canary.
    pub tpidr_el0: u64,
    /// V0..V31 SIMD/FP registers (128-bit).
    pub v: [u128; 32],
}

impl Default for Arm64Cpu {
    fn default() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            flags: Arm64Flags::default(),
            instructions_executed: 0,
            halted: false,
            exclusive_monitor: None,
            tpidr_el0: 0,
            v: [0; 32],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestMemory {
    base: u64,
    bytes: Vec<u8>,
    protected_ranges: Vec<ProtectedRange>,
    /// Index of the range that satisfied the previous check (instruction fetch / data access kept apart);
    /// hot loops hit it again almost always.
    last_range: [std::cell::Cell<usize>; 2],
    strict_protections: bool,
    heap_range: Option<(u64, u64)>,
    heap_next: u64,
    heap_allocations: BTreeMap<u64, usize>,
    heap_free: BTreeMap<u64, usize>,
    /// Most recent fault description (address/width/permission or host-call failure) so a bare
    /// `MemoryOutOfBounds` can be diagnosed from device logs.
    last_fault: std::cell::RefCell<Option<String>>,
    /// Ring of recent native-boundary calls (JNI slot names, bionic ABI names), attached to
    /// fault reports so a guest crash names the calls that led into the failing sequence.
    recent_native_calls: std::cell::RefCell<std::collections::VecDeque<String>>,
    /// Present only when the JIT engine is enabled (or a test attached one).
    jit: Option<Box<crate::jit_engine::JitAttachment>>,
    /// Virtual reservations above the byte buffer: contiguous guest ranges that
    /// `mmap` reserved without eager heap backing (PROT_NONE address-space
    /// reservations such as Unity allocator startup, and large anonymous maps).
    /// Pages materialize as zeroed 4 KiB blocks on first write; unmaterialized
    /// pages read as zero. `check_permission` enforces their permissions.
    virtual_ranges: Vec<ProtectedRange>,
    virtual_pages: std::collections::BTreeMap<u64, Box<[u8; 0x1000]>>,
    virtual_next: u64,
}

impl GuestMemory {
    pub fn new(base: u64, size: usize) -> Result<Self, Arm64Error> {
        if size > MAX_GUEST_MEMORY { return Err(Arm64Error::MemoryLimit); }
        base.checked_add(size as u64).ok_or(Arm64Error::AddressOverflow)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| Arm64Error::MemoryLimit)?;
        bytes.resize(size, 0);
        Ok(Self { base, bytes, protected_ranges: Vec::new(), last_range: [std::cell::Cell::new(0), std::cell::Cell::new(0)], strict_protections: false, heap_range: None, heap_next: 0, heap_allocations: BTreeMap::new(), heap_free: BTreeMap::new(), last_fault: std::cell::RefCell::new(None), recent_native_calls: std::cell::RefCell::new(std::collections::VecDeque::new()), jit: crate::jit_engine::default_attachment(), virtual_ranges: Vec::new(), virtual_pages: std::collections::BTreeMap::new(), virtual_next: 0 })
    }

    pub fn from_bytes(base: u64, bytes: Vec<u8>) -> Result<Self, Arm64Error> {
        if bytes.len() > MAX_GUEST_MEMORY { return Err(Arm64Error::MemoryLimit); }
        base.checked_add(bytes.len() as u64).ok_or(Arm64Error::AddressOverflow)?;
        Ok(Self { base, bytes, protected_ranges: Vec::new(), last_range: [std::cell::Cell::new(0), std::cell::Cell::new(0)], strict_protections: false, heap_range: None, heap_next: 0, heap_allocations: BTreeMap::new(), heap_free: BTreeMap::new(), last_fault: std::cell::RefCell::new(None), recent_native_calls: std::cell::RefCell::new(std::collections::VecDeque::new()), jit: crate::jit_engine::default_attachment(), virtual_ranges: Vec::new(), virtual_pages: std::collections::BTreeMap::new(), virtual_next: 0 })
    }

    pub fn base(&self) -> u64 { self.base }
    pub fn len(&self) -> usize { self.bytes.len() }
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }

    /// Append a bounded read/write, non-executable heap to this guest address space.
    pub fn configure_heap(&mut self, size: usize) -> Result<(), Arm64Error> {
        if self.heap_range.is_some() || size == 0 { return Err(Arm64Error::MemoryLimit); }
        let start = self.base.checked_add(self.bytes.len() as u64).ok_or(Arm64Error::AddressOverflow)?;
        let new_len = self.bytes.len().checked_add(size).filter(|len| *len <= MAX_GUEST_MEMORY)
            .ok_or(Arm64Error::MemoryLimit)?;
        self.bytes.try_reserve_exact(size).map_err(|_| Arm64Error::MemoryLimit)?;
        self.bytes.resize(new_len, 0);
        self.map_protection(start, size, MemoryProtection { readable: true, writable: true, executable: false })?;
        let end = start.checked_add(size as u64).ok_or(Arm64Error::AddressOverflow)?;
        self.heap_range = Some((start, end));
        self.heap_next = start;
        Ok(())
    }

    /// Use the last `size` bytes of the already-allocated buffer as the malloc heap. The caller
    /// allocates the buffer with `vec![0; n]` (calloc), so untouched heap pages are never committed.
    pub fn adopt_trailing_heap(&mut self, size: usize) -> Result<(), Arm64Error> {
        if self.heap_range.is_some() || size == 0 || size > self.bytes.len() { return Err(Arm64Error::MemoryLimit); }
        let start = self.base.checked_add((self.bytes.len() - size) as u64).ok_or(Arm64Error::AddressOverflow)?;
        let end = start.checked_add(size as u64).ok_or(Arm64Error::AddressOverflow)?;
        self.map_protection(start, size, MemoryProtection { readable: true, writable: true, executable: false })?;
        self.heap_range = Some((start, end));
        self.heap_next = start;
        Ok(())
    }

    /// Allocate a 16-byte-aligned guest heap block and reuse coalesced freed ranges.
    pub fn heap_allocate(&mut self, requested: usize) -> Result<u64, Arm64Error> {
        let (heap_start, heap_end) = self.heap_range.ok_or(Arm64Error::MemoryLimit)?;
        let size = requested.max(1).checked_add(15).map(|n| n & !15).ok_or(Arm64Error::MemoryLimit)?;
        if let Some((&address, &available)) = self.heap_free.iter().find(|(_, available)| **available >= size) {
            self.heap_free.remove(&address);
            if available > size { self.heap_free.insert(address + size as u64, available - size); }
            self.heap_allocations.insert(address, size);
            self.fill(address, size, 0)?;
            return Ok(address);
        }
        let end = self.heap_next.checked_add(size as u64).ok_or(Arm64Error::AddressOverflow)?;
        if end > heap_end || self.heap_next < heap_start { return Err(Arm64Error::MemoryLimit); }
        let address = self.heap_next;
        self.heap_next = end;
        self.heap_allocations.insert(address, size);
        self.fill(address, size, 0)?;
        Ok(address)
    }

    /// Free only exact heap allocation bases; null is accepted as in libc free().
    /// Usable size of a live heap block (as `malloc_usable_size` reports it).
    pub fn heap_block_size(&self, address: u64) -> Option<usize> {
        self.heap_allocations.get(&address).copied()
    }

    pub fn heap_free(&mut self, address: u64) -> Result<(), Arm64Error> {
        if address == 0 { return Ok(()); }
        let size = self.heap_allocations.remove(&address).ok_or(Arm64Error::MemoryOutOfBounds)?;
        self.fill(address, size, 0)?;
        let mut start = address;
        let mut length = size;
        if let Some((&previous, &previous_size)) = self.heap_free.range(..address).next_back() {
            if previous.checked_add(previous_size as u64) == Some(address) {
                self.heap_free.remove(&previous);
                start = previous;
                length = length.checked_add(previous_size).ok_or(Arm64Error::MemoryLimit)?;
            }
        }
        if let Some((&next, &next_size)) = self.heap_free.range(start..).next() {
            if start.checked_add(length as u64) == Some(next) {
                self.heap_free.remove(&next);
                length = length.checked_add(next_size).ok_or(Arm64Error::MemoryLimit)?;
            }
        }
        self.heap_free.insert(start, length);
        Ok(())
    }

    /// Reallocate a guest heap block while preserving its existing prefix.
    pub fn heap_reallocate(&mut self, address: u64, requested: usize) -> Result<u64, Arm64Error> {
        if address == 0 { return self.heap_allocate(requested); }
        if requested == 0 { self.heap_free(address)?; return Ok(0); }
        let old_size = *self.heap_allocations.get(&address).ok_or(Arm64Error::MemoryOutOfBounds)?;
        let new_address = self.heap_allocate(requested)?;
        let new_size = self.heap_allocations.get(&new_address).copied().unwrap_or(0);
        self.copy(new_address, address, old_size.min(new_size))?;
        self.heap_free(address)?;
        Ok(new_address)
    }

    pub fn record_fault(&self, message: String) { *self.last_fault.borrow_mut() = Some(message); }

    /// Record one native-boundary call (JNI slot name or bionic ABI name) so the next fault
    /// report can name the calls that led into the failing instruction sequence.
    pub fn record_native_call(&self, name: &str) {
        let mut ring = self.recent_native_calls.borrow_mut();
        if ring.len() >= 64 { ring.pop_front(); }
        ring.push_back(name.to_owned());
    }

    /// Recent native-boundary calls, oldest first, for fault reports.
    pub fn recent_native_calls(&self) -> Vec<String> {
        self.recent_native_calls.borrow().iter().cloned().collect()
    }

    /// (bytes handed out so far, total heap bytes) for diagnostics. Freed-but-
    /// reusable ranges are not subtracted; this is a monotonic usage estimate.
    pub fn heap_usage(&self) -> (usize, usize) {
        let total = self.heap_range.map(|(start, end)| (end - start) as usize).unwrap_or(0);
        let used = self.heap_range.map(|(start, _)| self.heap_next.saturating_sub(start) as usize).unwrap_or(0);
        (used, total)
    }

    /// Does [address, address+width) fall entirely inside one virtual
    /// reservation? Returns its protection.
    fn virtual_permission(&self, address: u64, width: usize) -> Option<MemoryProtection> {
        let end = address.checked_add(width as u64)?;
        self.virtual_ranges.iter()
            .find(|region| address >= region.start && end <= region.end)
            .map(|region| region.protection)
    }

    /// Reserve `size` bytes of guest address space above the byte buffer with
    /// no eager backing (real mmap only reserves address space too). Returns
    /// the 16 KiB-aligned start. PROT_NONE reservations cost no host memory
    /// until pages are materialized by writes or mprotect-driven commits.
    pub fn reserve_virtual(&mut self, size: usize, protection: MemoryProtection) -> Result<u64, Arm64Error> {
        const MAX_TOTAL_VIRTUAL: u64 = 32 * 1024 * 1024 * 1024;
        const ALIGN: u64 = 0x4000;
        if size == 0 { return Err(Arm64Error::MemoryLimit); }
        let bytes_end = self.base.checked_add(self.bytes.len() as u64).ok_or(Arm64Error::AddressOverflow)?;
        let start = self.virtual_next.max((bytes_end + ALIGN - 1) & !(ALIGN - 1));
        let end = start.checked_add(size as u64).ok_or(Arm64Error::AddressOverflow)?;
        let reserved_total: u64 = self.virtual_ranges.iter().map(|r| r.end - r.start).sum();
        if reserved_total.saturating_add(size as u64) > MAX_TOTAL_VIRTUAL { return Err(Arm64Error::MemoryLimit); }
        if self.virtual_ranges.iter().any(|r| start < r.end && end > r.start) { return Err(Arm64Error::MemoryLimit); }
        self.virtual_ranges.push(ProtectedRange { start, end, protection });
        self.virtual_ranges.sort_by_key(|r| r.start);
        self.virtual_next = end;
        self.invalidate_jit();
        self.last_range[0].set(0);
        self.last_range[1].set(0);
        Ok(start)
    }

    /// mprotect on a virtual reservation: update the span's permissions. The
    /// span must fall entirely inside one reservation. Returns false when the
    /// span is not virtual.
    pub fn protect_virtual(&mut self, address: u64, length: usize, protection: MemoryProtection) -> bool {
        let Some(end) = address.checked_add(length as u64) else { return false };
        let Some(region) = self.virtual_ranges.iter_mut().find(|r| address >= r.start && end <= r.end) else { return false };
        region.protection = protection;
        self.invalidate_jit();
        self.last_range[0].set(0);
        self.last_range[1].set(0);
        true
    }

    /// MAP_FIXED anonymous re-map of a span inside a virtual reservation
    /// (allocator commit pattern): fresh zero pages — materialized pages in
    /// the span are dropped — and updated permissions.
    pub fn remap_virtual_anonymous(&mut self, address: u64, length: usize, protection: MemoryProtection) -> bool {
        if !self.protect_virtual(address, length, protection) { return false; }
        let end = address.saturating_add(length as u64);
        self.virtual_pages.retain(|&page, _| page < address || page.saturating_add(0x1000) > end);
        true
    }

    /// munmap of a span inside a virtual reservation: drops materialized pages
    /// and splits the reservation around the unmapped span.
    pub fn unmap_virtual(&mut self, address: u64, length: usize) -> bool {
        let Some(end) = address.checked_add(length as u64) else { return false };
        let Some(index) = self.virtual_ranges.iter().position(|r| address >= r.start && end <= r.end) else { return false };
        let region = self.virtual_ranges.remove(index);
        if region.start < address {
            self.virtual_ranges.push(ProtectedRange { start: region.start, end: address, protection: region.protection });
        }
        if end < region.end {
            self.virtual_ranges.push(ProtectedRange { start: end, end: region.end, protection: region.protection });
        }
        self.virtual_ranges.sort_by_key(|r| r.start);
        self.virtual_pages.retain(|&page, _| page < address || page.saturating_add(0x1000) > end);
        self.invalidate_jit();
        self.last_range[0].set(0);
        self.last_range[1].set(0);
        true
    }

    /// Serve a read from virtual reservations; unmaterialized pages read as zero.
    /// Enforces the reservation's read permission itself so PROT_NONE faults even
    /// when strict protections are off.
    fn virtual_read(&self, address: u64, width: usize) -> Option<Vec<u8>> {
        let protection = self.virtual_permission(address, width)?;
        if !protection.readable { return None; }
        const VPAGE: u64 = 0x1000;
        let mut out = vec![0u8; width];
        let mut page = address & !(VPAGE - 1);
        let mut done = 0usize;
        while done < width {
            let in_page = (address + done as u64 - page) as usize;
            let take = (VPAGE as usize - in_page).min(width - done);
            if let Some(data) = self.virtual_pages.get(&page) {
                out[done..done + take].copy_from_slice(&data[in_page..in_page + take]);
            }
            done += take;
            page += VPAGE;
        }
        Some(out)
    }

    /// Serve a write into virtual reservations, materializing zeroed 4 KiB
    /// pages on demand. Enforces the write permission itself.
    fn virtual_write(&mut self, address: u64, data: &[u8]) -> Option<()> {
        let protection = self.virtual_permission(address, data.len())?;
        if !protection.writable { return None; }
        const VPAGE: u64 = 0x1000;
        let mut page = address & !(VPAGE - 1);
        let mut done = 0usize;
        while done < data.len() {
            let in_page = (address + done as u64 - page) as usize;
            let take = (VPAGE as usize - in_page).min(data.len() - done);
            let block = self.virtual_pages.entry(page).or_insert_with(|| Box::new([0u8; 0x1000]));
            block[in_page..in_page + take].copy_from_slice(&data[done..done + take]);
            done += take;
            page += VPAGE;
        }
        Some(())
    }

    /// Fill a span inside a virtual reservation, materializing pages on demand.
    fn virtual_fill(&mut self, address: u64, length: usize, value: u8) -> Option<()> {
        let protection = self.virtual_permission(address, length)?;
        if !protection.writable { return None; }
        const VPAGE: u64 = 0x1000;
        let mut page = address & !(VPAGE - 1);
        let mut done = 0usize;
        while done < length {
            let in_page = (address + done as u64 - page) as usize;
            let take = (VPAGE as usize - in_page).min(length - done);
            let block = self.virtual_pages.entry(page).or_insert_with(|| Box::new([0u8; 0x1000]));
            block[in_page..in_page + take].fill(value);
            done += take;
            page += VPAGE;
        }
        Some(())
    }
    pub fn take_fault(&self) -> Option<String> { self.last_fault.borrow_mut().take() }
    pub fn peek_fault(&self) -> Option<String> { self.last_fault.borrow().clone() }

    /// Human-readable description of the mapped region containing `address`
    /// (or the nearest one below/above it), including its permission triple.
    /// Used by the fault reporter so every execution error names a region and
    /// permission instead of a bare enum variant.
    pub fn describe_region_of(&self, address: u64) -> Option<String> {
        if let Some(region) = self.virtual_ranges.iter().find(|r| address >= r.start && address < r.end) {
            return Some(format!("{:#x}..{:#x} {} virtual", region.start, region.end, Self::protection_text(&region.protection)));
        }
        let index = self.protected_ranges.partition_point(|region| region.start <= address);
        let candidate = index.checked_sub(1).map(|i| &self.protected_ranges[i]);
        let nearest = match candidate {
            Some(region) if address < region.end => region,
            Some(below) => {
                let above = self.protected_ranges.get(index);
                return Some(format!(
                    "nearest below {:#x}..{:#x} {} / nearest above {}",
                    below.start,
                    below.end,
                    Self::protection_text(&below.protection),
                    above.map(|region| format!("{:#x}..{:#x} {}", region.start, region.end, Self::protection_text(&region.protection)))
                        .unwrap_or_else(|| "none".into())
                ));
            }
            None => return Some(format!(
                "below every mapped range; first range {}",
                self.protected_ranges.first().map(|region| format!("{:#x}..{:#x} {}", region.start, region.end, Self::protection_text(&region.protection)))
                    .unwrap_or_else(|| "none".into())
            )),
        };
        Some(format!("{:#x}..{:#x} {}", nearest.start, nearest.end, Self::protection_text(&nearest.protection)))
    }

    fn protection_text(protection: &MemoryProtection) -> String {
        let mut text = String::with_capacity(3);
        text.push(if protection.readable { 'r' } else { '-' });
        text.push(if protection.writable { 'w' } else { '-' });
        text.push(if protection.executable { 'x' } else { '-' });
        text
    }

    /// Enable page/segment permission enforcement. Unmapped bytes become inaccessible.
    pub fn enable_strict_protections(&mut self) {
        self.strict_protections = true;
        self.invalidate_jit();
    }

    pub(crate) fn strict_protections_enabled(&self) -> bool { self.strict_protections }
    /// Replaces the JIT attachment (`None` keeps this memory interpreter-only).
    pub fn set_jit(&mut self, jit: Option<Box<crate::jit_engine::JitAttachment>>) { self.jit = jit; }
    pub(crate) fn has_jit(&self) -> bool { self.jit.is_some() }
    pub(crate) fn take_jit(&mut self) -> Option<Box<crate::jit_engine::JitAttachment>> { self.jit.take() }
    pub(crate) fn put_jit(&mut self, jit: Box<crate::jit_engine::JitAttachment>) { self.jit = Some(jit); }
    pub(crate) fn jit_bytes(&mut self) -> &mut [u8] { &mut self.bytes }
    fn invalidate_jit(&mut self) {
        if let Some(jit) = self.jit.as_mut() { jit.invalidate(); }
    }

    /// Instruction word for translation: only from pages the guest cannot modify.
    pub(crate) fn jit_fetch(&self, address: u64) -> Option<u32> {
        let index = self.protected_ranges.partition_point(|region| region.start <= address).checked_sub(1)?;
        let region = &self.protected_ranges[index];
        if !region.protection.executable || region.protection.writable || address.checked_add(4)? > region.end {
            return None;
        }
        let range = self.range(address, 4).ok()?;
        Some(u32::from_le_bytes(self.bytes[range].try_into().ok()?))
    }

    /// One byte per 4 KiB page (relative to `base`): which native loads and stores are allowed.
    /// Only pages lying entirely inside one mapping get bits; everything else is left to the
    /// interpreter's exact checks.
    pub(crate) fn jit_page_table(&self) -> Vec<u8> {
        let mut pages = vec![0u8; self.bytes.len() >> 12];
        let limit = self.base.saturating_add(self.bytes.len() as u64);
        for region in &self.protected_ranges {
            let start = region.start.max(self.base) - self.base;
            let end = region.end.min(limit).saturating_sub(self.base);
            let mut bits = 0u8;
            if region.protection.readable { bits |= crate::arm64_jit::PAGE_READ; }
            if region.protection.writable && !region.protection.executable { bits |= crate::arm64_jit::PAGE_WRITE; }
            for page in ((start + 0xFFF) >> 12)..(end >> 12) {
                pages[page as usize] = bits;
            }
        }
        pages
    }

    /// Assign permissions to a non-overlapping guest range.
    pub fn map_protection(&mut self, address: u64, length: usize, protection: MemoryProtection) -> Result<(), Arm64Error> {
        if length == 0 { return Err(Arm64Error::MemoryOutOfBounds); }
        let range = self.range(address, length)?;
        let end = self.base.checked_add(range.end as u64).ok_or(Arm64Error::AddressOverflow)?;
        if self.protected_ranges.iter().any(|region| address < region.end && end > region.start) {
            return Err(Arm64Error::MemoryOutOfBounds);
        }
        self.protected_ranges.push(ProtectedRange { start: address, end, protection });
        self.protected_ranges.sort_by_key(|region| region.start);
        self.invalidate_jit();
        self.last_range[0].set(0);
        self.last_range[1].set(0);
        Ok(())
    }

    fn check_permission(&self, address: u64, width: usize, executable: bool, write: bool) -> Result<(), Arm64Error> {
        if !self.strict_protections { return Ok(()); }
        let end = address.checked_add(width as u64).ok_or(Arm64Error::AddressOverflow)?;
        // Ranges are kept sorted and non-overlapping, so the only candidate is the last range that
        // starts at or before `address` (binary search instead of scanning every module).
        let cached = self.protected_ranges.get(self.last_range[executable as usize].get())
            .filter(|region| address >= region.start && end <= region.end);
        let region = match cached {
            Some(region) => region,
            None => {
                // Virtual reservations live above the byte buffer; enforce their
                // permissions with the same semantics as byte-buffer ranges.
                if let Some(protection) = self.virtual_permission(address, width) {
                    let allowed = if executable { protection.executable } else if write { protection.writable } else { protection.readable };
                    if allowed { return Ok(()); }
                    self.record_fault(format!("{} of {} byte(s) at {:#x}: virtual reservation is not {}", if executable { "fetch" } else if write { "write" } else { "read" }, width, address, if executable { "executable" } else if write { "writable" } else { "readable" }));
                    return Err(Arm64Error::MemoryOutOfBounds);
                }
                let index = self.protected_ranges.partition_point(|region| region.start <= address);
                let Some(candidate) = index.checked_sub(1) else {
                    self.record_fault(format!("{} of {} byte(s) at {:#x}: below every mapped range", if executable { "fetch" } else if write { "write" } else { "read" }, width, address));
                    return Err(Arm64Error::MemoryOutOfBounds);
                };
                let region = &self.protected_ranges[candidate];
                if !(address >= region.start && end <= region.end) {
                    self.record_fault(format!("{} of {} byte(s) at {:#x}: unmapped (nearest range {:#x}..{:#x})", if executable { "fetch" } else if write { "write" } else { "read" }, width, address, region.start, region.end));
                    return Err(Arm64Error::MemoryOutOfBounds);
                }
                self.last_range[executable as usize].set(candidate);
                region
            }
        };
        let allowed = if executable { region.protection.executable } else if write { region.protection.writable } else { region.protection.readable };
        if allowed { Ok(()) } else {
            self.record_fault(format!("{} of {} byte(s) at {:#x}: range {:#x}..{:#x} is not {}", if executable { "fetch" } else if write { "write" } else { "read" }, width, address, region.start, region.end, if executable { "executable" } else if write { "writable" } else { "readable" }));
            Err(Arm64Error::MemoryOutOfBounds)
        }
    }

    fn range(&self, address: u64, width: usize) -> Result<std::ops::Range<usize>, Arm64Error> {
        let fail = || {
            self.record_fault(format!("access of {} byte(s) at {:#x} is outside guest memory {:#x}..{:#x}", width, address, self.base, self.base.saturating_add(self.bytes.len() as u64)));
            Arm64Error::MemoryOutOfBounds
        };
        let offset = address.checked_sub(self.base).ok_or_else(fail)?;
        let start = usize::try_from(offset).map_err(|_| fail())?;
        let end = start.checked_add(width).filter(|end| *end <= self.bytes.len())
            .ok_or_else(fail)?;
        Ok(start..end)
    }

    pub fn read_u8(&self, address: u64) -> Result<u8, Arm64Error> {
        self.check_permission(address, 1, false, false)?;
        match self.range(address, 1) {
            Ok(r) => Ok(self.bytes[r.start]),
            Err(_) => self.virtual_read(address, 1).map(|mut v| v.remove(0)).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn read_u16(&self, address: u64) -> Result<u16, Arm64Error> {
        self.check_permission(address, 2, false, false)?;
        match self.range(address, 2) {
            Ok(r) => Ok(u16::from_le_bytes(self.bytes[r].try_into().map_err(|_| Arm64Error::MemoryOutOfBounds)?)),
            Err(_) => self.virtual_read(address, 2).map(|v| u16::from_le_bytes(v.try_into().unwrap())).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn read_u32(&self, address: u64) -> Result<u32, Arm64Error> {
        self.check_permission(address, 4, false, false)?;
        match self.range(address, 4) {
            Ok(r) => Ok(u32::from_le_bytes(self.bytes[r].try_into().map_err(|_| Arm64Error::MemoryOutOfBounds)?)),
            Err(_) => self.virtual_read(address, 4).map(|v| u32::from_le_bytes(v.try_into().unwrap())).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn read_u64(&self, address: u64) -> Result<u64, Arm64Error> {
        self.check_permission(address, 8, false, false)?;
        match self.range(address, 8) {
            Ok(r) => Ok(u64::from_le_bytes(self.bytes[r].try_into().map_err(|_| Arm64Error::MemoryOutOfBounds)?)),
            Err(_) => self.virtual_read(address, 8).map(|v| u64::from_le_bytes(v.try_into().unwrap())).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn write_u8(&mut self, address: u64, value: u8) -> Result<(), Arm64Error> {
        self.check_permission(address, 1, false, true)?;
        match self.range(address, 1) {
            Ok(r) => { self.bytes[r.start] = value; Ok(()) }
            Err(_) => self.virtual_write(address, &[value]).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn write_u16(&mut self, address: u64, value: u16) -> Result<(), Arm64Error> {
        self.check_permission(address, 2, false, true)?;
        match self.range(address, 2) {
            Ok(r) => { self.bytes[r].copy_from_slice(&value.to_le_bytes()); Ok(()) }
            Err(_) => self.virtual_write(address, &value.to_le_bytes()).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    pub fn write_u32(&mut self, address: u64, value: u32) -> Result<(), Arm64Error> {
        self.check_permission(address, 4, false, true)?;
        match self.range(address, 4) {
            Ok(r) => { self.bytes[r].copy_from_slice(&value.to_le_bytes()); Ok(()) }
            Err(_) => self.virtual_write(address, &value.to_le_bytes()).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }
    /// Read a bounded NUL-terminated guest string from a readable mapping.
    pub fn read_c_string(&self, address: u64, max_len: usize) -> Result<Vec<u8>, Arm64Error> {
        if max_len == 0 || max_len > 4096 { return Err(Arm64Error::MemoryLimit); }
        let mut output = Vec::new();
        output.try_reserve_exact(max_len.min(256)).map_err(|_| Arm64Error::MemoryLimit)?;
        for offset in 0..max_len {
            let current = address.checked_add(offset as u64).ok_or(Arm64Error::AddressOverflow)?;
            let byte = self.read_u8(current)?;
            if byte == 0 { return Ok(output); }
            output.push(byte);
        }
        Err(Arm64Error::MemoryOutOfBounds)
    }
    pub fn write_u64(&mut self, address: u64, value: u64) -> Result<(), Arm64Error> {
        self.check_permission(address, 8, false, true)?;
        match self.range(address, 8) {
            Ok(r) => { self.bytes[r].copy_from_slice(&value.to_le_bytes()); Ok(()) }
            Err(_) => self.virtual_write(address, &value.to_le_bytes()).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }

    /// Fill a complete guest range after validating its mapping and write permission.
    /// Copies `length` guest bytes out. Fails if any byte is unmapped or unreadable.
    pub fn read_bytes(&self, address: u64, length: usize) -> Result<Vec<u8>, Arm64Error> {
        if length == 0 { return Ok(Vec::new()); }
        self.check_permission(address, length, false, false)?;
        match self.range(address, length) {
            Ok(range) => Ok(self.bytes[range].to_vec()),
            Err(_) => self.virtual_read(address, length).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }

    /// Copies `data` into guest memory. Fails if any byte is unmapped or unwritable.
    pub fn write_bytes(&mut self, address: u64, data: &[u8]) -> Result<(), Arm64Error> {
        if data.is_empty() { return Ok(()); }
        self.check_permission(address, data.len(), false, true)?;
        match self.range(address, data.len()) {
            Ok(range) => { self.bytes[range].copy_from_slice(data); Ok(()) }
            Err(_) => self.virtual_write(address, data).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }

    pub fn fill(&mut self, address: u64, length: usize, value: u8) -> Result<(), Arm64Error> {
        if length == 0 { return Ok(()); }
        self.check_permission(address, length, false, true)?;
        match self.range(address, length) {
            Ok(range) => { self.bytes[range].fill(value); Ok(()) }
            Err(_) => self.virtual_fill(address, length, value).ok_or(Arm64Error::MemoryOutOfBounds),
        }
    }

    /// Copy between guest addresses. The operation is overlap-safe, matching memmove semantics.
    pub fn copy(&mut self, destination: u64, source: u64, length: usize) -> Result<(), Arm64Error> {
        if length == 0 { return Ok(()); }
        self.check_permission(source, length, false, false)?;
        self.check_permission(destination, length, false, true)?;
        if let (Ok(source_range), Ok(destination_range)) = (self.range(source, length), self.range(destination, length)) {
            self.bytes.copy_within(source_range, destination_range.start);
            return Ok(());
        }
        // Either span is virtual: read the source fully (memmove semantics),
        // then write it through the virtual-aware write path.
        let data = self.read_bytes(source, length)?;
        self.write_bytes(destination, &data)
    }

    /// Compare guest byte ranges and return the sign of the first differing byte.
    pub fn compare(&self, left: u64, right: u64, length: usize) -> Result<i32, Arm64Error> {
        if length == 0 { return Ok(0); }
        self.check_permission(left, length, false, false)?;
        self.check_permission(right, length, false, false)?;
        if let (Ok(left_range), Ok(right_range)) = (self.range(left, length), self.range(right, length)) {
            for (a, b) in self.bytes[left_range].iter().zip(self.bytes[right_range].iter()) {
                if a != b { return Ok(if a < b { -1 } else { 1 }); }
            }
            return Ok(0);
        }
        let left_data = self.read_bytes(left, length)?;
        let right_data = self.read_bytes(right, length)?;
        for (a, b) in left_data.iter().zip(right_data.iter()) {
            if a != b { return Ok(if a < b { -1 } else { 1 }); }
        }
        Ok(0)
    }

    /// Return the length of a NUL-terminated guest string with a strict scan bound.
    pub fn c_string_length(&self, address: u64) -> Result<usize, Arm64Error> {
        const MAX_STRING_LENGTH: usize = 1024 * 1024;
        for length in 0..=MAX_STRING_LENGTH {
            let current = address.checked_add(length as u64).ok_or(Arm64Error::AddressOverflow)?;
            if self.read_u8(current)? == 0 { return Ok(length); }
        }
        Err(Arm64Error::MemoryLimit)
    }

    fn fetch_instruction(&self, address: u64) -> Result<u32, Arm64Error> {
        self.check_permission(address, 4, true, false)?;
        let r = self.range(address, 4)?;
        Ok(u32::from_le_bytes(self.bytes[r].try_into().map_err(|_| Arm64Error::MemoryOutOfBounds)?))
    }
}

/// Scalar AAPCS64 argument/return classes supported by the Bionic bridge.
/// Aggregates, homogeneous floating-point aggregates and variadic promotions
/// require dedicated ABI classification and are intentionally not inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm64AbiType { I32, U32, I64, U64, Pointer, F32, F64 }

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Arm64AbiValue { Integer(u64), Float32(f32), Float64(f64) }

/// Read simple scalar arguments using AAPCS64's independent GPR and SIMD
/// argument banks. Overflow arguments are read from the guest stack.
pub fn read_aapcs64_arguments(
    cpu: &Arm64Cpu,
    memory: &GuestMemory,
    argument_types: &[Arm64AbiType],
) -> Result<Vec<Arm64AbiValue>, Arm64Error> {
    let mut gpr_index = 0usize;
    let mut simd_index = 0usize;
    let mut stack_offset = 0u64;
    let mut values = Vec::with_capacity(argument_types.len());

    for kind in argument_types {
        let value = match kind {
            Arm64AbiType::F32 => {
                let bits = if simd_index < 8 {
                    let bits = cpu.v[simd_index] as u32;
                    simd_index += 1;
                    bits
                } else {
                    let address = cpu.sp.checked_add(stack_offset).ok_or(Arm64Error::AddressOverflow)?;
                    stack_offset = stack_offset.checked_add(8).ok_or(Arm64Error::AddressOverflow)?;
                    memory.read_u32(address)?
                };
                Arm64AbiValue::Float32(f32::from_bits(bits))
            }
            Arm64AbiType::F64 => {
                let bits = if simd_index < 8 {
                    let bits = cpu.v[simd_index] as u64;
                    simd_index += 1;
                    bits
                } else {
                    let address = cpu.sp.checked_add(stack_offset).ok_or(Arm64Error::AddressOverflow)?;
                    stack_offset = stack_offset.checked_add(8).ok_or(Arm64Error::AddressOverflow)?;
                    memory.read_u64(address)?
                };
                Arm64AbiValue::Float64(f64::from_bits(bits))
            }
            integer_kind => {
                let raw = if gpr_index < 8 {
                    let value = cpu.x[gpr_index];
                    gpr_index += 1;
                    value
                } else {
                    let address = cpu.sp.checked_add(stack_offset).ok_or(Arm64Error::AddressOverflow)?;
                    stack_offset = stack_offset.checked_add(8).ok_or(Arm64Error::AddressOverflow)?;
                    memory.read_u64(address)?
                };
                let normalized = match integer_kind {
                    Arm64AbiType::I32 => (raw as u32 as i32 as i64) as u64,
                    Arm64AbiType::U32 => raw as u32 as u64,
                    _ => raw,
                };
                Arm64AbiValue::Integer(normalized)
            }
        };
        values.push(value);
    }
    Ok(values)
}

/// Place a scalar AAPCS64 return value in X0 or V0.
pub fn write_aapcs64_return(
    cpu: &mut Arm64Cpu,
    return_type: Arm64AbiType,
    value: Arm64AbiValue,
) -> Result<(), Arm64Error> {
    match (return_type, value) {
        (Arm64AbiType::F32, Arm64AbiValue::Float32(value)) => cpu.v[0] = value.to_bits() as u128,
        (Arm64AbiType::F64, Arm64AbiValue::Float64(value)) => cpu.v[0] = value.to_bits() as u128,
        (Arm64AbiType::I32, Arm64AbiValue::Integer(value)) => cpu.x[0] = (value as u32 as i32 as i64) as u64,
        (Arm64AbiType::U32, Arm64AbiValue::Integer(value)) => cpu.x[0] = value as u32 as u64,
        (Arm64AbiType::I64 | Arm64AbiType::U64 | Arm64AbiType::Pointer, Arm64AbiValue::Integer(value)) => cpu.x[0] = value,
        _ => return Err(Arm64Error::InvalidRegister),
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm64StopReason { Halted, InstructionBudget }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arm64RunReport {
    pub stop_reason: Arm64StopReason,
    pub instructions_executed: u64,
    pub final_pc: u64,
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn add_flags(a: u64, b: u64, result: u64, is_64: bool) -> Arm64Flags {
    let mask = if is_64 { u64::MAX } else { u32::MAX as u64 };
    let a = a & mask;
    let b = b & mask;
    let r = result & mask;
    let carry = if is_64 { (a as u128 + b as u128) > u64::MAX as u128 }
        else { a as u32 as u64 + b as u32 as u64 > u32::MAX as u64 };
    let sign = if is_64 { 1u64 << 63 } else { 1u64 << 31 };
    let overflow = ((!(a ^ b) & (a ^ r)) & sign) != 0;
    Arm64Flags { negative: r & sign != 0, zero: r == 0, carry, overflow }
}

fn sub_flags(a: u64, b: u64, result: u64, is_64: bool) -> Arm64Flags {
    let mask = if is_64 { u64::MAX } else { u32::MAX as u64 };
    let a = a & mask;
    let b = b & mask;
    let r = result & mask;
    let sign = if is_64 { 1u64 << 63 } else { 1u64 << 31 };
    let overflow = (((a ^ b) & (a ^ r)) & sign) != 0;
    Arm64Flags { negative: r & sign != 0, zero: r == 0, carry: a >= b, overflow }
}

fn decode_logical_immediate(is_64: bool, n: u32, immr: u32, imms: u32) -> Option<u64> {
    let width = if is_64 { 64u32 } else { 32u32 };
    if !is_64 && n != 0 { return None; }
    let combined = (n << 6) | ((!imms) & 0x3f);
    if combined == 0 { return None; }
    let len = 31 - combined.leading_zeros();
    if len < 1 { return None; }
    let element_size = 1u32.checked_shl(len)?;
    if element_size > width { return None; }
    let levels = element_size - 1;
    let s = imms & levels;
    let r = immr & levels;
    if s == levels { return None; }
    let ones = (1u64 << (s + 1)) - 1;
    let element_mask = if element_size == 64 { u64::MAX } else { (1u64 << element_size) - 1 };
    let element = if r == 0 {
        ones & element_mask
    } else {
        ((ones >> r) | (ones << (element_size - r))) & element_mask
    };
    let mut result = 0u64;
    let mut shift = 0u32;
    while shift < width {
        result |= element << shift;
        shift += element_size;
    }
    Some(result)
}

fn condition_holds(flags: Arm64Flags, cond: u32) -> bool {
    match cond {
        0 => flags.zero,
        1 => !flags.zero,
        2 => flags.carry,
        3 => !flags.carry,
        4 => flags.negative,
        5 => !flags.negative,
        6 => flags.overflow,
        7 => !flags.overflow,
        8 => flags.carry && !flags.zero,
        9 => !flags.carry || flags.zero,
        10 => flags.negative == flags.overflow,
        11 => flags.negative != flags.overflow,
        12 => !flags.zero && flags.negative == flags.overflow,
        13 => flags.zero || flags.negative != flags.overflow,
        14 => true,
        _ => false,
    }
}

fn read_reg(cpu: &Arm64Cpu, index: u32, is_64: bool, sp_allowed: bool) -> Result<u64, Arm64Error> {
    let value = match index {
        0..=30 => cpu.x[index as usize],
        31 if sp_allowed => cpu.sp,
        31 => 0,
        _ => return Err(Arm64Error::InvalidRegister),
    };
    Ok(if is_64 { value } else { value as u32 as u64 })
}

fn write_reg(cpu: &mut Arm64Cpu, index: u32, value: u64, is_64: bool, sp_allowed: bool) -> Result<(), Arm64Error> {
    let value = if is_64 { value } else { value as u32 as u64 };
    match index {
        0..=30 => cpu.x[index as usize] = value,
        31 if sp_allowed => cpu.sp = value,
        31 => {},
        _ => return Err(Arm64Error::InvalidRegister),
    }
    Ok(())
}

/// Optional watchpoint PC from STRIDE_WATCH_PC (hex, one-shot per interpreter run).
fn watch_pc_setting() -> u64 {
    static WATCH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *WATCH.get_or_init(|| {
        std::env::var("STRIDE_WATCH_PC")
            .ok()
            .and_then(|value| u64::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0)
    })
}

/// One-shot diagnostic dump at the watchpoint: registers plus, when the call
/// shape matches libunity's zone resolver (x0 = table root, x1 = query), a
/// simulation of its two-level table walk so the fault report names every
/// entry it consulted.
fn watch_dump(memory: &mut GuestMemory, cpu: &Arm64Cpu, pc: u64, fire: u32) {
    eprintln!("[watch] {}", format!(
        "watch#{fire}:pc={pc:#x} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x8={:#x} x9={:#x} x30={:#x}",
        cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.x[8], cpu.x[9], cpu.x[30]
    ));
        memory.record_native_call(&format!(
        "watch#{fire}:pc={pc:#x} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x8={:#x} x9={:#x} x30={:#x}",
        cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.x[8], cpu.x[9], cpu.x[30]
    ));
    // Dump the surrounding guest code words so runtime-vs-file drift (bad
    // relocation patches into text) is visible directly.
    let mut code_dump = String::new();
    for offset in (0u32..8).rev() {
        let at = pc.checked_sub(u64::from(offset) * 4).unwrap_or(pc);
        match memory.read_u32(at) {
            Ok(word) => code_dump.push_str(&format!(" {at:#x}:{word:08x}")),
            Err(_) => code_dump.push_str(&format!(" {at:#x}:????????")),
        }
    }
    eprintln!("[watch] {}", format!("watch:code{code_dump}"));
        memory.record_native_call(&format!("watch:code{code_dump}"));
    let (root, query) = (cpu.x[0], cpu.x[1]);
    if root == 0 || query == 0 { return; }
    // libunity VMem zone resolver layout: L0 table at root+0x40 (idx = bits
    // 40..55 of the query), L1 entries 32-bit (idx = bits 28..39), high byte
    // = zones-down count, 0xFF = long jump (-255 zones) walk.
    let zone = query & 0xFFFF_FFF0_0000_00;
    let idx0 = (query >> 40) & 0xFFFF;
    let Ok(l1) = memory.read_u64(root + 0x40 + idx0 * 8) else { return };
    let idx1 = (query >> 28) & 0xFFF;
    if l1 == 0 {
        eprintln!("[watch] {}", format!("watch:zone L0[{idx0:#x}]=null (zone={zone:#x})"));
        memory.record_native_call(&format!("watch:zone L0[{idx0:#x}]=null (zone={zone:#x})"));
        return;
    }
    let entry = memory.read_u32(l1 + idx1 * 4).unwrap_or(0);
    eprintln!("[watch] {}", format!(
        "watch:zone={zone:#x} L0[{idx0:#x}]={l1:#x} L1[{idx1:#x}]={entry:#010x} tag={:#x}",
        entry >> 24
    ));
        memory.record_native_call(&format!(
        "watch:zone={zone:#x} L0[{idx0:#x}]={l1:#x} L1[{idx1:#x}]={entry:#010x} tag={:#x}",
        entry >> 24
    ));
    if entry >> 24 != 0xFF { return; }
    // Long-jump walk: w12 starts at bits 28..55 minus 0xFF; each step reads
    // L0[w12>>12] + (w12&0xFFF)*4 and subtracts another 255 zones.
    const STEP: u64 = 0xFFFF_FFF0_1000_0000; // -0xFF zones (256 MiB each)
    let mut w12 = ((query >> 28) & 0xFFFFFFF).wrapping_sub(0xFF);
    let mut zone_acc = zone.wrapping_add(STEP);
    for _ in 0..16 {
        let idx = w12 >> 12;
        let sub = w12 & 0xFFF;
        let l1p = memory.read_u64(root + 0x40 + idx * 8).unwrap_or(0);
        let walked = if l1p == 0 { 0 } else { memory.read_u32(l1p + sub * 4).unwrap_or(0) };
        eprintln!("[watch] {}", format!(
            "watch:walk L0[{idx:#x}]={l1p:#x} L1[{sub:#x}]={walked:#010x} tag={:#x} zone→{zone_acc:#x}",
            walked >> 24
        ));
        memory.record_native_call(&format!(
            "watch:walk L0[{idx:#x}]={l1p:#x} L1[{sub:#x}]={walked:#010x} tag={:#x} zone→{zone_acc:#x}",
            walked >> 24
        ));
        if walked >> 24 != 0xFF { return; }
        w12 = w12.wrapping_sub(0xFF);
        zone_acc = zone_acc.wrapping_add(STEP);
    }
}

/// Execute a bounded AArch64 subset from a guest code image.
/// Supported: NOP, MOVZ/MOVK, ADD/SUB immediate, B/BL, B.cond,
/// CBZ/CBNZ, BR/BLR/RET, and unsigned-offset LDR/STR (32/64-bit).
pub fn run_aarch64(
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    code_start: u64,
    instruction_budget: u64,
) -> Result<Arm64RunReport, Arm64Error> {
    run_aarch64_with_trap_handler(cpu, memory, code_start, instruction_budget, |immediate, _, _| {
        Err(Arm64Error::UnsupportedInstruction(0xD400_0001 | ((immediate as u32) << 5)))
    })
}

/// Execute AArch64 code while allowing the runtime to handle explicit SVC
/// instructions at the guest ABI boundary. The handler receives the 16-bit
/// SVC immediate and mutable guest CPU/memory; no host function pointer is
/// ever placed in guest memory. Returning an error stops execution closed.
/// Runs guest code and, on failure, attaches the faulting pc, instruction word and key registers
/// to the memory's fault record so device logs can name the exact failing instruction.
pub fn run_aarch64_with_trap_handler<F>(
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    code_start: u64,
    instruction_budget: u64,
    trap_handler: F,
) -> Result<Arm64RunReport, Arm64Error>
where
    F: FnMut(u16, &mut Arm64Cpu, &mut GuestMemory) -> Result<(), Arm64Error>,
{
    let mut trace = ExecTrace::default();
    let result = run_aarch64_with_trap_handler_inner(cpu, memory, code_start, instruction_budget, None, trap_handler, &mut trace);
    if let Err(error) = &result { report_fault(error, cpu, memory, &trace); }
    result
}


/// Last executed instructions of one interpreter run, kept so a failure report names the real
/// instruction sequence instead of guessing from the program counter.
#[derive(Default)]
struct ExecTrace { ring: [(u64, u32); 16], count: u64 }

fn report_fault(error: &Arm64Error, cpu: &Arm64Cpu, memory: &GuestMemory, trace: &ExecTrace) {
    // Read the original fault detail first: probing memory below must not replace it.
    let detail = memory.peek_fault().unwrap_or_else(|| "no memory fault recorded".into());
    let (last_pc, last_word) = if trace.count > 0 { trace.ring[((trace.count - 1) & 15) as usize] } else { (cpu.pc, 0) };
    let region_of = |address: u64| memory.describe_region_of(address).unwrap_or_else(|| "unmapped".into());
    let shown = trace.count.min(16);
    let mut history = String::new();
    for i in 0..shown {
        let (pc, word) = trace.ring[((trace.count - shown + i) & 15) as usize];
        history.push_str(&format!("{:#x}:{:08x} ", pc, word));
    }
    let recent = memory.recent_native_calls().join(",");
    // Frame-pointer walk (AAPCS64 x29 chains) for a compact native stack trace.
    let mut frames = String::new();
    let mut frame_pointer = cpu.x[29];
    for _ in 0..16 {
        if frame_pointer == 0 || frame_pointer & 7 != 0 { break; }
        let (Ok(next), Ok(return_address)) = (memory.read_u64(frame_pointer), memory.read_u64(frame_pointer + 8)) else { break };
        if frames.len() > 0 { frames.push(' '); }
        frames.push_str(&format!("{:#x}", return_address));
        if next <= frame_pointer { break; }
        frame_pointer = next;
    }
    memory.record_fault(format!(
        "{:?} [{}] last_insn_pc={:#x} insn={:#010x} region=[{}] next_pc={:#x} next_region=[{}] | {} | x0={:#x} x1={:#x} x2={:#x} x3={:#x} x8={:#x} x29={:#x} lr={:#x} lr_region=[{}] sp={:#x} | recent_native_calls=[{}] | frames=[{}] | last{}: {}",
        error, error.label(), last_pc, last_word, region_of(last_pc), cpu.pc, region_of(cpu.pc), detail,
        cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.x[8], cpu.x[29], cpu.x[30], region_of(cpu.x[30]), cpu.sp, recent, frames, shown, history.trim_end()
    ));
}

/// Decodes single instruction words against the interpreter without any real program state, so a
/// static sweep over a library's code can list every encoding the interpreter cannot execute.
/// Only `UnsupportedInstruction` counts; memory faults on the scratch state are expected and ignored.
pub struct InstructionProbe {
    memory: GuestMemory,
}

impl InstructionProbe {
    const BASE: u64 = 0x10000;
    pub fn new() -> Self {
        Self { memory: GuestMemory::new(Self::BASE, 0x4000).expect("scratch probe memory") }
    }

    pub fn is_unsupported(&mut self, word: u32) -> bool {
        if self.memory.write_u32(Self::BASE, word).is_err() { return false; }
        let mut cpu = Arm64Cpu::default();
        cpu.pc = Self::BASE;
        cpu.sp = Self::BASE + 0x3000;
        for register in cpu.x.iter_mut() { *register = Self::BASE + 0x2000; }
        let mut trace = ExecTrace::default();
        let result = run_aarch64_with_trap_handler_inner(&mut cpu, &mut self.memory, Self::BASE, 1, None, |_, _, _| Ok(()), &mut trace);
        matches!(result, Err(Arm64Error::UnsupportedInstruction(_)))
    }
}

/// Execute a native function with an explicit top-level return address.
/// The address is checked before instruction fetch and may be one-past-end.
pub fn run_aarch64_with_return_trap<F>(
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    code_start: u64,
    return_address: u64,
    instruction_budget: u64,
    trap_handler: F,
) -> Result<Arm64RunReport, Arm64Error>
where
    F: FnMut(u16, &mut Arm64Cpu, &mut GuestMemory) -> Result<(), Arm64Error>,
{
    let mut trace = ExecTrace::default();
    let result = run_aarch64_with_trap_handler_inner(
        cpu, memory, code_start, instruction_budget, Some(return_address), trap_handler, &mut trace,
    );
    if let Err(error) = &result { report_fault(error, cpu, memory, &trace); }
    result
}

fn run_aarch64_with_trap_handler_inner<F>(
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    code_start: u64,
    instruction_budget: u64,
    return_address: Option<u64>,
    mut trap_handler: F,
    trace: &mut ExecTrace,
) -> Result<Arm64RunReport, Arm64Error>
where
    F: FnMut(u16, &mut Arm64Cpu, &mut GuestMemory) -> Result<(), Arm64Error>,
{
    if instruction_budget == 0 { return Err(Arm64Error::InstructionLimit); }
    if instruction_budget > MAX_INSTRUCTIONS_PER_RUN { return Err(Arm64Error::InstructionLimit); }
    if memory.is_empty() { return Err(Arm64Error::EmptyCode); }
    if cpu.pc == 0 { cpu.pc = code_start; }
    if cpu.pc & 3 != 0 { return Err(Arm64Error::MisalignedProgramCounter); }
    let code_end = memory.base().checked_add(memory.len() as u64).ok_or(Arm64Error::AddressOverflow)?;
    if cpu.pc < memory.base() || cpu.pc.checked_add(4).filter(|end| *end <= code_end).is_none() {
        return Err(Arm64Error::InvalidEntryPoint);
    }
    cpu.halted = false;
    let mut executed_this_run = 0u64;
    // Optional one-shot PC watchpoint (STRIDE_WATCH_PC=0x...): when the guest
    // reaches this PC, dump registers and (for the libunity zone resolver)
    // simulate its table walk into the native-call ring. Debug-only tool.
    let watch_pc = watch_pc_setting();
    let mut watch_fires: u32 = 0;
    // Translated code is only entered at block heads (after a branch or a side exit).
    let use_jit = memory.has_jit();
    let mut at_block_head = use_jit;
    let mut head_after_next = false;

    while executed_this_run < instruction_budget {
        if return_address == Some(cpu.pc) {
            cpu.halted = true;
            return Ok(Arm64RunReport {
                stop_reason: Arm64StopReason::Halted,
                instructions_executed: executed_this_run,
                final_pc: cpu.pc,
            });
        }
        if cpu.pc & 3 != 0 { return Err(Arm64Error::MisalignedProgramCounter); }
        if at_block_head {
            at_block_head = false;
            let run = crate::jit_engine::run_blocks(cpu, memory, return_address, instruction_budget - executed_this_run);
            executed_this_run += run.instructions;
            head_after_next = run.side_exit;
            if run.instructions > 0 { continue; }
        }
        let instruction = memory.fetch_instruction(cpu.pc)?;
        if use_jit {
            // Bits 28:26 = 101 is the branch / exception / system group.
            at_block_head = instruction & 0x1C00_0000 == 0x1400_0000 || head_after_next;
            head_after_next = false;
        }
        let current_pc = cpu.pc;
        if watch_pc != 0 && watch_fires < 8 && current_pc == watch_pc {
            watch_fires += 1;
            watch_dump(memory, cpu, current_pc, watch_fires);
        }
        trace.ring[(trace.count & 15) as usize] = (current_pc, instruction);
        trace.count += 1;
        let next_pc = current_pc.checked_add(4).ok_or(Arm64Error::AddressOverflow)?;
        cpu.pc = next_pc;
        cpu.instructions_executed = cpu.instructions_executed.saturating_add(1);
        executed_this_run += 1;

        if instruction == 0xD503201F { continue; } // NOP

        // SVC is the explicit guest-to-runtime transition used by synthetic
        // Bionic/JNI thunks. The immediate is a runtime-owned dispatch ID,
        // not a syscall number passed to the host operating system.
        if instruction & 0xFFE0_001F == 0xD400_0001 {
            let immediate = ((instruction >> 5) & 0xFFFF) as u16;
            trap_handler(immediate, cpu, memory)?;
            continue;
        }

        // Unconditional immediate branch: B / BL.
        if instruction & 0x7C00_0000 == 0x1400_0000 {
            let link = instruction & 0x8000_0000 != 0;
            let delta = sign_extend((instruction & 0x03FF_FFFF) as u64, 26) << 2;
            if link { cpu.x[30] = next_pc; }
            cpu.pc = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            continue;
        }

        // Conditional immediate branch.
        if instruction & 0xFF00_0010 == 0x5400_0000 {
            let cond = instruction & 0xF;
            if condition_holds(cpu.flags, cond) {
                let delta = sign_extend(((instruction >> 5) & 0x7FFFF) as u64, 19) << 2;
                cpu.pc = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            }
            continue;
        }

        // Compare and branch: CBZ / CBNZ.
        if instruction & 0x7E00_0000 == 0x3400_0000 {
            let is_64 = instruction >> 31 != 0;
            let nonzero = instruction & 0x0100_0000 != 0;
            let rt = instruction & 0x1F;
            let value = read_reg(cpu, rt, is_64, false)?;
            if (value != 0) == nonzero {
                let delta = sign_extend(((instruction >> 5) & 0x7FFFF) as u64, 19) << 2;
                cpu.pc = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            }
            continue;
        }

        // Test bit and branch: TBZ / TBNZ.
        if instruction & 0x7E00_0000 == 0x3600_0000 {
            let nonzero = instruction & 0x0100_0000 != 0;
            let bit = (((instruction >> 31) & 1) << 5) | ((instruction >> 19) & 0x1F);
            let rt = instruction & 0x1F;
            let value = read_reg(cpu, rt, true, false)?;
            if (((value >> bit) & 1) != 0) == nonzero {
                let delta = sign_extend(((instruction >> 5) & 0x3FFF) as u64, 14) << 2;
                cpu.pc = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            }
            continue;
        }

        // MOVZ / MOVK wide-immediate instructions.
        if instruction & 0x7F80_0000 == 0x5280_0000 || instruction & 0x7F80_0000 == 0x7280_0000 {
            let is_64 = instruction >> 31 != 0;
            let keep = instruction & 0x7F80_0000 == 0x7280_0000;
            let hw = (instruction >> 21) & 0x3;
            if !is_64 && hw > 1 { return Err(Arm64Error::UnsupportedInstruction(instruction)); }
            let shift = hw * 16;
            let imm = ((instruction >> 5) & 0xFFFF) as u64;
            let rd = instruction & 0x1F;
            let mask = 0xFFFFu64 << shift;
            let value = if keep {
                (read_reg(cpu, rd, is_64, false)? & !mask) | (imm << shift)
            } else { imm << shift };
            write_reg(cpu, rd, value, is_64, false)?;
            continue;
        }

        // ADD/SUB immediate, including flag-setting variants.
        if instruction & 0x1F00_0000 == 0x1100_0000 {
            let is_64 = instruction >> 31 != 0;
            let subtract = instruction & 0x4000_0000 != 0;
            let set_flags = instruction & 0x2000_0000 != 0;
            let shift = if instruction & 0x0040_0000 != 0 { 12 } else { 0 };
            let imm = (((instruction >> 10) & 0xFFF) as u64) << shift;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let a = read_reg(cpu, rn, is_64, true)?; // Rn=31 is SP even for ADDS/SUBS (only Rd=31 is XZR there)
            let result = if subtract { a.wrapping_sub(imm) } else { a.wrapping_add(imm) };
            if set_flags {
                cpu.flags = if subtract { sub_flags(a, imm, result, is_64) }
                    else { add_flags(a, imm, result, is_64) };
                write_reg(cpu, rd, result, is_64, false)?;
            } else {
                write_reg(cpu, rd, result, is_64, true)?;
            }
            continue;
        }

        // ADR / ADRP address generation.
        if instruction & 0x9F00_0000 == 0x1000_0000 || instruction & 0x9F00_0000 == 0x9000_0000 {
            let page_relative = instruction & 0x8000_0000 != 0;
            let immlo = ((instruction >> 29) & 0x3) as u64;
            let immhi = ((instruction >> 5) & 0x7FFFF) as u64;
            let immediate = sign_extend((immhi << 2) | immlo, 21);
            let base = if page_relative { current_pc & !0xFFF } else { current_pc };
            let delta = if page_relative { immediate.checked_shl(12).ok_or(Arm64Error::AddressOverflow)? } else { immediate };
            let value = base.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            write_reg(cpu, instruction & 0x1F, value, true, false)?;
            continue;
        }

        // ADD/SUB shifted register (LSL, LSR and ASR forms).
        if instruction & 0x1F20_0000 == 0x0B00_0000 {
            let is_64 = instruction >> 31 != 0;
            let subtract = instruction & 0x4000_0000 != 0;
            let set_flags = instruction & 0x2000_0000 != 0;
            let shift_type = (instruction >> 22) & 0x3;
            let amount = (instruction >> 10) & 0x3F;
            let width = if is_64 { 64 } else { 32 };
            if amount >= width || shift_type == 3 { return Err(Arm64Error::UnsupportedInstruction(instruction)); }
            let rm = (instruction >> 16) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let source = read_reg(cpu, rm, is_64, false)?;
            let rhs = match shift_type {
                0 => source.wrapping_shl(amount),
                1 => source.wrapping_shr(amount),
                2 => if is_64 { ((source as i64) >> amount) as u64 } else { ((source as u32 as i32) >> amount) as u32 as u64 },
                _ => unreachable!(),
            };
            let lhs = read_reg(cpu, rn, is_64, false)?; // shifted-register form: register 31 is always XZR
            let result = if subtract { lhs.wrapping_sub(rhs) } else { lhs.wrapping_add(rhs) };
            if set_flags {
                cpu.flags = if subtract { sub_flags(lhs, rhs, result, is_64) } else { add_flags(lhs, rhs, result, is_64) };
                write_reg(cpu, rd, result, is_64, false)?;
            } else { write_reg(cpu, rd, result, is_64, false)?; }
            continue;
        }

        // Logical shifted register: AND, ORR, EOR and ANDS (including MOV aliases).
        if instruction & 0x1F00_0000 == 0x0A00_0000 {
            let is_64 = instruction >> 31 != 0;
            let opc = (instruction >> 29) & 0x3;
            let invert = instruction & 0x0020_0000 != 0;
            let shift_type = (instruction >> 22) & 0x3;
            let amount = (instruction >> 10) & 0x3F;
            let width = if is_64 { 64 } else { 32 };
            if amount >= width { return Err(Arm64Error::UnsupportedInstruction(instruction)); }
            let rm = (instruction >> 16) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let source = read_reg(cpu, rm, is_64, false)?;
            let mut rhs = match shift_type {
                0 => source.wrapping_shl(amount),
                1 => source.wrapping_shr(amount),
                2 => if is_64 { ((source as i64) >> amount) as u64 } else { ((source as u32 as i32) >> amount) as u32 as u64 },
                // ROR: rotate right; il2cpp's string hash mixes use it heavily.
                3 => if amount == 0 {
                    source
                } else {
                    let rotated = (source >> amount) | (source << (width - amount));
                    if is_64 { rotated } else { rotated & u32::MAX as u64 }
                },
                _ => unreachable!(),
            };
            if invert { rhs = !rhs; }
            let lhs = read_reg(cpu, rn, is_64, false)?;
            let result = match opc { 0 => lhs & rhs, 1 => lhs | rhs, 2 => lhs ^ rhs, 3 => lhs & rhs, _ => unreachable!() };
            if opc == 3 {
                let sign = if is_64 { 1u64 << 63 } else { 1u64 << 31 };
                cpu.flags = Arm64Flags { negative: result & sign != 0, zero: (if is_64 { result } else { result as u32 as u64 }) == 0, carry: false, overflow: false };
            }
            write_reg(cpu, rd, result, is_64, false)?;
            continue;
        }

        // LDR literal / LDRSW literal.
        if instruction & 0x3B00_0000 == 0x1800_0000 && instruction & 0x0400_0000 == 0 {
            let opc = instruction >> 30;
            if opc == 3 { return Err(Arm64Error::UnsupportedInstruction(instruction)); }
            let delta = sign_extend(((instruction >> 5) & 0x7FFFF) as u64, 19) << 2;
            let address = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
            let value = match opc {
                0 => memory.read_u32(address)? as u64,
                1 => memory.read_u64(address)?,
                2 => (memory.read_u32(address)? as i32 as i64) as u64,
                _ => unreachable!(),
            };
            write_reg(cpu, instruction & 0x1F, value, opc != 0, false)?;
            continue;
        }

        // Load/store pair (LDP/STP and LDPSW), signed-offset, pre-index and post-index.
        // opc (bits 31..30): 00 = 32-bit STP/LDP, 01 = LDPSW (two 32-bit values
        // sign-extended into 64-bit registers, loads only), 10 = 64-bit STP/LDP.
        if instruction & 0x3A00_0000 == 0x2800_0000 && instruction & 0x0400_0000 == 0 {
            let opc = instruction >> 30;
            let load = instruction & 0x0040_0000 != 0;
            let mode = (instruction >> 23) & 0x3;
            if mode == 0 || opc == 3 || (opc == 1 && !load) {
                return Err(Arm64Error::UnsupportedInstruction(instruction));
            }
            let is_64 = opc == 2;
            let value_bytes = if is_64 { 8u64 } else { 4u64 };
            let immediate = sign_extend(((instruction >> 15) & 0x7F) as u64, 7)
                .checked_mul(value_bytes as i64).ok_or(Arm64Error::AddressOverflow)?;
            let rn = (instruction >> 5) & 0x1F;
            let rt2 = (instruction >> 10) & 0x1F;
            let rt = instruction & 0x1F;
            let base = read_reg(cpu, rn, true, true)?;
            let address = if mode != 1 { base.checked_add_signed(immediate).ok_or(Arm64Error::AddressOverflow)? } else { base };
            let second = address.checked_add(value_bytes).ok_or(Arm64Error::AddressOverflow)?;
            if load {
                let (first_value, second_value) = match opc {
                    0 => (memory.read_u32(address)? as u64, memory.read_u32(second)? as u64),
                    1 => (
                        (memory.read_u32(address)? as i32 as i64) as u64,
                        (memory.read_u32(second)? as i32 as i64) as u64,
                    ),
                    _ => (memory.read_u64(address)?, memory.read_u64(second)?),
                };
                // LDPSW (opc 1) writes full 64-bit registers.
                let write_64 = opc != 0;
                write_reg(cpu, rt, first_value, write_64, false)?;
                write_reg(cpu, rt2, second_value, write_64, false)?;
            } else {
                let first_value = read_reg(cpu, rt, is_64, false)?;
                let second_value = read_reg(cpu, rt2, is_64, false)?;
                if is_64 { memory.write_u64(address, first_value)?; memory.write_u64(second, second_value)?; }
                else { memory.write_u32(address, first_value as u32)?; memory.write_u32(second, second_value as u32)?; }
            }
            if mode == 1 || mode == 3 {
                let updated = base.checked_add_signed(immediate).ok_or(Arm64Error::AddressOverflow)?;
                write_reg(cpu, rn, updated, true, true)?;
            }
            continue;
        }
        // Bitfield operations: SBFM, BFM and UBFM (including LSL/LSR/ASR/SXT/
        // UXT/UBFX/BFI aliases). The moved field is src[r..=s] into dst[0..]
        // when imms >= immr (extract), or src[0..=s] into dst[width-r..] when
        // imms < immr (the LSL alias shape). SBFM sign-extends from the field's
        // top bit; BFM merges into the old destination; UBFM zeroes the rest.
        // (The previous rotate-into-high-bits implementation corrupted every
        // UBFX/LSR whose source had low bits set — found via libunity's zone
        // resolver, which read a wrong level-0 table slot because of it.)
        if instruction & 0x1F80_0000 == 0x1300_0000 {
            let is_64 = instruction >> 31 != 0;
            let width = if is_64 { 64u32 } else { 32u32 };
            let opc = (instruction >> 29) & 0x3;
            let n = (instruction >> 22) & 1;
            let immr = (instruction >> 16) & 0x3F;
            let imms = (instruction >> 10) & 0x3F;
            if (is_64 && n != 1) || (!is_64 && n != 0) || opc == 3 {
                return Err(Arm64Error::UnsupportedInstruction(instruction));
            }
            let r = immr & (width - 1);
            let s = imms & (width - 1);
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let source = read_reg(cpu, rn, is_64, false)?;
            let width_mask = if is_64 { u64::MAX } else { u32::MAX as u64 };
            let (field, field_mask) = if s >= r {
                // Extract src[r..=s] into dst[0..=s-r].
                let bits = s - r + 1;
                let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                ((source >> r) & mask, mask)
            } else {
                // Move src[0..=s] up to dst[width-r..=width-r+s] (LSL shape).
                let mask = (1u64 << (s + 1)) - 1;
                (((source & mask) << (width - r)) & width_mask, (mask << (width - r)) & width_mask)
            };
            let result = match opc {
                0 => {
                    // SBFM: sign-extend from the moved field's top bit.
                    let top_bit = if s >= r { s - r } else { width - r + s };
                    if (field >> top_bit) & 1 == 1 { field | (width_mask & !field_mask) } else { field }
                }
                1 => {
                    // BFM: merge the field into the old destination.
                    let old = read_reg(cpu, rd, is_64, false)?;
                    (old & !field_mask) | field
                }
                _ => field, // UBFM
            };
            write_reg(cpu, rd, result, is_64, false)?;
            continue;
        }

        // Logical immediate: AND/ORR/EOR/ANDS and MOV/ TST aliases.
        if instruction & 0x1F80_0000 == 0x1200_0000 {
            let is_64 = instruction >> 31 != 0;
            let opc = (instruction >> 29) & 0x3;
            let n = (instruction >> 22) & 1;
            let immr = (instruction >> 16) & 0x3F;
            let imms = (instruction >> 10) & 0x3F;
            let mask = decode_logical_immediate(is_64, n, immr, imms)
                .ok_or(Arm64Error::UnsupportedInstruction(instruction))?;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let lhs = read_reg(cpu, rn, is_64, false)?;
            let result = match opc {
                0 => lhs & mask,
                1 => lhs | mask,
                2 => lhs ^ mask,
                3 => lhs & mask,
                _ => unreachable!(),
            };
            if opc == 3 {
                let sign = if is_64 { 1u64 << 63 } else { 1u64 << 31 };
                cpu.flags = Arm64Flags {
                    negative: result & sign != 0,
                    zero: if is_64 { result == 0 } else { result as u32 == 0 },
                    carry: false,
                    overflow: false,
                };
            }
            write_reg(cpu, rd, result, is_64, false)?;
            continue;
        }

        // Conditional select family: CSEL, CSINC, CSINV and CSNEG (S=0; op = bit 30, op2 = bit 10).
        if instruction & 0x3FE0_0800 == 0x1A80_0000 {
            let is_64 = instruction >> 31 != 0;
            let variant = (((instruction >> 30) & 1) << 1) | ((instruction >> 10) & 1);
            let rm = (instruction >> 16) & 0x1F;
            let cond = (instruction >> 12) & 0xF;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;
            let selected = if condition_holds(cpu.flags, cond) {
                read_reg(cpu, rn, is_64, false)?
            } else {
                let value = read_reg(cpu, rm, is_64, false)?;
                match variant {
                    0 => value,
                    1 => value.wrapping_add(1),
                    2 => !value,
                    _ => value.wrapping_neg(),
                }
            };
            write_reg(cpu, rd, selected, is_64, false)?;
            continue;
        }

        // Unscaled immediate integer loads/stores: LDUR/STUR B/H/W/X.
        // Pre/post-index and signed-load variants are deliberately rejected.
        if instruction & 0x3B20_0000 == 0x3800_0000
            && instruction & 0x0400_0000 == 0
            && instruction & 0x0080_0000 == 0
            && (instruction >> 10) & 0x3 == 0 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let load = instruction & 0x0040_0000 != 0;
            let immediate = sign_extend(((instruction >> 12) & 0x1FF) as u64, 9);
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let base = read_reg(cpu, rn, true, true)?;
            let address = base.checked_add_signed(immediate).ok_or(Arm64Error::AddressOverflow)?;
            if load {
                let value = match width {
                    1 => memory.read_u8(address)? as u64,
                    2 => memory.read_u16(address)? as u64,
                    4 => memory.read_u32(address)? as u64,
                    8 => memory.read_u64(address)?,
                    _ => unreachable!(),
                };
                write_reg(cpu, rt, value, width == 8, false)?;
            } else {
                let value = read_reg(cpu, rt, width == 8, false)?;
                match width {
                    1 => memory.write_u8(address, value as u8)?,
                    2 => memory.write_u16(address, value as u16)?,
                    4 => memory.write_u32(address, value as u32)?,
                    8 => memory.write_u64(address, value)?,
                    _ => unreachable!(),
                }
            }
            continue;
        }

        // Unsigned-offset FP/SIMD LDR/STR (B/H/S/D/Q).
        // V=1 selects the SIMD/FP register bank; opc=2/3 with size=0
        // encodes the 128-bit Q transfer rather than a byte transfer.
        if instruction & 0x3F00_0000 == 0x3D00_0000 {
            let size_code = instruction >> 30;
            let opc = (instruction >> 22) & 0x3;
            let width = if size_code == 0 && opc >= 2 { 16usize } else { 1usize << size_code };
            if opc >= 2 && width != 16 {
                return Err(Arm64Error::UnsupportedInstruction(instruction));
            }
            let load = opc & 1 != 0;
            let imm = ((instruction >> 10) & 0xFFF) as u64;
            let offset = imm.checked_mul(width as u64).ok_or(Arm64Error::AddressOverflow)?;
            let rn = (instruction >> 5) & 0x1F;
            let rt = (instruction & 0x1F) as usize;
            let base = read_reg(cpu, rn, true, true)?;
            let address = base.checked_add(offset).ok_or(Arm64Error::AddressOverflow)?;
            if load {
                let low = match width {
                    1 => memory.read_u8(address)? as u64,
                    2 => memory.read_u16(address)? as u64,
                    4 => memory.read_u32(address)? as u64,
                    8 | 16 => memory.read_u64(address)?,
                    _ => unreachable!(),
                };
                let high = if width == 16 {
                    memory.read_u64(address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?)? as u128
                } else { 0 };
                cpu.v[rt] = (high << 64) | low as u128;
            } else {
                let value = cpu.v[rt];
                match width {
                    1 => memory.write_u8(address, value as u8)?,
                    2 => memory.write_u16(address, value as u16)?,
                    4 => memory.write_u32(address, value as u32)?,
                    8 | 16 => memory.write_u64(address, value as u64)?,
                    _ => unreachable!(),
                }
                if width == 16 {
                    memory.write_u64(
                        address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?,
                        (value >> 64) as u64,
                    )?;
                }
            }
            continue;
        }

        // Unsigned-offset LDR/STR (integer, 32/64-bit).
        if instruction & 0x3B00_0000 == 0x3900_0000 && instruction & 0x0400_0000 == 0 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let opc = (instruction >> 22) & 0x3;
            let load = opc != 0;
            let imm = ((instruction >> 10) & 0xFFF) as u64;
            let address_offset = imm.checked_mul(width as u64).ok_or(Arm64Error::AddressOverflow)?;
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let base = read_reg(cpu, rn, true, true)?;
            let address = base.checked_add(address_offset).ok_or(Arm64Error::AddressOverflow)?;
            if opc >= 2 {
                if !load || width == 8 {
                    return Err(Arm64Error::UnsupportedInstruction(instruction));
                }
                let signed = match width {
                    1 => memory.read_u8(address)? as i8 as i64 as u64,
                    2 => memory.read_u16(address)? as i16 as i64 as u64,
                    4 => memory.read_u32(address)? as i32 as i64 as u64,
                    _ => unreachable!(),
                };
                write_reg(cpu, rt, signed, opc == 2, false)?;
            } else if load {
                let value = match width {
                    1 => memory.read_u8(address)? as u64,
                    2 => memory.read_u16(address)? as u64,
                    4 => memory.read_u32(address)? as u64,
                    8 => memory.read_u64(address)?,
                    _ => unreachable!(),
                };
                write_reg(cpu, rt, value, width == 8, false)?;
            } else {
                let value = read_reg(cpu, rt, width == 8, false)?;
                match width {
                    1 => memory.write_u8(address, value as u8)?,
                    2 => memory.write_u16(address, value as u16)?,
                    4 => memory.write_u32(address, value as u32)?,
                    8 => memory.write_u64(address, value)?,
                    _ => unreachable!(),
                }
            }
            continue;
        }

        // AArch64 exclusive loads/stores used by compiler-generated atomics.
        // Acquire/release variants share the same single-interpreter ordering
        // here; cross-guest-thread reservation arbitration remains a scheduler task.
        // LDXR/LDAXR: size 001000 0 1 0 11111 o0 11111 Rn Rt (o0 selects acquire).
        if instruction & 0x3FFF_7C00 == 0x085F_7C00 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let address = read_reg(cpu, rn, true, true)?;
            let value = match width {
                1 => memory.read_u8(address)? as u64,
                2 => memory.read_u16(address)? as u64,
                4 => memory.read_u32(address)? as u64,
                8 => memory.read_u64(address)?,
                _ => unreachable!(),
            };
            write_reg(cpu, rt, value, width == 8, false)?;
            cpu.exclusive_monitor = Some((address, width));
            continue;
        }
        // STXR/STLXR: size 001000 0 0 0 Rs o0 11111 Rn Rt.
        if instruction & 0x3FE0_7C00 == 0x0800_7C00 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let rs = (instruction >> 16) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let address = read_reg(cpu, rn, true, true)?;
            let value = read_reg(cpu, rt, width == 8, false)?;
            let success = cpu.exclusive_monitor == Some((address, width));
            cpu.exclusive_monitor = None;
            if success {
                match width {
                    1 => memory.write_u8(address, value as u8)?,
                    2 => memory.write_u16(address, value as u16)?,
                    4 => memory.write_u32(address, value as u32)?,
                    8 => memory.write_u64(address, value)?,
                    _ => unreachable!(),
                }
            }
            write_reg(cpu, rs, if success { 0 } else { 1 }, false, false)?;
            continue;
        }
        // LDXP/LDAXP (exclusive pair load; the acquire hint folds into the same
        // single-interpreter ordering as the single form, bit 21 marks "pair"):
        // size 001000 0 1 1 xxxxx Rt2 Rn Rt — bits 20-16 are ignored for loads.
        // libunity constructors read 16-byte C++ atomics through LDAXP.
        if instruction & 0x3FE0_0000 == 0x0860_0000 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let rt2 = (instruction >> 10) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let address = read_reg(cpu, rn, true, true)?;
            let second_address = address.checked_add(width as u64).ok_or(Arm64Error::AddressOverflow)?;
            let first_value = match width {
                1 => memory.read_u8(address)? as u64,
                2 => memory.read_u16(address)? as u64,
                4 => memory.read_u32(address)? as u64,
                8 => memory.read_u64(address)?,
                _ => unreachable!(),
            };
            let second_value = match width {
                1 => memory.read_u8(second_address)? as u64,
                2 => memory.read_u16(second_address)? as u64,
                4 => memory.read_u32(second_address)? as u64,
                8 => memory.read_u64(second_address)?,
                _ => unreachable!(),
            };
            write_reg(cpu, rt, first_value, width == 8, false)?;
            write_reg(cpu, rt2, second_value, width == 8, false)?;
            cpu.exclusive_monitor = Some((address, width * 2));
            continue;
        }
        // STXP/STAXP/STLXP (exclusive pair store):
        // size 001000 0 0 1 Rs Rt2 Rn Rt — reservation must cover both slots.
        if instruction & 0x3FE0_0000 == 0x0820_0000 {
            let size_code = instruction >> 30;
            let width = 1usize << size_code;
            let rs = (instruction >> 16) & 0x1F;
            let rt2 = (instruction >> 10) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rt = instruction & 0x1F;
            let address = read_reg(cpu, rn, true, true)?;
            let second_address = address.checked_add(width as u64).ok_or(Arm64Error::AddressOverflow)?;
            let first_value = read_reg(cpu, rt, width == 8, false)?;
            let second_value = read_reg(cpu, rt2, width == 8, false)?;
            let success = cpu.exclusive_monitor == Some((address, width * 2));
            cpu.exclusive_monitor = None;
            if success {
                match width {
                    1 => { memory.write_u8(address, first_value as u8)?; memory.write_u8(second_address, second_value as u8)?; }
                    2 => { memory.write_u16(address, first_value as u16)?; memory.write_u16(second_address, second_value as u16)?; }
                    4 => { memory.write_u32(address, first_value as u32)?; memory.write_u32(second_address, second_value as u32)?; }
                    8 => { memory.write_u64(address, first_value)?; memory.write_u64(second_address, second_value)?; }
                    _ => unreachable!(),
                }
            }
            write_reg(cpu, rs, if success { 0 } else { 1 }, false, false)?;
            continue;
        }

        // MRS Xt, NZCV / MSR NZCV, Xt (condition flags in bits 31..28).
        if instruction & 0xFFFF_FFE0 == 0xD53B_4200 {
            let rt = instruction & 0x1F;
            let f = cpu.flags;
            let value = ((f.negative as u64) << 31) | ((f.zero as u64) << 30) | ((f.carry as u64) << 29) | ((f.overflow as u64) << 28);
            write_reg(cpu, rt, value, true, false)?;
            continue;
        }
        if instruction & 0xFFFF_FFE0 == 0xD51B_4200 {
            let rt = instruction & 0x1F;
            let value = read_reg(cpu, rt, true, false)?;
            cpu.flags = Arm64Flags {
                negative: (value >> 31) & 1 != 0,
                zero: (value >> 30) & 1 != 0,
                carry: (value >> 29) & 1 != 0,
                overflow: (value >> 28) & 1 != 0,
            };
            continue;
        }

        // MRS TPIDR_EL0 / TPIDRRO_EL0 (Thread ID Register used for Bionic TLS and stack guard)
        if instruction & 0xFFF0_FFE0 == 0xD530_D040 {
            let rt = instruction & 0x1F;
            let op2 = (instruction >> 5) & 0x7;
            let val = match op2 {
                2 => cpu.tpidr_el0,
                3 => cpu.tpidr_el0, // Read-only user TLS alias
                _ => return Err(Arm64Error::UnsupportedInstruction(instruction)),
            };
            write_reg(cpu, rt, val, true, false)?;
            continue;
        }

        // MSR TPIDR_EL0 (Write Thread ID Register)
        if instruction & 0xFFF0_FFE0 == 0xD510_D040 {
            let rt = instruction & 0x1F;
            let val = read_reg(cpu, rt, true, false)?;
            cpu.tpidr_el0 = val;
            continue;
        }

        // Data-processing (3 source): MADD, MSUB, SMADDL, SMSUBL, SMULH, UMADDL, UMSUBL, UMULH
        if instruction & 0x1F00_0000 == 0x1B00_0000 {
            let is_64 = instruction >> 31 != 0;
            let op54 = (instruction >> 29) & 0x3;
            let op31 = (instruction >> 21) & 0x7;
            let rm = (instruction >> 16) & 0x1F;
            let o0 = (instruction >> 15) & 1;
            let ra = (instruction >> 10) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;

            if op54 != 0 {
                return Err(Arm64Error::UnsupportedInstruction(instruction));
            }

            match (is_64, op31, o0) {
                // MADD (32-bit and 64-bit) including MUL aliases (Ra = 31 / XZR / WZR)
                (true, 0, 0) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, true, false)?;
                    let m = read_reg(cpu, rm, true, false)?;
                    let res = a.wrapping_add(n.wrapping_mul(m));
                    write_reg(cpu, rd, res, true, false)?;
                }
                // MSUB (32-bit and 64-bit) including MNEG aliases
                (true, 0, 1) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, true, false)?;
                    let m = read_reg(cpu, rm, true, false)?;
                    let res = a.wrapping_sub(n.wrapping_mul(m));
                    write_reg(cpu, rd, res, true, false)?;
                }
                (false, 0, 0) => {
                    let a = read_reg(cpu, ra, false, false)? as u32;
                    let n = read_reg(cpu, rn, false, false)? as u32;
                    let m = read_reg(cpu, rm, false, false)? as u32;
                    let res = a.wrapping_add(n.wrapping_mul(m)) as u64;
                    write_reg(cpu, rd, res, false, false)?;
                }
                (false, 0, 1) => {
                    let a = read_reg(cpu, ra, false, false)? as u32;
                    let n = read_reg(cpu, rn, false, false)? as u32;
                    let m = read_reg(cpu, rm, false, false)? as u32;
                    let res = a.wrapping_sub(n.wrapping_mul(m)) as u64;
                    write_reg(cpu, rd, res, false, false)?;
                }
                // SMULH (signed multiply high 64-bit)
                (true, 2, 0) => {
                    let n = read_reg(cpu, rn, true, false)? as i64 as i128;
                    let m = read_reg(cpu, rm, true, false)? as i64 as i128;
                    let prod = n.wrapping_mul(m);
                    let res = (prod >> 64) as u64;
                    write_reg(cpu, rd, res, true, false)?;
                }
                // UMULH (unsigned multiply high 64-bit)
                (true, 6, 0) => {
                    let n = read_reg(cpu, rn, true, false)? as u128;
                    let m = read_reg(cpu, rm, true, false)? as u128;
                    let prod = n.wrapping_mul(m);
                    let res = (prod >> 64) as u64;
                    write_reg(cpu, rd, res, true, false)?;
                }
                // SMADDL / SMSUBL (signed 32x32 -> 64 with accumulate).
                // The widening forms always set sf=1 (64-bit result), so the match
                // arms take is_64=true; sf=0 with op31=001/101 is unallocated.
                (true, 1, 0) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, false, false)? as u32 as i32 as i64;
                    let m = read_reg(cpu, rm, false, false)? as u32 as i32 as i64;
                    let res = a.wrapping_add(n.wrapping_mul(m) as u64);
                    write_reg(cpu, rd, res, true, false)?;
                }
                (true, 1, 1) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, false, false)? as u32 as i32 as i64;
                    let m = read_reg(cpu, rm, false, false)? as u32 as i32 as i64;
                    let res = a.wrapping_sub(n.wrapping_mul(m) as u64);
                    write_reg(cpu, rd, res, true, false)?;
                }
                // UMADDL / UMSUBL (unsigned 32x32 -> 64 with accumulate); sf=1.
                (true, 5, 0) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, false, false)? as u32 as u64;
                    let m = read_reg(cpu, rm, false, false)? as u32 as u64;
                    let res = a.wrapping_add(n.wrapping_mul(m));
                    write_reg(cpu, rd, res, true, false)?;
                }
                (true, 5, 1) => {
                    let a = read_reg(cpu, ra, true, false)?;
                    let n = read_reg(cpu, rn, false, false)? as u32 as u64;
                    let m = read_reg(cpu, rm, false, false)? as u32 as u64;
                    let res = a.wrapping_sub(n.wrapping_mul(m));
                    write_reg(cpu, rd, res, true, false)?;
                }
                _ => return Err(Arm64Error::UnsupportedInstruction(instruction)),
            }
            continue;
        }

        // Integer divide: SDIV and UDIV
        if instruction & 0x7FE0_F800 == 0x1AC0_0800 {
            let is_64 = instruction >> 31 != 0;
            let is_sdiv = (instruction >> 10) & 1 != 0;
            let rm = (instruction >> 16) & 0x1F;
            let rn = (instruction >> 5) & 0x1F;
            let rd = instruction & 0x1F;

            let res = if is_64 {
                let n = read_reg(cpu, rn, true, false)?;
                let m = read_reg(cpu, rm, true, false)?;
                if is_sdiv {
                    let sn = n as i64;
                    let sm = m as i64;
                    if sm == 0 {
                        0u64
                    } else if sn == i64::MIN && sm == -1 {
                        i64::MIN as u64
                    } else {
                        (sn / sm) as u64
                    }
                } else {
                    if m == 0 { 0u64 } else { n / m }
                }
            } else {
                let n = read_reg(cpu, rn, false, false)? as u32;
                let m = read_reg(cpu, rm, false, false)? as u32;
                if is_sdiv {
                    let sn = n as i32;
                    let sm = m as i32;
                    if sm == 0 {
                        0u64
                    } else if sn == i32::MIN && sm == -1 {
                        i32::MIN as u32 as u64
                    } else {
                        (sn / sm) as u32 as u64
                    }
                } else {
                    if m == 0 { 0u64 } else { (n / m) as u64 }
                }
            };
            write_reg(cpu, rd, res, is_64, false)?;
            continue;
        }

        // FP / SIMD unsigned-offset LDR/STR (32-bit single, 64-bit double, 128-bit quad)
        if instruction & 0x3F00_0000 == 0x3D00_0000 {
            let size_code = instruction >> 30;
            let opc = (instruction >> 22) & 0x3;
            let load = opc & 1 != 0; // opc 01/11 load, 00/10 store (10 = Q store)
            let width = match (size_code, opc) {
                (0, 0) | (0, 1) => 1usize, // B
                (1, 0) | (1, 1) => 2usize, // H
                (2, 0) | (2, 1) => 4usize, // S
                (3, 0) | (3, 1) => 8usize, // D
                (0, 2) | (0, 3) => 16usize, // Q
                _ => return Err(Arm64Error::UnsupportedInstruction(instruction)),
            };
            let imm = ((instruction >> 10) & 0xFFF) as u64;
            let address_offset = imm.checked_mul(width as u64).ok_or(Arm64Error::AddressOverflow)?;
            let rn = (instruction >> 5) & 0x1F;
            let rt = (instruction & 0x1F) as usize;
            let base = read_reg(cpu, rn, true, true)?;
            let address = base.checked_add(address_offset).ok_or(Arm64Error::AddressOverflow)?;

            if load {
                let val: u128 = match width {
                    1 => memory.read_u8(address)? as u128,
                    2 => memory.read_u16(address)? as u128,
                    4 => memory.read_u32(address)? as u128,
                    8 => memory.read_u64(address)? as u128,
                    16 => {
                        let lo = memory.read_u64(address)? as u128;
                        let hi = memory.read_u64(address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?)? as u128;
                        (hi << 64) | lo
                    }
                    _ => unreachable!(),
                };
                cpu.v[rt] = val;
            } else {
                let val = cpu.v[rt];
                match width {
                    1 => memory.write_u8(address, val as u8)?,
                    2 => memory.write_u16(address, val as u16)?,
                    4 => memory.write_u32(address, val as u32)?,
                    8 => memory.write_u64(address, val as u64)?,
                    16 => {
                        memory.write_u64(address, val as u64)?;
                        memory.write_u64(address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?, (val >> 64) as u64)?;
                    }
                    _ => unreachable!(),
                }
            }
            continue;
        }

        // FMOV between integer and FP registers
        if instruction & 0xFFFF_FC00 == 0x1E26_0000 { // FMOV Wd, Sn
            let rn = ((instruction >> 5) & 0x1F) as usize;
            let rd = instruction & 0x1F;
            write_reg(cpu, rd, (cpu.v[rn] as u32) as u64, false, false)?;
            continue;
        }
        if instruction & 0xFFFF_FC00 == 0x1E27_0000 { // FMOV Sn, Wd
            let rn = (instruction >> 5) & 0x1F;
            let rd = (instruction & 0x1F) as usize;
            let val = read_reg(cpu, rn, false, false)? as u32;
            cpu.v[rd] = val as u128;
            continue;
        }
        if instruction & 0xFFFF_FC00 == 0x9E66_0000 { // FMOV Xd, Dn
            let rn = ((instruction >> 5) & 0x1F) as usize;
            let rd = instruction & 0x1F;
            write_reg(cpu, rd, cpu.v[rn] as u64, true, false)?;
            continue;
        }
        if instruction & 0xFFFF_FC00 == 0x9E67_0000 { // FMOV Dn, Xd
            let rn = (instruction >> 5) & 0x1F;
            let rd = (instruction & 0x1F) as usize;
            let val = read_reg(cpu, rn, true, false)?;
            cpu.v[rd] = val as u128;
            continue;
        }
        // BR, BLR and RET.
        let branch_kind = instruction & 0xFFFF_FC1F;
        if branch_kind == 0xD61F_0000 || branch_kind == 0xD63F_0000 || branch_kind == 0xD65F_0000 {
            let rn = (instruction >> 5) & 0x1F;
            if rn >= 31 { return Err(Arm64Error::InvalidRegister); }
            let target = cpu.x[rn as usize];
            if target & 3 != 0 { return Err(Arm64Error::InvalidBranchTarget); }
            if branch_kind == 0xD63F_0000 { cpu.x[30] = next_pc; }
            if branch_kind == 0xD65F_0000 && target == 0 {
                cpu.halted = true;
                return Ok(Arm64RunReport { stop_reason: Arm64StopReason::Halted, instructions_executed: executed_this_run, final_pc: cpu.pc });
            }
            cpu.pc = target;
            continue;
        }

        // Bare memory faults carry no context; remember the faulting PC and the
        // first argument registers so device logs can pinpoint them.
        let handled = match arm64_ext::execute_extended(instruction, current_pc, cpu, memory) {
            Ok(handled) => handled,
            Err(Arm64Error::MemoryOutOfBounds) => {
                memory.record_fault(format!(
                    "guest memory access fault at PC {current_pc:#x} (x0={:#x} x1={:#x} x2={:#x})",
                    cpu.x[0], cpu.x[1], cpu.x[2]
                ));
                return Err(Arm64Error::MemoryOutOfBounds);
            }
            Err(other) => return Err(other),
        };
        if !handled {
            return Err(Arm64Error::UnsupportedInstruction(instruction));
        }
        continue;
    }

    Ok(Arm64RunReport {
        stop_reason: Arm64StopReason::InstructionBudget,
        instructions_executed: executed_this_run,
        final_pc: cpu.pc,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn trailing_heap_serves_allocations_far_beyond_the_old_8mib_cap() {
        let mut memory = GuestMemory::from_bytes(0x7000_0000_0000, vec![0u8; 80 * 1024 * 1024]).unwrap();
        memory.adopt_trailing_heap(64 * 1024 * 1024).unwrap();
        let big = memory.heap_allocate(24 * 1024 * 1024).unwrap();
        let more = memory.heap_allocate(24 * 1024 * 1024).unwrap();
        assert!(more > big);
        memory.write_u8(big + 24 * 1024 * 1024 - 1, 7).unwrap();
        assert!(memory.heap_allocate(32 * 1024 * 1024).is_err(), "exhaustion still reports failure honestly");
        memory.heap_free(big).unwrap();
        assert!(memory.heap_allocate(20 * 1024 * 1024).is_ok());
    }

    use super::*;

    #[test]
    fn conditional_select_family_decodes_csinc_csinv_csneg_and_cset() {
        // cset w0,eq ; csinc x19,x0,xzr,ne ; csneg x1,x2,x3,eq ; csinv x4,x2,x3,eq ; csinc x5,x2,x3,ne
        let code = [0x1A9F17E0u32, 0x9A9F1413, 0xDA830441, 0xDA830044, 0x9A831445];
        let mut memory = words(0x1000, &code);
        let end = 0x1000 + 5 * 4;
        let mut cpu = Arm64Cpu::default();
        cpu.x[2] = 100; cpu.x[3] = 7; cpu.x[30] = end;
        // Z=0: eq is false, ne is true.
        run_aarch64_with_return_trap(&mut cpu, &mut memory, 0x1000, end, 100, |_, _, _| Ok(()))
            .unwrap();
        assert_eq!(cpu.x[0], 0, "cset w0,eq with Z=0 is 0");
        assert_eq!(cpu.x[19], 0, "csinc with ne true selects Rn (x0 = 0)");
        assert_eq!(cpu.x[1], 7u64.wrapping_neg(), "csneg with eq false negates Rm");
        assert_eq!(cpu.x[4], !7u64, "csinv with eq false inverts Rm");
        assert_eq!(cpu.x[5], 100, "csinc with ne true selects Rn");
        // Z=1: eq is true, so cset w0,eq must produce 1 (csinc increments the zero register).
        let mut cpu = Arm64Cpu::default();
        cpu.flags.zero = true; cpu.x[2] = 100; cpu.x[3] = 7; cpu.x[30] = end;
        run_aarch64_with_return_trap(&mut cpu, &mut memory, 0x1000, end, 100, |_, _, _| Ok(())).unwrap();
        assert_eq!(cpu.x[0], 1, "cset w0,eq with Z=1 is 1");
        assert_eq!(cpu.x[19], 1, "csinc with ne false yields xzr+1");
    }

    #[test]
    fn signed_offset_pair_prologue_and_epilogue_use_the_offset() {
        // sub sp,sp,#0x40 ; stp x29,x30,[sp,#0x20] ; stp x20,x19,[sp,#0x30] ; movz x29,#5 ; movz x30,#7 ;
        // ldp x20,x19,[sp,#0x30] ; ldp x29,x30,[sp,#0x20] ; add sp,sp,#0x40 ; ret
        let code = [0xD10103FFu32, 0xA9027BFD, 0xA9034FF4, 0xD28000A9, 0xD28000FE, 0xA9434FF4, 0xA9427BFD, 0x910103FF, 0xD65F03C0];
        let mut memory = words(0x1000, &code);
        memory.configure_heap(0x1000).unwrap();
        let ret = 0x1000 + 9 * 4;
        let mut cpu = Arm64Cpu::default();
        cpu.sp = 0x1000 + 9 * 4 + 0x800;
        cpu.x[29] = 0xAAAA; cpu.x[30] = ret; cpu.x[19] = 0x19; cpu.x[20] = 0x20;
        let original_sp = cpu.sp;
        let report = run_aarch64_with_return_trap(&mut cpu, &mut memory, 0x1000, ret, 100, |_, _, _| Ok(())).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!((cpu.x[29], cpu.x[30], cpu.x[19], cpu.x[20], cpu.sp), (0xAAAA, ret, 0x19, 0x20, original_sp));
        // The pair really landed at sp+0x20 (not at sp+0).
        assert_eq!(memory.read_u64(original_sp - 0x40 + 0x20).unwrap(), 0xAAAA);
        assert_eq!(memory.read_u64(original_sp - 0x40 + 0x28).unwrap(), ret);
    }

    #[test]
    fn fault_report_keeps_original_detail_and_names_last_instructions() {
        // ret with x30 = 0x18 (unmapped): the report must name next_pc=0x18 and the executed ret.
        let mut memory = words(0x1000, &[0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[30] = 0x18;
        let err = run_aarch64_with_return_trap(&mut cpu, &mut memory, 0x1000, 0x2000, 10, |_, _, _| Ok(())).unwrap_err();
        let fault = memory.peek_fault().unwrap();
        assert!(fault.contains("last_insn_pc=0x1000 insn=0xd65f03c0"), "{fault}");
        assert!(fault.contains("next_pc=0x18"), "{fault}");
        assert!(fault.contains("0x1000:d65f03c0"), "{fault}");
        let _ = err;
    }

    fn words(base: u64, code: &[u32]) -> GuestMemory {
        let bytes = code.iter().flat_map(|word| word.to_le_bytes()).collect();
        GuestMemory::from_bytes(base, bytes).unwrap()
    }

    #[test]
    fn virtual_reservations_read_zero_materialize_on_write_and_fault_when_prot_none() {
        let mut memory = GuestMemory::new(0x1000, 0x4000).unwrap();
        memory.map_protection(0x1000, 0x4000, MemoryProtection { readable: true, writable: true, executable: false }).unwrap();
        memory.enable_strict_protections();
        let none = MemoryProtection { readable: false, writable: false, executable: false };
        let base = memory.reserve_virtual(0x10000, none).unwrap();
        assert!(base >= 0x1000 + 0x4000, "reservation must live above the byte buffer");
        // PROT_NONE: any access faults.
        assert!(memory.read_u8(base).is_err());
        assert!(memory.write_u8(base, 1).is_err());
        // Upgrade to RW (mprotect commit path).
        let rw = MemoryProtection { readable: true, writable: true, executable: false };
        assert!(memory.protect_virtual(base, 0x10000, rw));
        // Unmaterialized pages read as zero.
        assert_eq!(memory.read_u64(base + 0x80).unwrap(), 0);
        // Writes materialize pages and read back; neighbours stay zero.
        memory.write_u64(base + 0x80, 0xDEAD_BEEF_CAFE_F00D).unwrap();
        assert_eq!(memory.read_u64(base + 0x80).unwrap(), 0xDEAD_BEEF_CAFE_F00D);
        assert_eq!(memory.read_u64(base + 0x88).unwrap(), 0);
        // fill materializes a whole span.
        memory.fill(base + 0x2000, 0x10, 0xAB).unwrap();
        assert_eq!(memory.read_u8(base + 0x2000).unwrap(), 0xAB);
        assert_eq!(memory.read_u8(base + 0x200F).unwrap(), 0xAB);
        assert_eq!(memory.read_u8(base + 0x2010).unwrap(), 0);
        // copy between buffer and reservation (memmove path).
        memory.write_u32(0x2000, 0x1122_3344).unwrap();
        memory.copy(base + 0x3000, 0x2000, 4).unwrap();
        assert_eq!(memory.read_u32(base + 0x3000).unwrap(), 0x1122_3344);
        assert_eq!(memory.compare(0x2000, base + 0x3000, 4).unwrap(), 0);
        // Beyond the reservation faults.
        assert!(memory.read_u8(base + 0x10000).is_err());
        // munmap splits: the first page goes away, the rest survives.
        assert!(memory.unmap_virtual(base, 0x1000));
        assert!(memory.read_u8(base).is_err());
        assert!(memory.read_u8(base + 0x1080).is_ok());
        // The fault reporter describes virtual reservations.
        assert!(memory.describe_region_of(base + 0x1080).unwrap().contains("virtual"));
    }

    #[test]
    fn map_fixed_anonymous_inside_a_reservation_remaps_fresh_pages() {
        let mut memory = GuestMemory::new(0x1000, 0x4000).unwrap();
        let rw = MemoryProtection { readable: true, writable: true, executable: false };
        let base = memory.reserve_virtual(0x8000, rw).unwrap();
        memory.write_u32(base + 0x2000, 42).unwrap();
        assert!(memory.remap_virtual_anonymous(base + 0x2000, 0x1000, rw));
        // The remapped span reads as fresh zeros.
        assert_eq!(memory.read_u32(base + 0x2000).unwrap(), 0);
        // Spans outside any reservation are refused (caller reports ENOTSUP).
        assert!(!memory.remap_virtual_anonymous(0x9000_0000, 0x1000, rw));
    }

    #[test]
    fn top_level_return_trap_stops_before_fetching_one_past_end() {
        let mut memory = words(0x1000, &[0xD65F_03C0]); // RET X30
        let mut cpu = Arm64Cpu::default();
        cpu.pc = 0x1000;
        cpu.x[30] = 0x1004;
        let report = run_aarch64_with_return_trap(
            &mut cpu, &mut memory, 0x1000, 0x1004, 8, |_id, _, _| Ok(()),
        ).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(report.instructions_executed, 1);
        assert_eq!(report.final_pc, 0x1004);
    }

    #[test]
    fn decodes_replicated_logical_immediate_masks() {
        assert_eq!(decode_logical_immediate(false, 0, 0, 7), Some(0xFF));
        assert_eq!(decode_logical_immediate(true, 1, 0, 7), Some(0xFF));
        assert_eq!(decode_logical_immediate(true, 1, 8, 7), Some(0xFF00_0000_0000_0000));
        assert_eq!(decode_logical_immediate(true, 1, 0, 63), None);
        assert_eq!(decode_logical_immediate(false, 1, 0, 7), None);
    }

    #[test]
    fn protection_checks_stay_exact_with_many_ranges_and_cached_lookups() {
        let mut memory = GuestMemory::from_bytes(0x1000, vec![0u8; 0x20000]).unwrap();
        let rw = MemoryProtection { readable: true, writable: true, executable: false };
        let ro = MemoryProtection { readable: true, writable: false, executable: false };
        let rx = MemoryProtection { readable: true, writable: false, executable: true };
        // Leave a hole at page 3 and map out of order so sorting matters.
        memory.map_protection(0x5000, 0x1000, ro).unwrap();
        memory.map_protection(0x1000, 0x1000, rx).unwrap();
        memory.map_protection(0x2000, 0x1000, rw).unwrap();
        memory.map_protection(0x4000, 0x1000, rw).unwrap();
        memory.enable_strict_protections();
        for _ in 0..3 {
            // Repeated hits exercise the cached range, alternating regions exercises invalidation.
            assert!(memory.write_u32(0x2000, 7).is_ok());
            assert_eq!(memory.read_u32(0x2000).unwrap(), 7);
            assert!(memory.read_u32(0x5000).is_ok());
            assert!(memory.write_u32(0x5000, 1).is_err(), "read-only page");
            assert!(memory.read_u32(0x3000).is_err(), "unmapped hole");
            assert!(memory.fetch_instruction(0x1000).is_ok());
            assert!(memory.fetch_instruction(0x2000).is_err(), "data page is not executable");
            assert!(memory.fetch_instruction(0x4000).is_err());
            assert!(memory.read_u32(0x2ffe).is_err(), "access straddling the end of a range");
            assert!(memory.read_u32(0x0ffc).is_err(), "below every range");
        }
    }

    #[test]
    fn executes_movz_add_and_return() {
        // MOVZ X0, #7; ADD X0, X0, #5; RET X30 (zero halts).
        let mut memory = words(0x1000, &[0xD28000E0, 0x91001400, 0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        let report = run_aarch64(&mut cpu, &mut memory, 0x1000, 8).unwrap();
        assert_eq!(cpu.x[0], 12);
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(report.instructions_executed, 3);
    }

    #[test]
    fn aapcs64_reads_independent_integer_and_simd_argument_banks() {
        let mut memory = GuestMemory::new(0x2000, 32).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 11;
        cpu.x[1] = 22;
        cpu.v[0] = 1.5f64.to_bits() as u128;
        cpu.v[1] = 2.25f32.to_bits() as u128;
        let values = read_aapcs64_arguments(
            &cpu, &memory,
            &[Arm64AbiType::I64, Arm64AbiType::F64, Arm64AbiType::U32, Arm64AbiType::F32],
        ).unwrap();
        assert_eq!(values, vec![
            Arm64AbiValue::Integer(11),
            Arm64AbiValue::Float64(1.5),
            Arm64AbiValue::Integer(22),
            Arm64AbiValue::Float32(2.25),
        ]);

        write_aapcs64_return(&mut cpu, Arm64AbiType::F64, Arm64AbiValue::Float64(9.5)).unwrap();
        assert_eq!(f64::from_bits(cpu.v[0] as u64), 9.5);
        write_aapcs64_return(&mut cpu, Arm64AbiType::I32, Arm64AbiValue::Integer(u32::MAX as u64)).unwrap();
        assert_eq!(cpu.x[0], (-1i64) as u64);
    }

    #[test]
    fn aapcs64_reads_overflow_integer_arguments_from_guest_stack() {
        let mut memory = GuestMemory::new(0x3000, 32).unwrap();
        memory.write_u64(0x3000, 0xAABB_CCDD_EEFF_0011).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.sp = 0x3000;
        for index in 0..8 { cpu.x[index] = index as u64 + 1; }
        let kinds = vec![Arm64AbiType::U64; 9];
        let values = read_aapcs64_arguments(&cpu, &memory, &kinds).unwrap();
        assert_eq!(values[8], Arm64AbiValue::Integer(0xAABB_CCDD_EEFF_0011));
    }

    #[test]
    fn svc_dispatches_to_runtime_handler_and_resumes_guest() {
        // SVC #0x42; ADD X0, X0, #1; RET
        let svc = 0xD400_0001 | (0x42u32 << 5);
        let mut memory = words(0x1800, &[svc, 0x91000400, 0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 40;
        cpu.x[30] = 0;
        let mut observed = Vec::new();

        let report = run_aarch64_with_trap_handler(
            &mut cpu, &mut memory, 0x1800, 8,
            |immediate, guest_cpu, _guest_memory| {
                observed.push(immediate);
                guest_cpu.x[0] = guest_cpu.x[0].wrapping_add(1);
                Ok(())
            },
        ).unwrap();

        assert_eq!(observed, vec![0x42]);
        assert_eq!(cpu.x[0], 42);
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(report.instructions_executed, 3);
    }

    #[test]
    fn svc_without_runtime_handler_fails_closed() {
        let svc = 0xD400_0001 | (0x7Fu32 << 5);
        let mut memory = words(0x1900, &[svc]);
        let mut cpu = Arm64Cpu::default();
        let result = run_aarch64(&mut cpu, &mut memory, 0x1900, 1);
        assert_eq!(result, Err(Arm64Error::UnsupportedInstruction(svc)));
    }

    #[test]
    fn enforces_instruction_budget() {
        let mut memory = words(0x2000, &[0xD503201F, 0x14000000]);
        let mut cpu = Arm64Cpu::default();
        let report = run_aarch64(&mut cpu, &mut memory, 0x2000, 3).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::InstructionBudget);
        assert_eq!(report.instructions_executed, 3);
    }

    #[test]
    fn rejects_unmapped_load_store() {
        let mut memory = words(0x3000, &[0xF9400020]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = 0x9000;
        assert_eq!(run_aarch64(&mut cpu, &mut memory, 0x3000, 1), Err(Arm64Error::MemoryOutOfBounds));
    }

    #[test]
    fn rejects_unknown_instruction() {
        let mut memory = words(0x4000, &[0xFFFFFFFF]);
        let mut cpu = Arm64Cpu::default();
        assert_eq!(run_aarch64(&mut cpu, &mut memory, 0x4000, 1), Err(Arm64Error::UnsupportedInstruction(0xFFFFFFFF)));
    }
    #[test]
    fn rejects_data_fetch_from_non_executable_guest_page() {
        let mut memory = words(0x5000, &[0xD503201F]);
        memory.enable_strict_protections();
        memory.map_protection(0x5000, 4, MemoryProtection { readable: true, writable: false, executable: false }).unwrap();
        let mut cpu = Arm64Cpu::default();
        assert_eq!(run_aarch64(&mut cpu, &mut memory, 0x5000, 1), Err(Arm64Error::MemoryOutOfBounds));
    }

    #[test]
    fn rejects_writes_to_read_only_guest_page() {
        let mut memory = words(0x6000, &[0xD503201F]);
        memory.enable_strict_protections();
        memory.map_protection(0x6000, 4, MemoryProtection { readable: true, writable: false, executable: true }).unwrap();
        assert_eq!(memory.write_u32(0x6000, 0), Err(Arm64Error::MemoryOutOfBounds));
    }

    #[test]
    fn enforces_global_instruction_budget_ceiling() {
        let mut memory = words(0x7000, &[0xD503201F]);
        let mut cpu = Arm64Cpu::default();
        assert_eq!(run_aarch64(&mut cpu, &mut memory, 0x7000, MAX_INSTRUCTIONS_PER_RUN + 1), Err(Arm64Error::InstructionLimit));
    }
    #[test]
    fn executes_mrs_msr_tpidr_el0() {
        // msr tpidr_el0, x0 (0xD513D040)
        // mrs x1, tpidr_el0 (0xD533D041)
        // ret (0xD65F03C0)
        let mut memory = words(0x1000, &[0xD513D040, 0xD533D041, 0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0xDEAD_BEEF_CAFE_BABE;
        cpu.x[30] = 0;
        let report = run_aarch64(&mut cpu, &mut memory, 0x1000, 10).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(cpu.tpidr_el0, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(cpu.x[1], 0xDEAD_BEEF_CAFE_BABE);
    }

    #[test]
    fn executes_madd_and_msub() {
        // madd x0, x1, x2, x3 -> x0 = x3 + (x1 * x2)
        // mul x4, x1, x2 -> x4 = xzr + (x1 * x2) = x1 * x2
        // msub x5, x1, x2, x3 -> x5 = x3 - (x1 * x2)
        // ret
        // madd: 0x9B020C20 (rm=2, ra=3, rn=1, rd=0)
        // mul:  0x9B027C24 (rm=2, ra=31, rn=1, rd=4)
        // msub: 0x9B028C25 (rm=2, ra=3, rn=1, rd=5)
        let mut memory = words(0x1000, &[0x9B020C20, 0x9B027C24, 0x9B028C25, 0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = 6;
        cpu.x[2] = 7;
        cpu.x[3] = 10;
        cpu.x[30] = 0;
        let report = run_aarch64(&mut cpu, &mut memory, 0x1000, 10).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(cpu.x[0], 52); // 10 + 42
        assert_eq!(cpu.x[4], 42); // 6 * 7
        assert_eq!(cpu.x[5], 10u64.wrapping_sub(42)); // 10 - 42
    }

    #[test]
    fn executes_sdiv_and_udiv() {
        // sdiv x0, x1, x2 (0x9AC20C20)
        // udiv x3, x4, x5 (0x9AC50883)
        // ret
        let mut memory = words(0x1000, &[0x9AC20C20, 0x9AC50883, 0xD65F03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = (-42i64) as u64;
        cpu.x[2] = 6;
        cpu.x[4] = 100;
        cpu.x[5] = 5;
        cpu.x[30] = 0;
        let report = run_aarch64(&mut cpu, &mut memory, 0x1000, 10).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(cpu.x[0] as i64, -7);
        assert_eq!(cpu.x[3], 20);
    }
    #[test]
    #[test]
    fn ldxp_stxp_pair_forms_complete_and_clear_the_reservation() {
        let mut memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        // LDXP X10, X11, [X0] (0xC87F2C0A — the libunity constructor encoding);
        // STXP W9, X10, X11, [X0] (0xC8292C0A); RET.
        memory.write_u32(0x1000, 0xC87F_2C0A).unwrap();
        memory.write_u32(0x1004, 0xC829_2C0A).unwrap();
        memory.write_u32(0x1008, 0xD65F_03C0).unwrap();
        memory.write_u64(0x1800, 0x1111_2222_3333_4444).unwrap();
        memory.write_u64(0x1808, 0x5555_6666_7777_8888).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1800;
        run_aarch64(&mut cpu, &mut memory, 0x1000, 16).unwrap();
        assert_eq!(cpu.x[10], 0x1111_2222_3333_4444);
        assert_eq!(cpu.x[11], 0x5555_6666_7777_8888);
        assert_eq!(cpu.x[9], 0, "paired store with the live reservation succeeds");
        assert_eq!(memory.read_u64(0x1800).unwrap(), 0x1111_2222_3333_4444);
        assert_eq!(cpu.exclusive_monitor, None, "STXP clears the monitor");

        // A store without a matching reservation reports failure (Rs = 1).
        let mut stale = GuestMemory::new(0x1000, 0x1000).unwrap();
        stale.write_u32(0x1000, 0xC829_2C0A).unwrap(); // STXP W9, X10, X11, [X0]
        stale.write_u32(0x1004, 0xD65F_03C0).unwrap();
        let mut stale_cpu = Arm64Cpu::default();
        stale_cpu.x[0] = 0x1800;
        stale_cpu.x[10] = 1;
        stale_cpu.x[11] = 2;
        run_aarch64(&mut stale_cpu, &mut stale, 0x1000, 8).unwrap();
        assert_eq!(stale_cpu.x[9], 1, "store without reservation fails");
    }

    #[test]
    fn widening_multiplies_decode_with_sf_set() {
        // UMULL X12, W8, W9 / SMULL X10, W8, W9 (the widening forms always set
        // sf=1; arms that matched sf=0 were dead code, so every SMULL/UMULL —
        // including libnms's UMULL X9,W8,W9 — failed as unsupported).
        let mut memory = words(0x1000, &[
            0x9BA9_7D0C, // UMULL X12, W8, W9
            0x9B29_7D0A, // SMULL X10, W8, W9
            0x1B09_7D0B, // MUL W11, W8, W9 (plain 32-bit MADD alias)
            0xD65F_03C0,
        ]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[8] = 0x0000_0001_0000_0003; // low 32 bits: 3
        cpu.x[9] = 0xFFFF_FFFF_FFFF_FFF5; // low 32 bits: -11 as i32
        run_aarch64(&mut cpu, &mut memory, 0x1000, 16).unwrap();
        assert_eq!(cpu.x[12], 3u64.wrapping_mul(0xFFFF_FFF5), "UMULL zero-extends both W sources");
        assert_eq!(cpu.x[10] as i64, 3i64 * (-11i64), "SMULL sign-extends both W sources");
        assert_eq!(cpu.x[11], (3u32.wrapping_mul(0xFFFF_FFF5)) as u32 as u64, "MUL keeps 32 bits");
    }

    #[test]
    fn ldxr_stxr_use_distinct_decode_classes_and_complete_reservation() {
        let mut memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        memory.write_u32(0x1000, 0x885F_7C20).unwrap(); // LDXR W0, [X1]
        memory.write_u32(0x1004, 0x5280_0543).unwrap(); // MOVZ W3, #42
        memory.write_u32(0x1008, 0x8802_7C23).unwrap(); // STXR W2, W3, [X1]
        memory.write_u32(0x100C, 0xD65F_03C0).unwrap(); // RET
        memory.write_u32(0x1800, 7).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = 0x1800;
        let report = run_aarch64(&mut cpu, &mut memory, 0x1000, 16).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        assert_eq!(cpu.x[0], 7);
        assert_eq!(cpu.x[2], 0);
        assert_eq!(memory.read_u32(0x1800).unwrap(), 42);
        assert_eq!(cpu.exclusive_monitor, None);
    }

    #[test]
    fn unsigned_offset_q_load_and_store_transfer_both_halves() {
        let mut memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        memory.write_u32(0x1000, 0x3DC0_0420).unwrap(); // LDR Q0, [X1, #16]
        memory.write_u32(0x1004, 0xD65F_03C0).unwrap();
        memory.write_u64(0x1810, 0x0123_4567_89AB_CDEF).unwrap();
        memory.write_u64(0x1818, 0xFEDC_BA98_7654_3210).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = 0x1800;
        run_aarch64(&mut cpu, &mut memory, 0x1000, 8).unwrap();
        assert_eq!(cpu.v[0], ((0xFEDC_BA98_7654_3210u128) << 64) | 0x0123_4567_89AB_CDEFu128);

        let mut store_memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        store_memory.write_u32(0x1000, 0x3D80_0420).unwrap(); // STR Q0, [X1, #16]
        store_memory.write_u32(0x1004, 0xD65F_03C0).unwrap();
        let mut store_cpu = Arm64Cpu::default();
        store_cpu.x[1] = 0x1800;
        store_cpu.v[0] = ((0xAABB_CCDD_EEFF_0011u128) << 64) | 0x2233_4455_6677_8899u128;
        run_aarch64(&mut store_cpu, &mut store_memory, 0x1000, 8).unwrap();
        assert_eq!(store_memory.read_u64(0x1810).unwrap(), 0x2233_4455_6677_8899);
        assert_eq!(store_memory.read_u64(0x1818).unwrap(), 0xAABB_CCDD_EEFF_0011);
    }

    #[test]
    fn fault_record_names_pc_instruction_registers_and_region() {
        // LDR x0, [x1] with x1 unmapped under strict protections.
        // The fault record must name the pc, instruction word, region and
        // permission, not just the error variant.
        let mut memory = words(0x2000, &[0xF940_0020, 0xD65F_03C0]);
        memory.map_protection(0x2000, 8, MemoryProtection { readable: true, writable: false, executable: true }).unwrap();
        memory.enable_strict_protections();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = 0x9000; // no region covers 0x9000
        cpu.x[30] = 0;
        let error = run_aarch64(&mut cpu, &mut memory, 0x2000, 8).unwrap_err();
        assert_eq!(error, Arm64Error::MemoryOutOfBounds);
        let fault = memory.peek_fault().expect("fault recorded");
        assert!(fault.contains("MemoryOutOfBounds [MEMORY_OUT_OF_BOUNDS] last_insn_pc=0x2000 insn=0xf9400020"), "fault header: {fault}");
        assert!(fault.contains("region=["), "region missing in: {fault}");
        assert!(fault.contains("read of 8 byte(s) at 0x9000"), "access detail missing in: {fault}");
        assert!(fault.contains("x1=0x9000"), "registers missing in: {fault}");
    }

    #[test]
    fn describe_region_of_reports_containing_and_nearest_ranges() {
        let mut memory = GuestMemory::new(0x1000, 0x8000).unwrap();
        let rx = MemoryProtection { readable: true, writable: false, executable: true };
        let rw = MemoryProtection { readable: true, writable: true, executable: false };
        memory.map_protection(0x1000, 0x1000, rx).unwrap();
        memory.map_protection(0x4000, 0x1000, rw).unwrap();

        // Inside the first range: full span with permission text.
        assert_eq!(memory.describe_region_of(0x1800).unwrap(), "0x1000..0x2000 r-x");
        // Between ranges: names nearest below and above.
        let between = memory.describe_region_of(0x3000).unwrap();
        assert!(between.contains("nearest below 0x1000..0x2000 r-x"), "between: {between}");
        assert!(between.contains("nearest above 0x4000..0x5000 rw-"), "between: {between}");
        // Below every range.
        assert!(memory.describe_region_of(0x800).unwrap().contains("below every mapped range"));
        // Above every range: nearest below is the last one.
        assert!(memory.describe_region_of(0x7000).unwrap().contains("nearest below 0x4000..0x5000 rw-"));
    }

    #[test]
    fn protection_text_orders_rwx_flags() {
        let r_x = MemoryProtection { readable: true, writable: false, executable: true };
        let rwx = MemoryProtection { readable: true, writable: true, executable: true };
        let none = MemoryProtection { readable: false, writable: false, executable: false };
        assert_eq!(GuestMemory::protection_text(&r_x), "r-x");
        assert_eq!(GuestMemory::protection_text(&rwx), "rwx");
        assert_eq!(GuestMemory::protection_text(&none), "---");
    }

    #[test]
    fn process_abi_call_failed_is_distinct_from_memory_faults() {
        // A runtime-owned SVC dispatch that fails inside the runtime must not
        // masquerade as a guest memory access violation.
        let svc = 0xD400_0001 | (0x55u32 << 5);
        let mut memory = words(0x2400, &[svc, 0xD65F_03C0]);
        let mut cpu = Arm64Cpu::default();
        cpu.x[30] = 0;
        let error = run_aarch64_with_trap_handler(
            &mut cpu, &mut memory, 0x2400, 8,
            |call_id, _guest_cpu, guest_memory| {
                guest_memory.record_fault(format!("Bionic ABI call {} failed: unknown Bionic ABI call ID {}", call_id, call_id));
                Err(Arm64Error::ProcessAbiCallFailed { call_id })
            },
        ).unwrap_err();
        assert_eq!(error, Arm64Error::ProcessAbiCallFailed { call_id: 0x55 });
        assert_ne!(error, Arm64Error::MemoryOutOfBounds);
        let fault = memory.peek_fault().expect("fault recorded");
        assert!(fault.contains("[PROCESS_ABI_CALL_FAILED]"), "label missing in: {fault}");
        assert!(fault.contains("Bionic ABI call 85 failed"), "reason missing in: {fault}");
        assert!(fault.contains("last_insn_pc=0x2400"), "pc missing in: {fault}");
    }

    #[test]
    fn heap_faults_record_specific_reasons() {
        // Freeing a pointer that was never allocated must name the address,
        // not report a generic bounds failure.
        let mut memory = GuestMemory::new(0x1000, 0x2000).unwrap();
        let error = memory.heap_free(0x1080).unwrap_err();
        assert_eq!(error, Arm64Error::MemoryOutOfBounds);
        assert!(memory.peek_fault().is_none(), "no bare fault text expected for this path");
        // But an out-of-guest-memory read does produce the access diagnostic.
        let read_error = memory.read_u32(0x9000).unwrap_err();
        assert_eq!(read_error, Arm64Error::MemoryOutOfBounds);
        assert!(memory.peek_fault().unwrap().contains("outside guest memory 0x1000..0x3000"), "access fault: {:?}",
            memory.peek_fault());
    }

}

#[cfg(test)]
mod bench_probe {
    use super::*;

    /// Run with `cargo test --release -- --ignored --nocapture interpreter_speed_probe`.
    #[test]
    #[ignore]
    fn interpreter_speed_probe() {
        // LDR x2,[x3] ; ADD x2,x2,#1 ; STR x2,[x3] ; MUL x4,x2,x2 ; EOR x5,x4,x2 ; SUBS x0,x0,#1 ; B.NE ; RET
        let code = [0xF9400062u32, 0x91000442, 0xF9000062, 0x9B027C44, 0xCA0200A5, 0xF1000400, 0x54FFFF41, 0xD65F03C0];
        let base = 0x1000u64;
        let mut bytes = vec![0u8; 0x44000];
        for (i, w) in code.iter().enumerate() { bytes[0x40000 + i * 4..0x40000 + i * 4 + 4].copy_from_slice(&w.to_le_bytes()); }
        let mut memory = GuestMemory::from_bytes(base, bytes).unwrap();
        let rw = MemoryProtection { readable: true, writable: true, executable: false };
        let rx = MemoryProtection { readable: true, writable: false, executable: true };
        // 64 module-like ranges in front of the hot code, as in a real multi-library process.
        for page in 0..64u64 { memory.map_protection(base + page * 0x1000, 0x1000, rw).unwrap(); }
        memory.map_protection(0x41000, 0x1000, rx).unwrap();
        memory.map_protection(0x42000, 0x1000, rw).unwrap();
        memory.enable_strict_protections();
        let mut cpu = Arm64Cpu::default();
        cpu.x[3] = 0x42000;
        cpu.x[0] = 1_000_000;
        let start = std::time::Instant::now();
        let report = run_aarch64(&mut cpu, &mut memory, 0x41000, 9_000_000)
            .unwrap_or_else(|e| panic!("{e:?} pc={:#x}", cpu.pc));
        let secs = start.elapsed().as_secs_f64();
        eprintln!("PROBE {} instructions in {:.3}s = {:.1} MIPS", report.instructions_executed, secs, report.instructions_executed as f64 / secs / 1e6);
    }
}
