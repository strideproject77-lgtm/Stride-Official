//! C stdio (`FILE*`) on top of the sandboxed file descriptors in `libc_fs`.
//!
//! `stdin`/`stdout`/`stderr` are the three `FILE` slots of the shared `__sF` data symbol
//! (see `libc_data`); streams from `fopen`/`fdopen` are 152-byte guest-heap blocks, the size the
//! guest's own headers assume. Reads go through a small per-stream buffer; writes are unbuffered, so
//! `fflush` has nothing to flush and output is never lost on abort. Writes to stdout/stderr land in the
//! native log exactly like `write(1/2, ...)`.

use std::collections::{HashMap, VecDeque};

use crate::arm64_guest::{Arm64AbiType as T, GuestMemory};
use crate::libc_data::FILE_SIZE;
use crate::libc_shim::{set_errno_pub, LibcState, SharedLibcState};

const EOF: u64 = u64::MAX;
const EBADF: u64 = 9;
const EINVAL: u64 = 22;
const SEEK_CUR: u64 = 1;
const READ_CHUNK: usize = 4096;

#[derive(Debug, Default)]
pub struct Stream {
    fd: i32,
    eof: bool,
    error: bool,
    /// Bytes already read from the descriptor but not yet consumed by the guest.
    pending: VecDeque<u8>,
}

#[derive(Debug, Default)]
pub struct StdioState {
    /// Guest address of `__sF` once the linker has placed it; 0 before any library is loaded.
    pub std_base: u64,
    streams: HashMap<u64, Stream>,
}

pub const STDIO_ABI: &[(&str, &[T], T)] = &[
    ("fopen", &[T::Pointer, T::Pointer], T::Pointer), ("fdopen", &[T::I32, T::Pointer], T::Pointer),
    ("fclose", &[T::Pointer], T::I32), ("fflush", &[T::Pointer], T::I32),
    ("fread", &[T::Pointer, T::U64, T::U64, T::Pointer], T::U64),
    ("fwrite", &[T::Pointer, T::U64, T::U64, T::Pointer], T::U64),
    ("fseek", &[T::Pointer, T::I64, T::I32], T::I32), ("fseeko", &[T::Pointer, T::I64, T::I32], T::I32),
    ("ftell", &[T::Pointer], T::I64), ("ftello", &[T::Pointer], T::I64), ("rewind", &[T::Pointer], T::U64),
    ("fgets", &[T::Pointer, T::I32, T::Pointer], T::Pointer),
    ("fgetc", &[T::Pointer], T::I32), ("getc", &[T::Pointer], T::I32), ("getchar", &[], T::I32),
    ("ungetc", &[T::I32, T::Pointer], T::I32),
    ("fputc", &[T::I32, T::Pointer], T::I32), ("putc", &[T::I32, T::Pointer], T::I32),
    ("putchar", &[T::I32], T::I32), ("fputs", &[T::Pointer, T::Pointer], T::I32), ("puts", &[T::Pointer], T::I32),
    ("feof", &[T::Pointer], T::I32), ("ferror", &[T::Pointer], T::I32), ("clearerr", &[T::Pointer], T::U64),
    ("fileno", &[T::Pointer], T::I32), ("remove", &[T::Pointer], T::I32),
    ("setvbuf", &[T::Pointer, T::Pointer, T::I32, T::U64], T::I32), ("setbuf", &[T::Pointer, T::Pointer], T::U64),
];

pub fn handles(name: &str) -> bool {
    STDIO_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

fn errno(state: &mut LibcState, memory: &mut GuestMemory, code: u64) {
    let _ = set_errno_pub(state, memory, code);
}

/// Maps a `FILE*` to its descriptor, for std streams and opened streams alike.
fn descriptor(state: &LibcState, file: u64) -> Option<i32> {
    let base = state.stdio.std_base;
    if base != 0 && file >= base && file < base + 3 * FILE_SIZE && (file - base) % FILE_SIZE == 0 {
        return Some(((file - base) / FILE_SIZE) as i32);
    }
    state.stdio.streams.get(&file).map(|stream| stream.fd)
}

/// Stream bookkeeping, created on first use for the std streams.
fn stream<'a>(state: &'a mut LibcState, file: u64) -> Option<&'a mut Stream> {
    let fd = descriptor(state, file)?;
    Some(state.stdio.streams.entry(file).or_insert_with(|| Stream { fd, ..Default::default() }))
}

fn fs_call(state: &mut LibcState, memory: &mut GuestMemory, name: &str, args: &[u64]) -> Result<u64, String> {
    crate::libc_fs::call(name, args, memory, state)
}

/// Writes host bytes to a descriptor through `libc_fs::write` using a temporary guest buffer.
fn write_fd(state: &mut LibcState, memory: &mut GuestMemory, fd: i32, bytes: &[u8]) -> Result<bool, String> {
    if bytes.is_empty() { return Ok(true); }
    let scratch = memory.heap_allocate(bytes.len()).map_err(|e| format!("stdio scratch allocation failed: {e:?}"))?;
    let result = memory.write_bytes(scratch, bytes)
        .map_err(|e| format!("stdio scratch write failed: {e:?}"))
        .and_then(|()| fs_call(state, memory, "write", &[fd as u64, scratch, bytes.len() as u64]));
    let _ = memory.heap_free(scratch);
    Ok(result? == bytes.len() as u64)
}

/// Writes formatted output to a `FILE*` (used by `fprintf`/`vfprintf`). Returns false on failure.
pub fn write_stream(state: &mut LibcState, memory: &mut GuestMemory, file: u64, bytes: &[u8]) -> Result<bool, String> {
    let Some(fd) = descriptor(state, file) else { errno(state, memory, EBADF); return Ok(false); };
    // Discard read-ahead so the write lands where the guest believes the position is.
    let ahead = stream(state, file).map(|s| std::mem::take(&mut s.pending).len()).unwrap_or(0);
    if ahead > 0 { let _ = fs_call(state, memory, "lseek", &[fd as u64, (-(ahead as i64)) as u64, SEEK_CUR]); }
    let written = write_fd(state, memory, fd, bytes)?;
    if !written { if let Some(s) = stream(state, file) { s.error = true; } }
    Ok(written)
}

/// Refills the read buffer; false at end of file or on error.
fn fill(state: &mut LibcState, memory: &mut GuestMemory, file: u64) -> Result<bool, String> {
    let Some(fd) = descriptor(state, file) else { return Ok(false) };
    let scratch = memory.heap_allocate(READ_CHUNK).map_err(|e| format!("stdio scratch allocation failed: {e:?}"))?;
    let read = fs_call(state, memory, "read", &[fd as u64, scratch, READ_CHUNK as u64]);
    let data = match &read {
        Ok(count) if *count != u64::MAX && *count > 0 => memory.read_bytes(scratch, *count as usize).ok(),
        _ => None,
    };
    let _ = memory.heap_free(scratch);
    let count = read?;
    let Some(stream) = stream(state, file) else { return Ok(false) };
    match data {
        Some(bytes) => { stream.pending.extend(bytes); Ok(true) }
        None => { if count == u64::MAX { stream.error = true; } else { stream.eof = true; } Ok(false) }
    }
}

fn next_byte(state: &mut LibcState, memory: &mut GuestMemory, file: u64) -> Result<Option<u8>, String> {
    if stream(state, file).is_none() { errno(state, memory, EBADF); return Ok(None); }
    if stream(state, file).is_some_and(|s| s.pending.is_empty()) && !fill(state, memory, file)? { return Ok(None); }
    Ok(stream(state, file).and_then(|s| s.pending.pop_front()))
}

/// Buffered next-byte read for module partners (fscanf in libc_more).
/// Semantics identical to fgetc: None at EOF or for an unknown stream.
pub fn next_byte_public(state: &mut LibcState, memory: &mut GuestMemory, file: u64) -> Result<Option<u8>, String> {
    next_byte(state, memory, file)
}

/// Pushes one byte back to the front of a stream's pending queue (ungetc
/// semantics, without the byte-limit checks ungetc applies to unknown streams).
pub fn unget_byte_public(state: &mut LibcState, memory: &mut GuestMemory, file: u64, byte: u8) -> Result<(), String> {
    if stream(state, file).is_none() { errno(state, memory, EBADF); return Ok(()); }
    if let Some(stream) = stream(state, file) {
        stream.pending.push_front(byte);
        stream.eof = false;
    }
    Ok(())
}

fn mode_flags(mode: &[u8]) -> Option<u64> {
    let plus = mode.contains(&b'+');
    Some(match (mode.first()?, plus) {
        (b'r', false) => 0,
        (b'r', true) => 2,
        (b'w', false) => 0x241,
        (b'w', true) => 0x242,
        (b'a', false) => 0x441,
        (b'a', true) => 0x442,
        _ => return None,
    })
}

fn new_file(state: &mut LibcState, memory: &mut GuestMemory, fd: i32) -> Result<u64, String> {
    let block = memory.heap_allocate(FILE_SIZE as usize).map_err(|e| format!("FILE allocation failed: {e:?}"))?;
    memory.fill(block, FILE_SIZE as usize, 0).map_err(|e| format!("FILE init failed: {e:?}"))?;
    state.stdio.streams.insert(block, Stream { fd, ..Default::default() });
    Ok(block)
}

pub fn call(name: &str, args: &[u64], memory: &mut GuestMemory, libc: &SharedLibcState) -> Result<u64, String> {
    let arg = |k: usize| args.get(k).copied().unwrap_or(0);
    let mut guard = libc.lock().map_err(|_| "libc lock poisoned")?;
    let state = &mut *guard;

    match name {
        "fopen" => {
            let mode = memory.read_c_string(arg(1), 16).map_err(|e| format!("fopen mode: {e:?}"))?;
            let Some(flags) = mode_flags(&mode) else { errno(state, memory, EINVAL); return Ok(0); };
            let fd = fs_call(state, memory, "open", &[arg(0), flags, 0o666])?;
            if fd == u64::MAX { return Ok(0); }
            new_file(state, memory, fd as i32)
        }
        "fdopen" => {
            let mode = memory.read_c_string(arg(1), 16).map_err(|e| format!("fdopen mode: {e:?}"))?;
            if mode_flags(&mode).is_none() { errno(state, memory, EINVAL); return Ok(0); }
            new_file(state, memory, arg(0) as i32)
        }
        "fclose" => {
            let file = arg(0);
            let Some(fd) = descriptor(state, file) else { errno(state, memory, EBADF); return Ok(EOF); };
            if (0..3).contains(&fd) { return Ok(0); }
            state.stdio.streams.remove(&file);
            let _ = memory.heap_free(file);
            let closed = fs_call(state, memory, "close", &[fd as u64])?;
            Ok(if closed == 0 { 0 } else { EOF })
        }
        "fflush" => Ok(0),
        "setvbuf" => Ok(0),
        "setbuf" => Ok(0),
        "fread" => {
            let (buffer, size, count, file) = (arg(0), arg(1), arg(2), arg(3));
            let Some(total) = size.checked_mul(count).filter(|total| *total <= 256 * 1024 * 1024) else { return Ok(0); };
            if size == 0 || total == 0 { return Ok(0); }
            let mut got = 0u64;
            while got < total {
                match next_byte(state, memory, file)? {
                    Some(byte) => { memory.write_u8(buffer + got, byte).map_err(|e| format!("fread write failed: {e:?}"))?; got += 1; }
                    None => break,
                }
            }
            Ok(got / size)
        }
        "fwrite" => {
            let (buffer, size, count, file) = (arg(0), arg(1), arg(2), arg(3));
            let Some(total) = size.checked_mul(count).filter(|total| *total <= 256 * 1024 * 1024) else { return Ok(0); };
            if size == 0 || total == 0 { return Ok(0); }
            let bytes = memory.read_bytes(buffer, total as usize).map_err(|e| format!("fwrite read failed: {e:?}"))?;
            Ok(if write_stream(state, memory, file, &bytes)? { count } else { 0 })
        }
        "fputc" | "putc" | "putchar" => {
            let (byte, file) = if name == "putchar" { (arg(0) as u8, state.stdio.std_base + FILE_SIZE) } else { (arg(0) as u8, arg(1)) };
            Ok(if write_stream(state, memory, file, &[byte])? { byte as u64 } else { EOF })
        }
        "fputs" | "puts" => {
            let length = memory.c_string_length(arg(0)).map_err(|e| format!("{name} read failed: {e:?}"))?;
            let text = memory.read_bytes(arg(0), length).map_err(|e| format!("{name} read failed: {e:?}"))?;
            let mut bytes = text;
            let file = if name == "puts" { bytes.push(b'\n'); state.stdio.std_base + FILE_SIZE } else { arg(1) };
            Ok(if write_stream(state, memory, file, &bytes)? { 1 } else { EOF })
        }
        "fgetc" | "getc" | "getchar" => {
            let file = if name == "getchar" { state.stdio.std_base } else { arg(0) };
            Ok(next_byte(state, memory, file)?.map_or(EOF, |byte| byte as u64))
        }
        "ungetc" => {
            if arg(0) as u32 as i32 == -1 { return Ok(EOF); }
            match stream(state, arg(1)) {
                Some(stream) => { stream.pending.push_front(arg(0) as u8); stream.eof = false; Ok(arg(0) as u8 as u64) }
                None => { errno(state, memory, EBADF); Ok(EOF) }
            }
        }
        "fgets" => {
            let (buffer, size, file) = (arg(0), arg(1) as u32 as i32, arg(2));
            if size <= 0 { return Ok(0); }
            let mut written = 0u64;
            while (written as i32) < size - 1 {
                let Some(byte) = next_byte(state, memory, file)? else { break };
                memory.write_u8(buffer + written, byte).map_err(|e| format!("fgets write failed: {e:?}"))?;
                written += 1;
                if byte == b'\n' { break; }
            }
            if written == 0 { return Ok(0); }
            memory.write_u8(buffer + written, 0).map_err(|e| format!("fgets write failed: {e:?}"))?;
            Ok(buffer)
        }
        "fseek" | "fseeko" | "rewind" => {
            let file = arg(0);
            let (offset, whence) = if name == "rewind" { (0i64, 0u64) } else { (arg(1) as i64, arg(2) & 0xFFFF_FFFF) };
            let Some(fd) = descriptor(state, file) else { errno(state, memory, EBADF); return Ok(EOF); };
            let ahead = stream(state, file).map(|s| std::mem::take(&mut s.pending).len()).unwrap_or(0) as i64;
            // A relative seek must start from the guest's logical position, not the read-ahead position.
            let offset = if whence == SEEK_CUR { offset - ahead } else { offset };
            let moved = fs_call(state, memory, "lseek", &[fd as u64, offset as u64, whence])?;
            if let Some(s) = stream(state, file) { s.eof = false; if moved == u64::MAX { s.error = true; } }
            if name == "rewind" { return Ok(0); }
            Ok(if moved == u64::MAX { EOF } else { 0 })
        }
        "ftell" | "ftello" => {
            let file = arg(0);
            let Some(fd) = descriptor(state, file) else { errno(state, memory, EBADF); return Ok(EOF); };
            let ahead = stream(state, file).map_or(0, |s| s.pending.len()) as u64;
            let position = fs_call(state, memory, "lseek", &[fd as u64, 0, SEEK_CUR])?;
            Ok(if position == u64::MAX { EOF } else { position - ahead })
        }
        "feof" => Ok(stream(state, arg(0)).map_or(0, |s| s.eof as u64)),
        "ferror" => Ok(stream(state, arg(0)).map_or(0, |s| s.error as u64)),
        "clearerr" => { if let Some(s) = stream(state, arg(0)) { s.eof = false; s.error = false; } Ok(0) }
        "fileno" => match descriptor(state, arg(0)) {
            Some(fd) => Ok(fd as u64),
            None => { errno(state, memory, EBADF); Ok(EOF) }
        },
        "remove" => {
            let removed = fs_call(state, memory, "unlink", &[arg(0)])?;
            if removed == 0 { return Ok(0); }
            let removed = fs_call(state, memory, "rmdir", &[arg(0)])?;
            Ok(if removed == 0 { 0 } else { EOF })
        }
        other => Err(format!("{other} is not a stdio function")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn setup() -> (GuestMemory, SharedLibcState, std::path::PathBuf) {
        let mut memory = GuestMemory::new(0x10000, 0x10000).unwrap();
        memory.configure_heap(0x8000).unwrap();
        let root = std::env::temp_dir().join(format!("stride-stdio-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = LibcState::default();
        let libc = Mutex::new(state);
        libc.lock().unwrap().fs.sandbox = Some(crate::libc_fs::Sandbox {
            root: std::sync::Arc::new(Mutex::new(Some(root.clone()))),
            package: "com.test".into(),
        });
        libc.lock().unwrap().stdio.std_base = memory.heap_allocate(FILE_SIZE as usize * 3).unwrap();
        (memory, libc, root)
    }

    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let a = memory.heap_allocate(text.len() + 1).unwrap();
        memory.write_bytes(a, text.as_bytes()).unwrap();
        memory.write_u8(a + text.len() as u64, 0).unwrap();
        a
    }

    #[test]
    fn every_listed_function_is_handled() {
        let (mut memory, libc, _root) = setup();
        for (name, _, _) in STDIO_ABI {
            if let Err(message) = call(name, &[0, 0, 0, 0], &mut memory, &libc) {
                assert!(!message.contains("is not a stdio function"), "{name} is listed but not implemented");
            }
        }
    }

    fn c(memory: &mut GuestMemory, libc: &SharedLibcState, name: &str, args: &[u64]) -> u64 {
        call(name, args, memory, libc).unwrap()
    }

    #[test]
    fn files_round_trip_through_fopen_fwrite_fgets_fseek() {
        let (mut memory, libc, root) = setup();
        let path = put(&mut memory, "data.txt");
        let w = put(&mut memory, "w");
        let r = put(&mut memory, "r");
        let out = c(&mut memory, &libc, "fopen", &[path, w]);
        assert_ne!(out, 0);
        let text = put(&mut memory, "line one\nline two\n");
        assert_eq!(c(&mut memory, &libc, "fwrite", &[text, 1, 18, out]), 18);
        assert_eq!(c(&mut memory, &libc, "fputc", &[b'!' as u64, out]), b'!' as u64);
        assert_eq!(c(&mut memory, &libc, "fclose", &[out]), 0);
        assert_eq!(std::fs::read(root.join("data/data/com.test/data.txt")).or_else(|_| std::fs::read(root.join("data.txt"))).unwrap(), b"line one\nline two\n!");

        let input = c(&mut memory, &libc, "fopen", &[path, r]);
        assert_ne!(input, 0);
        let buffer = memory.heap_allocate(64).unwrap();
        assert_eq!(c(&mut memory, &libc, "fgets", &[buffer, 64, input]), buffer);
        assert_eq!(memory.read_c_string(buffer, 64).unwrap(), b"line one\n");
        assert_eq!(c(&mut memory, &libc, "ftell", &[input]), 9, "ftell hides the read-ahead");
        assert_eq!(c(&mut memory, &libc, "ungetc", &[b'X' as u64, input]), b'X' as u64);
        assert_eq!(c(&mut memory, &libc, "fgetc", &[input]), b'X' as u64);
        assert_eq!(c(&mut memory, &libc, "fseek", &[input, 0, 0]), 0);
        assert_eq!(c(&mut memory, &libc, "fread", &[buffer, 4, 2, input]), 2);
        assert_eq!(memory.read_bytes(buffer, 8).unwrap(), b"line one");
        assert_eq!(c(&mut memory, &libc, "fseek", &[input, 0, 2]), 0);
        assert_eq!(c(&mut memory, &libc, "fgetc", &[input]), u64::MAX);
        assert_eq!(c(&mut memory, &libc, "feof", &[input]), 1);
        assert_eq!(c(&mut memory, &libc, "fclose", &[input]), 0);
        let missing = put(&mut memory, "nope.txt");
        assert_eq!(c(&mut memory, &libc, "fopen", &[missing, r]), 0, "missing file fails honestly");
    }

    #[test]
    fn std_streams_log_and_fprintf_goes_through_the_stream() {
        let (mut memory, libc, _root) = setup();
        let base = libc.lock().unwrap().stdio.std_base;
        let msg = put(&mut memory, "hello stderr\n");
        assert_eq!(c(&mut memory, &libc, "fputs", &[msg, base + 2 * FILE_SIZE]), 1);
        assert_eq!(c(&mut memory, &libc, "fileno", &[base + 2 * FILE_SIZE]), 2);
        let fmt = put(&mut memory, "v=%d\n");
        let mut cpu = crate::arm64_guest::Arm64Cpu::default();
        cpu.x[0] = base + FILE_SIZE;
        cpu.x[1] = fmt;
        cpu.x[2] = 42;
        assert_eq!(crate::printf::call("fprintf", &cpu, &mut memory, &libc).unwrap(), 5);
        let log = libc.lock().unwrap().log_lines.iter().cloned().collect::<Vec<_>>().join("|");
        assert!(log.contains("hello stderr"), "{log}");
        assert!(log.contains("v=42"), "{log}");
    }
}
